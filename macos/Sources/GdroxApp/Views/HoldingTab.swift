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

struct HoldingTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var itemPendingDelete: HeldItemDTO?
    @State private var confirmEmpty = false

    var body: some View {
        let l10n = vm.l10n
        Group {
            if vm.heldItems.isEmpty {
                ContentUnavailableView(
                    l10n.string("holding.empty.title"),
                    systemImage: "archivebox",
                    description: Text(l10n.string("holding.empty.description"))
                )
            } else {
                VStack(spacing: 0) {
                HStack {
                    Label(l10n.format("holding.header.usage", l10n.formatBytes(heldTotalBytes)), systemImage: "internaldrive")
                        .font(.headline)
                    Text(l10n.plural("plural.items", count: vm.heldItems.count))
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button(l10n.string("holding.button.empty"), role: .destructive) { confirmEmpty = true }
                }
                .padding(8)
                List(vm.heldItems) { item in
                    HStack {
                        VStack(alignment: .leading) {
                            Text(item.original_path).bold()
                            Text(l10n.format(
                                "holding.row.meta",
                                l10n.formatBytes(item.size_bytes),
                                l10n.formatTimestamp(item.held_at_pst),
                                l10n.formatTimestamp(item.expires_at_pst),
                                l10n.heldItemReason(item.reason)
                            ))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        HStack(spacing: 8) {
                            Button(l10n.string("holding.button.restore")) { vm.restoreHeldItem(id: item.id) }
                            Button(l10n.string("holding.button.delete"), role: .destructive) {
                                itemPendingDelete = item
                            }
                        }
                    }
                }
                }
            }
        }
        .alert(l10n.string("holding.alert.empty.title"), isPresented: $confirmEmpty) {
            Button(l10n.string("common.cancel"), role: .cancel) {}
            Button(l10n.string("holding.alert.empty.confirm"), role: .destructive) { vm.emptyHolding() }
        } message: {
            Text(l10n.format(
                "holding.alert.empty.message",
                l10n.plural("plural.items", count: vm.heldItems.count),
                l10n.formatBytes(heldTotalBytes)
            ))
        }
        .alert(
            l10n.string("holding.alert.delete.title"),
            isPresented: Binding(
                get: { itemPendingDelete != nil },
                set: { if !$0 { itemPendingDelete = nil } }
            ),
            presenting: itemPendingDelete
        ) { item in
            Button(l10n.string("common.cancel"), role: .cancel) { itemPendingDelete = nil }
            Button(l10n.string("holding.alert.delete.confirm"), role: .destructive) {
                let id = item.id
                itemPendingDelete = nil
                vm.deleteHeldItem(id: id)
            }
        } message: { item in
            Text(l10n.format(
                "holding.alert.delete.message",
                item.original_path,
                l10n.formatBytes(item.size_bytes)
            ))
        }
    }

    private var heldTotalBytes: UInt64 { vm.heldItems.reduce(0) { $0 + $1.size_bytes } }
}
