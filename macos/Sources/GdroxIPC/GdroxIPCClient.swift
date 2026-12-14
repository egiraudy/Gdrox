// Copyright 2026 The Gdrox Contributors
// SPDX-License-Identifier: Apache-2.0
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

import CryptoKit
import Darwin
import Foundation

public enum GdroxIPCError: Error, LocalizedError, Sendable {
    case socketPathTooLong(String, Int)
    case connectFailed(String)
    case ioFailed(String)
    case agentError(String)
    case localizedAgentError(LocalizedMessageDTO, fallback: String)
    case invalidResponse(String)
    case disallowedURL(String)

    public var errorDescription: String? {
        switch self {
        case let .socketPathTooLong(path, len):
            return "IPC socket path exceeds macOS 103-byte sun_path limit (\(len) B): \(path)"
        case let .connectFailed(msg): return "Could not connect to gdrox-agent: \(msg)"
        case let .ioFailed(msg): return "IPC I/O error: \(msg)"
        case let .agentError(msg): return "Agent error: \(msg)"
        case let .localizedAgentError(_, fallback): return "Agent error: \(fallback)"
        case let .invalidResponse(msg): return "Invalid IPC response: \(msg)"
        case let .disallowedURL(msg): return "Disallowed URL: \(msg)"
        }
    }
}

/// Pure Darwin `AF_UNIX` client communicating with per-profile `gdrox-agent` instances
/// over the single short-path App Group (or dev Cache) Unix domain socket.
public struct GdroxIPCClient: Sendable {
    public let profileID: String
    public let appGroupID: String?

    public init(profileID: String, appGroupID: String? = ProcessInfo.processInfo.environment["GDROX_APP_GROUP"]) {
        self.profileID = profileID
        self.appGroupID = appGroupID?.isEmpty == true ? nil : appGroupID
    }

    public func socketPath() throws -> String {
        let home = NSHomeDirectory()
        let path: String
        if let group = appGroupID {
            path = "\(home)/Library/Group Containers/\(group)/s/\(profileID).sock"
        } else {
            path = "\(home)/Library/Caches/gdrox/s/\(profileID).sock"
        }
        let byteLen = path.utf8.count
        if byteLen > GdroxProtocol.maxSunPathBytes {
            throw GdroxIPCError.socketPathTooLong(path, byteLen)
        }
        return path
    }

    /// Discovers configured profiles under `~/Library/Application Support/Gdrox/profiles/`.
    public static func discoverProfiles() -> [ProfileMetadataFile] {
        let dir = URL(fileURLWithPath: NSHomeDirectory())
            .appendingPathComponent("Library/Application Support/Gdrox/profiles")
        guard let entries = try? FileManager.default.contentsOfDirectory(
            at: dir,
            includingPropertiesForKeys: nil
        ) else {
            return []
        }
        var results: [ProfileMetadataFile] = []
        for entry in entries {
            let file = entry.appendingPathComponent("profile.json")
            if let data = try? Data(contentsOf: file),
               let parsed = try? JSONDecoder().decode(ProfileMetadataFile.self, from: data) {
                results.append(parsed)
            }
        }
        return results.sorted { $0.profile_id < $1.profile_id }
    }

    /// Configures timeouts and `SO_NOSIGPIPE` on a client Unix socket so writing to a
    /// restarting/closed agent socket returns `EPIPE` instead of terminating the app with `SIGPIPE`.
    public static func configureSocketOptions(_ fd: Int32, timeoutSecs: Int = 10) {
        var noSigPipe: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &noSigPipe, socklen_t(MemoryLayout<Int32>.size))
        var tv = timeval(tv_sec: timeoutSecs, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
    }

    /// Runs a subprocess and drains stdout/stderr BEFORE `waitUntilExit()` so output exceeding
    /// the 64 KiB macOS pipe buffer never deadlocks.
    public static func runCapturingOutput(executableURL: URL, arguments: [String]) throws -> (status: Int32, output: String) {
        let proc = Process()
        proc.executableURL = executableURL
        proc.arguments = arguments
        let pipe = Pipe()
        proc.standardOutput = pipe
        proc.standardError = pipe
        try proc.run()
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        proc.waitUntilExit()
        let text = String(data: data, encoding: .utf8)?
            .trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return (proc.terminationStatus, text)
    }

    /// Requests that can take long: the agent serialises them behind the running sync cycle
    /// (`sync_lock`, which `report` also takes since #191) or they wait on a full scan or on Drive
    /// (an export, the shared-drive list), so 10 s is far too short (#196).
    static let syncLockedOps: Set<String> = [
        "select_folder", "apply_folder_selections", "restore_holding", "delete_holding", "empty_holding",
        "resolve_conflict", "rename_disambiguated", "enable_shared_drive", "poll_shared_drive_now",
        "report", "export_offline_copy", "list_shared_drives",
    ]

    /// Same bound as the agent's frame cap (`gdrox-ipc`, 32 MiB).
    static let maxFrameBytes = 32 * 1024 * 1024

    public func sendRaw(requestObject: [String: Any]) throws -> ResponsePayloadDTO {
        let envelope: [String: Any] = [
            "version": GdroxProtocol.version,
            "request": requestObject,
        ]
        var reqData = try JSONSerialization.data(withJSONObject: envelope, options: [])
        reqData.append(0x0A) // newline delimiter

        let path = try socketPath()
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        if fd < 0 {
            throw GdroxIPCError.connectFailed(String(cString: strerror(errno)))
        }
        defer { Darwin.close(fd) }

        let op = requestObject["op"] as? String ?? ""
        Self.configureSocketOptions(fd, timeoutSecs: Self.syncLockedOps.contains(op) ? 300 : 10)

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let pathBytes = Array(path.utf8)
        withUnsafeMutableBytes(of: &addr.sun_path) { rawBuf in
            for (idx, b) in pathBytes.enumerated() where idx < rawBuf.count - 1 {
                rawBuf[idx] = b
            }
        }

        let connectRC = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.connect(fd, sockPtr, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        if connectRC != 0 {
            throw GdroxIPCError.connectFailed(String(cString: strerror(errno)))
        }

        return try Self.exchangeConnectedSocket(fd: fd, requestData: reqData)
    }

    /// Performs peer-UID verification, framed JSON write/read, and envelope decoding on an already
    /// connected `AF_UNIX` stream descriptor.
    static func exchangeConnectedSocket(fd: Int32, requestData reqData: Data) throws -> ResponsePayloadDTO {
        // Verify peer belongs to our own OS user (defense-in-depth on client side too).
        var peerUID: uid_t = 0
        var peerGID: gid_t = 0
        if getpeereid(fd, &peerUID, &peerGID) != 0 || peerUID != geteuid() {
            throw GdroxIPCError.connectFailed("IPC peer UID verification failed")
        }

        try reqData.withUnsafeBytes { rawBuf in
            var sent = 0
            while sent < rawBuf.count {
                let n = Darwin.write(fd, rawBuf.baseAddress!.advanced(by: sent), rawBuf.count - sent)
                if n < 0 && errno == EINTR {
                    continue
                }
                if n <= 0 {
                    throw GdroxIPCError.ioFailed(String(cString: strerror(errno)))
                }
                sent += n
            }
        }

        var responseBytes = Data()
        var chunk = [UInt8](repeating: 0, count: 65536)
        while true {
            let n = Darwin.read(fd, &chunk, chunk.count)
            if n < 0 {
                if errno == EINTR {
                    continue
                }
                if errno == EAGAIN {
                    // SO_RCVTIMEO expired: the agent may still finish the request after we stop waiting.
                    throw GdroxIPCError.ioFailed(
                        "gdrox-agent did not answer in time; it may still complete the change. Refresh to check."
                    )
                }
                throw GdroxIPCError.ioFailed(String(cString: strerror(errno)))
            }
            if n == 0 {
                break
            }
            let slice = chunk[0..<n]
            responseBytes.append(contentsOf: slice)
            if slice.contains(0x0A) {
                break
            }
            if responseBytes.count > Self.maxFrameBytes {
                throw GdroxIPCError.invalidResponse("agent reply is larger than the 32 MiB frame limit")
            }
        }

        let env = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: responseBytes)
        if !env.ok {
            if let locMsg = env.error_message {
                throw GdroxIPCError.localizedAgentError(locMsg, fallback: env.error ?? locMsg.code)
            }
            throw GdroxIPCError.agentError(env.error ?? "unknown agent error")
        }
        guard let payload = env.payload else {
            throw GdroxIPCError.invalidResponse("missing payload")
        }
        return payload
    }

    public func ping() -> Bool {
        (try? sendRaw(requestObject: ["op": "ping"])) != nil
    }

    public func status() throws -> ProfileStatusDTO {
        let payload = try sendRaw(requestObject: ["op": "status"])
        guard let dto = payload.asStatus() else {
            throw GdroxIPCError.invalidResponse("expected status payload")
        }
        return dto
    }

    public func pause() throws -> ProfileStatusDTO {
        let payload = try sendRaw(requestObject: ["op": "pause"])
        guard let dto = payload.asStatus() else {
            throw GdroxIPCError.invalidResponse("expected status payload")
        }
        return dto
    }

    /// Asks the agent to exit, which releases the profile lock that offline CLI writes need.
    public func shutdown() throws {
        _ = try sendRaw(requestObject: ["op": "shutdown"])
    }

    public func resume() throws -> ProfileStatusDTO {
        let payload = try sendRaw(requestObject: ["op": "resume"])
        guard let dto = payload.asStatus() else {
            throw GdroxIPCError.invalidResponse("expected status payload")
        }
        return dto
    }

    public func syncNow() throws -> ProfileStatusDTO {
        let payload = try sendRaw(requestObject: ["op": "sync_now"])
        guard let dto = payload.asStatus() else {
            throw GdroxIPCError.invalidResponse("expected status payload")
        }
        return dto
    }

    public func report() throws -> SyncPlanReportDTO {
        let payload = try sendRaw(requestObject: ["op": "report"])
        guard let dto = payload.asReport() else {
            throw GdroxIPCError.invalidResponse("expected report payload")
        }
        return dto
    }

    public func approve(enableWrite: Bool) throws -> ProfileStatusDTO {
        let payload = try sendRaw(requestObject: ["op": "approve", "enable_write": enableWrite])
        guard let dto = payload.asStatus() else {
            throw GdroxIPCError.invalidResponse("expected status payload")
        }
        return dto
    }

    public func activityLog(
        days: Int = 45,
        action: String? = nil,
        pathContains: String? = nil,
        limit: Int = 100
    ) throws -> [ActivityItemDTO] {
        var req: [String: Any] = [
            "op": "query_activity_log",
            "days": days,
            "limit": limit,
        ]
        if let action, !action.isEmpty {
            req["action"] = action
        }
        if let pathContains, !pathContains.isEmpty {
            req["path_contains"] = pathContains
        }
        let payload = try sendRaw(requestObject: req)
        return payload.entries ?? []
    }

    public func folderTree() throws -> [FolderTreeNodeDTO] {
        let payload = try sendRaw(requestObject: ["op": "get_folder_tree"])
        return payload.nodes ?? []
    }

    public func folderPending() throws -> FolderPendingDTO {
        let payload = try sendRaw(requestObject: ["op": "get_folder_pending"])
        guard let dto = payload.asFolderPending() else {
            throw GdroxIPCError.invalidResponse("expected folder_pending payload")
        }
        return dto
    }

    public func selectFolder(folder: String, mode: String, apply: Bool) throws -> String {
        try selectFolderResult(folder: folder, mode: mode, apply: apply).text
    }

    public func selectFolderResult(folder: String, mode: String, apply: Bool) throws -> AgentMessageResult {
        let payload = try sendRaw(requestObject: [
            "op": "select_folder",
            "folder": folder,
            "mode": mode,
            "apply": apply,
        ])
        return AgentMessageResult(text: payload.text ?? "Updated folder selection.", message: payload.message)
    }

    public func applyFolderSelections(_ changes: [FolderSelectionChangeDTO]) throws -> String {
        try applyFolderSelectionsResult(changes).text
    }

    public func applyFolderSelectionsResult(_ changes: [FolderSelectionChangeDTO]) throws -> AgentMessageResult {
        let rawChanges: [[String: String]] = changes.map {
            ["folder_id": $0.folder_id, "mode": $0.mode]
        }
        let payload = try sendRaw(requestObject: [
            "op": "apply_folder_selections",
            "changes": rawChanges,
        ])
        return AgentMessageResult(text: payload.text ?? "Saved folder selection changes.", message: payload.message)
    }

    public func holdingList() throws -> [HeldItemDTO] {
        let payload = try sendRaw(requestObject: ["op": "list_holding"])
        return payload.items ?? []
    }

    public func restoreHolding(id: Int64) throws -> String {
        try restoreHoldingResult(id: id).text
    }

    public func restoreHoldingResult(id: Int64) throws -> AgentMessageResult {
        let payload = try sendRaw(requestObject: ["op": "restore_holding", "id": id])
        return AgentMessageResult(text: payload.text ?? "Restored.", message: payload.message)
    }

    public func deleteHolding(id: Int64) throws -> String {
        try deleteHoldingResult(id: id).text
    }

    public func deleteHoldingResult(id: Int64) throws -> AgentMessageResult {
        let payload = try sendRaw(requestObject: ["op": "delete_holding", "id": id])
        return AgentMessageResult(text: payload.text ?? "Deleted from holding.", message: payload.message)
    }

    public func emptyHolding() throws -> String {
        try emptyHoldingResult().text
    }

    public func emptyHoldingResult() throws -> AgentMessageResult {
        let payload = try sendRaw(requestObject: ["op": "empty_holding"])
        return AgentMessageResult(text: payload.text ?? "Emptied holding.", message: payload.message)
    }

    public func safetyHolds() throws -> [SafetyHoldDTO] {
        let payload = try sendRaw(requestObject: ["op": "list_safety_holds"])
        return payload.holds ?? []
    }

    /// Every path of one hold; `safetyHolds()` lists only the first few (#196).
    public func safetyHoldPaths(id: Int64) throws -> [String] {
        let payload = try sendRaw(requestObject: ["op": "safety_hold_paths", "id": id])
        guard let hold = payload.holds?.first(where: { $0.id == id }) else {
            throw GdroxIPCError.invalidResponse("expected safety hold \(id)")
        }
        return hold.sample_paths
    }

    public func approveSafetyHold(id: Int64) throws -> String {
        try approveSafetyHoldResult(id: id).text
    }

    public func approveSafetyHoldResult(id: Int64) throws -> AgentMessageResult {
        let payload = try sendRaw(requestObject: ["op": "approve_safety_hold", "id": id])
        return AgentMessageResult(text: payload.text ?? "Approved.", message: payload.message)
    }

    public func restoreSafetyHold(id: Int64) throws -> String {
        try restoreSafetyHoldResult(id: id).text
    }

    public func restoreSafetyHoldResult(id: Int64) throws -> AgentMessageResult {
        let payload = try sendRaw(requestObject: ["op": "restore_safety_hold", "id": id])
        return AgentMessageResult(text: payload.text ?? "Rejected.", message: payload.message)
    }

    public func conflicts() throws -> [ConflictDTO] {
        let payload = try sendRaw(requestObject: ["op": "list_conflicts"])
        return payload.conflicts ?? []
    }

    public func resolveConflict(id: Int64, resolution: String) throws -> String {
        try resolveConflictResult(id: id, resolution: resolution).text
    }

    public func resolveConflictResult(id: Int64, resolution: String) throws -> AgentMessageResult {
        let payload = try sendRaw(requestObject: [
            "op": "resolve_conflict",
            "id": id,
            "resolution": resolution,
        ])
        return AgentMessageResult(text: payload.text ?? "Resolved conflict.", message: payload.message)
    }

    public func disambiguatedItems() throws -> [DisambiguatedItemDTO] {
        let payload = try sendRaw(requestObject: ["op": "list_disambiguated"])
        return payload.disambiguated_items ?? []
    }

    public func renameDisambiguated(fileID: String, newName: String) throws -> String {
        try renameDisambiguatedResult(fileID: fileID, newName: newName).text
    }

    public func renameDisambiguatedResult(fileID: String, newName: String) throws -> AgentMessageResult {
        let payload = try sendRaw(requestObject: [
            "op": "rename_disambiguated",
            "file_id": fileID,
            "new_name": newName,
        ])
        return AgentMessageResult(text: payload.text ?? "Renamed item.", message: payload.message)
    }

    public func sharedDrives() throws -> [SharedDriveDTO] {
        let payload = try sendRaw(requestObject: ["op": "list_shared_drives"])
        return payload.drives ?? []
    }

    public func enableSharedDrive(driveID: String, enabled: Bool) throws -> String {
        try enableSharedDriveResult(driveID: driveID, enabled: enabled).text
    }

    public func enableSharedDriveResult(driveID: String, enabled: Bool) throws -> AgentMessageResult {
        let payload = try sendRaw(requestObject: [
            "op": "enable_shared_drive",
            "drive_id": driveID,
            "enabled": enabled,
        ])
        return AgentMessageResult(
            text: payload.text ?? (enabled ? "Enabled Shared Drive." : "Disabled Shared Drive."),
            message: payload.message
        )
    }

    public func pollSharedDriveNow(driveID: String) throws -> String {
        try pollSharedDriveNowResult(driveID: driveID).text
    }

    public func pollSharedDriveNowResult(driveID: String) throws -> AgentMessageResult {
        let payload = try sendRaw(requestObject: [
            "op": "poll_shared_drive_now",
            "drive_id": driveID,
        ])
        return AgentMessageResult(text: payload.text ?? "Polled Shared Drive.", message: payload.message)
    }

    public func getSettings() throws -> ProfileSettingsDTO {
        let payload = try sendRaw(requestObject: ["op": "get_settings"])
        guard let dto = payload.asSettings() else {
            throw GdroxIPCError.invalidResponse("expected settings payload")
        }
        return dto
    }

    public func updateSettings(
        pauseOnMetered: Bool,
        maxDownloadBytesPerSec: UInt64?,
        maxUploadBytesPerSec: UInt64?,
        timezone: String? = nil,
        debugAPILogging: Bool? = nil
    ) throws -> ProfileSettingsDTO {
        var req: [String: Any] = [
            "op": "update_settings",
            "pause_on_metered": pauseOnMetered,
        ]
        if let debugAPILogging { req["debug_api_logging"] = debugAPILogging }
        req["max_download_bytes_per_sec"] = maxDownloadBytesPerSec ?? NSNull()
        req["max_upload_bytes_per_sec"] = maxUploadBytesPerSec ?? NSNull()
        if let timezone, !timezone.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            req["timezone"] = timezone.trimmingCharacters(in: .whitespacesAndNewlines)
        }
        let payload = try sendRaw(requestObject: req)
        guard let dto = payload.asSettings() else {
            throw GdroxIPCError.invalidResponse("expected settings payload")
        }
        return dto
    }

    public func setWriteMode(enabled: Bool) throws -> ProfileStatusDTO {
        let payload = try sendRaw(requestObject: [
            "op": "set_write_mode",
            "enabled": enabled,
        ])
        guard let st = payload.asStatus() else {
            throw GdroxIPCError.invalidResponse("expected status payload")
        }
        return st
    }

    public func badgeStatus(relPath: String) throws -> BadgeState {
        let payload = try sendRaw(requestObject: ["op": "badge_status", "rel_path": relPath])
        return payload.state ?? .unknown
    }

    public func driveLink(relPath: String) throws -> URL {
        let payload = try sendRaw(requestObject: ["op": "drive_link", "rel_path": relPath])
        guard let raw = payload.url else {
            throw GdroxIPCError.invalidResponse("missing url")
        }
        return try StubURLValidator.validateGoogleURL(raw)
    }

    public func exportOfflineCopy(relPath: String, format: String, destPath: String) throws -> String {
        let payload = try sendRaw(requestObject: [
            "op": "export_offline_copy",
            "rel_path": relPath,
            "format": format,
            "dest_path": destPath,
        ])
        return payload.text ?? "Exported."
    }
}

/// Validates URLs extracted from `.gdoc`/`.gsheet`/`.gslides`/`.gshortcut` stubs or IPC
/// strictly against HTTPS + allowed Google domains before opening in the default browser.
public enum StubURLValidator {
    private static let allowedHosts: Set<String> = [
        "accounts.google.com",
        "drive.google.com",
        "docs.google.com",
        "sheets.google.com",
        "slides.google.com",
        "forms.google.com",
        "sites.google.com",
        "drawings.google.com",
        "mymaps.google.com",
    ]

    public static func validateGoogleURL(_ raw: String) throws -> URL {
        guard let url = URL(string: raw),
              url.scheme?.lowercased() == "https",
              let host = url.host?.lowercased(),
              allowedHosts.contains(host)
        else {
            throw GdroxIPCError.disallowedURL(raw)
        }
        return url
    }
}

/// JSON payload serialized inside `.gdoc`, `.gsheet`, `.gslides`, `.gshortcut`, etc. stub files.
public struct StubFilePayload: Decodable, Sendable {
    public let doc_id: String
    public let url: String
    public let resource_key: String?
    public let email: String?
    public let target_id: String?
}

/// Resolves Google Workspace stub files into validated HTTPS Google URLs with account hints.
///
/// Per architecture spec: when the stub lives inside a synced Gdrox root and the profile agent
/// is reachable, identity is resolved from the agent's SQLite `synced_node` table via IPC
/// rather than trusting user-editable JSON bytes.
public enum StubFileOpener {
    public static let stubExtensions: Set<String> = [
        "gdoc", "gsheet", "gslides", "gdraw", "gform", "gsite", "gmap", "gshortcut", "glink",
    ]

    public static func isStubFile(_ url: URL) -> Bool {
        stubExtensions.contains(url.pathExtension.lowercased())
    }

    public static func appendHints(to baseURL: String, email: String?, resourceKey: String?) -> String {
        guard var comps = URLComponents(string: baseURL) else { return baseURL }
        var items = comps.queryItems ?? []
        if let email, !email.isEmpty, !items.contains(where: { $0.name == "authuser" }) {
            items.append(URLQueryItem(name: "authuser", value: email))
        }
        if let rk = resourceKey, !rk.isEmpty, !items.contains(where: { $0.name == "resourcekey" }) {
            items.append(URLQueryItem(name: "resourcekey", value: rk))
        }
        if !items.isEmpty {
            comps.queryItems = items
        }
        return comps.string ?? baseURL
    }

    public static func resolveOpenURL(
        fileURL: URL,
        profiles: [ProfileMetadataFile] = GdroxIPCClient.discoverProfiles(),
        ipcLookup: ((_ profileID: String, _ relPath: String) throws -> URL)? = nil
    ) throws -> URL {
        // Symlinks resolved on both sides (`/var` vs `/private/var`); the file itself is not
        // followed, only its folder (#196).
        func real(_ url: URL) -> String { url.resolvingSymlinksInPath().standardizedFileURL.path }
        let stdPath = real(fileURL.deletingLastPathComponent()) + "/" + fileURL.lastPathComponent
        for profile in profiles {
            guard let root = profile.sync_root else { continue }
            let rootPath = real(URL(fileURLWithPath: root))
            if stdPath.hasPrefix(rootPath + "/") {
                let relPath = String(stdPath.dropFirst(rootPath.count + 1))
                let lookup = ipcLookup ?? { pid, rel in
                    try GdroxIPCClient(profileID: pid).driveLink(relPath: rel)
                }
                do {
                    let resolved = try lookup(profile.profile_id, relPath)
                    return try StubURLValidator.validateGoogleURL(resolved.absoluteString)
                } catch GdroxIPCError.connectFailed, GdroxIPCError.socketPathTooLong {
                    // Agent not running: the file's own link below is all there is.
                }
                // Any other answer (say, a copied stub the agent refuses) is the agent's verdict:
                // reported, not overridden by the file's JSON (#196).
            }
        }

        // Fallback when agent is stopped or file was copied outside the sync root:
        // parse JSON payload and strictly validate against allowed HTTPS Google domains.
        let data = try Data(contentsOf: fileURL)
        let payload = try JSONDecoder().decode(StubFilePayload.self, from: data)
        let withHints = appendHints(
            to: payload.url,
            email: payload.email,
            resourceKey: payload.resource_key
        )
        return try StubURLValidator.validateGoogleURL(withHints)
    }
}

/// Validates release manifests (HTTPS-only trusted hosts, no userinfo spoofing, strict SemVer upgrade, 64-hex SHA-256).
public enum UpdateManifestValidator {
    public static let allowedHosts: Set<String> = [
        "github.com",
        "objects.githubusercontent.com",
        "release-assets.githubusercontent.com",
        "releases.gdrox.app",
    ]

    public static let allowedGitHubRepoPrefixes: [String] = [
        "/egiraudy/gdrox/",
    ]

    public struct SemVer: Comparable, Sendable {
        public let major: Int
        public let minor: Int
        public let patch: Int
        public let preRelease: String?

        public init?(_ raw: String) {
            let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
            let stripped = trimmed.hasPrefix("v") ? String(trimmed.dropFirst()) : trimmed
            let withoutBuild = stripped.split(separator: "+", maxSplits: 1, omittingEmptySubsequences: false).first ?? ""
            let dashSplit = withoutBuild.split(separator: "-", maxSplits: 1, omittingEmptySubsequences: false)
            let core = dashSplit[0]
            let pre: String?
            if dashSplit.count == 2 {
                guard !dashSplit[1].isEmpty else { return nil }
                pre = String(dashSplit[1])
            } else {
                pre = nil
            }
            // Exactly three plain non-negative integers: `1.2.foo.3` or `1.2.+3` is not a version (#196).
            let fields = core.split(separator: ".", omittingEmptySubsequences: false)
            guard fields.count == 3,
                  fields.allSatisfy({ !$0.isEmpty && $0.allSatisfy(\.isASCII) && $0.allSatisfy(\.isNumber) })
            else { return nil }
            if let pre, !Self.validPreRelease(pre) { return nil }
            let parts = fields.compactMap { Int($0) }
            guard parts.count == 3 else { return nil }
            self.major = parts[0]
            self.minor = parts[1]
            self.patch = parts[2]
            self.preRelease = pre
        }

        public static func < (lhs: SemVer, rhs: SemVer) -> Bool {
            if (lhs.major, lhs.minor, lhs.patch) != (rhs.major, rhs.minor, rhs.patch) {
                return (lhs.major, lhs.minor, lhs.patch) < (rhs.major, rhs.minor, rhs.patch)
            }
            switch (lhs.preRelease, rhs.preRelease) {
            case (nil, nil): return false
            case (.some, nil): return true
            case (nil, .some): return false
            case let (.some(a), .some(b)): return preReleaseLess(a, b)
            }
        }

        /// Dot-separated identifiers of letters, digits and hyphens, none empty.
        static func validPreRelease(_ s: String) -> Bool {
            s.split(separator: ".", omittingEmptySubsequences: false).allSatisfy { id in
                !id.isEmpty && id.allSatisfy { $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "-") }
            }
        }

        /// SemVer 2.0 precedence: identifier by identifier, numbers compared as numbers and below
        /// words, and a shorter list first when one is a prefix of the other (`alpha.2 < alpha.10`).
        static func preReleaseLess(_ a: String, _ b: String) -> Bool {
            let x = a.split(separator: "."), y = b.split(separator: ".")
            for (l, r) in zip(x, y) where l != r {
                switch (Int(l), Int(r)) {
                case let (.some(m), .some(n)): return m < n
                case (.some, nil): return true
                case (nil, .some): return false
                case (nil, nil): return l < r
                }
            }
            return x.count < y.count
        }
    }

    /// Fetches an update file, following redirects only to allowed hosts (`UpdateRedirectGuard`)
    /// and refusing a non-2xx answer (#196).
    public static func fetch(_ url: URL) async throws -> Data {
        let (data, response) = try await URLSession.shared.data(from: url, delegate: UpdateRedirectGuard())
        if let http = response as? HTTPURLResponse, !(200..<300).contains(http.statusCode) {
            throw GdroxIPCError.ioFailed("release server returned HTTP \(http.statusCode)")
        }
        return data
    }

    /// Checks a downloaded release against the signed manifest's SHA-256 (#196).
    public static func verifyArtifact(_ data: Data, sha256 expected: String) throws {
        let actual = SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
        guard actual == expected.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() else {
            throw GdroxIPCError.invalidResponse("downloaded update does not match the signed checksum")
        }
    }

    public static func validateDownloadURL(_ raw: String) throws -> URL {
        guard let url = URL(string: raw),
              url.scheme?.lowercased() == "https",
              url.user == nil,
              url.password == nil,
              url.port == nil || url.port == 443,
              let host = url.host?.lowercased(),
              allowedHosts.contains(host)
        else {
            throw GdroxIPCError.disallowedURL(raw)
        }
        if host == "github.com" {
            let pathLower = url.path.lowercased()
            guard allowedGitHubRepoPrefixes.contains(where: { pathLower.hasPrefix($0) }) else {
                throw GdroxIPCError.disallowedURL(raw)
            }
        }
        return url
    }

    /// Returns the validated manifest if it represents a strict SemVer upgrade over `currentVersion`, else `nil`.
    /// Raw Ed25519 public key (base64) of the release signing key. Keep in sync with
    /// `UPDATE_SIGNING_PUBLIC_KEY_B64` in `crates/gdrox-core/src/updater.rs`.
    public static let signingPublicKeyBase64 = "algU9C8t7Ic3BETV6JGw8Tyyq3vvOnUKCTGkREkAaXM="

    /// Verifies `signatureData` (the base64 `update-manifest.json.sig`) over the manifest's exact
    /// bytes, then validates the manifest. The only entry point for manifests from the network.
    public static func evaluateSigned(
        currentVersion: String,
        manifestData: Data,
        signatureData: Data,
        publicKeyBase64: String = signingPublicKeyBase64
    ) throws -> ReleaseManifestDTO? {
        let sigText = String(decoding: signatureData, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
        guard let signature = Data(base64Encoded: sigText),
              let keyData = Data(base64Encoded: publicKeyBase64),
              let key = try? Curve25519.Signing.PublicKey(rawRepresentation: keyData),
              key.isValidSignature(signature, for: manifestData)
        else {
            throw GdroxIPCError.invalidResponse("release manifest signature is missing or invalid")
        }
        return try evaluate(currentVersion: currentVersion, manifestData: manifestData)
    }

    /// Whether this Mac's macOS (or `os`, for tests) meets a manifest's `min_macos_version`.
    /// Missing parts count as 0; a minimum that doesn't parse is not met (#197).
    public static func meetsMinimumMacOS(
        _ min: String?,
        os: OperatingSystemVersion = ProcessInfo.processInfo.operatingSystemVersion
    ) -> Bool {
        guard let min else { return true }
        let parts = min.trimmingCharacters(in: .whitespaces).split(separator: ".", omittingEmptySubsequences: false).map { Int($0) }
        guard !parts.isEmpty, parts.count <= 3, !parts.contains(nil) else { return false }
        let req = parts.compactMap { $0 } + Array(repeating: 0, count: 3 - parts.count)
        let cur = [os.majorVersion, os.minorVersion, os.patchVersion]
        return cur.lexicographicallyPrecedes(req) == false
    }

    /// Internal: callers go through `evaluateSigned` so the signature can't be skipped.
    static func evaluate(currentVersion: String, manifestData: Data) throws -> ReleaseManifestDTO? {
        let manifest = try JSONDecoder().decode(ReleaseManifestDTO.self, from: manifestData)
        guard let cur = SemVer(currentVersion), let next = SemVer(manifest.version) else {
            throw GdroxIPCError.invalidResponse("invalid semantic version in release manifest")
        }
        _ = try validateDownloadURL(manifest.download_url)
        let hex = manifest.sha256.trimmingCharacters(in: .whitespacesAndNewlines)
        guard hex.count == 64, hex.allSatisfy({ $0.isHexDigit }) else {
            throw GdroxIPCError.invalidResponse("invalid sha256 checksum in release manifest")
        }
        if cur.preRelease == nil && next.preRelease != nil {
            return nil
        }
        return next > cur ? manifest : nil
    }
}

/// Follows an update download's redirects only to hosts `UpdateManifestValidator` allows
/// (GitHub sends release assets through its asset CDN), so a redirect can't swap the host (#196).
public final class UpdateRedirectGuard: NSObject, URLSessionTaskDelegate, Sendable {
    public func urlSession(
        _ session: URLSession,
        task: URLSessionTask,
        willPerformHTTPRedirection response: HTTPURLResponse,
        newRequest request: URLRequest,
        completionHandler: @escaping @Sendable (URLRequest?) -> Void
    ) {
        completionHandler(Self.allow(request) ? request : nil)
    }

    static func allow(_ request: URLRequest) -> Bool {
        guard let raw = request.url?.absoluteString else { return false }
        return (try? UpdateManifestValidator.validateDownloadURL(raw)) != nil
    }
}

/// A speed-cap field in Settings: off, a positive whole number of KiB/s, or text that is neither.
/// Invalid text used to become "no limit" silently (#197).
public enum BandwidthCapInput: Equatable, Sendable {
    case unlimited
    case kbps(UInt64)
    case invalid

    public init(enabled: Bool, text: String) {
        guard enabled else { self = .unlimited; return }
        if let v = UInt64(text.trimmingCharacters(in: .whitespaces)), v > 0 {
            self = .kbps(v)
        } else {
            self = .invalid
        }
    }

    public var kbps: UInt64? {
        if case .kbps(let v) = self { return v }
        return nil
    }
}
