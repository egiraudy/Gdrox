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

struct SettingsTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var pauseOnMetered: Bool = false
    @State private var downloadLimitEnabled: Bool = false
    @State private var downloadKBpsText: String = "2048"
    @State private var uploadLimitEnabled: Bool = false
    @State private var uploadKBpsText: String = "1024"
    @State private var selectedTimezone: String = TimeZone.current.identifier
    @State private var debugAPILogging: Bool = false
    @State private var loadedFromAgent: Bool = false

    private var availableTimezones: [String] {
        var ids = Set(TimeZone.knownTimeZoneIdentifiers)
        ids.insert("UTC")
        if !selectedTimezone.isEmpty {
            ids.insert(selectedTimezone)
        }
        return ids.sorted()
    }

    var body: some View {
        let l10n = vm.l10n
        // Scrolls instead of clipping when the window is shorter than the settings (#197).
        ScrollView {
        VStack(alignment: .leading, spacing: 14) {
            GroupBox(l10n.string("settings.language.box_title")) {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 8) {
                        Text(l10n.string("settings.language.label"))
                            .frame(width: 240, alignment: .leading)
                        Picker("", selection: $vm.appLanguage) {
                            ForEach(AppLanguage.allCases) { option in
                                Text(l10n.languageOptionLabel(option)).tag(option)
                            }
                        }
                        .labelsHidden()
                        .frame(maxWidth: 230)
                    }
                    Text(l10n.string("settings.language.hint"))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(6)
            }

            AccountSettingsBox(vm: vm)

            GroupBox(l10n.string("settings.host.box_title")) {
                if let st = vm.status {
                    Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 6) {
                        GridRow {
                            Text(l10n.string("settings.host.network")).bold()
                            Text(l10n.string(
                                st.network_online
                                    ? (st.network_metered ? "settings.host.network.metered" : "settings.host.network.online")
                                    : "settings.host.network.offline"
                            ))
                        }
                        GridRow {
                            Text(l10n.string("settings.host.power")).bold()
                            Text(l10n.string(st.on_battery ? "settings.host.power.battery" : "settings.host.power.ac"))
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                } else {
                    Text(l10n.string("settings.host.disconnected"))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .padding(6)
                }
            }

            GroupBox(l10n.string("settings.bandwidth.box_title")) {
                VStack(alignment: .leading, spacing: 10) {
                    Toggle(l10n.string("settings.bandwidth.pause_metered"), isOn: $pauseOnMetered)

                    HStack {
                        Toggle(l10n.string("settings.bandwidth.limit_dl"), isOn: $downloadLimitEnabled)
                            .frame(width: 260, alignment: .leading)
                        TextField(l10n.string("settings.bandwidth.kibs"), text: $downloadKBpsText)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: 110)
                            .disabled(!downloadLimitEnabled)
                    }

                    HStack {
                        Toggle(l10n.string("settings.bandwidth.limit_ul"), isOn: $uploadLimitEnabled)
                            .frame(width: 260, alignment: .leading)
                        TextField(l10n.string("settings.bandwidth.kibs"), text: $uploadKBpsText)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: 110)
                            .disabled(!uploadLimitEnabled)
                    }

                    HStack(spacing: 8) {
                        Text(l10n.string("settings.bandwidth.timezone"))
                            .frame(width: 260, alignment: .leading)
                        Picker("", selection: $selectedTimezone) {
                            ForEach(availableTimezones, id: \.self) { tz in
                                Text(tz).tag(tz)
                            }
                        }
                        .labelsHidden()
                        .frame(maxWidth: 230)
                        Button(l10n.string("settings.bandwidth.use_system")) {
                            selectedTimezone = TimeZone.current.identifier
                        }
                        .controlSize(.small)
                        .help(l10n.format("settings.bandwidth.help_system_tz", TimeZone.current.identifier))
                    }

                    HStack {
                        Toggle(l10n.string("settings.bandwidth.debug_logging"), isOn: $debugAPILogging)
                        Spacer()
                        Button(l10n.string("settings.bandwidth.show_log")) {
                            let log = GdroxAgentFiles.agentLogURL(profileID: vm.selectedProfileID)
                            if FileManager.default.fileExists(atPath: log.path) {
                                NSWorkspace.shared.open(log)
                            } else {
                                vm.bannerMessage = vm.profileMessage("settings.bandwidth.no_log", vm.selectedProfileID)
                            }
                        }
                        .controlSize(.small)
                        .help(l10n.string("settings.bandwidth.help_show_log"))
                    }

                    let dl = BandwidthCapInput(enabled: downloadLimitEnabled, text: downloadKBpsText)
                    let ul = BandwidthCapInput(enabled: uploadLimitEnabled, text: uploadKBpsText)
                    let capsValid = dl != .invalid && ul != .invalid
                    HStack {
                        Button(l10n.string("settings.bandwidth.apply")) {
                            vm.saveSettings(
                                pauseOnMetered: pauseOnMetered,
                                maxDownloadKBps: dl.kbps,
                                maxUploadKBps: ul.kbps,
                                timezone: selectedTimezone,
                                debugAPILogging: debugAPILogging
                            )
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(vm.status == nil || !capsValid)
                        if capsValid {
                            Text(l10n.string("settings.bandwidth.apply_hint"))
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        } else {
                            Text(l10n.string("settings.bandwidth.invalid_caps"))
                                .font(.caption)
                                .foregroundStyle(.red)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(6)
            }

            GroupBox(l10n.string("settings.login.box_title")) {
                Toggle(l10n.string("settings.login.toggle"), isOn: Binding(
                    get: { vm.supervisorRegistered },
                    set: { vm.toggleSupervisor(enable: $0) }
                ))
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(6)
            }

            GroupBox(l10n.string("settings.updates.box_title")) {
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text(l10n.format("settings.updates.current_version", l10n.buildInfoDisplayText(vm.buildInfo))).font(.caption)
                        Spacer()
                        Button(l10n.string("settings.updates.check")) { vm.checkForUpdates() }
                    }
                    if let msg = vm.updateStatusMessage {
                        Text(msg).font(.caption2).foregroundStyle(.secondary)
                    }
                    if let upd = vm.availableUpdate,
                       (try? UpdateManifestValidator.validateDownloadURL(upd.download_url)) != nil {
                        HStack {
                            Text(l10n.format("settings.updates.sha256", String(upd.sha256.prefix(16))))
                                .font(.system(.caption2, design: .monospaced))
                            Spacer()
                            Button(l10n.string("settings.updates.download_verify")) { vm.downloadUpdate(upd) }
                                .controlSize(.small)
                        }
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(6)
            }
        }
        .padding(.trailing, 4)
        }
        .onAppear { syncFieldsFromSettings() }
        .onChange(of: vm.selectedProfileID) { _, _ in
            loadedFromAgent = false
            syncFieldsFromSettings()
        }
        .onChange(of: vm.settings) { _, _ in syncFieldsFromSettings() }
    }

    private func syncFieldsFromSettings() {
        guard let s = vm.settings else {
            pauseOnMetered = false
            downloadLimitEnabled = false
            uploadLimitEnabled = false
            selectedTimezone = TimeZone.current.identifier
            debugAPILogging = false
            loadedFromAgent = false
            return
        }
        pauseOnMetered = s.pause_on_metered
        debugAPILogging = s.debug_api_logging ?? false
        if let dl = s.max_download_bytes_per_sec, dl > 0 {
            downloadLimitEnabled = true
            downloadKBpsText = "\(max(1, dl / 1024))"
        } else {
            downloadLimitEnabled = false
        }
        if let ul = s.max_upload_bytes_per_sec, ul > 0 {
            uploadLimitEnabled = true
            uploadKBpsText = "\(max(1, ul / 1024))"
        } else {
            uploadLimitEnabled = false
        }
        if let tz = s.timezone, !tz.isEmpty {
            selectedTimezone = tz
        } else if !loadedFromAgent {
            selectedTimezone = TimeZone.current.identifier
        }
        loadedFromAgent = true
    }
}

/// Sync folder and account removal for the selected profile; works without a running agent.
private struct AccountSettingsBox: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var confirmRemove = false
    @State private var confirmSignOut = false

    var body: some View {
        let l10n = vm.l10n
        let profile = vm.profiles.first { $0.profile_id == vm.selectedProfileID }
        GroupBox(l10n.string("settings.account.box_title")) {
            VStack(alignment: .leading, spacing: 8) {
                let email = profile?.account_email ?? l10n.string("common.not_signed_in")
                Text(vm.namesProfiles ? "\(vm.selectedProfileID) • \(email)" : email)
                HStack {
                    Text(l10n.format("settings.account.sync_folder", profile?.sync_root ?? l10n.string("common.not_set")))
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                    Spacer()
                    Button(l10n.string("settings.account.change_folder")) {
                        let panel = NSOpenPanel()
                        panel.canChooseDirectories = true
                        panel.canChooseFiles = false
                        panel.canCreateDirectories = true
                        panel.allowsMultipleSelection = false
                        if panel.runModal() == .OK, let url = panel.url, url.path != profile?.sync_root {
                            vm.changeSyncFolder(to: url.path)
                        }
                    }
                    .disabled(profile?.account_email == nil || profile?.isSignedOut == true || vm.isGeneratingReport)
                }
                Text(l10n.string("settings.account.change_folder_hint"))
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                HStack {
                    Spacer()
                    if profile?.isSignedOut == true {
                        Text(l10n.string("account.signed_out")).foregroundStyle(.secondary)
                        Button(l10n.string("account.sign_in")) { vm.finishSetup() }
                    } else {
                        Button(l10n.string("settings.account.sign_out_button")) { confirmSignOut = true }
                            .disabled(profile?.account_email == nil || vm.isGeneratingReport)
                    }
                    Button(l10n.string("settings.account.remove_button"), role: .destructive) { confirmRemove = true }
                        .disabled(profile == nil || vm.isGeneratingReport)
                }
                if let error = vm.signOutError {
                    Text(error).font(.caption).foregroundStyle(.red).textSelection(.enabled)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(6)
        }
        // On a view of its own: two dialogs on one view would replace each other.
        .background(Color.clear.confirmationDialog(
            l10n.string("settings.account.sign_out_confirm_title"),
            isPresented: $confirmSignOut
        ) {
            Button(l10n.string("settings.account.sign_out_confirm_action")) {
                vm.signOut(profileID: vm.selectedProfileID)
            }
        } message: {
            Text(l10n.string("settings.account.sign_out_confirm_message"))
        })
        .confirmationDialog(
            vm.profileMessage("settings.account.remove_confirm_title", vm.selectedProfileID),
            isPresented: $confirmRemove
        ) {
            Button(l10n.string("settings.account.remove_confirm_action"), role: .destructive) {
                vm.removeAccount(profileID: vm.selectedProfileID)
            }
        } message: {
            Text(l10n.string("settings.account.remove_confirm_message"))
        }
    }
}
