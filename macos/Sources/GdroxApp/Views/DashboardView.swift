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

struct DashboardView: View {
    @ObservedObject var vm: GdroxViewModel
    private let appIcon = GdroxAppIcon.load()

    var body: some View {
        let l10n = vm.l10n
        VStack(spacing: 0) {
            HStack(spacing: 10) {
                if let appIcon {
                    Image(nsImage: appIcon)
                        .resizable()
                        .interpolation(.high)
                        .frame(width: 28, height: 28)
                }
                // Status sits under the title, in a row that keeps its height when idle, so its
                // changing length never moves the title, the profile picker or the content below.
                VStack(alignment: .leading, spacing: 3) {
                    Text(l10n.string("dashboard.header.title")).font(.title3).bold()
                        .lineLimit(1)
                        .fixedSize()
                    // A confirmation (banner) briefly takes the row over the live phase (#68).
                    let banner = vm.bannerMessage
                    let tint: Color = banner == nil ? .teal : .green
                    HStack(spacing: 5) {
                        if banner == nil {
                            ProgressView().controlSize(.mini)
                        }
                        Text(banner ?? vm.liveActivityPhase ?? " ")
                            .font(.caption)
                            .foregroundStyle(tint)
                            .lineLimit(1)
                            .truncationMode(.middle)
                    }
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(tint.opacity(0.14))
                    .clipShape(Capsule())
                    .help(banner ?? "")
                    .opacity(banner == nil && vm.liveActivityPhase == nil ? 0 : 1)
                }
                .layoutPriority(1)
                Spacer()
                if vm.namesProfiles {
                    Picker(l10n.string("common.profile"), selection: $vm.selectedProfileID) {
                        ForEach(vm.profiles) { p in
                            Text("\(p.profile_id) (\(p.account_email ?? l10n.string("common.unauthenticated")))")
                                .tag(p.profile_id)
                        }
                    }
                    .frame(width: 260)
                    .onChange(of: vm.selectedProfileID) { _, _ in
                        if vm.isDashboardVisible {
                            vm.refreshAll()
                        } else {
                            vm.refreshStatusOnly()
                        }
                    }
                }
                if AccountRules.canAddAccount(vm.profiles) {
                    Button {
                        vm.showOnboarding = true
                    } label: {
                        Label(l10n.string("dashboard.button.add_account"), systemImage: "person.badge.plus")
                    }
                }
                Button(l10n.string("common.refresh")) { vm.refreshAll() }
            }
            .padding()
            .sheet(isPresented: $vm.showOnboarding) {
                OnboardingSheet(vm: vm)
                    .environment(\.locale, l10n.locale)
            }

            if let err = vm.lastError, !vm.needsSetup {
                Text(err)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal)
                    .padding(.bottom, 4)
            }

            // An agent left running from another build (#272).
            if let warning = vm.agentBuildWarning {
                HStack(spacing: 8) {
                    Image(systemName: "arrow.triangle.2.circlepath").foregroundStyle(.orange)
                    Text(warning)
                        .font(.caption)
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer()
                    Button(l10n.string("common.restart_agent")) { vm.restartAgent() }
                        .controlSize(.small)
                        .disabled(vm.isStartingAgent)
                }
                .padding(8)
                .background(Color.orange.opacity(0.12))
                .clipShape(RoundedRectangle(cornerRadius: 6))
                .padding(.horizontal)
                .padding(.bottom, 6)
            }

            let profileAttention = vm.attention.filter { $0.profileID == vm.selectedProfileID }
            if !profileAttention.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(profileAttention) { item in
                        AttentionRow(item: item, showProfile: false, l10n: l10n) { vm.review(item) }
                    }
                }
                .padding(.horizontal)
                .padding(.bottom, 6)
            }

            TabView(selection: $vm.dashboardTab) {
                StatusQueueTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.status"), systemImage: "gauge") }
                    .tag(DashboardTab.status)
                SelectiveSyncTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.folders"), systemImage: "folder") }
                    .tag(DashboardTab.folders)
                ConflictsTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.conflicts"), systemImage: "exclamationmark.triangle") }
                    .tag(DashboardTab.conflicts)
                DisambiguatedTab(vm: vm)
                    .tabItem {
                        Label(
                            vm.disambiguatedItems.isEmpty
                                ? l10n.string("dashboard.tab.duplicates")
                                : l10n.format("dashboard.tab.duplicates_count", Int64(vm.disambiguatedItems.count)),
                            systemImage: "doc.on.doc"
                        )
                    }
                    .tag(DashboardTab.duplicates)
                JournalTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.journal"), systemImage: "list.bullet.rectangle") }
                    .tag(DashboardTab.journal)
                HoldingTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.holding"), systemImage: "archivebox") }
                    .tag(DashboardTab.holding)
                SafetyGateTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.safety_gate"), systemImage: "shield.lefthalf.filled") }
                    .tag(DashboardTab.safetyGate)
                SettingsTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.settings"), systemImage: "gearshape") }
                    .tag(DashboardTab.settings)
                AboutTab(vm: vm)
                    .tabItem { Label(l10n.string("dashboard.tab.about"), systemImage: "info.circle") }
                    .tag(DashboardTab.about)
            }
            .dashboardTabBarAboveContent()
            .padding()
        }
    }
}
