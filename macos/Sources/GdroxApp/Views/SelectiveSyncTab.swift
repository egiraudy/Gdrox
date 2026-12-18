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

import GdroxIPC
import SwiftUI

private struct VisibleFolderRow: Identifiable {
    let node: FolderTreeNodeDTO
    let depth: Int
    var id: String { node.folder_id }
}

struct SelectiveSyncTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var searchText: String = ""
    @State private var expandedFolderIDs: Set<String> = []

    var body: some View {
        let l10n = vm.l10n
        VStack(alignment: .leading, spacing: 8) {
            if !vm.sharedDrives.isEmpty {
                GroupBox(l10n.string("folders.shared_drives.box_title")) {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(vm.sharedDrives) { drive in
                            HStack(spacing: 8) {
                                Image(systemName: "externaldrive.connected.to.line.below")
                                    .foregroundStyle(drive.enabled ? .blue : .secondary)
                                VStack(alignment: .leading, spacing: 1) {
                                    Text(drive.name).bold()
                                    let lastPolled = drive.last_polled_pst.map { l10n.formatTimestamp($0) } ?? l10n.string("common.never")
                                    Text(l10n.format("folders.shared_drives.meta", drive.drive_id, lastPolled))
                                        .font(.caption2)
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                                if drive.enabled {
                                    Button(l10n.string("folders.shared_drives.poll_now")) {
                                        vm.pollSharedDriveNow(driveID: drive.drive_id)
                                    }
                                    .controlSize(.small)
                                }
                                Toggle("", isOn: Binding(
                                    get: { drive.enabled },
                                    set: { vm.toggleSharedDrive(driveID: drive.drive_id, enabled: $0) }
                                ))
                                .labelsHidden()
                                .toggleStyle(.switch)
                            }
                        }
                    }
                    .padding(4)
                }
            }

            HStack {
                TextField(l10n.string("folders.filter.placeholder"), text: $searchText)
                    .textFieldStyle(.roundedBorder)
                Text(l10n.string("folders.filter.hint"))
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            if vm.folderTree.isEmpty {
                ContentUnavailableView(
                    l10n.string("folders.empty.title"),
                    systemImage: "folder",
                    description: Text(l10n.string("folders.empty.description"))
                )
            } else {
                // A search with no match keeps Save and Cancel visible for staged changes (#197).
                if visibleRows.isEmpty {
                    ContentUnavailableView.search(text: searchText)
                } else {
                let effectiveMap = vm.effectiveFolderSelections
                let statusMap = FolderTreeNodeDTO.computeSyncStatusMap(
                    vm.folderTree,
                    effectiveIncluded: effectiveMap
                )
                let unsavedIDs = vm.unsavedChangedFolderIDs
                List(visibleRows) { row in
                    let isSearching = !searchText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    let isExpanded = isSearching || expandedFolderIDs.contains(row.node.folder_id)
                    let syncStatus = statusMap[row.node.folder_id] ?? row.node.syncStatus()
                    let isUnsavedChanged = unsavedIDs.contains(row.node.folder_id)
                    let effectiveIncluded = effectiveMap[row.node.folder_id] ?? (row.node.rule == "include")
                    FolderTreeRow(
                        node: row.node,
                        depth: row.depth,
                        isExpanded: isExpanded,
                        syncStatus: syncStatus,
                        effectiveIncluded: effectiveIncluded,
                        isUnsavedChanged: isUnsavedChanged,
                        isSaving: vm.isSavingFolderSelections,
                        l10n: l10n,
                        onToggleExpand: { toggleExpanded(row.node.folder_id) },
                        onCheckboxTap: {
                            if case .partial = syncStatus {
                                if !row.node.children.isEmpty && !isExpanded {
                                    toggleExpanded(row.node.folder_id)
                                }
                            } else {
                                vm.toggleFolderCheckbox(folderID: row.node.folder_id)
                            }
                        }
                    )
                }
                .listStyle(.inset(alternatesRowBackgrounds: true))
                }

                HStack(spacing: 10) {
                    if vm.isSavingFolderSelections {
                        ProgressView().controlSize(.small)
                        Text(l10n.string("folders.saving_changes"))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    } else if let err = vm.folderSaveError {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(.red)
                        Text(err)
                            .font(.caption)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                    } else if vm.hasUnsavedFolderChanges {
                        let count = vm.unsavedChangedFolderIDs.count
                        Image(systemName: "pencil.circle.fill")
                            .foregroundStyle(.blue)
                        Text(l10n.plural("plural.folders_changed", count: count))
                        .font(.caption)
                        .fontWeight(.medium)
                    } else {
                        Text(l10n.string("folders.staged_hint"))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }

                    Spacer()

                    Button(l10n.string("folders.button.select_all")) { vm.setAllFolders(included: true) }
                        .disabled(vm.folderTree.isEmpty || vm.isSavingFolderSelections)
                    Button(l10n.string("folders.button.unselect_all")) { vm.setAllFolders(included: false) }
                        .disabled(vm.folderTree.isEmpty || vm.isSavingFolderSelections)

                    Button(l10n.string("common.cancel")) {
                        vm.cancelFolderSelectionChanges()
                    }
                    .disabled(!vm.hasUnsavedFolderChanges || vm.isSavingFolderSelections)

                    Button(l10n.string("common.save")) {
                        vm.saveFolderSelectionChanges()
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(!vm.hasUnsavedFolderChanges || vm.isSavingFolderSelections)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 8)
                .background(
                    vm.hasUnsavedFolderChanges
                        ? Color.blue.opacity(0.10)
                        : Color.secondary.opacity(0.06)
                )
                .clipShape(RoundedRectangle(cornerRadius: 8))
            }
        }
    }

    private func toggleExpanded(_ folderID: String) {
        if expandedFolderIDs.contains(folderID) {
            expandedFolderIDs.remove(folderID)
        } else {
            expandedFolderIDs.insert(folderID)
        }
    }

    private var visibleRows: [VisibleFolderRow] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let tree = query.isEmpty ? vm.folderTree : filterNodes(vm.folderTree, query: query)
        let forceExpand = !query.isEmpty
        var rows: [VisibleFolderRow] = []
        flatten(tree, depth: 0, forceExpand: forceExpand, into: &rows)
        return rows
    }

    private func flatten(
        _ nodes: [FolderTreeNodeDTO],
        depth: Int,
        forceExpand: Bool,
        into out: inout [VisibleFolderRow]
    ) {
        for node in nodes {
            out.append(VisibleFolderRow(node: node, depth: depth))
            if !node.children.isEmpty && (forceExpand || expandedFolderIDs.contains(node.folder_id)) {
                flatten(node.children, depth: depth + 1, forceExpand: forceExpand, into: &out)
            }
        }
    }

    private func filterNodes(_ nodes: [FolderTreeNodeDTO], query: String) -> [FolderTreeNodeDTO] {
        var out: [FolderTreeNodeDTO] = []
        for n in nodes {
            let matchingChildren = filterNodes(n.children, query: query)
            if n.name.lowercased().contains(query) || !matchingChildren.isEmpty {
                out.append(
                    FolderTreeNodeDTO(
                        folder_id: n.folder_id,
                        name: n.name,
                        total_files: n.total_files,
                        total_bytes: n.total_bytes,
                        rule: n.rule,
                        has_explicit_rule: n.has_explicit_rule,
                        pending_changes: n.pending_changes,
                        active_syncing: n.active_syncing,
                        children: matchingChildren
                    )
                )
            }
        }
        return out
    }
}

struct FolderTreeRow: View {
    let node: FolderTreeNodeDTO
    let depth: Int
    let isExpanded: Bool
    let syncStatus: FolderSyncStatus
    let effectiveIncluded: Bool
    let isUnsavedChanged: Bool
    let isSaving: Bool
    let l10n: GdroxL10n
    let onToggleExpand: () -> Void
    let onCheckboxTap: () -> Void

    private var isPartial: Bool {
        if case .partial = syncStatus { return true }
        return false
    }

    var body: some View {
        HStack(alignment: .center, spacing: 6) {
            if !node.children.isEmpty {
                Button(action: onToggleExpand) {
                    Image(systemName: isExpanded ? "chevron.down" : "chevron.right")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(.secondary)
                        .frame(width: 18, height: 22, alignment: .center)
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            } else {
                Color.clear.frame(width: 18, height: 22)
            }

            Button(action: onCheckboxTap) {
                Image(systemName: checkboxIcon)
                    .font(.system(size: 15, weight: .medium))
                    .foregroundStyle(checkboxColor)
                    .frame(width: 20, height: 22, alignment: .center)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(isSaving)
            .help(checkboxHelpText)

            Image(systemName: folderIcon)
                .foregroundStyle(.secondary)

            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(l10n.folderDisplayName(folderID: node.folder_id, name: node.name))
                        .fontWeight(syncStatus.hasSyncedContent ? .semibold : .regular)
                    Text(statusBadgeText)
                        .font(.caption2)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 1)
                        .background(indicatorColor.opacity(0.15))
                        .foregroundStyle(indicatorColor)
                        .clipShape(Capsule())
                    if isUnsavedChanged {
                        Text(l10n.string("folders.badge.unsaved"))
                            .font(.caption2)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 1)
                            .background(Color.purple.opacity(0.16))
                            .foregroundStyle(.purple)
                            .clipShape(Capsule())
                    }
                }
                Text(l10n.format(
                    "folders.files_and_size",
                    l10n.plural("plural.files", count: node.total_files),
                    l10n.formatBytes(node.total_bytes)
                ))
                    .font(.caption2)
                    .foregroundStyle(.secondary)
            }

            Spacer()

            if node.active_syncing {
                HStack(spacing: 5) {
                    ProgressView()
                        .controlSize(.mini)
                    Text(
                        node.pending_changes > 1
                            ? l10n.format("folders.syncing_count", Int64(clamping: node.pending_changes))
                            : l10n.string("folders.syncing_ellipsis")
                    )
                    .font(.caption2)
                    .fontWeight(.medium)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(Color.teal.opacity(0.16))
                .foregroundStyle(.teal)
                .clipShape(Capsule())
                .help(l10n.string("folders.help.active_syncing"))
            } else if node.pending_changes > 0 {
                HStack(spacing: 4) {
                    Image(systemName: "clock.arrow.circlepath")
                        .font(.system(size: 10, weight: .semibold))
                    Text(l10n.plural("plural.pending_changes", count: node.pending_changes))
                    .font(.caption2)
                    .fontWeight(.medium)
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 3)
                .background(Color.orange.opacity(0.16))
                .foregroundStyle(.orange)
                .clipShape(Capsule())
                .help(l10n.plural("plural.pending_changes_help", count: node.pending_changes))
            }
        }
        .padding(.leading, CGFloat(depth) * 20)
        .padding(.vertical, 2)
    }

    private var checkboxIcon: String {
        switch syncStatus {
        case .synced:
            return "checkmark.square.fill"
        case .partial:
            return "minus.square.fill"
        case .notSynced:
            return "square"
        }
    }

    private var checkboxColor: Color {
        if node.active_syncing {
            return .teal
        }
        if node.pending_changes > 0 {
            return .orange
        }
        switch syncStatus {
        case .synced: return .green
        case .partial: return .blue
        case .notSynced: return .secondary
        }
    }

    private var folderIcon: String {
        // The agent's row for files directly in My Drive (ROOT_FILES_RULE_ID in gdrox-core).
        if node.folder_id == "gdrox:root-files" {
            return syncStatus.hasSyncedContent ? "doc.on.doc.fill" : "doc.on.doc"
        }
        switch syncStatus {
        case .synced, .partial: return "folder.fill"
        case .notSynced: return "folder"
        }
    }

    private var indicatorColor: Color {
        switch syncStatus {
        case .synced: return .green
        case .partial: return .blue
        case .notSynced: return .secondary
        }
    }

    private var statusBadgeText: String {
        switch syncStatus {
        case .synced:
            return l10n.string("folders.badge.synced")
        case let .partial(count):
            if effectiveIncluded {
                return l10n.string("folders.badge.partial")
            }
            return l10n.plural("plural.synced_subfolders", count: count)
        case .notSynced:
            return l10n.string((!isUnsavedChanged && node.rule == "detached") ? "folders.badge.detached" : "folders.badge.excluded")
        }
    }

    private var checkboxHelpText: String {
        switch syncStatus {
        case .synced:
            return l10n.string("folders.help.checkbox_synced")
        case let .partial(count):
            if effectiveIncluded {
                return l10n.string("folders.help.checkbox_partial_included")
            }
            return l10n.plural("plural.partial_subfolders_help", count: count)
        case .notSynced:
            return l10n.string("folders.help.checkbox_not_synced")
        }
    }
}
