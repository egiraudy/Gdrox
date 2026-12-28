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
import Testing
@testable import GdroxIPC

@Test func decodesRustStatusResponseEnvelope() throws {
    let json = """
    {
      "version": 1,
      "ok": true,
      "payload": {
        "kind": "status",
        "profile_id": "personal",
        "account_email": "user@example.com",
        "sync_root": "/Users/test/GdroxTest",
        "sync_mode": "ReadOnly",
        "paused": false,
        "last_sync_pst": "2026-12-01 21:45:00 PST",
        "queue": {
          "paused": false,
          "queued_downloads": 3,
          "queued_download_bytes": 4096,
          "queued_uploads": 0,
          "queued_upload_bytes": 0,
          "queued_metadata_ops": 0,
          "active_transfers": 0,
          "bytes_per_sec_down": 0,
          "bytes_per_sec_up": 0
        },
        "open_conflicts": 0,
        "held_count": 2,
        "pending_safety_holds": 1,
        "sync_phase": "Comparing local files with Google Drive…"
      }
    }
    """
    let env = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(json.utf8))
    #expect(env.ok == true)
    let status = env.payload?.asStatus()
    #expect(status?.profile_id == "personal")
    #expect(status?.queue.queued_downloads == 3)
    #expect(status?.pending_safety_holds == 1)
    #expect(status?.sync_phase == "Comparing local files with Google Drive…")
    // An agent older than build numbers (#272) sends neither field.
    #expect(status?.agent_version == nil)
    #expect(status?.agent_build == nil)
}

@Test func decodesAgentVersionAndBuildFromStatus() throws {
    let json = """
    {"version": 1, "ok": true, "payload": {"kind": "status", "profile_id": "p",
      "sync_mode": "ReadOnly", "paused": false,
      "queue": {"paused": false, "queued_downloads": 0, "queued_download_bytes": 0,
        "queued_uploads": 0, "queued_upload_bytes": 0, "queued_metadata_ops": 0,
        "active_transfers": 0, "bytes_per_sec_down": 0, "bytes_per_sec_up": 0},
      "open_conflicts": 0, "held_count": 0, "pending_safety_holds": 0,
      "agent_version": "0.1.0", "agent_build": "139-dev.1a2b3c4"}}
    """
    let status = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(json.utf8)).payload?.asStatus()
    #expect(status?.agent_version == "0.1.0")
    #expect(status?.agent_build == "139-dev.1a2b3c4")
}

@Test func buildInfoReadsTheBundleOnceAndSaysUnknown() {
    let info = GdroxBuildInfo(infoDictionary: [
        "CFBundleShortVersionString": "0.1.0", "CFBundleVersion": "139", "GdroxBuild": "139",
    ])
    #expect(info.displayText == "0.1.0 (build 139)")
    // No made-up numbers: a missing or empty value is "unknown", and CFBundleVersion isn't used.
    let bare = GdroxBuildInfo(infoDictionary: ["CFBundleShortVersionString": "", "CFBundleVersion": "1"])
    #expect(bare.version == nil && bare.build == nil)
    #expect(bare.displayText == "unknown (build unknown)")
    #expect(GdroxBuildInfo(infoDictionary: nil).displayText == "unknown (build unknown)")
}

@Test func agentBuildWarningComparesWholeBuildStrings() {
    let app = GdroxBuildInfo(version: "0.1.0", build: "139")
    #expect(app.agentBuildWarning(agentBuild: "139") == nil)
    #expect(app.agentBuildWarning(agentBuild: "136")
        == "The agent is build 136; this app is build 139. Restart the agent to finish updating.")
    // Dev builds compare the full string: same number, other commit, is another build.
    let dev = GdroxBuildInfo(version: "0.1.0", build: "139-dev.1a2b3c4")
    #expect(dev.agentBuildWarning(agentBuild: "139-dev.1a2b3c4") == nil)
    #expect(dev.agentBuildWarning(agentBuild: "139-dev.9f8e7d6") != nil)
    #expect(dev.agentBuildWarning(agentBuild: "139") != nil)
    // An agent that reports no build predates build numbers.
    #expect(app.agentBuildWarning(agentBuild: nil)
        == "The agent is an older build; this app is build 139. Restart the agent to finish updating.")
    // An app that doesn't know its own build (an unbundled run) never warns.
    #expect(GdroxBuildInfo(version: nil, build: nil).agentBuildWarning(agentBuild: "136") == nil)
}

@Test func socketPathRespectsMacOSSunPathLimit() throws {
    let client = GdroxIPCClient(profileID: "personal", appGroupID: nil)
    let path = try client.socketPath()
    #expect(path.utf8.count <= GdroxProtocol.maxSunPathBytes)

    let huge = GdroxIPCClient(profileID: "personal", appGroupID: String(repeating: "A", count: 100))
    #expect(throws: GdroxIPCError.self) {
        _ = try huge.socketPath()
    }
}

@Test func stubURLValidatorAllowsOnlyHttpsGoogleDomains() throws {
    let valid = try StubURLValidator.validateGoogleURL("https://docs.google.com/document/d/123/edit")
    #expect(valid.host == "docs.google.com")

    #expect(throws: GdroxIPCError.self) {
        _ = try StubURLValidator.validateGoogleURL("http://docs.google.com/document/d/123/edit")
    }
    #expect(throws: GdroxIPCError.self) {
        _ = try StubURLValidator.validateGoogleURL("https://evil.example.com/phish")
    }
}

@Test func decodesRecursiveFolderTreeResponse() throws {
    let json = """
    {
      "version": 1,
      "ok": true,
      "payload": {
        "kind": "folder_tree",
        "nodes": [
          {
            "folder_id": "work",
            "name": "Work",
            "total_files": 5,
            "total_bytes": 1024,
            "rule": "include",
            "has_explicit_rule": true,
            "children": [
              {
                "folder_id": "archive",
                "name": "Archive",
                "total_files": 2,
                "total_bytes": 512,
                "rule": "exclude",
                "has_explicit_rule": true,
                "children": []
              }
            ]
          }
        ]
      }
    }
    """
    let env = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(json.utf8))
    #expect(env.ok == true)
    let nodes = env.payload?.nodes ?? []
    #expect(nodes.count == 1)
    #expect(nodes[0].name == "Work")
    #expect(nodes[0].children.count == 1)
    #expect(nodes[0].children[0].name == "Archive")
    #expect(nodes[0].children[0].children.isEmpty)
}

@Test func decodesConflictsResponseEnvelope() throws {
    let json = """
    {
      "version": 1,
      "ok": true,
      "payload": {
        "kind": "conflicts",
        "conflicts": [
          {
            "id": 7,
            "kind": "edit_edit_conflict",
            "file_id": "f-shared",
            "original_path": "Work/shared.txt",
            "conflicted_copy_path": "Work/shared (conflicted copy, MacBook, 2026-12-02).txt",
            "detected_at_pst": "2026-12-02 09:50:00 PST",
            "status": "open"
          }
        ]
      }
    }
    """
    let env = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(json.utf8))
    #expect(env.ok == true)
    let list = env.payload?.conflicts ?? []
    #expect(list.count == 1)
    #expect(list[0].id == 7)
    #expect(list[0].kind == "edit_edit_conflict")
    #expect(list[0].original_path == "Work/shared.txt")
}

@Test func stubFileOpenerPrefersIPCIdentityAndValidatesFallbackJSON() throws {
    #expect(StubFileOpener.isStubFile(URL(fileURLWithPath: "/tmp/Notes.gdoc")))
    #expect(StubFileOpener.isStubFile(URL(fileURLWithPath: "/tmp/Budget.gsheet")))
    #expect(StubFileOpener.isStubFile(URL(fileURLWithPath: "/tmp/Link.gshortcut")))
    #expect(!StubFileOpener.isStubFile(URL(fileURLWithPath: "/tmp/Report.pdf")))

    let tmpDir = FileManager.default.temporaryDirectory.appendingPathComponent("gdrox-stub-test-\(UUID().uuidString)")
    try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: tmpDir) }

    // 1. Even if JSON inside a synced root was tampered to point at an evil URL,
    //    StubFileOpener resolves canonical identity from IPC first!
    let tamperedFile = tmpDir.appendingPathComponent("Notes.gdoc")
    let tamperedJSON = """
    {"doc_id":"evil","url":"https://evil.example.com/phish","resource_key":"","email":"user@example.com"}
    """
    try tamperedJSON.write(to: tamperedFile, atomically: true, encoding: .utf8)

    let profile = ProfileMetadataFile(
        profile_id: "personal",
        account_email: "user@example.com",
        sync_root: tmpDir.path,
        sync_mode: "ReadWrite",
        paused: false
    )
    let resolvedViaIPC = try StubFileOpener.resolveOpenURL(
        fileURL: tamperedFile,
        profiles: [profile],
        ipcLookup: { pid, rel in
            #expect(pid == "personal")
            #expect(rel == "Notes.gdoc")
            return URL(string: "https://docs.google.com/document/d/REAL_ID/edit?authuser=user%40example.com")!
        }
    )
    #expect(resolvedViaIPC.absoluteString == "https://docs.google.com/document/d/REAL_ID/edit?authuser=user%40example.com")

    // 2. When offline / outside sync root, tampered non-Google URL is strictly rejected.
    #expect(throws: GdroxIPCError.self) {
        _ = try StubFileOpener.resolveOpenURL(fileURL: tamperedFile, profiles: [])
    }

    // 3. Valid stub JSON outside sync root appends authuser + resourcekey hints.
    let validFile = tmpDir.appendingPathComponent("Sheet.gsheet")
    let validJSON = """
    {"doc_id":"abc123","url":"https://docs.google.com/spreadsheets/d/abc123/edit","resource_key":"rk-9","email":"user@example.com"}
    """
    try validJSON.write(to: validFile, atomically: true, encoding: .utf8)
    let fallbackURL = try StubFileOpener.resolveOpenURL(fileURL: validFile, profiles: [])
    #expect(fallbackURL.host == "docs.google.com")
    #expect(fallbackURL.absoluteString.contains("authuser=user@example.com") || fallbackURL.absoluteString.contains("authuser=user%40example.com"))
    #expect(fallbackURL.absoluteString.contains("resourcekey=rk-9"))
}

@Test func decodesDisambiguatedAndSettingsEnvelopes() throws {
    let disambJSON = """
    {
      "version": 1,
      "ok": true,
      "payload": {
        "kind": "disambiguated",
        "items": [
          {
            "file_id": "f-2",
            "drive_name": "Budget.pdf",
            "local_name": "Budget (a3f9).pdf",
            "rel_path": "Finance/Budget (a3f9).pdf",
            "is_stub": false
          }
        ]
      }
    }
    """
    let disambEnv = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(disambJSON.utf8))
    #expect(disambEnv.ok == true)
    let items = disambEnv.payload?.disambiguated_items ?? []
    #expect(items.count == 1)
    #expect(items[0].drive_name == "Budget.pdf")
    #expect(items[0].local_name == "Budget (a3f9).pdf")

    let settingsJSON = """
    {
      "version": 1,
      "ok": true,
      "payload": {
        "kind": "settings",
        "pause_on_metered": true,
        "max_download_bytes_per_sec": 2097152,
        "max_upload_bytes_per_sec": null,
        "timezone": "Europe/Paris"
      }
    }
    """
    let settingsEnv = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(settingsJSON.utf8))
    #expect(settingsEnv.ok == true)
    let settings = settingsEnv.payload?.asSettings()
    #expect(settings?.pause_on_metered == true)
    #expect(settings?.max_download_bytes_per_sec == 2_097_152)
    #expect(settings?.max_upload_bytes_per_sec == nil)
    #expect(settings?.timezone == "Europe/Paris")
}

@Test func decodesSharedDrivesAndValidatesReleaseManifest() throws {
    let drivesJSON = """
    {
      "version": 1,
      "ok": true,
      "payload": {
        "kind": "shared_drives",
        "drives": [
          {
            "drive_id": "0AEngDrive",
            "name": "Engineering",
            "enabled": true,
            "last_polled_pst": "2026-12-03 16:00:00 PST",
            "last_activity_pst": "2026-12-03 15:55:00 PST"
          }
        ]
      }
    }
    """
    let env = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(drivesJSON.utf8))
    #expect(env.ok == true)
    #expect(env.payload?.drives?.count == 1)
    #expect(env.payload?.drives?[0].name == "Engineering")

    let sha = String(repeating: "a", count: 64)
    let goodManifest = """
    {
      "version": "0.2.0",
      "download_url": "https://github.com/gdrox-app/Gdrox/releases/download/v0.2.0/Gdrox-0.2.0-universal.zip",
      "sha256": "\(sha)"
    }
    """
    let upgrade = try UpdateManifestValidator.evaluate(
        currentVersion: "0.1.0",
        manifestData: Data(goodManifest.utf8)
    )
    #expect(upgrade?.version == "0.2.0")

    let noDowngrade = try UpdateManifestValidator.evaluate(
        currentVersion: "0.2.0",
        manifestData: Data(goodManifest.utf8)
    )
    #expect(noDowngrade == nil)

    let httpManifest = goodManifest.replacingOccurrences(of: "https://", with: "http://")
    #expect(throws: GdroxIPCError.self) {
        _ = try UpdateManifestValidator.evaluate(
            currentVersion: "0.1.0",
            manifestData: Data(httpManifest.utf8)
        )
    }
}

@Test func updateManifestRequiresValidSignature() throws {
    let key = Curve25519.Signing.PrivateKey()
    let publicKey = key.publicKey.rawRepresentation.base64EncodedString()
    let manifest = Data("""
    {"version":"0.2.0","download_url":"https://github.com/gdrox-app/Gdrox/releases/download/v0.2.0/Gdrox.zip","sha256":"\(String(repeating: "a", count: 64))"}
    """.utf8)
    let signature = Data(try key.signature(for: manifest).base64EncodedString().utf8)

    let upgrade = try UpdateManifestValidator.evaluateSigned(
        currentVersion: "0.1.0", manifestData: manifest, signatureData: signature, publicKeyBase64: publicKey
    )
    #expect(upgrade?.version == "0.2.0")

    // A changed manifest, a garbage signature, or the real release key must all be refused.
    var tampered = manifest
    tampered[tampered.startIndex + 12] = UInt8(ascii: "9")
    for (m, sig, pk) in [
        (tampered, signature, publicKey),
        (manifest, Data("not base64!".utf8), publicKey),
        (manifest, signature, UpdateManifestValidator.signingPublicKeyBase64),
    ] {
        #expect(throws: GdroxIPCError.self) {
            _ = try UpdateManifestValidator.evaluateSigned(
                currentVersion: "0.1.0", manifestData: m, signatureData: sig, publicKeyBase64: pk
            )
        }
    }
    #expect(Data(base64Encoded: UpdateManifestValidator.signingPublicKeyBase64)?.count == 32)
}

@Test func folderTreeSyncStatusPropagatesUpwardThroughAncestors() {
    let deepSynced = FolderTreeNodeDTO(
        folder_id: "deep-synced",
        name: "Q4",
        total_files: 3,
        total_bytes: 300,
        rule: "include",
        has_explicit_rule: true,
        children: []
    )
    let midExcluded = FolderTreeNodeDTO(
        folder_id: "mid-excluded",
        name: "2026",
        total_files: 3,
        total_bytes: 300,
        rule: "exclude",
        has_explicit_rule: false,
        children: [deepSynced]
    )
    let topExcluded = FolderTreeNodeDTO(
        folder_id: "top-excluded",
        name: "Finance",
        total_files: 3,
        total_bytes: 300,
        rule: "exclude",
        has_explicit_rule: true,
        children: [midExcluded]
    )

    let excludedLeaf = FolderTreeNodeDTO(
        folder_id: "exc-leaf",
        name: "Archive",
        total_files: 1,
        total_bytes: 100,
        rule: "exclude",
        has_explicit_rule: true,
        children: []
    )
    let topIncludedWithExcludedChild = FolderTreeNodeDTO(
        folder_id: "top-inc-partial",
        name: "Projects",
        total_files: 5,
        total_bytes: 500,
        rule: "include",
        has_explicit_rule: true,
        children: [excludedLeaf]
    )

    let fullyIncluded = FolderTreeNodeDTO(
        folder_id: "full-inc",
        name: "Docs",
        total_files: 2,
        total_bytes: 200,
        rule: "include",
        has_explicit_rule: true,
        children: []
    )

    let map = FolderTreeNodeDTO.computeSyncStatusMap([
        topExcluded,
        topIncludedWithExcludedChild,
        fullyIncluded,
    ])

    #expect(map["deep-synced"] == .synced)
    #expect(map["mid-excluded"] == .partial(syncedSubfolders: 1))
    #expect(map["top-excluded"] == .partial(syncedSubfolders: 1))
    #expect(map["exc-leaf"] == .notSynced)
    #expect(map["top-inc-partial"] == .partial(syncedSubfolders: 0))
    #expect(map["full-inc"] == .synced)
}

@Test func triStateCheckboxStagedSelectionAndMinimalDiff() throws {
    let subA = FolderTreeNodeDTO(
        folder_id: "sub-a",
        name: "Alpha",
        total_files: 3,
        total_bytes: 300,
        rule: "exclude",
        has_explicit_rule: false,
        pending_changes: 2,
        active_syncing: true,
        children: []
    )
    let subB = FolderTreeNodeDTO(
        folder_id: "sub-b",
        name: "Beta",
        total_files: 4,
        total_bytes: 400,
        rule: "exclude",
        has_explicit_rule: false,
        pending_changes: 1,
        active_syncing: false,
        children: []
    )
    let parent = FolderTreeNodeDTO(
        folder_id: "parent",
        name: "Work",
        total_files: 7,
        total_bytes: 700,
        rule: "exclude",
        has_explicit_rule: true,
        pending_changes: 3,
        active_syncing: true,
        children: [subA, subB]
    )
    let roots = [parent]

    // 1. Initially all unselected.
    let initial = FolderTreeNodeDTO.effectiveIncludedMap(roots)
    #expect(FolderTreeNodeDTO.computeSyncStatusMap(roots, effectiveIncluded: initial)["parent"] == .notSynced)

    // 2. Selecting subA turns parent into .partial.
    let afterSubA = FolderTreeNodeDTO.toggleFolderSelection(
        folderID: "sub-a",
        roots: roots,
        currentEffective: initial
    )
    let mapAfterSubA = FolderTreeNodeDTO.computeSyncStatusMap(roots, effectiveIncluded: afterSubA)
    #expect(mapAfterSubA["sub-a"] == .synced)
    #expect(mapAfterSubA["sub-b"] == .notSynced)
    #expect(mapAfterSubA["parent"] == .partial(syncedSubfolders: 1))

    // 3. Partial parent CANNOT be toggled directly.
    let afterTryingPartial = FolderTreeNodeDTO.toggleFolderSelection(
        folderID: "parent",
        roots: roots,
        currentEffective: afterSubA
    )
    #expect(afterTryingPartial == afterSubA)

    // Diff for only subA selected should emit only sub-a = include.
    let diffSubA = FolderTreeNodeDTO.computeSelectionDiff(roots: roots, desiredIncluded: afterSubA)
    #expect(diffSubA == [FolderSelectionChangeDTO(folder_id: "sub-a", mode: "include")])

    // 4. Selecting subB as well automatically bubbles up to promote parent to .synced!
    let afterBoth = FolderTreeNodeDTO.toggleFolderSelection(
        folderID: "sub-b",
        roots: roots,
        currentEffective: afterSubA
    )
    let mapAfterBoth = FolderTreeNodeDTO.computeSyncStatusMap(roots, effectiveIncluded: afterBoth)
    #expect(mapAfterBoth["parent"] == .synced)
    #expect(mapAfterBoth["sub-a"] == .synced)
    #expect(mapAfterBoth["sub-b"] == .synced)

    // Minimal diff promotes only parent = include (subfolders inherit).
    let diffBoth = FolderTreeNodeDTO.computeSelectionDiff(roots: roots, desiredIncluded: afterBoth)
    #expect(diffBoth == [FolderSelectionChangeDTO(folder_id: "parent", mode: "include")])

    // 5. Clicking selected parent unselects entire subtree (returning to initial state -> empty diff).
    let afterUnselectParent = FolderTreeNodeDTO.toggleFolderSelection(
        folderID: "parent",
        roots: roots,
        currentEffective: afterBoth
    )
    #expect(FolderTreeNodeDTO.changedFolderIDs(roots: roots, desiredIncluded: afterUnselectParent).isEmpty)
    #expect(FolderTreeNodeDTO.computeSelectionDiff(roots: roots, desiredIncluded: afterUnselectParent).isEmpty)
}

@Test func decodesFolderTreePendingChangesAndActiveSyncing() throws {
    let json = """
    {
      "version": 1,
      "ok": true,
      "payload": {
        "kind": "folder_tree",
        "nodes": [
          {
            "folder_id": "f-root",
            "name": "Projects",
            "total_files": 12,
            "total_bytes": 4096,
            "rule": "include",
            "has_explicit_rule": true,
            "pending_changes": 5,
            "active_syncing": true,
            "children": [
              {
                "folder_id": "f-sub",
                "name": "Designs",
                "total_files": 5,
                "total_bytes": 2048,
                "rule": "include",
                "has_explicit_rule": false,
                "pending_changes": 5,
                "active_syncing": true,
                "children": []
              }
            ]
          }
        ]
      }
    }
    """
    let env = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(json.utf8))
    let nodes = env.payload?.nodes ?? []
    #expect(nodes.count == 1)
    #expect(nodes[0].pending_changes == 5)
    #expect(nodes[0].active_syncing == true)
    #expect(nodes[0].children[0].pending_changes == 5)
    #expect(nodes[0].children[0].active_syncing == true)
}

@Test func updateManifestValidatorRejectsUserinfoSpoofingUntrustedReposAndPrereleases() throws {
    #expect(throws: GdroxIPCError.self) {
        _ = try UpdateManifestValidator.validateDownloadURL("https://github.com:443@evil.example.com/Gdrox.zip")
    }
    #expect(throws: GdroxIPCError.self) {
        _ = try UpdateManifestValidator.validateDownloadURL("https://github.com/attacker/fake/releases/download/v1.0.0/Gdrox.zip")
    }
    // The address from before the move to the organization (#531). No release used it.
    #expect(throws: GdroxIPCError.self) {
        _ = try UpdateManifestValidator.validateDownloadURL("https://github.com/egiraudy/Gdrox/releases/download/v0.2.0/Gdrox.zip")
    }
    let ok = try UpdateManifestValidator.validateDownloadURL("https://github.com/gdrox-app/Gdrox/releases/download/v0.2.0/Gdrox.zip")
    #expect(ok.host == "github.com")

    let sha = String(repeating: "a", count: 64)
    let finalData = Data("""
    {"version":"0.2.0","download_url":"https://github.com/gdrox-app/Gdrox/releases/download/v0.2.0/Gdrox.zip","sha256":"\(sha)"}
    """.utf8)
    let rcUpgrade = try UpdateManifestValidator.evaluate(currentVersion: "0.2.0-rc.1", manifestData: finalData)
    #expect(rcUpgrade?.version == "0.2.0")

    let alphaData = Data("""
    {"version":"0.2.0-alpha.1","download_url":"https://github.com/gdrox-app/Gdrox/releases/download/v0.2.0-alpha.1/Gdrox.zip","sha256":"\(sha)"}
    """.utf8)
    let stableToAlpha = try UpdateManifestValidator.evaluate(currentVersion: "0.1.0", manifestData: alphaData)
    #expect(stableToAlpha == nil)
}

@Test func computeSelectionDiffPreservesDetachedFoldersWhenSavingUnrelatedChanges() throws {
    let detachedChild = FolderTreeNodeDTO(
        folder_id: "detached-child",
        name: "OfflineArchive",
        total_files: 5,
        total_bytes: 5000,
        rule: "detached",
        has_explicit_rule: true,
        children: []
    )
    let excludedParent = FolderTreeNodeDTO(
        folder_id: "excluded-parent",
        name: "Projects",
        total_files: 5,
        total_bytes: 5000,
        rule: "exclude",
        has_explicit_rule: true,
        children: [detachedChild]
    )
    let unrelated = FolderTreeNodeDTO(
        folder_id: "unrelated",
        name: "Notes",
        total_files: 1,
        total_bytes: 100,
        rule: "exclude",
        has_explicit_rule: true,
        children: []
    )

    let roots = [excludedParent, unrelated]
    var desired = FolderTreeNodeDTO.effectiveIncludedMap(roots)
    desired["unrelated"] = true

    let diff = FolderTreeNodeDTO.computeSelectionDiff(roots: roots, desiredIncluded: desired)
    #expect(
        diff == [FolderSelectionChangeDTO(folder_id: "unrelated", mode: "include")],
        "Saving unrelated folder must never emit inherit/exclude for a detached child"
    )

    // Explicitly checking the detached folder must still emit include.
    desired["detached-child"] = true
    let diffWithReInclude = FolderTreeNodeDTO.computeSelectionDiff(roots: roots, desiredIncluded: desired)
    #expect(diffWithReInclude.contains(FolderSelectionChangeDTO(folder_id: "detached-child", mode: "include")))
}

@Test func socketOptionsEnableNoSigPipeAndClosedPeerWriteReturnsEpipe() throws {
    var pair: [Int32] = [-1, -1]
    #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &pair) == 0)
    defer {
        if pair[0] >= 0 { Darwin.close(pair[0]) }
        if pair[1] >= 0 { Darwin.close(pair[1]) }
    }

    GdroxIPCClient.configureSocketOptions(pair[0])
    var val: Int32 = 0
    var len = socklen_t(MemoryLayout<Int32>.size)
    #expect(getsockopt(pair[0], SOL_SOCKET, SO_NOSIGPIPE, &val, &len) == 0)
    #expect(val != 0, "SO_NOSIGPIPE must be enabled on client IPC sockets")

    // Close the peer and write to pair[0]: must return EPIPE instead of killing the process with SIGPIPE.
    Darwin.close(pair[1])
    pair[1] = -1
    var byte: UInt8 = 0x0A
    let n = Darwin.write(pair[0], &byte, 1)
    #expect(n == -1)
    #expect(errno == EPIPE)
}

@Test func processOutputRunnerDrainsOutputLargerThanPipeBufferWithoutDeadlocking() throws {
    // Emit 128 KiB (>2x macOS 64 KiB pipe capacity) and verify it finishes without hanging.
    let (status, output) = try GdroxIPCClient.runCapturingOutput(
        executableURL: URL(fileURLWithPath: "/bin/sh"),
        arguments: ["-c", "dd if=/dev/zero bs=1024 count=128 2>/dev/null | tr '\\0' 'A'"]
    )
    #expect(status == 0)
    #expect(output.count == 128 * 1024)
}

@Test func folderPendingEnvelopeDecodesAndPropagatesUpFolderTree() throws {
    let json = """
    {
      "version": 1,
      "ok": true,
      "payload": {
        "kind": "folder_pending",
        "pending_by_folder": { "sub-a": 7, "sub-b": 3 },
        "active_folder_id": "sub-a"
      }
    }
    """
    let env = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(json.utf8))
    #expect(env.ok == true)
    let pending = try #require(env.payload?.asFolderPending())
    #expect(pending.pending_by_folder["sub-a"] == 7)
    #expect(pending.active_folder_id == "sub-a")

    let tree = [
        FolderTreeNodeDTO(
            folder_id: "root-a",
            name: "Work",
            total_files: 20,
            total_bytes: 2000,
            rule: "include",
            has_explicit_rule: true,
            children: [
                FolderTreeNodeDTO(
                    folder_id: "sub-a",
                    name: "Specs",
                    total_files: 10,
                    total_bytes: 1000,
                    rule: "include",
                    has_explicit_rule: false,
                    children: []
                ),
                FolderTreeNodeDTO(
                    folder_id: "sub-b",
                    name: "Archive",
                    total_files: 10,
                    total_bytes: 1000,
                    rule: "include",
                    has_explicit_rule: false,
                    children: []
                ),
            ]
        )
    ]

    let merged = FolderTreeNodeDTO.applyingPending(pending, to: tree)
    #expect(merged[0].pending_changes == 10)
    #expect(merged[0].active_syncing == true)
    #expect(merged[0].children[0].pending_changes == 7)
    #expect(merged[0].children[0].active_syncing == true)
    #expect(merged[0].children[1].pending_changes == 3)
    #expect(merged[0].children[1].active_syncing == false)

    // Empty pending snapshot clears all badges and spinners cleanly.
    let cleared = FolderTreeNodeDTO.applyingPending(
        FolderPendingDTO(pending_by_folder: [:], active_folder_id: nil),
        to: merged
    )
    #expect(cleared[0].pending_changes == 0)
    #expect(cleared[0].active_syncing == false)
}

@Test func dashboardPollPlanSkipsHeavyRPCsWhenClosedAndOnlyFetchesChangedTabs() throws {
    func makeStatus(
        active: UInt64 = 0,
        queuedUp: UInt64 = 0,
        lastSync: String? = "2026-04-01 12:00:00 PDT",
        held: UInt64 = 0,
        holds: UInt64 = 0,
        conflicts: UInt64 = 0,
        disamb: UInt64 = 0,
        phase: String? = nil
    ) -> ProfileStatusDTO {
        ProfileStatusDTO(
            profile_id: "personal",
            account_email: "user@example.com",
            sync_root: "/tmp/sync",
            sync_mode: "ReadWrite",
            paused: false,
            last_sync_pst: lastSync,
            queue: QueueSnapshotDTO(
                paused: false,
                queued_downloads: 0,
                queued_download_bytes: 0,
                queued_uploads: queuedUp,
                queued_upload_bytes: queuedUp * 1024,
                queued_metadata_ops: 0,
                active_transfers: active,
                bytes_per_sec_down: 0,
                bytes_per_sec_up: active > 0 ? 1024 : 0
            ),
            open_conflicts: conflicts,
            held_count: held,
            pending_safety_holds: holds,
            disambiguated_count: disamb,
            pause_on_metered: false,
            network_online: true,
            network_metered: false,
            on_battery: false,
            sync_phase: phase
        )
    }

    let prev = makeStatus(active: 1, queuedUp: 10, phase: "Syncing changes…")
    let nextTick = makeStatus(active: 1, queuedUp: 9, phase: "Syncing changes…")

    // 1. Dashboard closed -> zero secondary RPCs even during active sync.
    let closedPlan = DashboardPollPlan.compute(
        prev: prev,
        next: nextTick,
        isDashboardVisible: false,
        hasFolderTree: true
    )
    #expect(closedPlan == DashboardPollPlan(
        fetchActivityLog: false,
        fetchHolding: false,
        fetchSafetyHolds: false,
        fetchConflicts: false,
        fetchDisambiguated: false,
        fetchFolderTree: false,
        fetchFolderPending: false
    ))

    // 2. Dashboard open + active sync queue tick -> lightweight folderPending + activityLog ONLY (no full folderTree or unchanged tab lists).
    let activePlan = DashboardPollPlan.compute(
        prev: prev,
        next: nextTick,
        isDashboardVisible: true,
        hasFolderTree: true
    )
    #expect(activePlan.fetchFolderTree == false)
    #expect(activePlan.fetchFolderPending == true)
    #expect(activePlan.fetchActivityLog == true)
    #expect(activePlan.fetchHolding == false)
    #expect(activePlan.fetchSafetyHolds == false)
    #expect(activePlan.fetchConflicts == false)
    #expect(activePlan.fetchDisambiguated == false)

    // 3. Only held_count changes -> ONLY fetchHolding turns true.
    let idle = makeStatus()
    let heldChanged = makeStatus(held: 2)
    let heldPlan = DashboardPollPlan.compute(
        prev: idle,
        next: heldChanged,
        isDashboardVisible: true,
        hasFolderTree: true
    )
    #expect(heldPlan.fetchHolding == true)
    #expect(heldPlan.fetchSafetyHolds == false)
    #expect(heldPlan.fetchConflicts == false)
    #expect(heldPlan.fetchDisambiguated == false)
    #expect(heldPlan.fetchFolderTree == false)
    #expect(heldPlan.fetchFolderPending == false)
    #expect(heldPlan.fetchActivityLog == false)

    // 4. Sync cycle completes (last_sync_pst changes) -> refreshes full folderTree once.
    let finished = makeStatus(lastSync: "2026-04-01 12:01:00 PDT")
    let donePlan = DashboardPollPlan.compute(
        prev: prev,
        next: finished,
        isDashboardVisible: true,
        hasFolderTree: true
    )
    #expect(donePlan.fetchFolderTree == true)
    #expect(donePlan.fetchFolderPending == false)
}

@Test func menuBarSubtitleReflectsInitialSyncInsteadOfInitialComparisonOnceSyncing() {
    func status(
        lastSync: String? = nil,
        paused: Bool = false,
        active: UInt64 = 0,
        queuedUp: UInt64 = 0,
        phase: String? = nil
    ) -> ProfileStatusDTO {
        ProfileStatusDTO(
            profile_id: "personal",
            account_email: "user@example.com",
            sync_root: "/tmp/sync",
            sync_mode: "ReadWrite",
            paused: paused,
            last_sync_pst: lastSync,
            queue: QueueSnapshotDTO(
                paused: paused,
                queued_downloads: 0,
                queued_download_bytes: 0,
                queued_uploads: queuedUp,
                queued_upload_bytes: queuedUp * 1024,
                queued_metadata_ops: 0,
                active_transfers: active,
                bytes_per_sec_down: 0,
                bytes_per_sec_up: 0
            ),
            open_conflicts: 0,
            held_count: 0,
            pending_safety_holds: 0,
            disambiguated_count: 0,
            pause_on_metered: false,
            network_online: true,
            network_metered: false,
            on_battery: false,
            sync_phase: phase
        )
    }

    #expect(status(phase: "Comparing local files with Google Drive…").menuBarSubtitle == "Initial comparison in progress…")
    #expect(status(active: 4, queuedUp: 2895, phase: "Syncing changes…").menuBarSubtitle == "Initial sync in progress (4 active transfers)…")
    #expect(status(active: 1, queuedUp: 10, phase: "Syncing changes…").menuBarSubtitle == "Initial sync in progress (1 active transfer)…")
    #expect(status(active: 0, queuedUp: 2895, phase: "Syncing changes…").menuBarSubtitle == "Initial sync in progress…")
    let expectedLastSync = GdroxL10n(languageCode: "en").formatTimestamp("2026-12-04 18:00:00 PST")
    #expect(status(lastSync: "2026-12-04 18:00:00 PST").menuBarSubtitle == "Last sync: \(expectedLastSync)")
    #expect(status(paused: true).menuBarSubtitle == nil)
}

@Test func ipcClientRoundtripsLiveUnixSocketForStatusPendingAndAgentErrors() throws {
    func roundtrip(op: String, replyJSON: String) throws -> ResponsePayloadDTO {
        var pair: [Int32] = [-1, -1]
        #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &pair) == 0)
        let clientFD = pair[0]
        let serverFD = pair[1]
        defer {
            Darwin.close(clientFD)
        }
        GdroxIPCClient.configureSocketOptions(clientFD)

        let serverDone = DispatchSemaphore(value: 0)
        DispatchQueue.global(qos: .userInitiated).async {
            defer {
                Darwin.close(serverFD)
                serverDone.signal()
            }
            var reqData = Data()
            var buf = [UInt8](repeating: 0, count: 4096)
            while true {
                let n = Darwin.read(serverFD, &buf, buf.count)
                if n <= 0 { break }
                reqData.append(contentsOf: buf[0..<n])
                if buf[0..<n].contains(0x0A) { break }
            }
            let parsedOp = (try? JSONSerialization.jsonObject(with: reqData) as? [String: Any])
                .flatMap { $0["request"] as? [String: Any] }
                .flatMap { $0["op"] as? String }
            let outString = (parsedOp == op) ? replyJSON : #"{"version":1,"ok":false,"error":"unexpected op"}"#
            let out = Data((outString + "\n").utf8)
            out.withUnsafeBytes { raw in
                _ = Darwin.write(serverFD, raw.baseAddress!, raw.count)
            }
        }

        let envelope: [String: Any] = [
            "version": GdroxProtocol.version,
            "request": ["op": op],
        ]
        var reqData = try JSONSerialization.data(withJSONObject: envelope, options: [])
        reqData.append(0x0A)
        let result = Result {
            try GdroxIPCClient.exchangeConnectedSocket(fd: clientFD, requestData: reqData)
        }
        #expect(serverDone.wait(timeout: .now() + .seconds(5)) == .success)
        return try result.get()
    }

    let statusPayload = try roundtrip(
        op: "status",
        replyJSON: #"{"version":1,"ok":true,"payload":{"kind":"status","profile_id":"test","account_email":"u@example.com","sync_root":"/tmp/r","sync_mode":"ReadWrite","paused":false,"last_sync_pst":null,"queue":{"paused":false,"queued_downloads":0,"queued_download_bytes":0,"queued_uploads":2,"queued_upload_bytes":2048,"queued_metadata_ops":0,"active_transfers":1,"bytes_per_sec_down":0,"bytes_per_sec_up":512},"open_conflicts":0,"held_count":0,"pending_safety_holds":0,"sync_phase":"Syncing changes…"}}"#
    )
    let st = try #require(statusPayload.asStatus())
    #expect(st.profile_id == "test")
    #expect(st.queue.queued_uploads == 2)
    #expect(st.queue.active_transfers == 1)
    #expect(st.sync_phase == "Syncing changes…")

    let pendingPayload = try roundtrip(
        op: "get_folder_pending",
        replyJSON: #"{"version":1,"ok":true,"payload":{"kind":"folder_pending","pending_by_folder":{"f-work":3},"active_folder_id":"f-work"}}"#
    )
    let pending = try #require(pendingPayload.asFolderPending())
    #expect(pending.pending_by_folder["f-work"] == 3)
    #expect(pending.active_folder_id == "f-work")

    do {
        _ = try roundtrip(
            op: "trigger_error",
            replyJSON: #"{"version":1,"ok":false,"error":"simulated failure"}"#
        )
        Issue.record("expected GdroxIPCError.agentError")
    } catch let GdroxIPCError.agentError(msg) {
        #expect(msg == "simulated failure")
    }
}

@Test func decodesActiveWorkersAndFallsBackCleanlyWhenOmitted() throws {
    let richJSON = """
    {
      "version": 1,
      "ok": true,
      "payload": {
        "kind": "status",
        "profile_id": "personal",
        "account_email": "user@example.com",
        "sync_root": "/Users/test/Gdrox",
        "sync_mode": "ReadWrite",
        "paused": false,
        "last_sync_pst": null,
        "queue": {
          "paused": false,
          "queued_downloads": 2,
          "queued_download_bytes": 4096,
          "queued_uploads": 1,
          "queued_upload_bytes": 2048,
          "queued_metadata_ops": 0,
          "active_transfers": 2,
          "bytes_per_sec_down": 0,
          "bytes_per_sec_up": 0,
          "max_download_workers": 8,
          "max_upload_workers": 6,
          "active_workers": [
            {
              "worker_id": 1,
              "direction": "download",
              "rel_path": "Projects/2026/Report.pdf",
              "size_bytes": 2048
            },
            {
              "worker_id": 3,
              "direction": "upload",
              "rel_path": "Notes.txt",
              "size_bytes": 1024
            }
          ]
        },
        "open_conflicts": 0,
        "held_count": 0,
        "pending_safety_holds": 0
      }
    }
    """
    let richEnv = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(richJSON.utf8))
    let st = try #require(richEnv.payload?.asStatus())
    #expect(st.queue.effectiveDownloadWorkers == 8)
    #expect(st.queue.effectiveUploadWorkers == 6)
    #expect(st.queue.active_workers.count == 2)

    let dl1 = try #require(st.queue.activeWorker(direction: "download", slot: 1))
    #expect(dl1.isDownload)
    #expect(dl1.fileName == "Report.pdf")
    #expect(dl1.parentPath == "Projects/2026")
    #expect(dl1.size_bytes == 2048)

    let ul3 = try #require(st.queue.activeWorker(direction: "upload", slot: 3))
    #expect(ul3.isUpload)
    #expect(ul3.fileName == "Notes.txt")
    #expect(ul3.parentPath == nil)
    #expect(st.queue.activeWorker(direction: "download", slot: 2) == nil)

    // Older agent payload omitting worker fields must still decode with defaults (8 DL / 6 UL, empty list).
    let legacyJSON = """
    {
      "paused": false,
      "queued_downloads": 0,
      "queued_download_bytes": 0,
      "queued_uploads": 0,
      "queued_upload_bytes": 0,
      "queued_metadata_ops": 0,
      "active_transfers": 0,
      "bytes_per_sec_down": 0,
      "bytes_per_sec_up": 0
    }
    """
    let legacyQueue = try JSONDecoder().decode(QueueSnapshotDTO.self, from: Data(legacyJSON.utf8))
    #expect(legacyQueue.max_download_workers == 0)
    #expect(legacyQueue.max_upload_workers == 0)
    #expect(legacyQueue.effectiveDownloadWorkers == 8)
    #expect(legacyQueue.effectiveUploadWorkers == 6)
    #expect(legacyQueue.active_workers.isEmpty)
}

@Test func queueSnapshotDecodesQuotaStateAndDefaultsWhenMissing() throws {
    let base = """
      "paused": false, "queued_downloads": 0, "queued_download_bytes": 0, "queued_uploads": 0,
      "queued_upload_bytes": 0, "queued_metadata_ops": 0, "active_transfers": 0,
      "bytes_per_sec_down": 0, "bytes_per_sec_up": 0
    """
    let withQuota = try JSONDecoder().decode(
        QueueSnapshotDTO.self,
        from: Data("{\(base), \"quota_used_percent\": 12, \"rate_limited_secs\": 30}".utf8))
    #expect(withQuota.quota_used_percent == 12)
    #expect(withQuota.rate_limited_secs == 30)
    let legacy = try JSONDecoder().decode(QueueSnapshotDTO.self, from: Data("{\(base)}".utf8))
    #expect(legacy.quota_used_percent == 0)
    #expect(legacy.rate_limited_secs == 0)
}

@Test func attentionItemsDescribeHoldsPauseReasonAndConflicts() throws {
    let json = """
    {"version":1,"ok":true,"payload":{"kind":"status","profile_id":"work","sync_mode":"ReadWrite",
     "paused":true,"pause_reason":"auth_revoked_paused","open_conflicts":3,"held_count":0,
     "pending_safety_holds":1,"queue":{"paused":true,"queued_downloads":0,"queued_download_bytes":0,
     "queued_uploads":0,"queued_upload_bytes":0,"queued_metadata_ops":0,"active_transfers":0,
     "bytes_per_sec_down":0,"bytes_per_sec_up":0}}}
    """
    let st = try #require(try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(json.utf8)).payload?.asStatus())
    #expect(st.pause_reason == "auth_revoked_paused")
    let hold = SafetyHoldDTO(id: 1, status: "pending", direction: "local_to_remote", reason: "mass delete",
                             item_count: 2, total_bytes: 0, created_at_pst: "", sample_paths: [])
    let items = st.attentionItems(holds: [hold])
    #expect(items.map(\.kind) == [.safetyHold, .authRevoked, .conflicts])
    #expect(items[0].message.hasPrefix("2 deletions on Google Drive"))
    #expect(items[0].id == "work.safetyHold")
}

@Test func attentionTrackerNotifiesOnceUntilWorseAndWithdrawsResolved() {
    func item(_ kind: AttentionItem.Kind, _ n: UInt64) -> AttentionItem {
        AttentionItem(profileID: "p", kind: kind, count: n, message: "")
    }
    var t = AttentionTracker()
    #expect(t.update(profileID: "p", current: [item(.conflicts, 2)]).post.count == 1)
    #expect(t.update(profileID: "p", current: [item(.conflicts, 2)]).post.isEmpty)
    #expect(t.update(profileID: "p", current: [item(.conflicts, 1)]).post.isEmpty)
    #expect(t.update(profileID: "p", current: [item(.conflicts, 3)]).post.count == 1)
    let resolved = t.update(profileID: "p", current: [])
    #expect(resolved.withdraw == ["p.conflicts"])
    #expect(t.update(profileID: "other", current: []).withdraw.isEmpty)
    #expect(t.update(profileID: "p", current: [item(.conflicts, 1)]).post.count == 1)
}

@Test func silentAgentTimesOutWithActionableMessageAndLockedOpsWaitLonger() throws {
    var pair: [Int32] = [-1, -1]
    #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &pair) == 0)
    defer { pair.forEach { Darwin.close($0) } }
    GdroxIPCClient.configureSocketOptions(pair[0], timeoutSecs: 1)

    // The peer reads nothing and never replies, like an agent still waiting on its sync lock.
    #expect {
        _ = try GdroxIPCClient.exchangeConnectedSocket(fd: pair[0], requestData: Data("{}\n".utf8))
    } throws: { error in
        error.localizedDescription.contains("did not answer in time")
    }
    #expect(GdroxIPCClient.syncLockedOps.contains("apply_folder_selections"))
    #expect(!GdroxIPCClient.syncLockedOps.contains("status"))
}

@Test func maintenanceSentinelHoldsTheSupervisorOffUntilStale() throws {
    let url = FileManager.default.temporaryDirectory
        .appendingPathComponent("gdrox-sentinel-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: url) }
    #expect(!GdroxAgentFiles.sentinelIsFresh(at: url, now: Date()))
    FileManager.default.createFile(atPath: url.path, contents: nil)
    #expect(GdroxAgentFiles.sentinelIsFresh(at: url, now: Date()))
    // Left over from a crashed app: ignored, so the Supervisor isn't blocked for good.
    let later = Date().addingTimeInterval(GdroxAgentFiles.maintenanceMaxAge + 1)
    #expect(!GdroxAgentFiles.sentinelIsFresh(at: url, now: later))
}

@Test func lockProbeSeesAHeldProfileLockAndReleasesAFreeOne() throws {
    let url = FileManager.default.temporaryDirectory
        .appendingPathComponent("gdrox-lock-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: url) }
    #expect(!GdroxAgentFiles.lockIsHeld(at: url), "no lock file: nobody holds it")
    FileManager.default.createFile(atPath: url.path, contents: nil)
    #expect(!GdroxAgentFiles.lockIsHeld(at: url))
    // Held like `ProfileLock` holds it (flock on its own open file).
    let holder = open(url.path, O_RDWR)
    defer { close(holder) }
    #expect(flock(holder, LOCK_EX | LOCK_NB) == 0, "the probe released the lock")
    #expect(GdroxAgentFiles.lockIsHeld(at: url))
}

/// #196: a reply with no newline is cut off at the agent's 32 MiB frame cap instead of
/// growing without bound.
@Test func replyOverTheFrameCapIsRefused() throws {
    var pair: [Int32] = [-1, -1]
    #expect(socketpair(AF_UNIX, SOCK_STREAM, 0, &pair) == 0)
    GdroxIPCClient.configureSocketOptions(pair[0], timeoutSecs: 10)
    GdroxIPCClient.configureSocketOptions(pair[1], timeoutSecs: 10)
    let peer = pair[1]
    let writer = Thread {
        let block = [UInt8](repeating: 0x41, count: 1 << 20)
        // Stops when the client closes its end (EPIPE; SO_NOSIGPIPE keeps the test alive).
        for _ in 0..<40 {
            if block.withUnsafeBytes({ Darwin.write(peer, $0.baseAddress!, $0.count) }) <= 0 { break }
        }
    }
    writer.start()
    #expect {
        _ = try GdroxIPCClient.exchangeConnectedSocket(fd: pair[0], requestData: Data("{}\n".utf8))
    } throws: { error in
        error.localizedDescription.contains("32 MiB")
    }
    Darwin.close(pair[0])
    while writer.isExecuting { Thread.sleep(forTimeInterval: 0.01) }
    Darwin.close(pair[1])
}

/// #196: requests that wait on the sync lock, a scan or Drive get the long timeout.
@Test func slowRequestsGetTheLongTimeout() {
    for op in ["report", "export_offline_copy", "list_shared_drives"] {
        #expect(GdroxIPCClient.syncLockedOps.contains(op), "\(op)")
    }
}

/// #196: the report keeps the time it was generated.
@Test func reportKeepsGeneratedAt() throws {
    let json = Data("""
    {"kind":"report","generated_at":"2026-05-01T10:00:00Z","adopt_count":1,"download_count":2,
     "download_bytes":3,"upload_count":4,"upload_bytes":5,"conflict_count":0,
     "disambiguation_count":0,"skipped_count":0}
    """.utf8)
    let payload = try JSONDecoder().decode(ResponsePayloadDTO.self, from: json)
    #expect(payload.asReport()?.generated_at == "2026-05-01T10:00:00Z")
}

/// #196: removing a profile withdraws its delivered notifications, and only its own.
@Test func forgettingAProfileWithdrawsItsNotifications() {
    var t = AttentionTracker()
    let item = { (pid: String, kind: AttentionItem.Kind) in
        AttentionItem(profileID: pid, kind: kind, count: 1, message: "m")
    }
    _ = t.update(profileID: "p", current: [item("p", .conflicts), item("p", .safetyHold)])
    _ = t.update(profileID: "other", current: [item("other", .conflicts)])
    #expect(t.forget(profileID: "p") == ["p.conflicts", "p.safetyHold"])
    #expect(t.forget(profileID: "p").isEmpty)
    // The other profile is untouched: an unchanged item is not posted again.
    #expect(t.update(profileID: "other", current: [item("other", .conflicts)]).post.isEmpty)
}

/// #196: versions order by SemVer 2.0 precedence, and malformed ones are refused.
@Test func semverOrdersPreReleasesAndRefusesMalformedVersions() throws {
    typealias V = UpdateManifestValidator.SemVer
    let ordered = [
        "1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-alpha.2", "1.0.0-alpha.10", "1.0.0-alpha.beta",
        "1.0.0-beta", "1.0.0-beta.2", "1.0.0-beta.11", "1.0.0-rc.1", "1.0.0", "1.0.1", "1.10.0",
    ]
    for (a, b) in zip(ordered, ordered.dropFirst()) {
        let va = try #require(V(a)), vb = try #require(V(b))
        #expect(va < vb, "\(a) < \(b)")
        #expect(!(vb < va), "\(b) !< \(a)")
    }
    for bad in ["1.2.foo.3", "1.2", "1.2.3.4", "1.2.+3", "1..3", "1.2.3-", "1.2.3-a..b", "1.2.3-a_b", "١.2.3"] {
        #expect(V(bad) == nil, "\(bad)")
    }
    #expect(V("v1.2.3+build.5") != nil)
}

/// #196: an update download follows redirects only to allowed release hosts.
@Test func updateRedirectsStayOnAllowedHosts() throws {
    let allowed = URLRequest(url: try #require(URL(string:
        "https://release-assets.githubusercontent.com/github-production-release-asset/1/Gdrox.zip")))
    #expect(UpdateRedirectGuard.allow(allowed))
    for raw in [
        "https://evil.example.com/Gdrox.zip",
        "http://objects.githubusercontent.com/Gdrox.zip",
        "https://github.com/someone-else/gdrox/releases/download/v1/Gdrox.zip",
    ] {
        #expect(!UpdateRedirectGuard.allow(URLRequest(url: try #require(URL(string: raw)))), "\(raw)")
    }
}

/// #196: a downloaded release must match the signed checksum.
@Test func downloadedUpdateMustMatchTheSignedChecksum() throws {
    let data = Data("signed-dmg-payload".utf8)
    let sha = SHA256.hash(data: data).map { String(format: "%02x", $0) }.joined()
    try UpdateManifestValidator.verifyArtifact(data, sha256: sha.uppercased())
    #expect(throws: GdroxIPCError.self) {
        try UpdateManifestValidator.verifyArtifact(Data("tampered".utf8), sha256: sha)
    }
}

/// #196: the stub's own JSON is used only when the agent can't be reached; an agent refusal is
/// reported, and a sync folder reached through a symlink still counts as the sync folder.
@Test func stubOpenerFallsBackOnlyWhenTheAgentIsAbsent() throws {
    let base = FileManager.default.temporaryDirectory.appendingPathComponent("gdrox-stub-196-\(UUID().uuidString)")
    let realRoot = base.appendingPathComponent("real")
    try FileManager.default.createDirectory(at: realRoot, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: base) }
    let linkRoot = base.appendingPathComponent("link")
    try FileManager.default.createSymbolicLink(at: linkRoot, withDestinationURL: realRoot)
    let stub = realRoot.appendingPathComponent("Notes.gdoc")
    try """
    {"doc_id":"abc","url":"https://docs.google.com/document/d/abc/edit","resource_key":"","email":"u@example.com"}
    """.write(to: stub, atomically: true, encoding: .utf8)
    let profile = ProfileMetadataFile(
        profile_id: "p", account_email: "u@example.com", sync_root: linkRoot.path,
        sync_mode: "ReadWrite", paused: false)

    // Symlinked root: the file under the real path is still found inside the profile.
    var asked: String?
    let viaAgent = try StubFileOpener.resolveOpenURL(fileURL: stub, profiles: [profile]) { _, rel in
        asked = rel
        return URL(string: "https://docs.google.com/document/d/REAL/edit")!
    }
    #expect(asked == "Notes.gdoc")
    #expect(viaAgent.absoluteString.contains("/REAL/"))

    // The agent refuses (for example a copied stub): reported, not replaced by the JSON link.
    #expect(throws: GdroxIPCError.self) {
        _ = try StubFileOpener.resolveOpenURL(fileURL: stub, profiles: [profile]) { _, _ in
            throw GdroxIPCError.agentError("local copy of a stub")
        }
    }

    // The agent isn't running: the file's own link is used.
    let offline = try StubFileOpener.resolveOpenURL(fileURL: stub, profiles: [profile]) { _, _ in
        throw GdroxIPCError.connectFailed("No such file or directory")
    }
    #expect(offline.absoluteString.hasPrefix("https://docs.google.com/document/d/abc/edit"))
}

/// #196: the detailed report's action lines and the Debug API Logging setting decode, and
/// agents from before #196 (without them) still decode.
@Test func decodesReportActionsAndDebugLoggingSetting() throws {
    let report = try JSONDecoder().decode(ResponsePayloadDTO.self, from: Data("""
    {"kind":"report","adopt_count":0,"download_count":1,
     "download_bytes":5,"upload_count":0,"upload_bytes":0,"conflict_count":0,
     "disambiguation_count":0,"skipped_count":0,"action_count":3,
     "actions":["[DOWNLOAD]   a.txt (5 B)","[MKDIR]      d"]}
    """.utf8)).asReport()
    #expect(report?.action_count == 3)
    #expect(report?.actions.first == "[DOWNLOAD]   a.txt (5 B)")

    let old = try JSONDecoder().decode(ResponsePayloadDTO.self, from: Data("""
    {"kind":"report","adopt_count":0,"download_count":0,
     "download_bytes":0,"upload_count":0,"upload_bytes":0,"conflict_count":0,
     "disambiguation_count":0,"skipped_count":0}
    """.utf8)).asReport()
    #expect(old?.actions == [])

    let settings = try JSONDecoder().decode(ResponsePayloadDTO.self, from: Data("""
    {"kind":"settings","pause_on_metered":false,
     "max_download_bytes_per_sec":null,"max_upload_bytes_per_sec":null,"timezone":"UTC",
     "debug_api_logging":true}
    """.utf8)).asSettings()
    #expect(settings?.debug_api_logging == true)
}

/// #197: a release needing a newer macOS than this Mac's is not offered.
@Test func minimumMacOSIsCompared() {
    let os = OperatingSystemVersion(majorVersion: 15, minorVersion: 3, patchVersion: 1)
    #expect(UpdateManifestValidator.meetsMinimumMacOS(nil, os: os))
    #expect(UpdateManifestValidator.meetsMinimumMacOS("15", os: os))
    #expect(UpdateManifestValidator.meetsMinimumMacOS("15.3.1", os: os))
    #expect(!UpdateManifestValidator.meetsMinimumMacOS("15.4", os: os))
    #expect(!UpdateManifestValidator.meetsMinimumMacOS("26", os: os))
    #expect(!UpdateManifestValidator.meetsMinimumMacOS("fifteen", os: os))
}

/// #197: a speed-limit field with bad text blocks Apply instead of meaning "no limit".
@Test func bandwidthCapInputRejectsBadText() {
    #expect(BandwidthCapInput(enabled: false, text: "abc") == .unlimited)
    #expect(BandwidthCapInput(enabled: true, text: " 512 ") == .kbps(512))
    #expect(BandwidthCapInput(enabled: true, text: "abc") == .invalid)
    #expect(BandwidthCapInput(enabled: true, text: "0") == .invalid)
    #expect(BandwidthCapInput(enabled: true, text: "-5") == .invalid)
    #expect(BandwidthCapInput(enabled: true, text: "") == .invalid)
    #expect(BandwidthCapInput.invalid.kbps == nil)
}

@Test func aboutAgentStateComesFromTheStatusOutcome() throws {
    // Only a failed connection is "not running".
    #expect(AgentVersionState.from(.failure(GdroxIPCError.connectFailed("Connection refused"))) == .notRunning)
    #expect(AgentVersionState.from(.failure(GdroxIPCError.socketPathTooLong("/x", 200))) == .notRunning)
    // Connected but stuck, refusing, or answering badly is "not reachable" (review of PR 280).
    #expect(AgentVersionState.from(.failure(GdroxIPCError.ioFailed("Resource temporarily unavailable")))
        == .notReachable)
    #expect(AgentVersionState.from(.failure(GdroxIPCError.agentError("busy"))) == .notReachable)
    #expect(AgentVersionState.from(.failure(GdroxIPCError.invalidResponse("expected status payload")))
        == .notReachable)
    let json = """
    {"version": 1, "ok": true, "payload": {"kind": "status", "profile_id": "p",
      "sync_mode": "ReadOnly", "paused": false,
      "queue": {"paused": false, "queued_downloads": 0, "queued_download_bytes": 0,
        "queued_uploads": 0, "queued_upload_bytes": 0, "queued_metadata_ops": 0,
        "active_transfers": 0, "bytes_per_sec_down": 0, "bytes_per_sec_up": 0},
      "open_conflicts": 0, "held_count": 0, "pending_safety_holds": 0,
      "agent_version": "0.1.0", "agent_build": "140"}}
    """
    let status = try #require(
        try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(json.utf8)).payload?.asStatus())
    #expect(AgentVersionState.from(.success(status)) == .running(version: "0.1.0", build: "140"))
}

@Test func aboutAgentStatesReadPlainly() {
    #expect(AgentVersionState.notRunning.displayText == "not running")
    #expect(AgentVersionState.notReachable.displayText == "not reachable")
    #expect(AgentVersionState.running(version: "0.1.0", build: "139").displayText == "0.1.0 (build 139)")
    #expect(AgentVersionState.running(version: nil, build: nil).displayText
        == "an older build (no version reported)")
    let app = GdroxBuildInfo(version: "0.1.0", build: "139")
    #expect(AgentVersionState.running(version: "0.1.0", build: "139").warning(app: app) == nil)
    #expect(AgentVersionState.running(version: "0.1.0", build: "136").warning(app: app) != nil)
    #expect(AgentVersionState.running(version: nil, build: nil).warning(app: app) != nil)
    // Not running or unreachable is said as such, not as a version mismatch.
    #expect(AgentVersionState.notRunning.warning(app: app) == nil)
    #expect(AgentVersionState.notReachable.warning(app: app) == nil)
}

/// #515: the menu bar panel's version line reads the version in every language.
@Test func menuBarVersionLineNamesTheVersionInEveryLanguage() {
    let app = GdroxBuildInfo(version: "0.1.0", build: "139")
    for code in ["en", "fr", "es"] {
        let l10n = GdroxL10n(languageCode: code)
        let version = l10n.buildInfoDisplayText(app)
        #expect(version.contains("0.1.0") && version.contains("139"))
        #expect(l10n.format("menubar.accessibility.version", version).contains(version))
        #expect(!l10n.string("menubar.help.about").isEmpty)
    }
    #expect(GdroxL10n(languageCode: "en").format(
        "menubar.accessibility.version", "0.1.0 (build 139)") == "Version 0.1.0 (build 139). Opens About.")
}

@Test func diagnosticsCarryVersionsAndSystemOnly() {
    let app = GdroxBuildInfo(version: "0.1.0", build: "139")
    let text = GdroxDiagnostics.text(
        app: app,
        agent: .running(version: "0.1.0", build: "136"),
        protocolVersion: 1,
        macOS: "Version 15.2 (Build 24C101)",
        architecture: "arm64"
    )
    #expect(text == """
    Gdrox diagnostics
    App: 0.1.0 (build 139)
    Agent: 0.1.0 (build 136)
    Agent mismatch: The agent is build 136; this app is build 139. Restart the agent to finish updating.
    IPC protocol: 1
    macOS: Version 15.2 (Build 24C101)
    Architecture: arm64
    """)
    let same = GdroxDiagnostics.text(app: app, agent: .notRunning)
    #expect(same.contains("Agent: not running"))
    #expect(!same.contains("mismatch"))
    // Never an account or a path.
    #expect(!same.contains("@") && !same.contains("/Users"))
    #expect(["arm64", "x86_64"].contains(GdroxDiagnostics.currentArchitecture))
}

@Test func legalTextIsReadFromTheBundleOrMissing() throws {
    let dir = FileManager.default.temporaryDirectory.appendingPathComponent("gdrox-about-\(UUID().uuidString).bundle")
    try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
    defer { try? FileManager.default.removeItem(at: dir) }
    try "Gdrox\nCopyright 2026 The Gdrox Contributors\n".write(
        to: dir.appendingPathComponent("NOTICE"), atomically: true, encoding: .utf8)
    let bundle = try #require(Bundle(url: dir))
    #expect(GdroxAbout.legalText("NOTICE", in: bundle)?.hasPrefix("Gdrox\nCopyright") == true)
    #expect(GdroxAbout.legalText("TRADEMARKS.md", in: bundle) == nil)
}

// MARK: - Localization Tests (#264)

private func extractFormatSpecifiers(_ s: String) -> [String] {
    let pattern = #"%(\d+\$)?(@|lld|ld|d|u|llu|f|s|%)"#
    guard let regex = try? NSRegularExpression(pattern: pattern) else { return [] }
    let range = NSRange(s.startIndex..<s.endIndex, in: s)
    return regex.matches(in: s, range: range).compactMap { m in
        guard let r = Range(m.range, in: s) else { return nil }
        let token = String(s[r])
        return token == "%%" ? nil : token
    }
}

/// #264: every catalog key in English exists in French and Spanish with matching format placeholders
/// and non-empty translations, and `.stringsdict` plural keys match across all languages.
@Test func localizationCatalogsHaveMatchingKeysAndPlaceholders() throws {
    let en = try #require(GdroxL10n.stringsTable(for: "en"))
    let enKeys = Set(en.keys)
    #expect(!enKeys.isEmpty)

    let enPlurals = try #require(GdroxL10n.stringsdictKeys(for: "en"))
    #expect(!enPlurals.isEmpty)

    for code in AppLanguage.supportedCodes {
        let table = try #require(GdroxL10n.stringsTable(for: code), "missing Localizable.strings for \(code)")
        let keys = Set(table.keys)
        let missing = enKeys.subtracting(keys).sorted()
        let extra = keys.subtracting(enKeys).sorted()
        #expect(missing.isEmpty, "language '\(code)' is missing keys: \(missing)")
        #expect(extra.isEmpty, "language '\(code)' has extra keys: \(extra)")

        for (key, enValue) in en {
            let value = try #require(table[key])
            #expect(!value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, "\(code).\(key) is empty")
            let enSpecs = extractFormatSpecifiers(enValue)
            let specs = extractFormatSpecifiers(value)
            #expect(
                specs == enSpecs,
                "format specifiers mismatch for '\(key)' in '\(code)': expected \(enSpecs), got \(specs)"
            )
        }

        let plurals = try #require(GdroxL10n.stringsdictKeys(for: code), "missing Localizable.stringsdict for \(code)")
        #expect(plurals == enPlurals, "stringsdict keys mismatch for '\(code)'")
    }
}

/// #264: every agent message code and sync phase code declared in Rust (`gdrox-ipc`) has a Swift
/// mapping and renders non-empty localized text in English, French, and Spanish.
@Test func everyAgentMessageCodeAndSyncPhaseMapsInAllLanguages() throws {
    // Also cross-check against `crates/gdrox-ipc/src/protocol.rs` so new Rust codes cannot be missed.
    let testFileURL = URL(fileURLWithPath: #filePath)
    let protocolRS = testFileURL
        .deletingLastPathComponent() // GdroxIPCTests
        .deletingLastPathComponent() // Tests
        .deletingLastPathComponent() // macos
        .deletingLastPathComponent() // repo root
        .appendingPathComponent("crates/gdrox-ipc/src/protocol.rs")
    if let source = try? String(contentsOf: protocolRS, encoding: .utf8) {
        func extractRustArray(_ constName: String) -> [String] {
            guard let nameRange = source.range(of: "pub const \(constName): &[&str] =") else { return [] }
            let afterEq = source[nameRange.upperBound...]
            guard let openBracket = afterEq.range(of: "&[") else { return [] }
            let tail = afterEq[openBracket.upperBound...]
            guard let endIdx = tail.firstIndex(of: "]") else { return [] }
            let block = String(tail[..<endIdx])
            let regex = try? NSRegularExpression(pattern: #""([^"]+)""#)
            let range = NSRange(block.startIndex..<block.endIndex, in: block)
            return regex?.matches(in: block, range: range).compactMap { m in
                Range(m.range(at: 1), in: block).map { String(block[$0]) }
            } ?? []
        }
        let rustMsgCodes = extractRustArray("AGENT_MESSAGE_CODES")
        let rustPersistedCodes = extractRustArray("PERSISTED_MESSAGE_CODES")
        let rustPhaseCodes = extractRustArray("SYNC_PHASE_CODES")
        let rustConflictKinds = extractRustArray("CONFLICT_KINDS")
        let rustHeldReasons = extractRustArray("HELD_ITEM_REASONS")
        let rustSafetyStatuses = extractRustArray("SAFETY_HOLD_STATUSES")
        let rustActivityActions = extractRustArray("ACTIVITY_ACTIONS")
        let rustActivityOutcomes = extractRustArray("ACTIVITY_OUTCOMES")
        #expect(!rustMsgCodes.isEmpty)
        #expect(source.contains("pub const PERSISTED_MESSAGE_CODES: &[&str] ="))
        #expect(!rustPhaseCodes.isEmpty)
        #expect(Set(rustMsgCodes) == Set(GdroxL10n.knownAgentMessageCodes))
        #expect(Set(rustPersistedCodes) == Set(GdroxL10n.knownPersistedMessageCodes))
        #expect(Set(rustPhaseCodes) == Set(GdroxL10n.knownSyncPhaseCodes))
        #expect(Set(rustConflictKinds) == Set(GdroxL10n.knownConflictKinds))
        #expect(Set(rustHeldReasons) == Set(GdroxL10n.knownHeldItemReasons))
        #expect(Set(rustSafetyStatuses) == Set(GdroxL10n.knownSafetyHoldStatuses))
        #expect(Set(rustActivityActions) == Set(GdroxL10n.knownActivityActions))
        #expect(Set(rustActivityOutcomes) == Set(GdroxL10n.knownActivityOutcomes))
    }

    let sampleArgs: [String: String] = [
        "changes": "2",
        "purged": "3",
        "held": "1",
        "count": "2",
        "folders": "'Docs': a.txt",
        "name": "Projects",
        "id": "42",
        "path": "Docs/notes.txt",
        "drive_id": "0ADrive123",
        "bytes": "2048",
        "dest_path": "/Users/test/Desktop/out.pdf",
        "format": "rtf",
        "url": "https://drive.google.com/open?id=abc",
        "items": "12",
        "folder_count": "2",
        "same_name": "3",
        "root_verified": "false",
        "scan_complete": "true",
        "account_matches": "false",
        "rebuild": "true",
        "drives": "'Team'",
        "limit": "100",
        "limit_bytes": "5368709120",
        "total": "25",
        "percent": "10",
        "reason_code": "safety_reason_10m_count",
        "from": "old/a.txt",
        "old": "Report.docx",
        "new": "Report v2.docx",
        "reason": "remote_deleted_or_excluded",
        "leftovers": "a.tmp, b.tmp",
        "error": "No space left on device",
        "drive": "Team Drive",
        "paths": "Docs/a.txt, Docs/b.txt",
        "folder": "Docs",
    ]

    for code in AppLanguage.supportedCodes {
        let l10n = GdroxL10n(languageCode: code)
        for msgCode in GdroxL10n.knownAgentMessageCodes {
            let rendered = l10n.renderAgentMessage(code: msgCode, args: sampleArgs)
            #expect(rendered != nil, "missing Swift mapping for agent message code '\(msgCode)'")
            #expect(!(rendered ?? "").isEmpty, "empty rendering for '\(msgCode)' in '\(code)'")
            #expect(!(rendered ?? "").hasPrefix("agent.msg."), "missing catalog entry for '\(msgCode)' in '\(code)'")
            #expect(!(rendered ?? "").hasPrefix("agent.err."), "missing catalog entry for '\(msgCode)' in '\(code)'")
        }
        for persistedCode in GdroxL10n.knownPersistedMessageCodes {
            let rendered = l10n.renderPersistedMessage(code: persistedCode, args: sampleArgs)
            #expect(rendered != nil, "missing Swift mapping for persisted message code '\(persistedCode)'")
            #expect(!(rendered ?? "").isEmpty, "empty rendering for persisted '\(persistedCode)' in '\(code)'")
            #expect(!(rendered ?? "").hasPrefix("persisted."), "missing catalog entry for '\(persistedCode)' in '\(code)'")
            #expect(!(rendered ?? "").hasPrefix("journal.detail."), "missing catalog entry for '\(persistedCode)' in '\(code)'")
            #expect(!(rendered ?? "").hasPrefix("safety.reason."), "missing catalog entry for '\(persistedCode)' in '\(code)'")
            #expect(!(rendered ?? "").hasPrefix("holding.reason."), "missing catalog entry for '\(persistedCode)' in '\(code)'")
        }
        for phaseCode in GdroxL10n.knownSyncPhaseCodes {
            let rendered = l10n.syncPhaseForCode(phaseCode)
            #expect(rendered != nil, "missing Swift mapping for sync phase code '\(phaseCode)'")
            #expect(!(rendered ?? "").isEmpty, "empty rendering for phase '\(phaseCode)' in '\(code)'")
            #expect(!(rendered ?? "").hasPrefix("sync_phase."), "missing catalog entry for phase '\(phaseCode)' in '\(code)'")
        }
        for kind in GdroxL10n.knownConflictKinds {
            let rendered = l10n.conflictKind(kind)
            #expect(rendered != kind, "unmapped conflict kind '\(kind)' in '\(code)'")
            #expect(!rendered.hasPrefix("conflicts.kind."))
        }
        for reason in GdroxL10n.knownHeldItemReasons {
            let rendered = l10n.heldItemReason(reason)
            #expect(rendered != reason, "unmapped held item reason '\(reason)' in '\(code)'")
            #expect(!rendered.hasPrefix("holding.reason."))
        }
        for status in GdroxL10n.knownSafetyHoldStatuses {
            let rendered = l10n.safetyHoldStatus(status)
            #expect(rendered != status, "unmapped safety hold status '\(status)' in '\(code)'")
            #expect(!rendered.hasPrefix("safety.status."))
        }
        for action in GdroxL10n.knownActivityActions {
            let rendered = l10n.activityAction(action)
            #expect(rendered != action, "unmapped activity action '\(action)' in '\(code)'")
            #expect(!rendered.hasPrefix("journal.action."))
        }
        for outcome in GdroxL10n.knownActivityOutcomes {
            let rendered = l10n.activityOutcome(outcome)
            #expect(rendered != outcome, "unmapped activity outcome '\(outcome)' in '\(code)'")
            #expect(!rendered.hasPrefix("journal.outcome."))
        }
    }
}

/// #264: packaged `.app/Contents/Resources/` and `.app/Contents/PlugIns/*.appex` resolve
/// `GdroxMacOS_GdroxIPC.bundle` without falling through to `Bundle.module` (which crashes outside
/// the original SwiftPM build directory).
@Test func resourceBundleResolvesPackagedAppAndAppexLayouts() throws {
    let fm = FileManager.default
    let tmp = fm.temporaryDirectory.appendingPathComponent("gdrox-l10n-bundle-\(UUID().uuidString)")
    try fm.createDirectory(at: tmp, withIntermediateDirectories: true)
    defer { try? fm.removeItem(at: tmp) }

    let sourceBundleURL = GdroxL10n.resourceBundle().bundleURL
    let appURL = tmp.appendingPathComponent("Gdrox.app")
    let appResources = appURL.appendingPathComponent("Contents/Resources")
    try fm.createDirectory(at: appResources, withIntermediateDirectories: true)
    let appPlist = """
    <?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0"><dict>
      <key>CFBundleIdentifier</key><string>com.gdrox.test.app</string>
      <key>CFBundlePackageType</key><string>APPL</string>
    </dict></plist>
    """
    try appPlist.write(to: appURL.appendingPathComponent("Contents/Info.plist"), atomically: true, encoding: .utf8)
    let copiedAppBundle = appResources.appendingPathComponent("GdroxMacOS_GdroxIPC.bundle")
    try fm.copyItem(at: sourceBundleURL, to: copiedAppBundle)

    let fakeApp = try #require(Bundle(url: appURL))
    let resolvedForApp = GdroxL10n.resourceBundle(mainBundle: fakeApp)
    #expect(resolvedForApp.bundleURL.standardizedFileURL == copiedAppBundle.standardizedFileURL)
    #expect(GdroxL10n.stringsTable(for: "fr", in: resolvedForApp)?["common.quit_gdrox"] == "Quitter Gdrox")
    #expect(GdroxL10n.stringsTable(for: "es", in: resolvedForApp)?["common.quit_gdrox"] == "Salir de Gdrox")

    // Finder Sync `.appex` without its own copy falls back to the enclosing host app's Contents/Resources/.
    let appexURL = appURL.appendingPathComponent("Contents/PlugIns/GdroxFinderSync.appex")
    try fm.createDirectory(at: appexURL.appendingPathComponent("Contents"), withIntermediateDirectories: true)
    try appPlist.write(to: appexURL.appendingPathComponent("Contents/Info.plist"), atomically: true, encoding: .utf8)
    let fakeAppex = try #require(Bundle(url: appexURL))
    let resolvedForAppexFromHost = GdroxL10n.resourceBundle(mainBundle: fakeAppex)
    #expect(resolvedForAppexFromHost.bundleURL.standardizedFileURL == copiedAppBundle.standardizedFileURL)

    // When the `.appex` carries its own copy under Contents/Resources/, that copy wins.
    let appexResources = appexURL.appendingPathComponent("Contents/Resources")
    try fm.createDirectory(at: appexResources, withIntermediateDirectories: true)
    let copiedAppexBundle = appexResources.appendingPathComponent("GdroxMacOS_GdroxIPC.bundle")
    try fm.copyItem(at: sourceBundleURL, to: copiedAppexBundle)
    let resolvedForAppexOwn = GdroxL10n.resourceBundle(mainBundle: fakeAppex)
    #expect(resolvedForAppexOwn.bundleURL.standardizedFileURL == copiedAppexBundle.standardizedFileURL)
}

/// #264: App Group shared defaults are selected when configured so GdroxApp and GdroxFinderSync
/// share the user's Settings -> Language override.
@Test func appLanguageUsesSharedAppGroupDefaultsWhenConfigured() throws {
    let groupSuite = "com.gdrox.tests.group.\(UUID().uuidString)"
    let shared = AppLanguage.sharedDefaults(appGroupID: groupSuite)
    defer { shared.removePersistentDomain(forName: groupSuite) }

    AppLanguage.french.save(to: shared)
    let reloaded = AppLanguage.load(from: AppLanguage.sharedDefaults(appGroupID: groupSuite))
    #expect(reloaded == .french)
}

/// #264: language defaults to OS language (`Locale.preferredLanguages`), supports user override,
/// and persists cleanly in `UserDefaults`.
@Test func appLanguageDefaultsToOSAndSupportsOverride() throws {
    let suiteName = "com.gdrox.tests.language.\(UUID().uuidString)"
    let defaults = try #require(UserDefaults(suiteName: suiteName))
    defer { defaults.removePersistentDomain(forName: suiteName) }

    // Default preference is `.system`.
    #expect(AppLanguage.load(from: defaults) == .system)

    // System mode follows macOS preferred language order and falls back to English.
    #expect(AppLanguage.system.resolvedLanguageCode(preferredLanguages: ["fr-CA", "en-US"]) == "fr")
    #expect(AppLanguage.system.resolvedLanguageCode(preferredLanguages: ["es-419", "en-US"]) == "es")
    #expect(AppLanguage.system.resolvedLanguageCode(preferredLanguages: ["de-DE", "fr-FR", "en-US"]) == "fr")
    #expect(AppLanguage.system.resolvedLanguageCode(preferredLanguages: ["ja-JP"]) == "en")
    #expect(AppLanguage.system.resolvedLanguageCode(preferredLanguages: []) == "en")

    // Explicit user choice overrides OS language.
    #expect(AppLanguage.french.resolvedLanguageCode(preferredLanguages: ["en-US"]) == "fr")
    #expect(AppLanguage.spanish.resolvedLanguageCode(preferredLanguages: ["en-US"]) == "es")
    #expect(AppLanguage.english.resolvedLanguageCode(preferredLanguages: ["fr-FR"]) == "en")

    // Persistence round-trip and reset back to system default.
    AppLanguage.french.save(to: defaults)
    #expect(AppLanguage.load(from: defaults) == .french)
    AppLanguage.spanish.save(to: defaults)
    #expect(AppLanguage.load(from: defaults) == .spanish)
    AppLanguage.system.save(to: defaults)
    #expect(AppLanguage.load(from: defaults) == .system)
    #expect(defaults.string(forKey: AppLanguage.defaultsKey) == nil)
}

/// #264: plurals, byte counts, and timestamps follow the active locale in en, fr, and es.
@Test func localizationFormatsPluralsBytesAndTimestampsPerLocale() {
    let en = GdroxL10n(languageCode: "en")
    let fr = GdroxL10n(languageCode: "fr")
    let es = GdroxL10n(languageCode: "es")

    // Plurals (including French 0 = singular form with 0, not "1").
    #expect(en.plural("plural.items", count: 1) == "1 item")
    #expect(en.plural("plural.items", count: 3) == "3 items")
    #expect(fr.plural("plural.items", count: 0) == "0 élément")
    #expect(fr.plural("plural.items", count: 1) == "1 élément")
    #expect(fr.plural("plural.items", count: 3) == "3 éléments")
    #expect(es.plural("plural.items", count: 1) == "1 elemento")
    #expect(es.plural("plural.items", count: 3) == "3 elementos")

    // Byte count formatting respects the chosen language locale.
    let enBytes = en.formatBytes(1_500_000)
    let frBytes = fr.formatBytes(1_500_000)
    let esBytes = es.formatBytes(1_500_000)
    #expect(enBytes.contains("1.5") && enBytes.contains("MB"))
    #expect(frBytes.contains("1,5") && frBytes.contains("Mo"))
    #expect(esBytes.contains("1,5") && esBytes.contains("MB"))

    // Timestamps preserve the configured display timezone abbreviation and format per locale.
    let rawTs = "2026-12-04 21:05:09 CET"
    let enTs = en.formatTimestamp(rawTs)
    let frTs = fr.formatTimestamp(rawTs)
    let esTs = es.formatTimestamp(rawTs)
    #expect(enTs.hasSuffix(" CET"))
    #expect(frTs.hasSuffix(" CET"))
    #expect(esTs.hasSuffix(" CET"))
    #expect(frTs.contains("04/12/2026"))
    // Unparseable timestamps are returned verbatim.
    #expect(fr.formatTimestamp("not-a-date") == "not-a-date")
}

/// #264: structured IPC messages, errors, sync phases, and attention items decode and render
/// in en, fr, and es while preserving fallback behavior for older agents.
@Test func localizedAgentMessagesAndErrorsDecodeAndRenderInAllLanguages() throws {
    let msgJSON = """
    {"version":1,"ok":true,"payload":{"kind":"message","text":"Saved 2 folder selection change(s).",
      "message":{"code":"selection_applied","args":{"changes":"2","purged":"3","held":"1"}}}}
    """
    let env = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(msgJSON.utf8))
    let payload = try #require(env.payload)
    #expect(payload.message?.code == "selection_applied")

    let en = GdroxL10n(languageCode: "en")
    let fr = GdroxL10n(languageCode: "fr")
    let es = GdroxL10n(languageCode: "es")

    let frRendered = fr.agentMessage(payload.message, fallback: payload.text ?? "")
    let esRendered = es.agentMessage(payload.message, fallback: payload.text ?? "")
    #expect(frRendered.contains("2 modifications") && frRendered.contains("3 éléments") && frRendered.contains("1 fichier"))
    #expect(esRendered.contains("2 cambios") && esRendered.contains("3 elementos") && esRendered.contains("1 archivo"))

    // Unknown code falls back to the English text.
    let unknown = LocalizedMessageDTO(code: "future_code", args: [:])
    #expect(fr.agentMessage(unknown, fallback: "English fallback") == "English fallback")

    // Localized error envelope decodes cleanly.
    let errJSON = """
    {"version":1,"ok":false,"error":"Nothing was saved: 1 folder(s)...",
      "error_message":{"code":"selection_blocked_dirty","args":{"count":"1","folders":"'Docs': a.txt"}}}
    """
    let errEnv = try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(errJSON.utf8))
    #expect(errEnv.error_message?.code == "selection_blocked_dirty")
    let errObj = GdroxIPCError.localizedAgentError(try #require(errEnv.error_message), fallback: errEnv.error ?? "")
    #expect(fr.agentErrorBody(errObj).contains("Rien n’a été enregistré"))
    #expect(es.agentErrorBody(errObj).contains("No se guardó nada"))

    // Attention items re-render live in any chosen language.
    let hold = SafetyHoldDTO(
        id: 7, status: "pending", direction: "local_to_remote", reason: "mass_delete",
        item_count: 12, total_bytes: 4096, created_at_pst: "2026-12-04 12:00:00 PST", sample_paths: ["a.txt"]
    )
    let stJSON = """
    {"version":1,"ok":true,"payload":{"kind":"status","profile_id":"p","sync_mode":"ReadWrite","paused":false,
      "queue":{"paused":false,"queued_downloads":0,"queued_download_bytes":0,"queued_uploads":0,
      "queued_upload_bytes":0,"queued_metadata_ops":0,"active_transfers":0,"bytes_per_sec_down":0,"bytes_per_sec_up":0},
      "open_conflicts":2,"held_count":0,"pending_safety_holds":1,"sync_phase":"Checking Google Drive changes…",
      "sync_phase_code":"checking_drive_changes"}}
    """
    let status = try #require(try JSONDecoder().decode(ResponseEnvelopeDTO.self, from: Data(stJSON.utf8)).payload?.asStatus())
    #expect(status.sync_phase_code == "checking_drive_changes")
    #expect(fr.syncPhase(code: status.sync_phase_code, fallback: status.sync_phase) == "Vérification des changements Google Drive…")
    #expect(es.syncPhase(code: status.sync_phase_code, fallback: status.sync_phase) == "Comprobando cambios en Google Drive…")

    let attention = status.attentionItems(holds: [hold])
    #expect(attention.count == 2)
    #expect(en.attentionMessage(for: attention[0]).contains("12 deletions on Google Drive"))
    #expect(fr.attentionMessage(for: attention[0]).contains("12 suppressions sur Google Drive"))
    #expect(es.attentionMessage(for: attention[0]).contains("12 eliminaciones en Google Drive"))
    #expect(fr.attentionMessage(for: attention[1]).contains("2 conflits"))
    #expect(es.attentionMessage(for: attention[1]).contains("2 conflictos"))
}

/// #363: persisted Journal details, Safety Gate hold reasons, and Holding item reasons decode
/// optional `LocalizedMessageDTO` payloads, render known codes in the active language, and fall
/// back to the English text when missing or unknown.
@Test func persistedMessagesDecodeRenderInActiveLanguageAndFallBackToEnglish() throws {
    let payloadJSON = """
    {
      "activity": {
        "id": 1,
        "timestamp_pst": "2026-12-15 10:00:00 PST",
        "action": "holding_restored",
        "rel_path": "Docs/notes.txt",
        "bytes": 100,
        "outcome": "ok",
        "detail": "Restored held item #7 to Docs/notes.txt",
        "detail_message": {"code": "holding_restored", "args": {"id": "7", "path": "Docs/notes.txt"}}
      },
      "legacy_activity": {
        "id": 2,
        "timestamp_pst": "2026-12-15 10:00:00 PST",
        "action": "download_new",
        "rel_path": "Docs/old.txt",
        "bytes": 50,
        "outcome": "ok",
        "detail": "English-only v3 detail"
      },
      "hold": {
        "id": 10,
        "status": "pending",
        "direction": "local_to_remote",
        "reason": "English hold reason",
        "reason_message": {"code": "safety_hold_approved", "args": {"id": "10"}},
        "item_count": 5,
        "total_bytes": 500,
        "created_at_pst": "2026-12-15 10:00:00 PST",
        "sample_paths": ["a.txt"]
      },
      "legacy_hold": {
        "id": 11,
        "status": "pending",
        "direction": "local_to_remote",
        "reason": "Legacy v3 hold reason",
        "item_count": 2,
        "total_bytes": 200,
        "created_at_pst": "2026-12-15 10:00:00 PST",
        "sample_paths": []
      },
      "held": {
        "id": 20,
        "original_path": "Taxes/tmp~",
        "reason": "English held reason",
        "reason_message": {"code": "holding_deleted", "args": {"id": "20", "path": "Taxes/tmp~"}},
        "size_bytes": 42,
        "held_at_pst": "2026-12-15 10:00:00 PST",
        "expires_at_pst": "2027-01-14 10:00:00 PST"
      },
      "legacy_held_code": {
        "id": 21,
        "original_path": "Docs/a.txt",
        "reason": "replaced_version",
        "size_bytes": 12,
        "held_at_pst": "2026-12-15 10:00:00 PST",
        "expires_at_pst": "2027-01-14 10:00:00 PST"
      },
      "legacy_held_text": {
        "id": 22,
        "original_path": "Docs/b.txt",
        "reason": "temp/backup file or symlink from unchecked folder 'Taxes'",
        "size_bytes": 12,
        "held_at_pst": "2026-12-15 10:00:00 PST",
        "expires_at_pst": "2027-01-14 10:00:00 PST"
      }
    }
    """
    struct Fixture: Decodable {
        let activity: ActivityItemDTO
        let legacy_activity: ActivityItemDTO
        let hold: SafetyHoldDTO
        let legacy_hold: SafetyHoldDTO
        let held: HeldItemDTO
        let legacy_held_code: HeldItemDTO
        let legacy_held_text: HeldItemDTO
    }

    let fixture = try JSONDecoder().decode(Fixture.self, from: Data(payloadJSON.utf8))
    let en = GdroxL10n(languageCode: "en")
    let fr = GdroxL10n(languageCode: "fr")
    let es = GdroxL10n(languageCode: "es")

    // Known message code renders in the active language.
    #expect(en.activityDetail(fixture.activity) == "Restored #7 to Docs/notes.txt")
    #expect(fr.activityDetail(fixture.activity) == "Élément #7 restauré vers Docs/notes.txt")
    #expect(es.activityDetail(fixture.activity) == "Elemento #7 restaurado en Docs/notes.txt")

    #expect(en.safetyHoldReason(fixture.hold) == "Approved safety hold #10")
    #expect(fr.safetyHoldReason(fixture.hold) == "Blocage de sécurité #10 approuvé")
    #expect(es.safetyHoldReason(fixture.hold) == "Retención de seguridad #10 aprobada")

    #expect(en.heldItemReason(fixture.held).contains("#20"))
    #expect(fr.heldItemReason(fixture.held).contains("supprimé"))
    #expect(es.heldItemReason(fixture.held).contains("eliminado"))

    // Missing message falls back to English text (or translates fixed HELD_ITEM_REASONS code).
    #expect(fixture.legacy_activity.detail_message == nil)
    #expect(fr.activityDetail(fixture.legacy_activity) == "English-only v3 detail")
    #expect(fixture.legacy_hold.reason_message == nil)
    #expect(fr.safetyHoldReason(fixture.legacy_hold) == "Legacy v3 hold reason")
    #expect(fixture.legacy_held_code.reason_message == nil)
    #expect(fr.heldItemReason(fixture.legacy_held_code) == fr.heldItemReason("replaced_version"))
    #expect(fr.heldItemReason(fixture.legacy_held_text) == "temp/backup file or symlink from unchecked folder 'Taxes'")

    // Unknown code falls back to the English text.
    let unknown = LocalizedMessageDTO(code: "future_persisted_code", args: ["k": "v"])
    #expect(fr.activityDetail(message: unknown, fallback: "English detail fallback") == "English detail fallback")
    #expect(es.safetyHoldReason(message: unknown, fallback: "English hold fallback") == "English hold fallback")
    #expect(fr.heldItemReason(message: unknown, fallback: "replaced_version") == fr.heldItemReason("replaced_version"))
    #expect(fr.heldItemReason(message: unknown, fallback: "English held fallback") == "English held fallback")
}

/// #364: all 11 Safety Gate hold reasons and 3 Journal detail codes render in en, fr, and es
/// with pluralization and locale-formatted counts/sizes, and fall back cleanly when incomplete.
@Test func safetyHoldReasonsAndJournalDetailsRenderInAllLanguages() {
    let en = GdroxL10n(languageCode: "en")
    let fr = GdroxL10n(languageCode: "fr")
    let es = GdroxL10n(languageCode: "es")

    let makeHold: (LocalizedMessageDTO?, String) -> SafetyHoldDTO = { msg, fallback in
        SafetyHoldDTO(
            id: 7,
            status: "pending",
            direction: "local_to_remote",
            reason: fallback,
            item_count: 5,
            total_bytes: 1024,
            created_at_pst: "2026-12-18 10:00:00 PST",
            sample_paths: ["a.txt"],
            reason_message: msg
        )
    }

    // 1. Ransomware burst (singular and plural)
    let burstOne = LocalizedMessageDTO(code: "safety_reason_ransomware_burst", args: ["count": "1"])
    let burstMany = LocalizedMessageDTO(code: "safety_reason_ransomware_burst", args: ["count": "25"])
    #expect(en.safetyHoldReason(makeHold(burstOne, "en")).contains("1 suspicious change"))
    #expect(en.safetyHoldReason(makeHold(burstMany, "en")).contains("25 suspicious changes"))
    #expect(fr.safetyHoldReason(makeHold(burstOne, "en")).contains("1 modification suspecte"))
    #expect(fr.safetyHoldReason(makeHold(burstMany, "en")).contains("25 modifications suspectes"))
    #expect(es.safetyHoldReason(makeHold(burstOne, "en")).contains("1 cambio sospechoso"))
    #expect(es.safetyHoldReason(makeHold(burstMany, "en")).contains("25 cambios sospechosos"))

    // 2. Upload into excluded Drive folder(s) (1 folder vs many, with and without same_name, locale bytes)
    let mergeOne = LocalizedMessageDTO(
        code: "safety_reason_upload_excluded_merge",
        args: ["items": "1", "bytes": "1500000", "folders": "Archive", "folder_count": "1"]
    )
    let mergeManyWithDup = LocalizedMessageDTO(
        code: "safety_reason_upload_excluded_merge",
        args: [
            "items": "6", "bytes": "1500000", "folders": "Archive, Backup",
            "folder_count": "2", "same_name": "2",
        ]
    )
    let enMergeOne = en.safetyHoldReason(makeHold(mergeOne, "en"))
    let frMergeOne = fr.safetyHoldReason(makeHold(mergeOne, "en"))
    let esMergeOne = es.safetyHoldReason(makeHold(mergeOne, "en"))
    #expect(enMergeOne.contains("1 item") && enMergeOne.contains(en.formatBytes(1_500_000)) && enMergeOne.contains("excluded Drive folder: Archive"))
    #expect(frMergeOne.contains("1 élément") && frMergeOne.contains(fr.formatBytes(1_500_000)) && frMergeOne.contains("dossier Drive exclu : Archive"))
    #expect(esMergeOne.contains("1 elemento") && esMergeOne.contains(es.formatBytes(1_500_000)) && esMergeOne.contains("carpeta excluida de Drive: Archive"))

    let enMergeMany = en.safetyHoldReason(makeHold(mergeManyWithDup, "en"))
    let frMergeMany = fr.safetyHoldReason(makeHold(mergeManyWithDup, "en"))
    let esMergeMany = es.safetyHoldReason(makeHold(mergeManyWithDup, "en"))
    #expect(enMergeMany.contains("excluded Drive folders: Archive, Backup") && enMergeMany.contains("2 files share a name"))
    #expect(frMergeMany.contains("dossiers Drive exclus : Archive, Backup") && frMergeMany.contains("2 fichiers portent le même nom"))
    #expect(esMergeMany.contains("carpetas excluidas de Drive: Archive, Backup") && esMergeMany.contains("2 archivos comparten nombre"))

    // 3. Preconditions not met
    let pre = LocalizedMessageDTO(
        code: "safety_reason_preconditions_not_met",
        args: ["root_verified": "false", "scan_complete": "true", "account_matches": "false", "rebuild": "true"]
    )
    #expect(en.safetyHoldReason(makeHold(pre, "en")).contains("sync folder verified: no, scan complete: yes"))
    #expect(fr.safetyHoldReason(makeHold(pre, "en")).contains("dossier vérifié : non, analyse terminée : oui"))
    #expect(es.safetyHoldReason(makeHold(pre, "en")).contains("carpeta verificada: no, escaneo completo: sí"))

    // 4. Top-level folder disappeared
    let topFolder = LocalizedMessageDTO(code: "safety_reason_top_level_folder", args: [:])
    #expect(en.safetyHoldReason(makeHold(topFolder, "en")) == "a top-level folder disappeared")
    #expect(fr.safetyHoldReason(makeHold(topFolder, "en")) == "un dossier racine a disparu")
    #expect(es.safetyHoldReason(makeHold(topFolder, "en")) == "desapareció una carpeta raíz")

    // 5. Shared Drive access lost
    let sharedDrive = LocalizedMessageDTO(
        code: "safety_reason_shared_drive_access_lost",
        args: ["drives": "'Team'", "items": "3"]
    )
    #expect(en.safetyHoldReason(makeHold(sharedDrive, "en")).contains("Shared Drive 'Team'; 3 local items wait"))
    #expect(fr.safetyHoldReason(makeHold(sharedDrive, "en")).contains("Drive partagé 'Team' ; 3 éléments locaux"))
    #expect(es.safetyHoldReason(makeHold(sharedDrive, "en")).contains("unidad compartida 'Team'; 3 elementos locales"))

    // 6. Google Workspace stubs deleted (singular and plural)
    let stubOne = LocalizedMessageDTO(code: "safety_reason_workspace_stubs", args: ["count": "1"])
    let stubMany = LocalizedMessageDTO(code: "safety_reason_workspace_stubs", args: ["count": "4"])
    #expect(en.safetyHoldReason(makeHold(stubOne, "en")).contains("1 Google Workspace stub"))
    #expect(en.safetyHoldReason(makeHold(stubMany, "en")).contains("4 Google Workspace stubs"))
    #expect(fr.safetyHoldReason(makeHold(stubOne, "en")).contains("1 lien Google Workspace"))
    #expect(fr.safetyHoldReason(makeHold(stubMany, "en")).contains("4 liens Google Workspace"))
    #expect(es.safetyHoldReason(makeHold(stubOne, "en")).contains("1 enlace de Google Workspace"))
    #expect(es.safetyHoldReason(makeHold(stubMany, "en")).contains("4 enlaces de Google Workspace"))

    // 7–11. Rolling 10-minute and 24-hour count/bytes/ratio limits
    let m10Count = LocalizedMessageDTO(code: "safety_reason_10m_count", args: ["count": "1200", "limit": "100"])
    #expect(en.safetyHoldReason(makeHold(m10Count, "en")) == "10-minute delete count (1,200) exceeds limit (100)")
    #expect(fr.safetyHoldReason(makeHold(m10Count, "en")).contains("supérieur à la limite (100)"))
    #expect(es.safetyHoldReason(makeHold(m10Count, "en")).contains("supera el límite (100)"))

    let m10Bytes = LocalizedMessageDTO(
        code: "safety_reason_10m_bytes",
        args: ["bytes": "6000000000", "limit_bytes": "5000000000"]
    )
    #expect(en.safetyHoldReason(makeHold(m10Bytes, "en")).contains(en.formatBytes(6_000_000_000)) && en.safetyHoldReason(makeHold(m10Bytes, "en")).contains(en.formatBytes(5_000_000_000)))
    #expect(fr.safetyHoldReason(makeHold(m10Bytes, "en")).contains(fr.formatBytes(6_000_000_000)) && fr.safetyHoldReason(makeHold(m10Bytes, "en")).contains(fr.formatBytes(5_000_000_000)))
    #expect(es.safetyHoldReason(makeHold(m10Bytes, "en")).contains(es.formatBytes(6_000_000_000)) && es.safetyHoldReason(makeHold(m10Bytes, "en")).contains(es.formatBytes(5_000_000_000)))

    let m10Ratio = LocalizedMessageDTO(code: "safety_reason_10m_ratio", args: ["count": "25", "total": "100", "percent": "10"])
    #expect(en.safetyHoldReason(makeHold(m10Ratio, "en")) == "10-minute delete ratio (25/100) exceeds 10%")
    #expect(fr.safetyHoldReason(makeHold(m10Ratio, "en")) == "taux de suppression sur 10 minutes (25/100) supérieur à 10 %")
    #expect(es.safetyHoldReason(makeHold(m10Ratio, "en")) == "porcentaje de eliminaciones en 10 minutos (25/100) supera el 10%")

    let m24Count = LocalizedMessageDTO(code: "safety_reason_24h_count", args: ["count": "600", "limit": "500"])
    #expect(en.safetyHoldReason(makeHold(m24Count, "en")) == "24-hour delete count (600) exceeds limit (500)")
    #expect(fr.safetyHoldReason(makeHold(m24Count, "en")).contains("24 heures (600)"))
    #expect(es.safetyHoldReason(makeHold(m24Count, "en")).contains("24 horas (600)"))

    let m24Ratio = LocalizedMessageDTO(code: "safety_reason_24h_ratio", args: ["count": "30", "total": "100", "percent": "25"])
    #expect(en.safetyHoldReason(makeHold(m24Ratio, "en")) == "24-hour delete ratio (30/100) exceeds 25%")
    #expect(fr.safetyHoldReason(makeHold(m24Ratio, "en")) == "taux de suppression sur 24 heures (30/100) supérieur à 25 %")
    #expect(es.safetyHoldReason(makeHold(m24Ratio, "en")) == "porcentaje de eliminaciones en 24 horas (30/100) supera el 25%")

    // Journal details (3): safety_hold, safety_hold_approved, safety_hold_restored
    let makeActivity: (LocalizedMessageDTO?, String) -> ActivityItemDTO = { msg, detail in
        ActivityItemDTO(
            id: 1,
            timestamp_pst: "2026-12-18 10:00:00 PST",
            action: "safety_hold",
            rel_path: nil,
            bytes: nil,
            outcome: "paused_for_review",
            detail: detail,
            detail_message: msg
        )
    }

    let jHold = LocalizedMessageDTO(
        code: "journal_safety_hold",
        args: ["id": "7", "reason_code": "safety_reason_top_level_folder"]
    )
    #expect(en.activityDetail(makeActivity(jHold, "en")) == "hold #7: a top-level folder disappeared")
    #expect(fr.activityDetail(makeActivity(jHold, "en")) == "blocage #7 : un dossier racine a disparu")
    #expect(es.activityDetail(makeActivity(jHold, "en")) == "retención #7: desapareció una carpeta raíz")

    let jApprovedOne = LocalizedMessageDTO(
        code: "journal_safety_hold_approved",
        args: ["id": "7", "count": "1"]
    )
    let jApprovedMany = LocalizedMessageDTO(
        code: "journal_safety_hold_approved",
        args: ["id": "7", "count": "12"]
    )
    #expect(en.activityDetail(makeActivity(jApprovedOne, "en")) == "hold #7 (1 item)")
    #expect(en.activityDetail(makeActivity(jApprovedMany, "en")) == "hold #7 (12 items)")
    #expect(fr.activityDetail(makeActivity(jApprovedOne, "en")) == "blocage #7 (1 élément)")
    #expect(fr.activityDetail(makeActivity(jApprovedMany, "en")) == "blocage #7 (12 éléments)")
    #expect(es.activityDetail(makeActivity(jApprovedOne, "en")) == "retención #7 (1 elemento)")
    #expect(es.activityDetail(makeActivity(jApprovedMany, "en")) == "retención #7 (12 elementos)")

    let jRestored = LocalizedMessageDTO(code: "journal_safety_hold_restored", args: ["id": "7"])
    #expect(en.activityDetail(makeActivity(jRestored, "en")) == "hold #7 rejected; files kept")
    #expect(fr.activityDetail(makeActivity(jRestored, "en")) == "blocage #7 rejeté ; fichiers conservés")
    #expect(es.activityDetail(makeActivity(jRestored, "en")) == "retención #7 rechazada; archivos conservados")

    // Missing or unknown reason_code in journal_safety_hold falls back to stored English detail.
    let jUnknownReason = LocalizedMessageDTO(
        code: "journal_safety_hold",
        args: ["id": "7", "reason_code": "future_reason"]
    )
    #expect(fr.activityDetail(makeActivity(jUnknownReason, "hold #7: future English reason")) == "hold #7: future English reason")

    // Legacy hold saved without reason_message keeps showing its English reason.
    let legacyHold = makeHold(nil, "a top-level folder disappeared")
    #expect(fr.safetyHoldReason(legacyHold) == "a top-level folder disappeared")
    #expect(es.safetyHoldReason(legacyHold) == "a top-level folder disappeared")
}

/// #365: details written by the executor render in the active language, keep names and raw error
/// text as given, use plural forms for counts, and fall back to the stored English for unknown codes.
@Test func executorJournalDetailsRenderInAllLanguages() {
    let en = GdroxL10n(languageCode: "en")
    let fr = GdroxL10n(languageCode: "fr")
    let es = GdroxL10n(languageCode: "es")
    let make: (String, [String: String], String) -> ActivityItemDTO = { code, args, detail in
        ActivityItemDTO(
            id: 1,
            timestamp_pst: "2026-12-18 10:00:00 PST",
            action: "rename_remote",
            rel_path: nil,
            bytes: nil,
            outcome: "ok",
            detail: detail,
            detail_message: LocalizedMessageDTO(code: code, args: args)
        )
    }

    // Fixed sentence.
    let trashed = make("journal_trashed_to_drive", [:], "moved to Google Drive Trash")
    #expect(en.activityDetail(trashed) == "moved to Google Drive Trash")
    #expect(fr.activityDetail(trashed) == "placé dans la corbeille de Google Drive")
    #expect(es.activityDetail(trashed) == "enviado a la papelera de Google Drive")

    // File names pass through untouched.
    let renamed = make("journal_renamed_remote", ["old": "Été.docx", "new": "Summer.docx"], "x")
    #expect(fr.activityDetail(renamed) == "Été.docx -> Summer.docx")

    // Raw system error text is passed as a value, not translated.
    let failed = make("journal_download_recovery_failed", ["error": "No space left on device"], "x")
    #expect(fr.activityDetail(failed) == "impossible d'installer le téléchargement récupéré : No space left on device")

    // Counts use plural forms.
    let one = make("journal_index_rebuilt", ["total": "1"], "x")
    let many = make("journal_index_rebuilt", ["total": "12"], "x")
    #expect(en.activityDetail(one) == "rebuilt remote index (1 item, zero inferred deletes)")
    #expect(fr.activityDetail(many) == "index distant reconstruit (12 éléments, aucune suppression déduite)")
    let mergeNone = make("journal_selective_merge", ["same_name": "0"], "x")
    let mergeOne = make("journal_selective_merge", ["same_name": "1"], "x")
    #expect(es.activityDetail(mergeNone) == "subiendo a la carpeta de Drive excluida; el resto de su contenido sigue en la nube")
    #expect((es.activityDetail(mergeOne) ?? "").hasSuffix("1 archivo comparte nombre con uno que ya existe allí (se conservan ambos)"))
    let lost = make("journal_shared_drive_access_revoked", ["drive": "Team", "items": "3"], "x")
    #expect(en.activityDetail(lost) == "account lost access to Shared Drive 'Team' (3 items marked for local quarantine)")

    // A hold_local reason code renders like a Holding reason.
    let held = make("journal_hold_local", ["reason": "remote_deleted_or_excluded"], "remote_deleted_or_excluded")
    #expect(fr.activityDetail(held) == fr.heldItemReason("remote_deleted_or_excluded"))

    // An unknown code keeps the stored English detail.
    let unknown = make("journal_from_the_future", [:], "stored English detail")
    #expect(fr.activityDetail(unknown) == "stored English detail")
}

/// #366: details of resolved conflicts, Holding and folder selection render in the active
/// language, and the two Holding reasons written when unchecking a folder do too.
@Test func conflictHoldingAndSelectionJournalDetailsRenderInAllLanguages() {
    let en = GdroxL10n(languageCode: "en")
    let fr = GdroxL10n(languageCode: "fr")
    let es = GdroxL10n(languageCode: "es")
    let make: (String, [String: String]) -> ActivityItemDTO = { code, args in
        ActivityItemDTO(
            id: 1,
            timestamp_pst: "2026-12-18 10:00:00 PST",
            action: "selective_exclude",
            rel_path: nil,
            bytes: nil,
            outcome: "ok",
            detail: "stored English detail",
            detail_message: LocalizedMessageDTO(code: code, args: args)
        )
    }

    // Fixed sentences differ per language.
    let keepBoth = make("journal_conflict_resolved_keep_both", [:])
    #expect(en.activityDetail(keepBoth) == "resolved: kept both versions")
    #expect(fr.activityDetail(keepBoth) == "résolu : les deux versions sont conservées")
    #expect(es.activityDetail(keepBoth) == "resuelto: se conservaron ambas versiones")

    // The Holding item number is passed as a value.
    let restored = make("journal_holding_restored", ["id": "7"])
    #expect(en.activityDetail(restored) == "from Holding #7")
    #expect(fr.activityDetail(restored) == "depuis la rétention n° 7")

    // Counts use plural forms; paths pass through untouched.
    let one = make("journal_selective_blocked_dirty", ["count": "1", "paths": "Docs/a.txt"])
    let many = make("journal_selective_blocked_dirty", ["count": "3", "paths": "Docs/a.txt, Docs/b.txt, Docs/c.txt"])
    #expect(en.activityDetail(one) == "blocked by 1 unsynced local item: Docs/a.txt")
    #expect(fr.activityDetail(many) == "bloqué par 3 éléments locaux non synchronisés : Docs/a.txt, Docs/b.txt, Docs/c.txt")
    let removed = make("journal_selective_removed_clean", ["count": "1"])
    #expect(en.activityDetail(removed) == "removed 1 clean local item")
    #expect(es.activityDetail(make("journal_selective_removed_clean", ["count": "4"])) == "eliminado: 4 elementos locales al día")

    // The two Holding reasons shown in the Holding tab use the same codes.
    let temp = LocalizedMessageDTO(code: "journal_held_unchecked_temp", args: ["folder": "Docs"])
    #expect(en.heldItemReason(message: temp, fallback: "x") == "temp/backup file or symlink from unchecked folder 'Docs'")
    #expect(fr.heldItemReason(message: temp, fallback: "x") == "fichier temporaire/de sauvegarde ou lien symbolique du dossier décoché « Docs »")
    let changed = LocalizedMessageDTO(code: "journal_held_unchecked_changed", args: ["paths": "a.txt"])
    #expect(es.heldItemReason(message: changed, fallback: "x") == "cambió mientras se desmarcaba; conservado en retención en lugar de eliminarse: a.txt")

    // Older entries (no code) keep their stored English.
    #expect(fr.heldItemReason(message: nil, fallback: "stored English reason") == "stored English reason")
}

/// #367: details written by the agent and the CLI (mode, settings, rename, export, pauses)
/// render in the active language, with the sync mode named as elsewhere in the app.
@Test func agentAndCliJournalDetailsRenderInAllLanguages() {
    let en = GdroxL10n(languageCode: "en")
    let fr = GdroxL10n(languageCode: "fr")
    let es = GdroxL10n(languageCode: "es")
    func item(_ code: String, _ args: [String: String] = [:]) -> ActivityItemDTO {
        ActivityItemDTO(
            id: 1,
            timestamp_pst: "2026-12-18 10:00:00 PST",
            action: "mode_changed",
            rel_path: nil,
            bytes: nil,
            outcome: "ok",
            detail: "sync_mode=ReadWrite",
            detail_message: LocalizedMessageDTO(code: code, args: args)
        )
    }

    let changed = item("journal_mode_changed", ["mode": "read_write"])
    #expect(en.activityDetail(changed) == "sync mode changed to Write Mode")
    #expect(fr.activityDetail(changed) == "mode de synchronisation changé en Mode écriture")
    #expect(es.activityDetail(item("journal_mode_approved", ["mode": "read_only"]))
        == "informe aprobado, el modo de sincronización ahora es Solo lectura")

    // Settings read as a sentence; a missing limit means "no limit".
    let settings = item("journal_settings_updated", [
        "pause_on_metered": "true", "timezone": "Europe/Paris", "debug_api_logging": "false",
    ])
    #expect(en.activityDetail(settings) == "settings saved. Pause on metered networks: yes. Download limit: no limit. Upload limit: no limit. Time zone: Europe/Paris. API debug logging: no")
    #expect(fr.activityDetail(settings)?.contains("aucune limite") == true)

    // A pause translates the sentence and passes the raw error through as a value.
    let pause = item("journal_pause_root_unavailable", ["error": "No such file"])
    #expect(en.activityDetail(pause) == "paused: the sync folder is unavailable (No such file)")
    #expect(fr.activityDetail(pause) == "en pause : le dossier de synchronisation est indisponible (No such file)")

    let rename = item("journal_rename_disambiguated", ["from": "a (1).txt", "to": "a.txt"])
    #expect(fr.activityDetail(rename) == "« a (1).txt » renommé en « a.txt » sur ce Mac ; Google Drive suivra")

    // Older entries keep their stored English detail.
    #expect(fr.activityDetail(item("journal_from_the_future")) == "sync_mode=ReadWrite")
}

// MARK: - One account only (#543)

private func meta(_ id: String, email: String? = "u@example.com") -> ProfileMetadataFile {
    ProfileMetadataFile(profile_id: id, account_email: email, sync_root: nil, sync_mode: "Unconfigured", paused: false)
}

@Test func withNoProfileAnAccountCanBeAddedAsDefault() {
    #expect(AccountRules.canAddAccount([]))
    #expect(!AccountRules.namesProfiles([]))
    #expect(AccountRules.signInProfileID(requested: nil, selected: "personal", profiles: []) == "default")
}

@Test func withOneAccountNothingAddsASecondOrNamesTheProfile() {
    let one = [meta("Work")]
    #expect(!AccountRules.canAddAccount(one))
    #expect(!AccountRules.namesProfiles(one))
    // Signing in again reuses the profile, spelled as it is on disk.
    #expect(AccountRules.signInProfileID(requested: "Work", selected: "Work", profiles: one) == "Work")
    #expect(AccountRules.signInProfileID(requested: nil, selected: "personal", profiles: one) == "Work")
    // A profile that never signed in is not an account yet: it can be, without making another.
    let unsigned = [meta("work", email: nil)]
    #expect(AccountRules.canAddAccount(unsigned))
    #expect(AccountRules.signInProfileID(requested: nil, selected: "personal", profiles: unsigned) == "work")
}

@Test func withTwoProfilesBothStayNamedAndNoneCanBeAdded() {
    let two = [meta("personal"), meta("work")]
    #expect(!AccountRules.canAddAccount(two))
    #expect(AccountRules.namesProfiles(two))
    #expect(AccountRules.signInProfileID(requested: nil, selected: "work", profiles: two) == "work")
    #expect(AccountRules.signInProfileID(requested: "personal", selected: "work", profiles: two) == "personal")
}

@Test func signInOutputDropsProfileLinesWithOneAccount() {
    let output = """
        Signed in successfully!
          Profile: default
          Account: u@example.com
          Tokens:  stored in macOS Keychain (service: com.gdrox.profile.default)
          Note:    Share any target Google Drive folders with 'sa@example.com'.
        """
    let shown = AccountRules.cliOutput(output, profiles: [meta("default")])
    #expect(!shown.lowercased().contains("profile"))
    #expect(shown.contains("Account: u@example.com"))
    #expect(shown.contains("sa@example.com"))
    #expect(AccountRules.cliOutput(output, profiles: [meta("a"), meta("b")]) == output)
}

@Test func messagesNameTheProfileOnlyWhenAsked() {
    let keys: [(String, Int)] = [
        ("notification.attention.title", 0), ("menubar.working_profile", 0),
        ("menubar.connecting_profile", 0), ("menubar.setup_unfinished_profile", 0),
        ("menubar.agent_not_running", 0), ("status.starting_agent_profile", 0),
        ("status.agent_not_running_profile", 0), ("about.label.agent", 0),
        ("settings.account.remove_confirm_title", 0), ("settings.bandwidth.no_log", 0),
        ("vm.error.change_folder_failed", 1), ("vm.error.dry_run_failed", 1),
        ("vm.banner.account_removed", 0), ("vm.onboarding.opening_browser", 0),
        ("vm.onboarding.signed_in", 0), ("vm.onboarding.sa_authenticating", 0),
        ("vm.onboarding.sa_signed_in", 0), ("vm.error.profile_locked", 0),
    ]
    for language in ["en", "fr", "es"] {
        let l10n = GdroxL10n(languageCode: language)
        for (key, extra) in keys {
            let rest = Array(repeating: "boom" as CVarArg, count: extra)
            let single = l10n.profileMessage(key, "zzz-id", named: false, rest)
            #expect(single != key + "_single", "\(language) \(key) has no single-account text")
            #expect(!single.contains("zzz-id") && !single.contains("%"), "\(language) \(key): \(single)")
            #expect(single.contains("boom") == (extra == 1), "\(language) \(key): \(single)")
            #expect(l10n.profileMessage(key, "zzz-id", named: true, rest).contains("zzz-id"))
        }
    }
}

@Test func failedSignInWithOneAccountNamesNoProfileAndKeepsTheReason() {
    let output = """
        Opening your default browser for Google sign-in (profile 'default')...
        Error: profile 'default' syncs a@x.com, but you signed in as b@y.com; sign in with a@x.com or add a new profile for this account
        """
    let shown = AccountRules.cliOutput(output, profiles: [meta("default")])
    #expect(!shown.lowercased().contains("profile"), "\(shown)")
    #expect(shown.contains("this account syncs a@x.com, but you signed in as b@y.com"))
    #expect(shown.contains("remove this account first"))
    #expect(AccountRules.cliOutput(output, profiles: [meta("a"), meta("b")]) == output)
}

@Test func cliOutputKeepsLinesThatOnlyHappenToSayProfile() {
    let output = """
        If the browser does not open (or to use a specific browser profile), open:
          Service: sync@my-profile-tools.iam.gserviceaccount.com
          Key:     stored in macOS Keychain (service: com.gdrox.profile.default)
          Note:    Share any target Google Drive folders or Shared Drives with 'sync@my-profile-tools.iam.gserviceaccount.com'.
        """
    let shown = AccountRules.cliOutput(output, profiles: [])
    #expect(!shown.contains("com.gdrox.profile"))
    #expect(shown.contains("specific browser profile"))
    #expect(shown.contains("Service: sync@my-profile-tools"))
    #expect(shown.contains("Note:    Share any target"))
}

/// #544: the flag `gdrox auth logout` writes keeps agents stopped, also after a restart, and
/// signing in clears it. Profiles saved before it have no flag.
@Test func aSignedOutProfileRunsNoAgent() throws {
    func load(_ signedOut: String) throws -> ProfileMetadataFile {
        let json = """
        {"profile_id": "default", "account_email": "u@example.com", "sync_root": "/tmp/Drive",
         \(signedOut) "sync_mode": "ReadWrite", "paused": false}
        """
        return try JSONDecoder().decode(ProfileMetadataFile.self, from: Data(json.utf8))
    }
    #expect(try load("").runsAgent)
    #expect(try load("\"signed_out\": false,").runsAgent)
    let out = try load("\"signed_out\": true,")
    #expect(out.isSignedOut)
    #expect(!out.runsAgent)
    // Still the account this Mac syncs: no other can be added meanwhile.
    #expect(!AccountRules.canAddAccount([out]))
}
