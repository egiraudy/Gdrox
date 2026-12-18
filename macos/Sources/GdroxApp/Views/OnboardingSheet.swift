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
import UniformTypeIdentifiers

private enum OnboardingAuthMethod: String, CaseIterable, Identifiable {
    case oauth
    case serviceAccount
    var id: String { rawValue }

    func label(l10n: GdroxL10n) -> String {
        switch self {
        case .oauth: return l10n.string("onboarding.auth.oauth")
        case .serviceAccount: return l10n.string("onboarding.auth.service_account")
        }
    }
}

struct OnboardingSheet: View {
    @ObservedObject var vm: GdroxViewModel
    @Environment(\.dismiss) private var dismiss
    @State private var profileName: String = "work"
    @State private var authMethod: OnboardingAuthMethod = .oauth
    @State private var serviceAccountKeyPath: String = ""
    @State private var serviceAccountSubject: String = ""
    @State private var syncRootPath: String = ""
    /// The folder last sent to `gdrox config`, so a failed save is not retried in a loop.
    @State private var attemptedSyncRoot: String?

    private var profileValid: Bool {
        let trimmed = profileName.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard !trimmed.isEmpty, trimmed.count <= 16 else { return false }
        return trimmed.allSatisfy { ($0 >= "a" && $0 <= "z") || ($0 >= "0" && $0 <= "9") || $0 == "-" || $0 == "_" }
    }

    /// Saves the chosen folder once the profile is signed in, so a folder picked before sign-in
    /// or left without clicking Generate is not silently dropped. Returns true if a save started.
    @discardableResult
    private func saveFolderIfReady() -> Bool {
        let pid = profileName.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        guard profileValid, !syncRootPath.isEmpty, !vm.onboardingBusy, syncRootPath != attemptedSyncRoot,
              vm.profiles.contains(where: { $0.profile_id == pid && $0.account_email != nil })
        else { return false }
        attemptedSyncRoot = syncRootPath
        vm.runOnboardingConfigure(profileID: pid, syncRoot: syncRootPath)
        return true
    }

    var body: some View {
        let l10n = vm.l10n
        VStack(alignment: .leading, spacing: 14) {
            Text(l10n.string("onboarding.title")).font(.title3).bold()
            Text(l10n.string("onboarding.subtitle"))
                .font(.caption)
                .foregroundStyle(.secondary)

            GroupBox(l10n.string("onboarding.step1.title")) {
                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        Text(l10n.string("onboarding.profile_id")).frame(width: 95, alignment: .leading)
                        TextField(l10n.string("onboarding.profile_placeholder"), text: $profileName)
                            .textFieldStyle(.roundedBorder)
                    }

                    Picker(l10n.string("onboarding.auth_method"), selection: $authMethod) {
                        ForEach(OnboardingAuthMethod.allCases) { method in
                            Text(method.label(l10n: l10n)).tag(method)
                        }
                    }
                    .pickerStyle(.segmented)

                    switch authMethod {
                    case .oauth:
                        HStack {
                            Button(l10n.string("onboarding.button.sign_in_google")) {
                                vm.runOnboardingSignIn(profileID: profileName)
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(!profileValid || vm.onboardingBusy)
                            Spacer()
                        }
                        Text(l10n.string("onboarding.oauth_hint"))
                            .font(.caption2)
                            .foregroundStyle(.secondary)

                    case .serviceAccount:
                        HStack {
                            Text(l10n.string("onboarding.json_key")).frame(width: 95, alignment: .leading)
                            TextField(l10n.string("onboarding.json_key_placeholder"), text: $serviceAccountKeyPath)
                                .textFieldStyle(.roundedBorder)
                            Button(l10n.string("common.choose")) {
                                let panel = NSOpenPanel()
                                panel.canChooseDirectories = false
                                panel.canChooseFiles = true
                                panel.allowsMultipleSelection = false
                                panel.allowedContentTypes = [.json]
                                if panel.runModal() == .OK, let url = panel.url {
                                    serviceAccountKeyPath = url.path
                                }
                            }
                        }
                        HStack {
                            Text(l10n.string("onboarding.subject")).frame(width: 95, alignment: .leading)
                            TextField(l10n.string("onboarding.subject_placeholder"), text: $serviceAccountSubject)
                                .textFieldStyle(.roundedBorder)
                        }
                        HStack {
                            Button(l10n.string("onboarding.button.connect_sa")) {
                                vm.runOnboardingServiceAccountSignIn(
                                    profileID: profileName,
                                    keyPath: serviceAccountKeyPath,
                                    subject: serviceAccountSubject
                                )
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(!profileValid || serviceAccountKeyPath.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || vm.onboardingBusy)
                            Spacer()
                        }
                        Text(l10n.string("onboarding.sa_hint"))
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                }
                .padding(6)
            }

            GroupBox(l10n.string("onboarding.step2.title")) {
                VStack(alignment: .leading, spacing: 8) {
                    HStack {
                        TextField(l10n.string("onboarding.folder_placeholder"), text: $syncRootPath)
                            .textFieldStyle(.roundedBorder)
                        Button(l10n.string("common.choose")) {
                            let panel = NSOpenPanel()
                            panel.canChooseDirectories = true
                            panel.canChooseFiles = false
                            panel.canCreateDirectories = true
                            panel.allowsMultipleSelection = false
                            if panel.runModal() == .OK, let url = panel.url {
                                syncRootPath = url.path
                                saveFolderIfReady()
                            }
                        }
                    }
                    HStack {
                        Button(l10n.string("onboarding.button.save_folder")) {
                            attemptedSyncRoot = syncRootPath
                            vm.runOnboardingConfigure(profileID: profileName, syncRoot: syncRootPath)
                        }
                        .disabled(!profileValid || syncRootPath.isEmpty || vm.onboardingBusy)
                        if vm.onboardingBusy {
                            ProgressView().controlSize(.small)
                        }
                    }
                    Text(l10n.string("onboarding.step2_hint"))
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                .padding(6)
            }

            if !vm.onboardingLog.isEmpty {
                ScrollView {
                    Text(vm.onboardingLog)
                        .font(.system(.caption, design: .monospaced))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(height: 110)
                .padding(6)
                .background(Color.secondary.opacity(0.08))
                .clipShape(RoundedRectangle(cornerRadius: 6))
            }

            HStack {
                Spacer()
                Button(l10n.string("common.done")) {
                    // An unsaved folder is saved first; the sheet stays open to show the result.
                    if saveFolderIfReady() { return }
                    vm.refreshAll()
                    dismiss()
                }
            }
        }
        .padding(18)
        .frame(width: 560)
        .opaquePanelBackground()
        .background(KeyWindowAccessor())
        .onChange(of: vm.onboardingBusy) { _, busy in
            if !busy { saveFolderIfReady() }
        }
        .onAppear {
            if let pid = vm.onboardingProfileID {
                profileName = pid
                vm.onboardingProfileID = nil
            }
        }
    }
}
