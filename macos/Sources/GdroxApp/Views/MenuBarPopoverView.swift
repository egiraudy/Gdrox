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

struct MenuBarPopoverView: View {
    @ObservedObject var vm: GdroxViewModel
    @Environment(\.openWindow) private var openWindow
    private let appIcon = GdroxAppIcon.load()
    @State private var isVersionHovered = false

    /// Opens the Dashboard and closes this menu bar panel: a `.window`-style MenuBarExtra stays
    /// open when another window comes forward, and `dismiss` does not close it.
    private func openDashboard() {
        let panel = NSApp.keyWindow  // the panel whose button was just clicked
        bringDashboardToFront(openWindow: openWindow)
        if let panel,
           panel.identifier?.rawValue.hasPrefix("dashboard") != true,
           panel.title != vm.l10n.string("common.dashboard_title"),
           panel.title != "Gdrox Dashboard" {
            panel.close()
        }
    }

    var body: some View {
        let l10n = vm.l10n
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                if let appIcon {
                    Image(nsImage: appIcon)
                        .resizable()
                        .interpolation(.high)
                        .frame(width: 22, height: 22)
                }
                VStack(alignment: .leading, spacing: 1) {
                    Text(l10n.string("common.app_name")).font(.headline)
                    let version = l10n.buildInfoDisplayText(vm.buildInfo)
                    // The app's version, the same text as the About tab; a click opens that tab.
                    Button {
                        vm.dashboardTab = .about
                        openDashboard()
                    } label: {
                        Text(version)
                            .font(.caption2)
                            .underline(isVersionHovered)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    }
                    .buttonStyle(.plain)
                    .onHover { isVersionHovered = $0 }
                    .help(l10n.string("menubar.help.about"))
                    .accessibilityLabel(l10n.format("menubar.accessibility.version", version))
                }
                Spacer()
                if vm.namesProfiles {
                    Picker(l10n.string("common.profile"), selection: $vm.selectedProfileID) {
                        ForEach(vm.profiles) { p in
                            Text(p.profile_id).tag(p.profile_id)
                        }
                    }
                    .labelsHidden()
                    .frame(width: 130)
                    .onChange(of: vm.selectedProfileID) { _, _ in
                        if vm.isDashboardVisible {
                            vm.refreshAll()
                        } else {
                            vm.refreshStatusOnly()
                        }
                    }
                }
            }

            Divider()

            if !vm.attention.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(vm.attention) { item in
                        AttentionRow(item: item, showProfile: vm.namesProfiles, l10n: l10n) {
                            vm.review(item)
                            openDashboard()
                        }
                    }
                }
                Divider()
            }

            if let st = vm.status {
                VStack(alignment: .leading, spacing: 4) {
                    Text(st.account_email ?? l10n.string("common.authenticated")).font(.subheadline).bold()
                    HStack(spacing: 6) {
                        let stateText = l10n.idleReason(for: st) ?? vm.liveActivityPhase ?? l10n.string("menubar.up_to_date")
                        Text(l10n.format("menubar.mode_state", l10n.syncMode(st.sync_mode), stateText))
                            .font(.caption)
                            .foregroundStyle(.secondary)
                        if !st.paused && vm.liveActivityPhase != nil {
                            ProgressView().controlSize(.mini)
                        }
                    }
                    if let subtitle = l10n.menuBarSubtitle(for: st) {
                        Text(subtitle).font(.caption2).foregroundStyle(.secondary)
                    }
                    HStack(spacing: 12) {
                        Label("\(st.queue.queued_downloads) ↓ (\(l10n.formatBytes(st.queue.queued_download_bytes)))", systemImage: "arrow.down.circle")
                        Label("\(st.queue.queued_uploads) ↑ (\(l10n.formatBytes(st.queue.queued_upload_bytes)))", systemImage: "arrow.up.circle")
                    }
                    .font(.caption)
                    .padding(.top, 4)

                    if !st.network_online {
                        Text(l10n.string("menubar.network_offline"))
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    } else if st.pause_on_metered && st.network_metered {
                        Text(l10n.string("menubar.network_metered"))
                            .font(.caption2)
                            .foregroundStyle(.orange)
                    }
                }

                HStack {
                    if st.isSetupUnfinished {
                        Button(l10n.string("menubar.button.finish_setup")) {
                            vm.finishSetup()
                            openDashboard()
                        }
                        .buttonStyle(.borderedProminent)
                    } else {
                        Button(l10n.string(st.paused ? "menubar.button.resume" : "menubar.button.pause")) { vm.togglePause() }
                        Button(l10n.string("menubar.button.sync_now")) { vm.syncNow() }.disabled(st.paused)
                    }
                    Spacer()
                    Button(l10n.string("menubar.button.dashboard")) {
                        openDashboard()
                    }
                }
            } else if vm.needsSetup {
                VStack(alignment: .leading, spacing: 4) {
                    Text(l10n.string("menubar.welcome.title")).font(.subheadline).bold()
                    Text(l10n.string("menubar.welcome.body"))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                HStack {
                    Button(l10n.string("menubar.button.setup")) {
                        vm.showOnboarding = true
                        openDashboard()
                    }
                    .buttonStyle(.borderedProminent)
                    Spacer()
                }
            } else if vm.isGeneratingReport {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(vm.profileMessage("menubar.working_profile", vm.selectedProfileID))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            } else if vm.selectedProfileSignedOut {
                Text(l10n.string("account.signed_out")).font(.subheadline).bold()
                HStack {
                    Button(l10n.string("account.sign_in")) {
                        vm.finishSetup()
                        openDashboard()
                    }
                    .buttonStyle(.borderedProminent)
                    Spacer()
                    Button(l10n.string("menubar.button.dashboard")) {
                        openDashboard()
                    }
                }
            } else if vm.isStartingAgent || vm.isLoading {
                HStack(spacing: 8) {
                    ProgressView().controlSize(.small)
                    Text(vm.profileMessage("menubar.connecting_profile", vm.selectedProfileID))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                HStack {
                    Spacer()
                    Button(l10n.string("menubar.button.dashboard")) {
                        openDashboard()
                    }
                }
            } else if vm.selectedProfileUnfinished {
                Text(vm.profileMessage("menubar.setup_unfinished_profile", vm.selectedProfileID))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                HStack {
                    Button(l10n.string("menubar.button.finish_setup")) {
                        vm.finishSetup()
                        openDashboard()
                    }
                    .buttonStyle(.borderedProminent)
                    Spacer()
                    Button(l10n.string("menubar.button.dashboard")) {
                        openDashboard()
                    }
                }
            } else {
                Text(vm.profileMessage("menubar.agent_not_running", vm.selectedProfileID))
                    .font(.caption)
                    .foregroundStyle(.secondary)
                if let err = vm.lastError {
                    Text(err).font(.caption2).foregroundStyle(.red).lineLimit(3)
                }
                HStack {
                    Button(l10n.string("menubar.button.start_agent")) { vm.startAgentForSelectedProfile() }
                        .buttonStyle(.borderedProminent)
                    Button(l10n.string("common.retry")) { vm.refreshAll() }
                    Spacer()
                    Button(l10n.string("menubar.button.dashboard")) {
                        openDashboard()
                    }
                }
            }

            Divider()
            HStack {
                Button(l10n.string("common.quit_gdrox")) { quitGdrox(vm: vm) }
                Spacer()
                Button(l10n.string("common.refresh")) { vm.refreshAll() }
            }
            .buttonStyle(.link)
            .font(.caption)
        }
    }
}
