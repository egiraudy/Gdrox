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

/// What this Mac runs, for a bug report (#235).
struct AboutTab: View {
    @ObservedObject var vm: GdroxViewModel
    @State private var copied = false
    private let appIcon = GdroxAppIcon.load()
    private let notice = GdroxAbout.legalText("NOTICE")
    private let trademarks = GdroxAbout.legalText("TRADEMARKS.md")

    private var diagnostics: String {
        GdroxDiagnostics.text(app: vm.buildInfo, agent: vm.aboutAgent)
    }

    var body: some View {
        let l10n = vm.l10n
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                HStack(spacing: 12) {
                    if let appIcon {
                        Image(nsImage: appIcon)
                            .resizable()
                            .interpolation(.high)
                            .frame(width: 56, height: 56)
                    }
                    VStack(alignment: .leading, spacing: 3) {
                        Text(l10n.string("common.app_name")).font(.title2).bold()
                        Text(l10n.string("about.tagline"))
                            .foregroundStyle(.secondary)
                    }
                }

                GroupBox(l10n.string("about.box.versions")) {
                    Grid(alignment: .leading, horizontalSpacing: 14, verticalSpacing: 6) {
                        GridRow {
                            Text(l10n.string("about.label.app")).foregroundStyle(.secondary)
                            Text(l10n.buildInfoDisplayText(vm.buildInfo)).textSelection(.enabled)
                        }
                        GridRow {
                            Text(vm.profileMessage("about.label.agent", vm.selectedProfileID)).foregroundStyle(.secondary)
                            Text(l10n.agentVersionText(vm.aboutAgent)).textSelection(.enabled)
                        }
                        GridRow {
                            Text(l10n.string("about.label.ipc_protocol")).foregroundStyle(.secondary)
                            Text("\(GdroxProtocol.version)")
                        }
                        GridRow {
                            Text(l10n.string("about.label.macos")).foregroundStyle(.secondary)
                            Text(ProcessInfo.processInfo.operatingSystemVersionString)
                        }
                        GridRow {
                            Text(l10n.string("about.label.architecture")).foregroundStyle(.secondary)
                            Text(GdroxDiagnostics.currentArchitecture)
                        }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                    if case let .running(_, agentBuild) = vm.aboutAgent,
                       let warning = l10n.agentBuildWarning(app: vm.buildInfo, agentBuild: agentBuild) {
                        HStack {
                            Text(warning).font(.caption).foregroundStyle(.orange)
                            Spacer()
                            Button(l10n.string("common.restart_agent")) { vm.restartAgent() }
                                .controlSize(.small)
                                .disabled(vm.isStartingAgent)
                        }
                        .padding(.horizontal, 6)
                    }
                    HStack {
                        Button(l10n.string(copied ? "about.button.copied" : "about.button.copy_diagnostics")) {
                            let pb = NSPasteboard.general
                            pb.clearContents()
                            pb.setString(diagnostics, forType: .string)
                            copied = true
                        }
                        .help(l10n.string("about.help.copy_diagnostics"))
                        Button(l10n.string("about.button.check_agent")) { vm.refreshAboutAgent() }
                        Spacer()
                    }
                    .padding(6)
                }

                GroupBox(l10n.string("about.box.links")) {
                    VStack(alignment: .leading, spacing: 6) {
                        Link(l10n.string("about.link.repository"), destination: GdroxAbout.repositoryURL)
                        Link(l10n.string("about.link.user_guide"), destination: GdroxAbout.userGuideURL)
                        Link(l10n.string("about.link.report_issue"), destination: GdroxAbout.reportIssueURL)
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                }

                GroupBox(l10n.string("about.box.legal")) {
                    VStack(alignment: .leading, spacing: 8) {
                        Text(l10n.string("about.legal.copyright"))
                        HStack(spacing: 4) {
                            Text(l10n.string("about.legal.licensed_under"))
                            Link(l10n.string("about.legal.apache"), destination: GdroxAbout.licenseURL)
                        }
                        HStack(spacing: 4) {
                            Text(l10n.string("about.legal.third_party"))
                            Link("cargo-deny", destination: GdroxAbout.thirdPartyPolicyURL)
                        }
                        .fixedSize(horizontal: false, vertical: true)
                        if let notice {
                            DisclosureGroup(l10n.string("about.legal.notice")) {
                                Text(notice).font(.caption).textSelection(.enabled)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                        if let trademarks {
                            DisclosureGroup(l10n.string("about.legal.trademarks")) {
                                Text(trademarks).font(.caption).textSelection(.enabled)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                            }
                        }
                    }
                    .font(.callout)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                }
            }
            .padding()
        }
        .onAppear { vm.refreshAboutAgent() }
        .onChange(of: vm.selectedProfileID) { _, _ in
            copied = false
            vm.refreshAboutAgent()
        }
        .onChange(of: vm.aboutAgent) { _, _ in copied = false }
    }
}
