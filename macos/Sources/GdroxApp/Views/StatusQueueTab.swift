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

struct StatusQueueTab: View {
    @ObservedObject var vm: GdroxViewModel

    var body: some View {
        let l10n = vm.l10n
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                if let st = vm.status {
                    GroupBox(l10n.string("status.box.profile_queue")) {
                        Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 6) {
                            GridRow { Text(l10n.string("status.label.account")).bold(); Text(st.account_email ?? "-") }
                            GridRow { Text(l10n.string("status.label.sync_root")).bold(); Text(st.sync_root ?? "-") }
                            GridRow { Text(l10n.string("status.label.sync_mode")).bold(); Text(l10n.syncMode(st.sync_mode)) }
                            GridRow {
                                Text(l10n.string("status.label.state")).bold()
                                HStack(spacing: 6) {
                                    Text(l10n.idleReason(for: st) ?? vm.liveActivityPhase ?? l10n.string("menubar.up_to_date"))
                                    if !st.paused && vm.liveActivityPhase != nil {
                                        ProgressView().controlSize(.small)
                                    }
                                }
                            }
                            GridRow {
                                Text(l10n.string("status.label.last_sync")).bold()
                                Text(
                                    st.last_sync_pst.map { l10n.formatTimestamp($0) }
                                        ?? (l10n.idleReason(for: st) != nil
                                            ? l10n.string("status.last_sync.not_yet_run")
                                            : l10n.string("sync_phase.refreshing_initial_status"))
                                )
                            }
                            GridRow { Text(l10n.string("status.label.active_transfers")).bold(); Text("\(st.queue.active_transfers)") }
                            GridRow {
                                Text(l10n.string("status.label.queued_downloads")).bold()
                                Text(l10n.format(
                                    "status.queued_items_format",
                                    l10n.plural("plural.items", count: st.queue.queued_downloads),
                                    l10n.formatBytes(st.queue.queued_download_bytes)
                                ))
                            }
                            GridRow {
                                Text(l10n.string("status.label.queued_uploads")).bold()
                                Text(l10n.format(
                                    "status.queued_items_format",
                                    l10n.plural("plural.items", count: st.queue.queued_uploads),
                                    l10n.formatBytes(st.queue.queued_upload_bytes)
                                ))
                            }
                            GridRow { Text(l10n.string("status.label.open_conflicts")).bold(); Text("\(st.open_conflicts)") }
                            GridRow { Text(l10n.string("status.label.held_items")).bold(); Text("\(st.held_count)") }
                            GridRow { Text(l10n.string("status.label.pending_safety_holds")).bold(); Text("\(st.pending_safety_holds)") }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(6)
                    }

                    if st.isSetupUnfinished {
                        HStack {
                            Text(l10n.string("status.choose_folder_prompt"))
                                .foregroundStyle(.secondary)
                            Button(l10n.string("menubar.button.finish_setup")) { vm.finishSetup() }
                                .buttonStyle(.borderedProminent)
                        }
                    } else {
                        HStack {
                            Button(l10n.string(st.paused ? "status.button.resume_sync" : "status.button.pause_sync")) { vm.togglePause() }
                            Button(l10n.string("menubar.button.sync_now")) { vm.syncNow() }.disabled(st.paused)
                            if st.sync_mode == "DryRunPendingReview" {
                                Button(l10n.string("status.button.generate_dry_run")) { vm.generateDryRunReport() }
                                    .help(l10n.string("status.help.generate_dry_run"))
                                if vm.report != nil {
                                    Button(l10n.string("status.button.approve_read_only")) { vm.approveInitialReport(enableWrite: false) }
                                        .buttonStyle(.borderedProminent)
                                }
                            } else {
                                Button(l10n.string("status.button.dry_run_diff")) { vm.loadDryRunReport() }
                            }
                            if st.sync_mode == "ReadOnly" {
                                Button(l10n.string("status.button.enable_write")) { vm.setWriteMode(enabled: true) }
                                    .help(l10n.string("status.help.enable_write"))
                            } else if st.sync_mode == "ReadWrite" {
                                Button(l10n.string("status.button.switch_read_only")) { vm.setWriteMode(enabled: false) }
                            }
                        }

                        SyncWorkersPanel(queue: st.queue, paused: st.paused, l10n: l10n)
                    }
                } else if vm.needsSetup {
                    GroupBox(l10n.string("menubar.welcome.title")) {
                        VStack(alignment: .leading, spacing: 8) {
                            Text(l10n.string("status.welcome.body"))
                                .foregroundStyle(.secondary)
                                .fixedSize(horizontal: false, vertical: true)
                            Button {
                                vm.showOnboarding = true
                            } label: {
                                Label(l10n.string("status.button.add_account_ellipsis"), systemImage: "person.badge.plus")
                            }
                            .buttonStyle(.borderedProminent)
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(6)
                    }
                } else if vm.isGeneratingReport {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text(vm.profileMessage("menubar.working_profile", vm.selectedProfileID))
                            .foregroundStyle(.secondary)
                    }
                    .padding(.vertical, 8)
                } else if vm.selectedProfileSignedOut {
                    HStack {
                        Text(l10n.string("account.signed_out"))
                            .foregroundStyle(.secondary)
                        Button(l10n.string("account.sign_in")) { vm.finishSetup() }
                            .buttonStyle(.borderedProminent)
                    }
                    .padding(.vertical, 8)
                } else if vm.isStartingAgent || vm.isLoading {
                    HStack(spacing: 8) {
                        ProgressView().controlSize(.small)
                        Text(vm.profileMessage("status.starting_agent_profile", vm.selectedProfileID))
                            .foregroundStyle(.secondary)
                    }
                    .padding(.vertical, 8)
                } else if vm.selectedProfileUnfinished {
                    HStack {
                        Text(l10n.string("status.choose_folder_prompt"))
                            .foregroundStyle(.secondary)
                        Button(l10n.string("menubar.button.finish_setup")) { vm.finishSetup() }
                            .buttonStyle(.borderedProminent)
                    }
                    .padding(.vertical, 8)
                } else {
                    HStack(spacing: 10) {
                        Text(vm.profileMessage("status.agent_not_running_profile", vm.selectedProfileID))
                            .foregroundStyle(.secondary)
                        Button(l10n.string("menubar.button.start_agent")) { vm.startAgentForSelectedProfile() }
                            .buttonStyle(.borderedProminent)
                        Button(l10n.string("common.retry")) { vm.refreshAll() }
                    }
                }

                if let rep = vm.report {
                    GroupBox(l10n.string("status.dry_run.box_title")) {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(l10n.format("status.dry_run.adopt", Int64(clamping: rep.adopt_count)))
                            Text(l10n.format(
                                "status.dry_run.download",
                                l10n.plural("plural.items", count: rep.download_count),
                                l10n.formatBytes(rep.download_bytes)
                            ))
                            Text(l10n.format(
                                "status.dry_run.upload",
                                l10n.plural("plural.items", count: rep.upload_count),
                                l10n.formatBytes(rep.upload_bytes)
                            ))
                            Text(l10n.format("status.dry_run.conflicts", Int64(clamping: rep.conflict_count)))
                            Text(l10n.format("status.dry_run.disambiguations", Int64(clamping: rep.disambiguation_count)))
                            Text(l10n.format("status.dry_run.skipped", Int64(clamping: rep.skipped_count)))
                            if !rep.actions.isEmpty {
                                DisclosureGroup(l10n.format("status.dry_run.planned_actions", Int64(clamping: rep.action_count))) {
                                    ScrollView {
                                        LazyVStack(alignment: .leading, spacing: 1) {
                                            ForEach(Array(rep.actions.enumerated()), id: \.offset) { _, line in
                                                Text(line).font(.system(.caption2, design: .monospaced))
                                                    .textSelection(.enabled)
                                            }
                                            if rep.action_count > UInt64(rep.actions.count) {
                                                Text(l10n.format(
                                                    "status.dry_run.more_actions",
                                                    Int64(clamping: rep.action_count - UInt64(rep.actions.count))
                                                ))
                                                    .font(.caption2).foregroundStyle(.secondary)
                                            }
                                        }
                                    }
                                    .frame(maxHeight: 280)
                                }
                                .font(.caption)
                            }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .padding(6)
                    }
                }

                Toggle(l10n.string("status.toggle.supervisor_login"), isOn: Binding(
                    get: { vm.supervisorRegistered },
                    set: { vm.toggleSupervisor(enable: $0) }
                ))
            }
            .padding(.bottom, 8)
        }
    }
}

private struct SyncWorkersPanel: View {
    let queue: QueueSnapshotDTO
    let paused: Bool
    let l10n: GdroxL10n

    private let gridColumns = [
        GridItem(.flexible(), spacing: 8),
        GridItem(.flexible(), spacing: 8),
    ]

    private var downloadCap: Int { queue.effectiveDownloadWorkers }
    private var uploadCap: Int { queue.effectiveUploadWorkers }
    private var activeDownloads: Int { queue.active_workers.filter(\.isDownload).count }
    private var activeUploads: Int { queue.active_workers.filter(\.isUpload).count }

    /// Google Drive API quota state, so idle workers can be told apart from throttling.
    private var quotaPill: some View {
        let limited = queue.rate_limited_secs > 0
        let text = limited
            ? l10n.format("workers.rate_limited", Int64(clamping: queue.rate_limited_secs))
            : l10n.format("workers.quota_used", Int64(queue.quota_used_percent))
        return Label(text, systemImage: limited ? "hourglass" : "gauge.with.dots.needle.33percent")
            .font(.caption)
            .foregroundStyle(limited ? Color.orange : Color.secondary)
            .help(l10n.string(limited ? "workers.help.rate_limited" : "workers.help.quota_ok"))
    }

    var body: some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 10) {
                HStack(spacing: 10) {
                    Label(l10n.string("workers.title"), systemImage: "cpu")
                        .font(.headline)
                    Spacer()
                    quotaPill
                    workerCountPill(
                        icon: "arrow.down.circle.fill",
                        label: l10n.format("workers.pill.dl", Int64(activeDownloads), Int64(downloadCap)),
                        active: activeDownloads > 0,
                        tint: .blue
                    )
                    workerCountPill(
                        icon: "arrow.up.circle.fill",
                        label: l10n.format("workers.pill.ul", Int64(activeUploads), Int64(uploadCap)),
                        active: activeUploads > 0,
                        tint: .green
                    )
                }

                workerPoolSection(
                    title: l10n.string("workers.section.download"),
                    direction: "download",
                    capacity: downloadCap,
                    activeCount: activeDownloads,
                    tint: .blue,
                    activeIcon: "arrow.down.circle.fill",
                    idleIcon: "arrow.down.circle"
                )

                Divider()

                workerPoolSection(
                    title: l10n.string("workers.section.upload"),
                    direction: "upload",
                    capacity: uploadCap,
                    activeCount: activeUploads,
                    tint: .green,
                    activeIcon: "arrow.up.circle.fill",
                    idleIcon: "arrow.up.circle"
                )
            }
            .padding(6)
        }
    }

    private func workerCountPill(icon: String, label: String, active: Bool, tint: Color) -> some View {
        HStack(spacing: 4) {
            Image(systemName: icon)
                .font(.caption)
                .foregroundStyle(active ? tint : .secondary)
            Text(label)
                .font(.caption.monospacedDigit())
                .fontWeight(active ? .semibold : .regular)
                .foregroundStyle(active ? tint : .secondary)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 3)
        .background(active ? tint.opacity(0.14) : Color.secondary.opacity(0.10))
        .clipShape(Capsule())
    }

    private func workerPoolSection(
        title: String,
        direction: String,
        capacity: Int,
        activeCount: Int,
        tint: Color,
        activeIcon: String,
        idleIcon: String
    ) -> some View {
        let slotsByID = Dictionary(
            queue.active_workers
                .filter { $0.direction == direction }
                .map { ($0.worker_id, $0) },
            uniquingKeysWith: { _, latest in latest }
        )
        return VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 6) {
                Text(title)
                    .font(.subheadline)
                    .fontWeight(.semibold)
                HStack(spacing: 3) {
                    ForEach(1...capacity, id: \.self) { slot in
                        let busy = slotsByID[slot] != nil
                        Circle()
                            .fill(busy ? tint : Color.secondary.opacity(0.28))
                            .frame(width: 7, height: 7)
                    }
                }
                Spacer()
                Text(
                    activeCount == 0
                        ? l10n.string(paused ? "status.state.paused" : "workers.state.idle")
                        : l10n.format("workers.state.active_count", Int64(activeCount))
                )
                    .font(.caption)
                    .foregroundStyle(activeCount > 0 ? tint : .secondary)
            }

            LazyVGrid(columns: gridColumns, spacing: 6) {
                ForEach(1...capacity, id: \.self) { slot in
                    WorkerSlotCard(
                        slot: slot,
                        worker: slotsByID[slot],
                        paused: paused,
                        tint: tint,
                        activeIcon: activeIcon,
                        idleIcon: idleIcon,
                        l10n: l10n
                    )
                }
            }
        }
    }
}

private struct WorkerSlotCard: View {
    let slot: Int
    let worker: ActiveWorkerDTO?
    let paused: Bool
    let tint: Color
    let activeIcon: String
    let idleIcon: String
    let l10n: GdroxL10n

    var body: some View {
        HStack(spacing: 8) {
            HStack(spacing: 4) {
                Image(systemName: worker != nil ? activeIcon : idleIcon)
                    .font(.caption)
                    .foregroundStyle(worker != nil ? tint : .secondary)
                Text("#\(slot)")
                    .font(.caption.monospacedDigit())
                    .fontWeight(.semibold)
                    .foregroundStyle(worker != nil ? .primary : .secondary)
            }
            .frame(width: 34, alignment: .leading)

            if let worker {
                ProgressView()
                    .controlSize(.mini)
                VStack(alignment: .leading, spacing: 1) {
                    Text(worker.fileName)
                        .font(.caption)
                        .fontWeight(.medium)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    if let parent = worker.parentPath {
                        Text(parent)
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.head)
                    }
                }
                Spacer(minLength: 4)
                Text(l10n.formatBytes(worker.size_bytes))
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.secondary)
            } else {
                Text(l10n.string(paused ? "status.state.paused" : "workers.state.idle"))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                Spacer()
            }
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, minHeight: 34, alignment: .leading)
        .background(worker != nil ? tint.opacity(0.09) : Color.secondary.opacity(0.05))
        .overlay(
            RoundedRectangle(cornerRadius: 6)
                .stroke(worker != nil ? tint.opacity(0.32) : Color.secondary.opacity(0.14), lineWidth: 1)
        )
        .clipShape(RoundedRectangle(cornerRadius: 6))
        .help(worker?.rel_path ?? l10n.format("workers.help.slot_idle", Int64(slot)))
    }
}
