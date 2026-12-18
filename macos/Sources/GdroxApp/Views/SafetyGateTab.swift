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

struct SafetyGateTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var expandedHoldIDs: Set<Int64> = []

    var body: some View {
        let l10n = vm.l10n
        if vm.safetyHolds.isEmpty {
            ContentUnavailableView(
                l10n.string("safety.empty.title"),
                systemImage: "checkmark.shield",
                description: Text(l10n.string("safety.empty.description"))
            )
        } else {
            List(vm.safetyHolds) { hold in
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text(l10n.format(
                            "safety.row.header",
                            hold.id,
                            l10n.safetyHoldStatus(hold.status),
                            l10n.plural("plural.items", count: hold.item_count),
                            l10n.formatBytes(hold.total_bytes)
                        ))
                            .bold()
                        Text(l10n.safetyHoldDirection(hold.direction))
                            .font(.caption2)
                            .padding(.horizontal, 6)
                            .padding(.vertical, 2)
                            .background(directionColor(hold.direction).opacity(0.15))
                            .foregroundStyle(directionColor(hold.direction))
                            .clipShape(Capsule())
                        Spacer()
                        if hold.status == "pending" {
                            Button(l10n.string(hold.direction.hasPrefix("upload_") ? "safety.button.keep_paused" : "safety.button.restore_keep")) {
                                vm.resolveSafetyHold(id: hold.id, approve: false)
                            }
                            .help(l10n.safetyHoldRestoreHelp(hold.direction))
                        }
                        // An upload guard kept paused can still be allowed later (#125).
                        if hold.status == "pending" || (hold.status == "restored" && hold.direction.hasPrefix("upload_")) {
                            Button(l10n.safetyHoldApproveLabel(hold.direction)) {
                                vm.resolveSafetyHold(id: hold.id, approve: true)
                            }
                            .buttonStyle(.borderedProminent)
                        }
                    }
                    Text(l10n.format("safety.row.reason", l10n.safetyHoldReason(hold), l10n.formatTimestamp(hold.created_at_pst)))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    let isExpanded = expandedHoldIDs.contains(hold.id)
                    if isExpanded, let all = vm.fullHoldPaths[hold.id] {
                        // Can be thousands of paths: lazy and scrollable (#196).
                        ScrollView {
                            LazyVStack(alignment: .leading, spacing: 1) {
                                ForEach(Array(all.enumerated()), id: \.offset) { _, path in
                                    Text("• \(path)").font(.caption2).foregroundStyle(.secondary)
                                        .textSelection(.enabled)
                                }
                            }
                        }
                        .frame(maxHeight: 240)
                    } else {
                        ForEach(Array(hold.sample_paths.prefix(5)), id: \.self) { path in
                            Text("• \(path)").font(.caption2).foregroundStyle(.secondary)
                        }
                    }
                    if hold.item_count > 5 || hold.sample_paths.count > 5 {
                        Button(
                            isExpanded
                                ? l10n.string("safety.button.hide_full_list")
                                : l10n.format("safety.button.review_full_list", l10n.plural("plural.items", count: hold.item_count))
                        ) {
                            if isExpanded {
                                expandedHoldIDs.remove(hold.id)
                            } else {
                                expandedHoldIDs.insert(hold.id)
                                vm.loadFullHoldPaths(id: hold.id)
                            }
                        }
                        .buttonStyle(.link)
                        .font(.caption2)
                    }
                }
                .padding(.vertical, 4)
            }
        }
    }

    private func directionColor(_ dir: String) -> Color {
        switch dir {
        case "local_to_remote": return .red
        case "upload_ransomware_guard": return .purple
        case "upload_merge_guard": return .blue
        default: return .orange
        }
    }
}
