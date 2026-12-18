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

struct JournalTab: View {
    @ObservedObject var vm: GdroxViewModel

    private var commonActions: [(String, String)] {
        let l10n = vm.l10n
        return [
            (l10n.string("journal.filter.all_actions"), ""),
            (l10n.activityAction("download_new"), "download_new"),
            (l10n.activityAction("download_replace"), "download_replace"),
            (l10n.activityAction("restore_deleted"), "restore_deleted"),
            (l10n.activityAction("upload_new"), "upload_new"),
            (l10n.activityAction("upload_update"), "upload_update"),
            (l10n.activityAction("trash_remote"), "trash_remote"),
            (l10n.activityAction("hold_local"), "hold_local"),
            (l10n.activityAction("conflict_edit_edit"), "conflict_edit_edit"),
            (l10n.activityAction("safety_hold_approved"), "safety_hold_approved"),
            (l10n.activityAction("export_offline_copy"), "export_offline_copy"),
        ]
    }

    var body: some View {
        let l10n = vm.l10n
        VStack(spacing: 8) {
            HStack(spacing: 8) {
                Picker(l10n.string("journal.picker.window"), selection: $vm.journalDays) {
                    Text(l10n.string("journal.window.24h")).tag(1)
                    Text(l10n.plural("plural.days", count: 7)).tag(7)
                    Text(l10n.plural("plural.days", count: 30)).tag(30)
                    Text(l10n.plural("plural.days", count: 45)).tag(45)
                }
                .frame(width: 150)
                .onChange(of: vm.journalDays) { _, _ in vm.applyJournalFilters() }

                Picker(l10n.string("journal.picker.action"), selection: $vm.journalActionFilter) {
                    ForEach(commonActions, id: \.1) { label, val in
                        Text(label).tag(val)
                    }
                }
                .frame(width: 210)
                .onChange(of: vm.journalActionFilter) { _, _ in vm.applyJournalFilters() }

                TextField(l10n.string("journal.filter.placeholder"), text: $vm.journalPathFilter)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { vm.applyJournalFilters() }

                Button(l10n.string("journal.button.filter")) { vm.applyJournalFilters() }
                if !vm.journalActionFilter.isEmpty || !vm.journalPathFilter.isEmpty || vm.journalDays != 45 {
                    Button(l10n.string("journal.button.reset")) {
                        vm.journalDays = 45
                        vm.journalActionFilter = ""
                        vm.journalPathFilter = ""
                        vm.applyJournalFilters()
                    }
                }
            }

            List(vm.activityLog) { entry in
                HStack {
                    Text(l10n.formatTimestamp(entry.timestamp_pst))
                        .font(.system(.caption, design: .monospaced))
                        .frame(width: 190, alignment: .leading)
                    Text(l10n.activityAction(entry.action))
                        .bold()
                        .frame(width: 165, alignment: .leading)
                    Text(l10n.activityOutcome(entry.outcome))
                        .font(.caption)
                        .frame(width: 75, alignment: .leading)
                    let renderedDetail = l10n.activityDetail(entry)
                    VStack(alignment: .leading, spacing: 1) {
                        Text(entry.rel_path ?? renderedDetail ?? "-").lineLimit(1)
                        if entry.rel_path != nil, let detail = renderedDetail, !detail.isEmpty {
                            Text(detail).font(.caption).foregroundStyle(.secondary).lineLimit(2)
                        }
                    }
                    .help(renderedDetail ?? "")
                    Spacer()
                    if let b = entry.bytes {
                        Text(l10n.formatBytes(b)).font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
        }
    }
}
