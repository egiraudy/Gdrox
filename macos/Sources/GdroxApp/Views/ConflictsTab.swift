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
import GdroxIPC
import SwiftUI

struct ConflictsTab: View {
    @ObservedObject var vm: GdroxViewModel

    var body: some View {
        let l10n = vm.l10n
        if vm.conflicts.isEmpty {
            ContentUnavailableView(
                l10n.string("conflicts.empty.title"),
                systemImage: "checkmark.circle",
                description: Text(l10n.string("conflicts.empty.description"))
            )
        } else {
            List(vm.conflicts) { conflict in
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text(l10n.format(
                            "conflicts.row.header",
                            conflict.id,
                            l10n.conflictStatus(conflict.status),
                            l10n.conflictKind(conflict.kind)
                        ))
                            .bold()
                        Spacer()
                        if conflict.status == "open" {
                            if conflict.kind == "edit_vs_delete" {
                                Button(l10n.string("conflicts.button.keep_edited")) { vm.resolveConflict(id: conflict.id, resolution: "keep_both") }
                                    .controlSize(.small)
                                Button(l10n.string("conflicts.button.delete_again"), role: .destructive) {
                                    vm.resolveConflict(id: conflict.id, resolution: "delete_again")
                                }
                                .controlSize(.small)
                                .help(l10n.string("conflicts.help.delete_again"))
                            } else {
                                Button(l10n.string("conflicts.button.open_both")) { openBoth(conflict) }
                                    .controlSize(.small)
                                Button(l10n.string("conflicts.button.keep_both")) { vm.resolveConflict(id: conflict.id, resolution: "keep_both") }
                                    .controlSize(.small)
                                Button(l10n.string("conflicts.button.keep_remote")) { vm.resolveConflict(id: conflict.id, resolution: "keep_remote") }
                                    .controlSize(.small)
                                Button(l10n.string("conflicts.button.keep_local")) { vm.resolveConflict(id: conflict.id, resolution: "keep_local") }
                                    .controlSize(.small)
                                    .buttonStyle(.borderedProminent)
                            }
                        }
                    }
                    Text(l10n.format("conflicts.detected", l10n.formatTimestamp(conflict.detected_at_pst)))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    if let orig = conflict.original_path {
                        Text(l10n.format("conflicts.remote_original", orig)).font(.caption2).foregroundStyle(.secondary)
                    }
                    if let copy = conflict.conflicted_copy_path {
                        Text(l10n.format("conflicts.local_copy", copy)).font(.caption2).foregroundStyle(.secondary)
                    }
                }
                .padding(.vertical, 4)
            }
        }
    }

    private func openBoth(_ conflict: ConflictDTO) {
        guard let root = vm.status?.sync_root else { return }
        let rootURL = URL(fileURLWithPath: root)
        if let orig = conflict.original_path {
            NSWorkspace.shared.open(rootURL.appendingPathComponent(orig))
        }
        if let copy = conflict.conflicted_copy_path {
            NSWorkspace.shared.open(rootURL.appendingPathComponent(copy))
        }
    }
}
