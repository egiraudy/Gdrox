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

import AppKit
import FinderSync
import Foundation
import GdroxIPC

/// Sandboxed macOS Finder Sync extension (`FIFinderSync`).
///
/// Communicates exclusively with per-profile `gdrox-agent` processes over the single
/// short-path App Group Unix socket, never blocking Finder's main thread.
public final class GdroxFinderSyncController: FIFinderSync {
    private let ipcQueue = DispatchQueue(label: "com.gdrox.findersync.ipc", qos: .utility)
    private var rootToProfile: [URL: String] = [:]

    public override init() {
        super.init()
        configureBadges()
        refreshMonitoredRoots()
    }

    private func configureBadges() {
        let l10n = GdroxL10n.current
        let ctrl = FIFinderSyncController.default()
        let synced = l10n.string("finder.badge.synced")
        if let syncedImg = NSImage(systemSymbolName: "checkmark.circle.fill", accessibilityDescription: synced) {
            ctrl.setBadgeImage(syncedImg, label: synced, forBadgeIdentifier: BadgeState.synced.rawValue)
        }
        let syncing = l10n.string("finder.badge.syncing")
        if let syncingImg = NSImage(systemSymbolName: "arrow.triangle.2.circlepath.circle", accessibilityDescription: syncing) {
            ctrl.setBadgeImage(syncingImg, label: syncing, forBadgeIdentifier: BadgeState.syncing.rawValue)
        }
        if let detachedImg = NSImage(systemSymbolName: "link.badge.plus", accessibilityDescription: l10n.string("finder.badge.detached_a11y")) {
            ctrl.setBadgeImage(detachedImg, label: l10n.string("finder.badge.detached"), forBadgeIdentifier: BadgeState.detached.rawValue)
        }
        let conflict = l10n.string("finder.badge.conflict")
        if let conflictImg = NSImage(systemSymbolName: "exclamationmark.triangle.fill", accessibilityDescription: conflict) {
            ctrl.setBadgeImage(conflictImg, label: conflict, forBadgeIdentifier: BadgeState.conflict.rawValue)
        }
        let paused = l10n.string("finder.badge.paused")
        if let pausedImg = NSImage(systemSymbolName: "pause.circle.fill", accessibilityDescription: paused) {
            ctrl.setBadgeImage(pausedImg, label: paused, forBadgeIdentifier: BadgeState.paused.rawValue)
        }
    }

    public func refreshMonitoredRoots() {
        let profiles = GdroxIPCClient.discoverProfiles()
        var urls: Set<URL> = []
        var mapping: [URL: String] = [:]
        for p in profiles {
            if let root = p.sync_root {
                let url = URL(fileURLWithPath: root).standardizedFileURL
                urls.insert(url)
                mapping[url] = p.profile_id
            }
        }
        self.rootToProfile = mapping
        FIFinderSyncController.default().directoryURLs = urls
    }

    private func resolveProfileAndRelPath(for url: URL) -> (String, String)? {
        let std = url.standardizedFileURL.path
        for (rootURL, profileID) in rootToProfile {
            let rootPath = rootURL.path
            if std.hasPrefix(rootPath + "/") {
                let rel = String(std.dropFirst(rootPath.count + 1))
                return (profileID, rel)
            }
        }
        return nil
    }

    public override func requestBadgeIdentifier(for url: URL) {
        guard let (profileID, relPath) = resolveProfileAndRelPath(for: url) else {
            return
        }
        ipcQueue.async {
            let client = GdroxIPCClient(profileID: profileID)
            let state = (try? client.badgeStatus(relPath: relPath)) ?? .unknown
            let badgeID = state == .unknown ? "" : state.rawValue
            DispatchQueue.main.async {
                FIFinderSyncController.default().setBadgeIdentifier(badgeID, for: url)
            }
        }
    }

    public override func menu(for menuKind: FIMenuKind) -> NSMenu? {
        guard menuKind == .contextualMenuForItems || menuKind == .contextualMenuForContainer else {
            return nil
        }
        let l10n = GdroxL10n.current
        let menu = NSMenu(title: l10n.string("common.app_name"))
        menu.addItem(
            withTitle: l10n.string("finder.menu.open_in_drive"),
            action: #selector(openInDrive(_:)),
            keyEquivalent: ""
        )
        menu.addItem(
            withTitle: l10n.string("finder.menu.copy_link"),
            action: #selector(copyDriveLink(_:)),
            keyEquivalent: ""
        )

        let saveOfflineTitle = l10n.string("finder.menu.save_offline")
        let exportItem = NSMenuItem(title: saveOfflineTitle, action: nil, keyEquivalent: "")
        let sub = NSMenu(title: saveOfflineTitle)
        for (title, format) in [("PDF (.pdf)", "pdf"), ("Word (.docx)", "docx"), ("Excel (.xlsx)", "xlsx"), ("PowerPoint (.pptx)", "pptx")] {
            let item = NSMenuItem(title: title, action: #selector(saveOfflineCopy(_:)), keyEquivalent: "")
            item.representedObject = format
            sub.addItem(item)
        }
        exportItem.submenu = sub
        menu.addItem(exportItem)
        return menu
    }

    @objc private func openInDrive(_ sender: AnyObject?) {
        guard let target = FIFinderSyncController.default().selectedItemURLs()?.first,
              let (profileID, relPath) = resolveProfileAndRelPath(for: target)
        else { return }

        ipcQueue.async {
            let client = GdroxIPCClient(profileID: profileID)
            guard let url = try? client.driveLink(relPath: relPath) else { return }
            DispatchQueue.main.async {
                NSWorkspace.shared.open(url)
            }
        }
    }

    @objc private func copyDriveLink(_ sender: AnyObject?) {
        guard let target = FIFinderSyncController.default().selectedItemURLs()?.first,
              let (profileID, relPath) = resolveProfileAndRelPath(for: target)
        else { return }

        ipcQueue.async {
            let client = GdroxIPCClient(profileID: profileID)
            guard let url = try? client.driveLink(relPath: relPath) else { return }
            DispatchQueue.main.async {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(url.absoluteString, forType: .string)
            }
        }
    }

    @MainActor
    @objc private func saveOfflineCopy(_ sender: NSMenuItem) {
        guard let format = sender.representedObject as? String,
              let target = FIFinderSyncController.default().selectedItemURLs()?.first,
              let (profileID, relPath) = resolveProfileAndRelPath(for: target)
        else { return }

        let queue = self.ipcQueue
        let panel = NSSavePanel()
        let baseName = target.deletingPathExtension().lastPathComponent
        panel.nameFieldStringValue = "\(baseName).\(format)"
        panel.directoryURL = FileManager.default.urls(for: .desktopDirectory, in: .userDomainMask).first
        panel.begin { response in
            guard response == .OK, let destURL = panel.url else { return }
            let destPath = destURL.path
            queue.async {
                let client = GdroxIPCClient(profileID: profileID)
                do {
                    _ = try client.exportOfflineCopy(
                        relPath: relPath,
                        format: format,
                        destPath: destPath
                    )
                } catch {
                    let l10n = GdroxL10n.current
                    let errMsg = l10n.errorDescription(error)
                    let alertTitle = l10n.string("finder.alert.export_failed")
                    DispatchQueue.main.async {
                        let alert = NSAlert()
                        alert.alertStyle = .warning
                        alert.messageText = alertTitle
                        alert.informativeText = errMsg
                        alert.runModal()
                    }
                }
            }
        }
    }
}
