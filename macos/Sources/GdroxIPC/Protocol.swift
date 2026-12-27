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

import Foundation

public enum GdroxProtocol {
    public static let version: UInt32 = 1
    public static let maxSunPathBytes: Int = 103
}

/// Structured, localizable message sent by `gdrox-agent` alongside an English fallback (#264).
public struct LocalizedMessageDTO: Codable, Sendable, Equatable {
    public let code: String
    public let args: [String: String]

    public init(code: String, args: [String: String] = [:]) {
        self.code = code
        self.args = args
    }

    private enum CodingKeys: String, CodingKey {
        case code, args
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        code = try c.decode(String.self, forKey: .code)
        args = try c.decodeIfPresent([String: String].self, forKey: .args) ?? [:]
    }
}

/// A message returned by `gdrox-agent` carrying both an English fallback and optional structured code (#264).
public struct AgentMessageResult: Sendable, Equatable {
    public let text: String
    public let message: LocalizedMessageDTO?

    public init(text: String, message: LocalizedMessageDTO? = nil) {
        self.text = text
        self.message = message
    }
}

public enum BadgeState: String, Codable, Sendable {
    case synced
    case syncing
    case detached
    case conflict
    case excluded
    case paused
    case unknown
}

public struct ActiveWorkerDTO: Codable, Sendable, Equatable, Identifiable {
    public var id: String { "\(direction)-\(worker_id)" }
    public let worker_id: Int
    public let direction: String
    public let rel_path: String
    public let size_bytes: UInt64

    public init(worker_id: Int, direction: String, rel_path: String, size_bytes: UInt64) {
        self.worker_id = worker_id
        self.direction = direction
        self.rel_path = rel_path
        self.size_bytes = size_bytes
    }

    public var isDownload: Bool { direction == "download" }
    public var isUpload: Bool { direction == "upload" }

    public var fileName: String {
        rel_path.split(separator: "/").last.map(String.init) ?? rel_path
    }

    public var parentPath: String? {
        let parts = rel_path.split(separator: "/")
        guard parts.count > 1 else { return nil }
        return parts.dropLast().joined(separator: "/")
    }
}

public struct QueueSnapshotDTO: Codable, Sendable, Equatable {
    public let paused: Bool
    public let queued_downloads: UInt64
    public let queued_download_bytes: UInt64
    public let queued_uploads: UInt64
    public let queued_upload_bytes: UInt64
    public let queued_metadata_ops: UInt64
    public let active_transfers: UInt64
    public let bytes_per_sec_down: UInt64
    public let bytes_per_sec_up: UInt64
    public let max_download_workers: Int
    public let max_upload_workers: Int
    public let active_workers: [ActiveWorkerDTO]
    /// Share of the per-minute Drive API unit budget currently drawn down (0-100).
    public let quota_used_percent: Int
    /// Seconds left in a backoff after Drive rate-limited the agent (0 = not throttled).
    public let rate_limited_secs: UInt64

    public init(
        paused: Bool,
        queued_downloads: UInt64,
        queued_download_bytes: UInt64,
        queued_uploads: UInt64,
        queued_upload_bytes: UInt64,
        queued_metadata_ops: UInt64,
        active_transfers: UInt64,
        bytes_per_sec_down: UInt64,
        bytes_per_sec_up: UInt64,
        max_download_workers: Int = 8,
        max_upload_workers: Int = 6,
        active_workers: [ActiveWorkerDTO] = [],
        quota_used_percent: Int = 0,
        rate_limited_secs: UInt64 = 0
    ) {
        self.paused = paused
        self.queued_downloads = queued_downloads
        self.queued_download_bytes = queued_download_bytes
        self.queued_uploads = queued_uploads
        self.queued_upload_bytes = queued_upload_bytes
        self.queued_metadata_ops = queued_metadata_ops
        self.active_transfers = active_transfers
        self.bytes_per_sec_down = bytes_per_sec_down
        self.bytes_per_sec_up = bytes_per_sec_up
        self.max_download_workers = max_download_workers
        self.max_upload_workers = max_upload_workers
        self.active_workers = active_workers
        self.quota_used_percent = quota_used_percent
        self.rate_limited_secs = rate_limited_secs
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        paused = try c.decode(Bool.self, forKey: .paused)
        queued_downloads = try c.decode(UInt64.self, forKey: .queued_downloads)
        queued_download_bytes = try c.decode(UInt64.self, forKey: .queued_download_bytes)
        queued_uploads = try c.decode(UInt64.self, forKey: .queued_uploads)
        queued_upload_bytes = try c.decode(UInt64.self, forKey: .queued_upload_bytes)
        queued_metadata_ops = try c.decode(UInt64.self, forKey: .queued_metadata_ops)
        active_transfers = try c.decode(UInt64.self, forKey: .active_transfers)
        bytes_per_sec_down = try c.decode(UInt64.self, forKey: .bytes_per_sec_down)
        bytes_per_sec_up = try c.decode(UInt64.self, forKey: .bytes_per_sec_up)
        max_download_workers = try c.decodeIfPresent(Int.self, forKey: .max_download_workers) ?? 0
        max_upload_workers = try c.decodeIfPresent(Int.self, forKey: .max_upload_workers) ?? 0
        active_workers = try c.decodeIfPresent([ActiveWorkerDTO].self, forKey: .active_workers) ?? []
        quota_used_percent = try c.decodeIfPresent(Int.self, forKey: .quota_used_percent) ?? 0
        rate_limited_secs = try c.decodeIfPresent(UInt64.self, forKey: .rate_limited_secs) ?? 0
    }

    public var effectiveDownloadWorkers: Int {
        max_download_workers > 0 ? max_download_workers : 8
    }

    public var effectiveUploadWorkers: Int {
        max_upload_workers > 0 ? max_upload_workers : 6
    }

    public func activeWorker(direction: String, slot: Int) -> ActiveWorkerDTO? {
        active_workers.first { $0.direction == direction && $0.worker_id == slot }
    }
}

public struct ProfileStatusDTO: Codable, Sendable, Equatable {
    public let profile_id: String
    public let account_email: String?
    public let sync_root: String?
    public let sync_mode: String
    public let paused: Bool
    public let last_sync_pst: String?
    public let queue: QueueSnapshotDTO
    public let open_conflicts: UInt64
    public let held_count: UInt64
    public let pending_safety_holds: UInt64
    public let disambiguated_count: UInt64
    public let pause_on_metered: Bool
    public let network_online: Bool
    public let network_metered: Bool
    public let on_battery: Bool
    public let sync_phase: String?
    /// Machine code matching `sync_phase` for UI localization (#264); nil from older agents.
    public var sync_phase_code: String? = nil
    /// Why the agent paused itself, e.g. `auth_revoked_paused`; nil when user-paused or running.
    public var pause_reason: String? = nil
    /// The agent's version and build number (#272); nil from agents older than that.
    public var agent_version: String? = nil
    public var agent_build: String? = nil

    /// Signed in, but no sync folder chosen yet: the agent skips every cycle until setup finishes.
    public var isSetupUnfinished: Bool { sync_mode == "Unconfigured" }
    /// Why the agent is not syncing on purpose (it skips every cycle until setup and dry-run
    /// review are done), or nil when it syncs normally. Delegates to `GdroxL10n` (English).
    public var idleReason: String? {
        GdroxL10n(languageCode: "en").idleReason(for: self)
    }

    /// Secondary status line shown below the mode/phase row in the Menu Bar popover (English).
    /// UI code calls `GdroxL10n.menuBarSubtitle(for:)` directly for the active language.
    public var menuBarSubtitle: String? {
        GdroxL10n(languageCode: "en").menuBarSubtitle(for: self)
    }
}

public struct ProfileSettingsDTO: Codable, Sendable, Equatable {
    public let pause_on_metered: Bool
    public let max_download_bytes_per_sec: UInt64?
    public let max_upload_bytes_per_sec: UInt64?
    public let timezone: String?
    /// Absent from agents older than #196.
    public let debug_api_logging: Bool?
}

public struct DisambiguatedItemDTO: Codable, Sendable, Identifiable, Equatable {
    public var id: String { file_id }
    public let file_id: String
    public let drive_name: String
    public let local_name: String
    public let rel_path: String
    public let is_stub: Bool
}

public struct SharedDriveDTO: Codable, Sendable, Identifiable, Equatable {
    public var id: String { drive_id }
    public let drive_id: String
    public let name: String
    public let enabled: Bool
    public let last_polled_pst: String?
    public let last_activity_pst: String?
}

public struct ReleaseManifestDTO: Codable, Sendable, Equatable {
    public let version: String
    public let download_url: String
    public let sha256: String
    public let release_notes: String?
    public let published_at: String?
    public let min_macos_version: String?
}

public struct SyncPlanReportDTO: Codable, Sendable, Equatable {
    public let generated_at: String?
    public let adopt_count: UInt64
    public let download_count: UInt64
    public let download_bytes: UInt64
    public let upload_count: UInt64
    public let upload_bytes: UInt64
    public let conflict_count: UInt64
    public let disambiguation_count: UInt64
    public let skipped_count: UInt64
    /// All planned actions, and the first ones as report lines (empty from agents before #196).
    public var action_count: UInt64 = 0
    public var actions: [String] = []
}

public struct ActivityItemDTO: Codable, Sendable, Identifiable, Equatable {
    public let id: Int64
    public let timestamp_pst: String
    public let action: String
    public let rel_path: String?
    public let bytes: UInt64?
    public let outcome: String
    public let detail: String?
    public let detail_message: LocalizedMessageDTO?

    public init(
        id: Int64,
        timestamp_pst: String,
        action: String,
        rel_path: String?,
        bytes: UInt64?,
        outcome: String,
        detail: String?,
        detail_message: LocalizedMessageDTO? = nil
    ) {
        self.id = id
        self.timestamp_pst = timestamp_pst
        self.action = action
        self.rel_path = rel_path
        self.bytes = bytes
        self.outcome = outcome
        self.detail = detail
        self.detail_message = detail_message
    }
}

/// Effective synchronization state for a folder node, propagated up from descendants.
public enum FolderSyncStatus: Equatable, Sendable {
    /// This folder and all of its subfolders are included for synchronization.
    case synced
    /// Either this folder is excluded but contains one or more synced subfolders,
    /// or this folder is included with one or more excluded subfolders.
    case partial(syncedSubfolders: Int)
    /// Neither this folder nor any of its descendants is included for synchronization.
    case notSynced

    public var hasSyncedContent: Bool {
        switch self {
        case .synced, .partial: return true
        case .notSynced: return false
        }
    }
}

public struct FolderSelectionChangeDTO: Codable, Sendable, Equatable {
    public let folder_id: String
    public let mode: String

    public init(folder_id: String, mode: String) {
        self.folder_id = folder_id
        self.mode = mode
    }
}

public struct FolderTreeNodeDTO: Codable, Sendable, Identifiable, Equatable {
    public var id: String { folder_id }
    public let folder_id: String
    public let name: String
    public let total_files: UInt64
    public let total_bytes: UInt64
    public let rule: String
    public let has_explicit_rule: Bool
    public let pending_changes: UInt64
    public let active_syncing: Bool
    public let children: [FolderTreeNodeDTO]

    private enum CodingKeys: String, CodingKey {
        case folder_id, name, total_files, total_bytes, rule, has_explicit_rule
        case pending_changes, active_syncing, children
    }

    public init(
        folder_id: String,
        name: String,
        total_files: UInt64,
        total_bytes: UInt64,
        rule: String,
        has_explicit_rule: Bool,
        pending_changes: UInt64 = 0,
        active_syncing: Bool = false,
        children: [FolderTreeNodeDTO]
    ) {
        self.folder_id = folder_id
        self.name = name
        self.total_files = total_files
        self.total_bytes = total_bytes
        self.rule = rule
        self.has_explicit_rule = has_explicit_rule
        self.pending_changes = pending_changes
        self.active_syncing = active_syncing
        self.children = children
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        folder_id = try c.decode(String.self, forKey: .folder_id)
        name = try c.decode(String.self, forKey: .name)
        total_files = try c.decode(UInt64.self, forKey: .total_files)
        total_bytes = try c.decode(UInt64.self, forKey: .total_bytes)
        rule = try c.decode(String.self, forKey: .rule)
        has_explicit_rule = try c.decode(Bool.self, forKey: .has_explicit_rule)
        pending_changes = try c.decodeIfPresent(UInt64.self, forKey: .pending_changes) ?? 0
        active_syncing = try c.decodeIfPresent(Bool.self, forKey: .active_syncing) ?? false
        children = try c.decode([FolderTreeNodeDTO].self, forKey: .children)
    }

    /// Merges a lightweight `FolderPendingDTO` snapshot into an already-loaded folder tree,
    /// propagating pending counts and active-sync indicators upward from leaves to parents.
    public static func applyingPending(
        _ pending: FolderPendingDTO,
        to roots: [FolderTreeNodeDTO]
    ) -> [FolderTreeNodeDTO] {
        func apply(_ node: FolderTreeNodeDTO) -> FolderTreeNodeDTO {
            let directPending = pending.pending_by_folder[node.folder_id] ?? 0
            let directActive = pending.active_folder_id == node.folder_id
            let updatedChildren = node.children.map(apply)
            let childPending = updatedChildren.reduce(UInt64(0)) { acc, child in
                let (sum, overflow) = acc.addingReportingOverflow(child.pending_changes)
                return overflow ? UInt64.max : sum
            }
            let childActive = updatedChildren.contains { $0.active_syncing }
            let (totalPending, overflow) = directPending.addingReportingOverflow(childPending)
            return FolderTreeNodeDTO(
                folder_id: node.folder_id,
                name: node.name,
                total_files: node.total_files,
                total_bytes: node.total_bytes,
                rule: node.rule,
                has_explicit_rule: node.has_explicit_rule,
                pending_changes: overflow ? UInt64.max : totalPending,
                active_syncing: directActive || childActive,
                children: updatedChildren
            )
        }
        return roots.map(apply)
    }

    /// Builds a `folder_id -> Bool` map of whether each folder is effectively included in the saved tree.
    public static func effectiveIncludedMap(_ roots: [FolderTreeNodeDTO]) -> [String: Bool] {
        var out: [String: Bool] = [:]
        func visit(_ node: FolderTreeNodeDTO) {
            out[node.folder_id] = (node.rule == "include")
            for child in node.children {
                visit(child)
            }
        }
        for root in roots {
            visit(root)
        }
        return out
    }

    /// Computes this folder's synchronization state with upward propagation from all descendants.
    public func syncStatus() -> FolderSyncStatus {
        let stats = Self.subtreeSyncStats(self)
        if rule == "include" {
            if stats.excludedDescendants > 0 {
                return .partial(syncedSubfolders: stats.includedDescendants)
            }
            return .synced
        } else {
            if stats.includedDescendants > 0 {
                return .partial(syncedSubfolders: stats.includedDescendants)
            }
            return .notSynced
        }
    }

    /// Builds a lookup map of `folder_id -> FolderSyncStatus` across an entire folder forest
    /// (computed once from the unfiltered tree so indicators remain accurate during search).
    public static func computeSyncStatusMap(_ roots: [FolderTreeNodeDTO]) -> [String: FolderSyncStatus] {
        computeSyncStatusMap(roots, effectiveIncluded: effectiveIncludedMap(roots))
    }

    /// Builds a lookup map of `folder_id -> FolderSyncStatus` using an arbitrary staged
    /// `effectiveIncluded` map (supports unsaved tri-state checkbox previews).
    public static func computeSyncStatusMap(
        _ roots: [FolderTreeNodeDTO],
        effectiveIncluded: [String: Bool]
    ) -> [String: FolderSyncStatus] {
        var map: [String: FolderSyncStatus] = [:]
        func visit(_ node: FolderTreeNodeDTO) -> (includedDescendants: Int, excludedDescendants: Int) {
            var incDesc = 0
            var excDesc = 0
            for child in node.children {
                let childIncluded = effectiveIncluded[child.folder_id] ?? (child.rule == "include")
                let childStats = visit(child)
                incDesc += childStats.includedDescendants + (childIncluded ? 1 : 0)
                excDesc += childStats.excludedDescendants + (childIncluded ? 0 : 1)
            }
            let nodeIncluded = effectiveIncluded[node.folder_id] ?? (node.rule == "include")
            if nodeIncluded {
                map[node.folder_id] = excDesc > 0 ? .partial(syncedSubfolders: incDesc) : .synced
            } else {
                map[node.folder_id] = incDesc > 0 ? .partial(syncedSubfolders: incDesc) : .notSynced
            }
            return (incDesc, excDesc)
        }
        for root in roots {
            _ = visit(root)
        }
        return map
    }

    /// Toggles a folder's tri-state checkbox in a staged selection map:
    /// - `.notSynced` -> selects this folder and its entire subtree.
    /// - `.synced` -> unselects this folder and its entire subtree.
    /// - `.partial` -> cannot be changed directly (returns `currentEffective` unchanged).
    ///
    /// After updating the target subtree, propagates upward so an ancestor whose subfolders
    /// are now uniformly all-selected or all-unselected transitions automatically.
    public static func toggleFolderSelection(
        folderID: String,
        roots: [FolderTreeNodeDTO],
        currentEffective: [String: Bool]
    ) -> [String: Bool] {
        let statusMap = computeSyncStatusMap(roots, effectiveIncluded: currentEffective)
        guard let currentStatus = statusMap[folderID] else {
            return currentEffective
        }
        let targetIncluded: Bool
        switch currentStatus {
        case .synced:
            targetIncluded = false
        case .notSynced:
            targetIncluded = true
        case .partial:
            // Partially selected state is derived solely from subfolder statuses and cannot be changed directly.
            return currentEffective
        }

        var next = currentEffective

        func setSubtree(_ node: FolderTreeNodeDTO, included: Bool) {
            next[node.folder_id] = included
            for child in node.children {
                setSubtree(child, included: included)
            }
        }

        func findAndApply(_ nodes: [FolderTreeNodeDTO]) -> [FolderTreeNodeDTO]? {
            for node in nodes {
                if node.folder_id == folderID {
                    setSubtree(node, included: targetIncluded)
                    return []
                }
                if var ancestors = findAndApply(node.children) {
                    ancestors.append(node)
                    return ancestors
                }
            }
            return nil
        }

        guard let ancestors = findAndApply(roots) else {
            return currentEffective
        }

        // Bubble up from nearest parent to root: if all children of an ancestor are uniformly
        // selected or unselected, align the ancestor automatically.
        for ancestor in ancestors {
            let updatedMap = computeSyncStatusMap(roots, effectiveIncluded: next)
            let allChildrenSynced = !ancestor.children.isEmpty && ancestor.children.allSatisfy {
                updatedMap[$0.folder_id] == .synced
            }
            let allChildrenUnselected = !ancestor.children.isEmpty && ancestor.children.allSatisfy {
                updatedMap[$0.folder_id] == .notSynced
            }
            if allChildrenSynced {
                next[ancestor.folder_id] = true
            } else if allChildrenUnselected {
                next[ancestor.folder_id] = false
            }
        }
        return next
    }

    /// Returns the set of folder IDs whose staged effective inclusion differs from the saved tree.
    public static func changedFolderIDs(
        roots: [FolderTreeNodeDTO],
        desiredIncluded: [String: Bool]
    ) -> Set<String> {
        var changed: Set<String> = []
        func visit(_ node: FolderTreeNodeDTO) {
            let saved = (node.rule == "include")
            let want = desiredIncluded[node.folder_id] ?? saved
            if saved != want {
                changed.insert(node.folder_id)
            }
            for child in node.children {
                visit(child)
            }
        }
        for root in roots {
            visit(root)
        }
        return changed
    }

    /// Computes the minimal set of `include`, `exclude`, and `inherit` rule changes required to
    /// transition the saved tree to `desiredIncluded`.
    public static func computeSelectionDiff(
        roots: [FolderTreeNodeDTO],
        desiredIncluded: [String: Bool]
    ) -> [FolderSelectionChangeDTO] {
        var changes: [FolderSelectionChangeDTO] = []

        func visit(_ node: FolderTreeNodeDTO, parentDesiredIncluded: Bool?) {
            let curIncluded = (node.rule == "include")
            let want = desiredIncluded[node.folder_id] ?? curIncluded

            // Preserve CLI-detached folders unless the user explicitly checks them back in.
            if node.rule == "detached" && !want {
                for child in node.children {
                    visit(child, parentDesiredIncluded: false)
                }
                return
            }

            if let parentWant = parentDesiredIncluded {
                if want == parentWant {
                    if node.has_explicit_rule {
                        changes.append(FolderSelectionChangeDTO(folder_id: node.folder_id, mode: "inherit"))
                    }
                } else if !node.has_explicit_rule || curIncluded != want {
                    changes.append(
                        FolderSelectionChangeDTO(
                            folder_id: node.folder_id,
                            mode: want ? "include" : "exclude"
                        )
                    )
                }
            } else if want != curIncluded {
                changes.append(
                    FolderSelectionChangeDTO(
                        folder_id: node.folder_id,
                        mode: want ? "include" : "exclude"
                    )
                )
            }

            for child in node.children {
                visit(child, parentDesiredIncluded: want)
            }
        }

        for root in roots {
            visit(root, parentDesiredIncluded: nil)
        }
        return changes
    }

    private static func subtreeSyncStats(_ node: FolderTreeNodeDTO) -> (includedDescendants: Int, excludedDescendants: Int) {
        var inc = 0
        var exc = 0
        for child in node.children {
            let sub = subtreeSyncStats(child)
            inc += sub.includedDescendants + (child.rule == "include" ? 1 : 0)
            exc += sub.excludedDescendants + (child.rule == "include" ? 0 : 1)
        }
        return (inc, exc)
    }
}

public struct HeldItemDTO: Codable, Sendable, Identifiable, Equatable {
    public let id: Int64
    public let original_path: String
    public let reason: String
    public let reason_message: LocalizedMessageDTO?
    public let size_bytes: UInt64
    public let held_at_pst: String
    public let expires_at_pst: String

    public init(
        id: Int64,
        original_path: String,
        reason: String,
        size_bytes: UInt64,
        held_at_pst: String,
        expires_at_pst: String,
        reason_message: LocalizedMessageDTO? = nil
    ) {
        self.id = id
        self.original_path = original_path
        self.reason = reason
        self.reason_message = reason_message
        self.size_bytes = size_bytes
        self.held_at_pst = held_at_pst
        self.expires_at_pst = expires_at_pst
    }
}

public struct SafetyHoldDTO: Codable, Sendable, Identifiable, Equatable {
    public let id: Int64
    public let status: String
    public let direction: String
    public let reason: String
    public let reason_message: LocalizedMessageDTO?
    public let item_count: UInt64
    public let total_bytes: UInt64
    public let created_at_pst: String
    public let sample_paths: [String]

    public init(
        id: Int64,
        status: String,
        direction: String,
        reason: String,
        item_count: UInt64,
        total_bytes: UInt64,
        created_at_pst: String,
        sample_paths: [String],
        reason_message: LocalizedMessageDTO? = nil
    ) {
        self.id = id
        self.status = status
        self.direction = direction
        self.reason = reason
        self.reason_message = reason_message
        self.item_count = item_count
        self.total_bytes = total_bytes
        self.created_at_pst = created_at_pst
        self.sample_paths = sample_paths
    }
}

public struct ConflictDTO: Codable, Sendable, Identifiable, Equatable {
    public let id: Int64
    public let kind: String
    public let file_id: String
    public let original_path: String?
    public let conflicted_copy_path: String?
    public let detected_at_pst: String
    public let status: String
}

public struct ProfileMetadataFile: Codable, Sendable, Identifiable {
    public var id: String { profile_id }
    public let profile_id: String
    public let account_email: String?
    public let sync_root: String?
    public let sync_mode: String
    public let paused: Bool
    /// Written by `gdrox auth logout`; absent in profiles saved before #544.
    public var signed_out: Bool?

    public var isSignedOut: Bool { signed_out == true }

    /// Whether the app and the Supervisor keep an agent running for this profile.
    public var runsAgent: Bool { account_email != nil && sync_root != nil && !isSignedOut }
}

public struct FolderPendingDTO: Codable, Equatable, Sendable {
    public let pending_by_folder: [String: UInt64]
    public let active_folder_id: String?

    public init(pending_by_folder: [String: UInt64], active_folder_id: String?) {
        self.pending_by_folder = pending_by_folder
        self.active_folder_id = active_folder_id
    }
}

/// Decides which secondary Dashboard RPCs should be issued on a live status poll so the
/// menu bar never triggers Dashboard queries while closed and each tab only refreshes when
/// its own counter/state actually changed.
public struct DashboardPollPlan: Equatable, Sendable {
    public let fetchActivityLog: Bool
    public let fetchHolding: Bool
    public let fetchSafetyHolds: Bool
    public let fetchConflicts: Bool
    public let fetchDisambiguated: Bool
    public let fetchFolderTree: Bool
    public let fetchFolderPending: Bool

    public init(
        fetchActivityLog: Bool,
        fetchHolding: Bool,
        fetchSafetyHolds: Bool,
        fetchConflicts: Bool,
        fetchDisambiguated: Bool,
        fetchFolderTree: Bool,
        fetchFolderPending: Bool
    ) {
        self.fetchActivityLog = fetchActivityLog
        self.fetchHolding = fetchHolding
        self.fetchSafetyHolds = fetchSafetyHolds
        self.fetchConflicts = fetchConflicts
        self.fetchDisambiguated = fetchDisambiguated
        self.fetchFolderTree = fetchFolderTree
        self.fetchFolderPending = fetchFolderPending
    }

    public static func compute(
        prev: ProfileStatusDTO?,
        next: ProfileStatusDTO,
        isDashboardVisible: Bool,
        hasFolderTree: Bool
    ) -> DashboardPollPlan {
        guard isDashboardVisible else {
            return DashboardPollPlan(
                fetchActivityLog: false,
                fetchHolding: false,
                fetchSafetyHolds: false,
                fetchConflicts: false,
                fetchDisambiguated: false,
                fetchFolderTree: false,
                fetchFolderPending: false
            )
        }
        let queueOrPhaseChanged = prev == nil
            || next.queue != prev?.queue
            || next.last_sync_pst != prev?.last_sync_pst
            || next.sync_phase != prev?.sync_phase
        let isActiveSync = !next.paused && (
            next.queue.active_transfers > 0
                || next.queue.queued_downloads > 0
                || next.queue.queued_uploads > 0
                || next.sync_phase != nil
        )
        let syncCompleted = prev != nil && next.last_sync_pst != prev?.last_sync_pst
        let fetchFolderTree = !hasFolderTree || syncCompleted
        let fetchFolderPending = !fetchFolderTree && (isActiveSync || queueOrPhaseChanged)
        return DashboardPollPlan(
            fetchActivityLog: queueOrPhaseChanged,
            fetchHolding: prev == nil || next.held_count != prev?.held_count,
            fetchSafetyHolds: prev == nil || next.pending_safety_holds != prev?.pending_safety_holds,
            fetchConflicts: prev == nil || next.open_conflicts != prev?.open_conflicts,
            fetchDisambiguated: prev == nil || next.disambiguated_count != prev?.disambiguated_count,
            fetchFolderTree: fetchFolderTree,
            fetchFolderPending: fetchFolderPending
        )
    }
}

public struct ResponseEnvelopeDTO: Codable, Sendable {
    public let version: UInt32
    public let ok: Bool
    public let payload: ResponsePayloadDTO?
    public let error: String?
    public let error_message: LocalizedMessageDTO?
}

public struct ResponsePayloadDTO: Codable, Sendable {
    public let kind: String
    public let profile_id: String?
    public let state: BadgeState?
    public let url: String?
    public let text: String?
    public let message: LocalizedMessageDTO?
    public let entries: [ActivityItemDTO]?
    public let nodes: [FolderTreeNodeDTO]?
    public let pending_by_folder: [String: UInt64]?
    public let active_folder_id: String?
    public let items: [HeldItemDTO]?
    public let holds: [SafetyHoldDTO]?
    public let conflicts: [ConflictDTO]?
    public let disambiguated_items: [DisambiguatedItemDTO]?
    public let drives: [SharedDriveDTO]?
    // Flattened Status/Report/Settings fields
    public let account_email: String?
    public let sync_root: String?
    public let sync_mode: String?
    public let paused: Bool?
    public let last_sync_pst: String?
    public let queue: QueueSnapshotDTO?
    public let open_conflicts: UInt64?
    public let held_count: UInt64?
    public let pending_safety_holds: UInt64?
    public let disambiguated_count: UInt64?
    public let pause_on_metered: Bool?
    public let network_online: Bool?
    public let network_metered: Bool?
    public let on_battery: Bool?
    public let sync_phase: String?
    public let sync_phase_code: String?
    public let pause_reason: String?
    public let agent_version: String?
    public let agent_build: String?
    public let max_download_bytes_per_sec: UInt64?
    public let max_upload_bytes_per_sec: UInt64?
    public let timezone: String?
    public let debug_api_logging: Bool?
    public let generated_at: String?
    public let adopt_count: UInt64?
    public let download_count: UInt64?
    public let download_bytes: UInt64?
    public let upload_count: UInt64?
    public let upload_bytes: UInt64?
    public let conflict_count: UInt64?
    public let disambiguation_count: UInt64?
    public let skipped_count: UInt64?
    public let action_count: UInt64?
    public let actions: [String]?

    private enum CodingKeys: String, CodingKey {
        case kind, profile_id, state, url, text, message, entries, nodes, items, holds, conflicts, drives
        case pending_by_folder, active_folder_id
        case account_email, sync_root, sync_mode, paused, last_sync_pst, queue
        case open_conflicts, held_count, pending_safety_holds, disambiguated_count
        case pause_on_metered, network_online, network_metered, on_battery, sync_phase, sync_phase_code, pause_reason
        case agent_version, agent_build
        case max_download_bytes_per_sec, max_upload_bytes_per_sec, timezone, debug_api_logging
        case generated_at, adopt_count, download_count, download_bytes, upload_count, upload_bytes
        case conflict_count, disambiguation_count, skipped_count, action_count, actions
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        kind = try c.decode(String.self, forKey: .kind)
        profile_id = try c.decodeIfPresent(String.self, forKey: .profile_id)
        state = try c.decodeIfPresent(BadgeState.self, forKey: .state)
        url = try c.decodeIfPresent(String.self, forKey: .url)
        text = try c.decodeIfPresent(String.self, forKey: .text)
        message = try c.decodeIfPresent(LocalizedMessageDTO.self, forKey: .message)
        entries = try c.decodeIfPresent([ActivityItemDTO].self, forKey: .entries)
        nodes = try c.decodeIfPresent([FolderTreeNodeDTO].self, forKey: .nodes)
        pending_by_folder = try c.decodeIfPresent([String: UInt64].self, forKey: .pending_by_folder)
        active_folder_id = try c.decodeIfPresent(String.self, forKey: .active_folder_id)
        if kind == "disambiguated" {
            items = nil
            disambiguated_items = try c.decodeIfPresent([DisambiguatedItemDTO].self, forKey: .items)
        } else {
            items = try c.decodeIfPresent([HeldItemDTO].self, forKey: .items)
            disambiguated_items = nil
        }
        holds = try c.decodeIfPresent([SafetyHoldDTO].self, forKey: .holds)
        conflicts = try c.decodeIfPresent([ConflictDTO].self, forKey: .conflicts)
        drives = try c.decodeIfPresent([SharedDriveDTO].self, forKey: .drives)
        account_email = try c.decodeIfPresent(String.self, forKey: .account_email)
        sync_root = try c.decodeIfPresent(String.self, forKey: .sync_root)
        sync_mode = try c.decodeIfPresent(String.self, forKey: .sync_mode)
        paused = try c.decodeIfPresent(Bool.self, forKey: .paused)
        last_sync_pst = try c.decodeIfPresent(String.self, forKey: .last_sync_pst)
        queue = try c.decodeIfPresent(QueueSnapshotDTO.self, forKey: .queue)
        open_conflicts = try c.decodeIfPresent(UInt64.self, forKey: .open_conflicts)
        held_count = try c.decodeIfPresent(UInt64.self, forKey: .held_count)
        pending_safety_holds = try c.decodeIfPresent(UInt64.self, forKey: .pending_safety_holds)
        disambiguated_count = try c.decodeIfPresent(UInt64.self, forKey: .disambiguated_count)
        pause_on_metered = try c.decodeIfPresent(Bool.self, forKey: .pause_on_metered)
        network_online = try c.decodeIfPresent(Bool.self, forKey: .network_online)
        network_metered = try c.decodeIfPresent(Bool.self, forKey: .network_metered)
        on_battery = try c.decodeIfPresent(Bool.self, forKey: .on_battery)
        sync_phase = try c.decodeIfPresent(String.self, forKey: .sync_phase)
        sync_phase_code = try c.decodeIfPresent(String.self, forKey: .sync_phase_code)
        pause_reason = try c.decodeIfPresent(String.self, forKey: .pause_reason)
        agent_version = try c.decodeIfPresent(String.self, forKey: .agent_version)
        agent_build = try c.decodeIfPresent(String.self, forKey: .agent_build)
        max_download_bytes_per_sec = try c.decodeIfPresent(UInt64.self, forKey: .max_download_bytes_per_sec)
        max_upload_bytes_per_sec = try c.decodeIfPresent(UInt64.self, forKey: .max_upload_bytes_per_sec)
        timezone = try c.decodeIfPresent(String.self, forKey: .timezone)
        debug_api_logging = try c.decodeIfPresent(Bool.self, forKey: .debug_api_logging)
        generated_at = try c.decodeIfPresent(String.self, forKey: .generated_at)
        adopt_count = try c.decodeIfPresent(UInt64.self, forKey: .adopt_count)
        download_count = try c.decodeIfPresent(UInt64.self, forKey: .download_count)
        download_bytes = try c.decodeIfPresent(UInt64.self, forKey: .download_bytes)
        upload_count = try c.decodeIfPresent(UInt64.self, forKey: .upload_count)
        upload_bytes = try c.decodeIfPresent(UInt64.self, forKey: .upload_bytes)
        conflict_count = try c.decodeIfPresent(UInt64.self, forKey: .conflict_count)
        disambiguation_count = try c.decodeIfPresent(UInt64.self, forKey: .disambiguation_count)
        skipped_count = try c.decodeIfPresent(UInt64.self, forKey: .skipped_count)
        action_count = try c.decodeIfPresent(UInt64.self, forKey: .action_count)
        actions = try c.decodeIfPresent([String].self, forKey: .actions)
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.container(keyedBy: CodingKeys.self)
        try c.encode(kind, forKey: .kind)
        try c.encodeIfPresent(profile_id, forKey: .profile_id)
    }

    public func asStatus() -> ProfileStatusDTO? {
        guard kind == "status",
              let profile_id,
              let sync_mode,
              let paused,
              let queue,
              let open_conflicts,
              let held_count,
              let pending_safety_holds
        else { return nil }
        return ProfileStatusDTO(
            profile_id: profile_id,
            account_email: account_email,
            sync_root: sync_root,
            sync_mode: sync_mode,
            paused: paused,
            last_sync_pst: last_sync_pst,
            queue: queue,
            open_conflicts: open_conflicts,
            held_count: held_count,
            pending_safety_holds: pending_safety_holds,
            disambiguated_count: disambiguated_count ?? 0,
            pause_on_metered: pause_on_metered ?? false,
            network_online: network_online ?? true,
            network_metered: network_metered ?? false,
            on_battery: on_battery ?? false,
            sync_phase: sync_phase,
            sync_phase_code: sync_phase_code,
            pause_reason: pause_reason,
            agent_version: agent_version,
            agent_build: agent_build
        )
    }

    public func asSettings() -> ProfileSettingsDTO? {
        guard kind == "settings", let pause_on_metered else { return nil }
        return ProfileSettingsDTO(
            pause_on_metered: pause_on_metered,
            max_download_bytes_per_sec: max_download_bytes_per_sec,
            max_upload_bytes_per_sec: max_upload_bytes_per_sec,
            timezone: timezone,
            debug_api_logging: debug_api_logging
        )
    }

    public func asFolderPending() -> FolderPendingDTO? {
        guard kind == "folder_pending" else { return nil }
        return FolderPendingDTO(
            pending_by_folder: pending_by_folder ?? [:],
            active_folder_id: active_folder_id
        )
    }

    public func asReport() -> SyncPlanReportDTO? {
        guard kind == "report",
              let adopt_count,
              let download_count,
              let download_bytes,
              let upload_count,
              let upload_bytes,
              let conflict_count,
              let disambiguation_count,
              let skipped_count
        else { return nil }
        return SyncPlanReportDTO(
            generated_at: generated_at,
            adopt_count: adopt_count,
            download_count: download_count,
            download_bytes: download_bytes,
            upload_count: upload_count,
            upload_bytes: upload_bytes,
            conflict_count: conflict_count,
            disambiguation_count: disambiguation_count,
            skipped_count: skipped_count,
            action_count: action_count ?? 0,
            actions: actions ?? []
        )
    }
}
