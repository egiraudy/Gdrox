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

struct DisambiguatedTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var itemToRename: DisambiguatedItemDTO?
    @State private var newNameInput: String = ""

    var body: some View {
        let l10n = vm.l10n
        Group {
            if vm.disambiguatedItems.isEmpty {
                ContentUnavailableView(
                    l10n.string("duplicates.empty.title"),
                    systemImage: "doc.on.doc",
                    description: Text(l10n.string("duplicates.empty.description"))
                )
            } else {
                List(vm.disambiguatedItems) { item in
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(item.local_name).bold()
                            Text(l10n.format("duplicates.row.meta", item.drive_name, item.rel_path))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        Button(l10n.string("duplicates.button.rename")) {
                            itemToRename = item
                            newNameInput = item.local_name
                        }
                        .disabled(vm.status?.sync_mode != "ReadWrite")
                    }
                }
            }
        }
        .sheet(item: $itemToRename) { item in
            VStack(alignment: .leading, spacing: 12) {
                Text(l10n.string("duplicates.sheet.title")).font(.headline)
                Text(l10n.format("duplicates.sheet.original_name", item.drive_name)).font(.caption).foregroundStyle(.secondary)
                Text(l10n.format("duplicates.sheet.current_path", item.rel_path)).font(.caption).foregroundStyle(.secondary)
                TextField(l10n.string("duplicates.sheet.placeholder"), text: $newNameInput)
                    .textFieldStyle(.roundedBorder)
                HStack {
                    Spacer()
                    Button(l10n.string("common.cancel")) { itemToRename = nil }
                    Button(l10n.string("duplicates.sheet.confirm")) {
                        let targetName = newNameInput.trimmingCharacters(in: .whitespacesAndNewlines)
                        let fid = item.file_id
                        itemToRename = nil
                        if !targetName.isEmpty {
                            vm.renameDisambiguated(fileID: fid, newName: targetName)
                        }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(newNameInput.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
            }
            .padding(16)
            .frame(width: 420)
            .opaquePanelBackground()
            .environment(\.locale, l10n.locale)
        }
    }
}
