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

import Foundation
import GdroxIPC
import ServiceManagement
import SwiftUI

enum DashboardTab: Hashable {
    case status, folders, conflicts, duplicates, journal, holding, safetyGate, settings, about
}

@MainActor
final class GdroxViewModel: ObservableObject {
    /// UI language preference (defaults to OS language; user-configurable in Settings, #264).
    @Published var appLanguage: AppLanguage = AppLanguage.load() {
        didSet {
            guard oldValue != appLanguage else { return }
            appLanguage.save()
            l10n = GdroxL10n(language: appLanguage)
        }
    }
    /// Active localization helper; updates immediately whenever `appLanguage` or the system locale changes.
    @Published private(set) var l10n: GdroxL10n = GdroxL10n(language: AppLanguage.load())

    @Published var dashboardTab: DashboardTab = .status
    @Published var showOnboarding = false
    /// Profile the sign-in sheet opens with, when it is opened to sign a profile back in.
    var onboardingProfileID: String?
    /// Bumped to ask the menu bar label (which has `openWindow`) to bring the Dashboard forward.
    @Published var dashboardOpenRequest = 0
    /// What every configured profile is waiting on the user for.
    @Published var attention: [AttentionItem] = []
    private var attentionTracker = AttentionTracker()
    @Published var profiles: [ProfileMetadataFile] = []
    /// Only installs with several profiles see them named or switched between (#543).
    var namesProfiles: Bool { AccountRules.namesProfiles(profiles) }
    /// A message about profile `pid`, naming it only when there are several.
    func profileMessage(_ key: String, _ pid: String, _ rest: [CVarArg] = []) -> String {
        l10n.profileMessage(key, pid, named: namesProfiles, rest)
    }
    /// True on a fresh install: no profile has been created on this Mac yet, so there is
    /// no agent to connect to and the UI should guide the user to sign in instead of erroring.
    var needsSetup: Bool { profiles.isEmpty && status == nil }
    /// The selected profile has no sync folder yet and no agent is answering: the UI offers
    /// Finish Setup instead of an agent error, read from the profile file since there is no status.
    var selectedProfileUnfinished: Bool {
        status == nil && profiles.contains { $0.profile_id == selectedProfileID && $0.sync_root == nil && !$0.isSignedOut }
    }
    /// The selected profile was signed out and keeps its setup (#544): a normal state, not an error.
    var selectedProfileSignedOut: Bool {
        status == nil && profiles.contains { $0.profile_id == selectedProfileID && $0.isSignedOut }
    }
    private func isSignedOut(_ pid: String) -> Bool {
        GdroxIPCClient.discoverProfiles().contains { $0.profile_id == pid && $0.isSignedOut }
    }
    @Published var selectedProfileID: String = "personal" {
        didSet {
            if oldValue != selectedProfileID {
                clearActiveProfileState()
            }
        }
    }
    @Published var status: ProfileStatusDTO?
    @Published var report: SyncPlanReportDTO?
    @Published var folderTree: [FolderTreeNodeDTO] = []
    /// Unsaved staged folder selection overrides (`folder_id -> effectiveIncluded`), applied only when the user clicks Save.
    @Published var stagedFolderSelections: [String: Bool]? = nil
    @Published var isSavingFolderSelections: Bool = false
    /// Why the last Save was refused; kept apart from `lastError`, which live polling clears.
    @Published var folderSaveError: String?
    @Published var activityLog: [ActivityItemDTO] = []
    @Published var heldItems: [HeldItemDTO] = []
    @Published var safetyHolds: [SafetyHoldDTO] = []
    /// Review Full List: every path of a hold, fetched on demand (#196).
    @Published var fullHoldPaths: [Int64: [String]] = [:]
    @Published var conflicts: [ConflictDTO] = []
    @Published var disambiguatedItems: [DisambiguatedItemDTO] = []
    @Published var sharedDrives: [SharedDriveDTO] = []
    @Published var settings: ProfileSettingsDTO?
    @Published var updateStatusMessage: String?
    @Published var availableUpdate: ReleaseManifestDTO?
    @Published var journalDays: Int = 45
    @Published var journalActionFilter: String = ""
    @Published var journalPathFilter: String = ""
    @Published var onboardingBusy: Bool = false
    /// Profiles whose agent is stopped while `gdrox config` or `profile remove` runs (indexing
    /// Drive can take minutes). Per profile, so other accounts stay usable meanwhile.
    @Published var busyProfiles: Set<String> = []
    var isGeneratingReport: Bool { busyProfiles.contains(selectedProfileID) }
    @Published var onboardingLog: String = ""
    @Published var lastError: String?
    /// Why the last sign-out failed; kept apart from `lastError`, which restarting the agent clears.
    @Published var signOutError: String?
    /// Shown in the dashboard header's status row; clears itself after a few seconds so the row
    /// goes back to the live sync phase.
    @Published var bannerMessage: String? {
        didSet {
            guard let msg = bannerMessage, msg != oldValue else { return }
            DispatchQueue.main.asyncAfter(deadline: .now() + 5) { [weak self] in
                if self?.bannerMessage == msg { self?.bannerMessage = nil }
            }
        }
    }
    @Published var isLoading: Bool = false
    @Published var isStartingAgent: Bool = false
    @Published var supervisorRegistered: Bool = false
    /// Tracks whether the Dashboard window is currently open; when closed, live polling
    /// only refreshes `status()` for the Menu Bar without querying heavy Dashboard tabs.
    var isDashboardVisible: Bool = false

    private let supervisorPlistName = "com.gdrox.supervisor.plist"
    /// Child `gdrox-agent` processes launched directly by `GdroxApp` (when `SMAppService`
    /// supervisor is not already running them). Cleaned up on app quit unless supervised.
    private var managedAgents: [String: Process] = [:]

    init() {
        refreshProfiles()
        refreshSupervisorState()
        ensureAgentsRunningForConfiguredProfiles()
        startLivePolling()
        startAttentionPolling()
        // Registered here, not when a window first appears: quitting before any window opened
        // must still stop the agents this app started (#196).
        NotificationCenter.default.addObserver(
            forName: NSApplication.willTerminateNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated { self?.stopManagedAgentsIfNotSupervised() }
        }
        // Refresh `l10n` when macOS language/region changes while set to System Default (#264).
        NotificationCenter.default.addObserver(
            forName: NSLocale.currentLocaleDidChangeNotification, object: nil, queue: .main
        ) { [weak self] _ in
            MainActor.assumeIsolated {
                guard let self, self.appLanguage == .system else { return }
                self.l10n = GdroxL10n(language: .system)
            }
        }
        AttentionNotifier.shared.onOpen = { [weak self] profileID, kind in
            guard let self, let item = self.attention.first(where: { $0.profileID == profileID && $0.kind.rawValue == kind })
            else { return }
            self.review(item)
        }
    }

    /// Opens the Dashboard on the view that resolves `item`.
    func review(_ item: AttentionItem) {
        selectedProfileID = item.profileID
        switch item.kind {
        case .safetyHold: dashboardTab = .safetyGate
        case .conflicts: dashboardTab = .conflicts
        case .rootUnavailable, .diskFull: dashboardTab = .status
        case .authRevoked:
            dashboardTab = .status
            onboardingProfileID = item.profileID
            showOnboarding = true
        }
        dashboardOpenRequest += 1
    }

    /// Polls every profile (not just the selected one) for items waiting on the user.
    private func startAttentionPolling() {
        Task { [weak self] in
            while !Task.isCancelled {
                guard let self else { return }
                await self.pollAttention()
                try? await Task.sleep(nanoseconds: 15_000_000_000)
            }
        }
    }

    private func pollAttention() async {
        let ids = profiles.map(\.profile_id)
        let fetched: [String: [AttentionItem]] = await Task.detached {
            var out: [String: [AttentionItem]] = [:]
            // Nothing waits on a signed-out profile, whoever signed it out.
            for p in GdroxIPCClient.discoverProfiles() where p.isSignedOut { out[p.profile_id] = [] }
            for pid in ids where out[pid] == nil {
                let client = GdroxIPCClient(profileID: pid)
                // Unreachable agent: keep the last known items rather than flapping notifications.
                guard let st = try? client.status() else { continue }
                let holds = st.pending_safety_holds > 0 ? ((try? client.safetyHolds()) ?? []) : []
                out[pid] = st.attentionItems(holds: holds)
            }
            return out
        }.value
        var next = attention.filter { ids.contains($0.profileID) && fetched[$0.profileID] == nil }
        for pid in ids {
            guard let items = fetched[pid] else { continue }
            next += items
            let (post, withdraw) = attentionTracker.update(profileID: pid, current: items)
            AttentionNotifier.shared.withdraw(ids: withdraw)
            AttentionNotifier.shared.post(post, l10n: l10n, namesProfile: namesProfiles)
        }
        if next != attention { attention = next }
    }

    /// True whenever the app is starting the agent, performing initial refresh, or executing a sync cycle.
    var liveActivityPhase: String? {
        if let st = status {
            if st.paused { return nil }
            if let phase = l10n.syncPhase(code: st.sync_phase_code, fallback: st.sync_phase) {
                return phase
            }
            if st.queue.active_transfers > 0 {
                return l10n.string("sync_phase.syncing_changes")
            }
            if st.last_sync_pst == nil && st.sync_mode != "Unconfigured" && st.sync_mode != "DryRunPendingReview" {
                return l10n.string("sync_phase.refreshing_initial_status")
            }
            return nil
        }
        if isStartingAgent || isLoading {
            return l10n.string("sync_phase.starting_agent")
        }
        return nil
    }

    /// Ensures a `gdrox-agent` process is running for every configured profile when the app
    /// starts, without ever duplicating an agent already started by `SMAppService` or CLI.
    func ensureAgentsRunningForConfiguredProfiles() {
        let configured = profiles.filter(\.runsAgent)
        guard !configured.isEmpty else { return }
        isStartingAgent = true
        for profile in configured {
            startAgentIfNotRunning(profileID: profile.profile_id, showFeedback: false)
        }
    }

    func startAgentForSelectedProfile() {
        let pid = selectedProfileID
        isStartingAgent = true
        bannerMessage = l10n.format("vm.banner.starting_agent", pid)
        lastError = nil
        startAgentIfNotRunning(profileID: pid, showFeedback: true)
    }

    /// This app's version and build, read once from its Info.plist (#272).
    let buildInfo = GdroxBuildInfo.main

    /// The selected profile's agent as the About tab last saw it (#235).
    @Published var aboutAgent: AgentVersionState = .checking

    /// Asks the selected profile's agent for its version: no connection is "not running", a
    /// connection without a good status reply is "not reachable" (#235).
    func refreshAboutAgent() {
        let pid = selectedProfileID
        aboutAgent = .checking
        Task { [weak self] in
            let state = await Task.detached {
                AgentVersionState.from(Result { try GdroxIPCClient(profileID: pid).status() })
            }.value
            guard let self, self.selectedProfileID == pid else { return }
            self.aboutAgent = state
        }
    }

    /// Set when the selected profile's agent is another build than this app (#272).
    var agentBuildWarning: String? {
        guard let status else { return nil }
        return l10n.agentBuildWarning(app: buildInfo, agentBuild: status.agent_build)
    }

    /// Stops the selected profile's agent and starts this app's build of it (#272). With the
    /// Supervisor running, it may start the agent first; either way the lock keeps it to one.
    func restartAgent() {
        let pid = selectedProfileID
        isStartingAgent = true
        lastError = nil
        bannerMessage = l10n.format("vm.banner.restarting_agent", pid)
        Task { [weak self] in
            await Task.detached {
                try? GdroxIPCClient(profileID: pid).shutdown()
            }.value
            // Stopping can wait on a running scan, so give it a minute; starting while the old
            // agent still runs would only report "already running" and leave none once it exits.
            var stopped = false
            for _ in 0..<240 {
                let managedRunning = self?.managedAgents[pid]?.isRunning ?? false
                let stillListening = await Task.detached { GdroxIPCClient(profileID: pid).ping() }.value
                if !stillListening && !managedRunning { stopped = true; break }
                try? await Task.sleep(nanoseconds: 250_000_000)
            }
            guard stopped else {
                guard let self else { return }
                self.isStartingAgent = false
                self.bannerMessage = nil
                self.lastError = self.l10n.format("vm.error.agent_stop_timeout", pid)
                return
            }
            self?.startAgentIfNotRunning(profileID: pid, showFeedback: true)
            await Self.waitForAgent(profileID: pid)
            self?.refreshAboutAgent()
        }
    }

    private func startAgentIfNotRunning(profileID pid: String, showFeedback: Bool) {
        // Signed out: no agent until the next sign-in (#544).
        guard !isSignedOut(pid) else {
            isStartingAgent = false
            return
        }
        if let existing = managedAgents[pid], existing.isRunning {
            if showFeedback {
                bannerMessage = l10n.format("vm.banner.agent_already_running", pid)
                refreshAll()
            }
            return
        }

        Task { [weak self] in
            let alreadyListening = await Task.detached {
                GdroxIPCClient(profileID: pid).ping()
            }.value
            guard let self else { return }
            if alreadyListening {
                self.isStartingAgent = false
                if showFeedback {
                    self.bannerMessage = self.l10n.format("vm.banner.connected_agent", pid)
                }
                self.refreshAll()
                return
            }
            do {
                guard let proc = try Self.spawnProfileAgent(profileID: pid) else {
                    self.isStartingAgent = false
                    if showFeedback {
                        self.lastError = self.l10n.string("vm.error.missing_agent_binary")
                    }
                    return
                }
                self.managedAgents[pid] = proc
                if showFeedback {
                    self.bannerMessage = self.l10n.format("vm.banner.started_agent", pid)
                }
                // Poll rapidly until the newly spawned agent binds its Unix socket (up to ~12s).
                Task { [weak self] in
                    for _ in 0..<25 {
                        try? await Task.sleep(nanoseconds: 500_000_000)
                        let ready = await Task.detached { GdroxIPCClient(profileID: pid).ping() }.value
                        if ready {
                            self?.isStartingAgent = false
                            self?.refreshAll()
                            return
                        }
                    }
                    self?.isStartingAgent = false
                    self?.refreshAll()
                }
            } catch {
                self.isStartingAgent = false
                if showFeedback {
                    self.lastError = self.l10n.format("vm.error.start_agent_failed", error.localizedDescription)
                }
            }
        }
    }

    /// Cleanly terminates any `gdrox-agent` children spawned directly by `GdroxApp` on app quit
    /// (leaving `SMAppService`-supervised or externally started agents untouched).
    func stopManagedAgentsIfNotSupervised() {
        refreshSupervisorState()
        guard !supervisorRegistered else { return }
        for (_, proc) in managedAgents where proc.isRunning {
            proc.terminate()
        }
        let deadline = Date().addingTimeInterval(2.0)
        while Date() < deadline && managedAgents.values.contains(where: \.isRunning) {
            Thread.sleep(forTimeInterval: 0.05)
        }
        managedAgents.removeAll()
    }

    /// Continuously polls `gdrox-agent` status so the Dashboard and Menu Bar reflect live
    /// queue counts, byte progress, and new journal entries without manual refreshes.
    private func startLivePolling() {
        Task { [weak self] in
            while !Task.isCancelled {
                guard let self else { return }
                let isBusy = self.isStartingAgent
                    || self.status?.sync_phase != nil
                    || (self.status?.queue.active_transfers ?? 0) > 0
                    || (self.status?.queue.queued_downloads ?? 0) > 0
                    || (self.status?.queue.queued_uploads ?? 0) > 0
                let delayNs: UInt64 = isBusy ? 800_000_000 : 4_000_000_000
                try? await Task.sleep(nanoseconds: delayNs)
                if Task.isCancelled { return }
                await self.pollLiveStatus()
            }
        }
    }

    private func pollLiveStatus() async {
        let pid = selectedProfileID
        let prev = status
        let dashboardVisible = isDashboardVisible
        let hasTree = !folderTree.isEmpty
        let jDays = journalDays
        let jAction = journalActionFilter.isEmpty ? nil : journalActionFilter
        let jPath = journalPathFilter.isEmpty ? nil : journalPathFilter

        let result: Result<
            (
                ProfileStatusDTO,
                [ActivityItemDTO]?,
                [HeldItemDTO]?,
                [SafetyHoldDTO]?,
                [ConflictDTO]?,
                [DisambiguatedItemDTO]?,
                [FolderTreeNodeDTO]?,
                FolderPendingDTO?
            ),
            Error
        > = await Task.detached { [pid, prev, dashboardVisible, hasTree, jDays, jAction, jPath] in
            let client = GdroxIPCClient(profileID: pid)
            do {
                let st = try client.status()
                let plan = DashboardPollPlan.compute(
                    prev: prev,
                    next: st,
                    isDashboardVisible: dashboardVisible,
                    hasFolderTree: hasTree
                )
                let logs = plan.fetchActivityLog
                    ? (try? client.activityLog(days: jDays, action: jAction, pathContains: jPath, limit: 150))
                    : nil
                let held = plan.fetchHolding ? (try? client.holdingList()) : nil
                let holds = plan.fetchSafetyHolds ? (try? client.safetyHolds()) : nil
                let conflicts = plan.fetchConflicts ? (try? client.conflicts()) : nil
                let disamb = plan.fetchDisambiguated ? (try? client.disambiguatedItems()) : nil
                let tree = plan.fetchFolderTree ? (try? client.folderTree()) : nil
                let pending = plan.fetchFolderPending ? (try? client.folderPending()) : nil
                return .success((st, logs, held, holds, conflicts, disamb, tree, pending))
            } catch {
                return .failure(error)
            }
        }.value

        // Ignore stale poll if user switched profiles mid-flight.
        guard pid == selectedProfileID else { return }

        switch result {
        case let .success((st, logs, held, holds, conflicts, disamb, tree, pending)):
            self.isStartingAgent = false
            self.status = st
            self.lastError = nil
            if let logs { self.activityLog = logs }
            if let held { self.heldItems = held }
            if let holds { self.safetyHolds = holds }
            if let conflicts { self.conflicts = conflicts }
            if let disamb { self.disambiguatedItems = disamb }
            if let tree, tree != self.folderTree {
                self.folderTree = tree
            } else if let pending, !self.folderTree.isEmpty {
                let merged = FolderTreeNodeDTO.applyingPending(pending, to: self.folderTree)
                if merged != self.folderTree {
                    self.folderTree = merged
                }
            }
        case .failure:
            // Only clear status if the agent actually disconnected; preserve any user action error.
            self.status = nil
        }
    }

    /// Lightweight refresh used when opening the Menu Bar popover while the Dashboard is closed.
    func refreshStatusOnly() {
        refreshProfiles()
        let pid = selectedProfileID
        Task { [weak self] in
            let st = await Task.detached {
                try? GdroxIPCClient(profileID: pid).status()
            }.value
            guard let self, self.selectedProfileID == pid else { return }
            if let st {
                self.isStartingAgent = false
                self.status = st
                self.lastError = nil
            }
        }
    }

    func refreshProfiles() {
        profiles = GdroxIPCClient.discoverProfiles()
        if let first = profiles.first, !profiles.contains(where: { $0.profile_id == selectedProfileID }) {
            selectedProfileID = first.profile_id
        }
    }

    func refreshSupervisorState() {
        let svc = SMAppService.agent(plistName: supervisorPlistName)
        supervisorRegistered = (svc.status == .enabled)
    }

    func toggleSupervisor(enable: Bool) {
        let svc = SMAppService.agent(plistName: supervisorPlistName)
        do {
            if enable {
                try svc.register()
                bannerMessage = l10n.string("vm.banner.supervisor_registered")
            } else {
                try svc.unregister()
                bannerMessage = l10n.string("vm.banner.supervisor_unregistered")
            }
            refreshSupervisorState()
        } catch {
            lastError = l10n.format("vm.error.smappservice", error.localizedDescription)
        }
    }

    /// Clears all per-profile UI state immediately on profile switch so stale data from
    /// another profile can never be displayed or acted on while the new profile loads.
    private func clearActiveProfileState() {
        status = nil
        report = nil
        folderTree = []
        stagedFolderSelections = nil
        isSavingFolderSelections = false
        folderSaveError = nil
        signOutError = nil
        activityLog = []
        heldItems = []
        safetyHolds = []
        fullHoldPaths = [:]
        conflicts = []
        disambiguatedItems = []
        sharedDrives = []
        settings = nil
        lastError = nil
        bannerMessage = nil
    }

    func refreshAll() {
        refreshProfiles()
        let pid = selectedProfileID
        let jDays = journalDays
        let jAction = journalActionFilter.isEmpty ? nil : journalActionFilter
        let jPath = journalPathFilter.isEmpty ? nil : journalPathFilter
        isLoading = true
        lastError = nil
        // A report is not kept across app launches or agent restarts: fetch it again so the
        // dry-run can be reviewed and approved.
        let needReport = report == nil

        Task.detached { [pid, jDays, jAction, jPath, needReport] in
            let client = GdroxIPCClient(profileID: pid)
            do {
                let st = try client.status()
                let tree = (try? client.folderTree()) ?? []
                let logs = (try? client.activityLog(days: jDays, action: jAction, pathContains: jPath, limit: 150)) ?? []
                let held = (try? client.holdingList()) ?? []
                let holds = (try? client.safetyHolds()) ?? []
                let conflicts = (try? client.conflicts()) ?? []
                let disamb = (try? client.disambiguatedItems()) ?? []
                let drives = (try? client.sharedDrives()) ?? []
                let sets = try? client.getSettings()
                let rep = needReport && st.sync_mode == "DryRunPendingReview" ? try? client.report() : nil
                await MainActor.run {
                    guard self.selectedProfileID == pid else { return }
                    self.isStartingAgent = false
                    self.status = st
                    if let rep { self.report = rep }
                    self.folderTree = tree
                    self.activityLog = logs
                    self.heldItems = held
                    self.safetyHolds = holds
                    self.conflicts = conflicts
                    self.disambiguatedItems = disamb
                    self.sharedDrives = drives
                    if let sets { self.settings = sets }
                    self.isLoading = false
                }
            } catch {
                await MainActor.run {
                    guard self.selectedProfileID == pid else { return }
                    self.status = nil
                    self.bannerMessage = nil
                    self.lastError = self.isStartingAgent || self.selectedProfileUnfinished || self.selectedProfileSignedOut
                        || self.isGeneratingReport
                        ? nil : self.l10n.errorDescription(error)
                    self.isLoading = false
                }
            }
        }
    }

    func applyJournalFilters() {
        let pid = selectedProfileID
        let jDays = journalDays
        let jAction = journalActionFilter.isEmpty ? nil : journalActionFilter
        let jPath = journalPathFilter.isEmpty ? nil : journalPathFilter
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let logs = try client.activityLog(days: jDays, action: jAction, pathContains: jPath, limit: 200)
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.activityLog = logs
            }
        }
    }

    func togglePause() {
        let pid = selectedProfileID
        let shouldResume = status?.paused == true
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let updated = shouldResume ? try client.resume() : try client.pause()
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.status = updated
                self.bannerMessage = self.l10n.string(updated.paused ? "vm.banner.sync_paused" : "vm.banner.sync_resumed")
            }
        }
    }

    func syncNow() {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let updated = try client.syncNow()
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.status = updated
                self.bannerMessage = self.l10n.string("vm.banner.sync_triggered")
            }
        }
    }

    func loadDryRunReport() {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let rep = try client.report()
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.report = rep
            }
        }
    }

    func approveInitialReport(enableWrite: Bool) {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let updated = try client.approve(enableWrite: enableWrite)
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.status = updated
                let modeLabel = self.l10n.syncMode(updated.sync_mode)
                self.bannerMessage = updated.paused
                    ? self.l10n.format("vm.banner.approved_paused", modeLabel)
                    : self.l10n.format("vm.banner.approved_mode", modeLabel)
            }
        }
    }

    /// Effective `folder_id -> included` map combining saved rules with any unsaved local checkbox edits.
    var effectiveFolderSelections: [String: Bool] {
        var base = FolderTreeNodeDTO.effectiveIncludedMap(folderTree)
        if let staged = stagedFolderSelections {
            for (k, v) in staged where base[k] != nil {
                base[k] = v
            }
        }
        return base
    }

    /// Set of folder IDs whose staged selection differs from the currently saved server state.
    var unsavedChangedFolderIDs: Set<String> {
        guard stagedFolderSelections != nil else { return [] }
        return FolderTreeNodeDTO.changedFolderIDs(
            roots: folderTree,
            desiredIncluded: effectiveFolderSelections
        )
    }

    /// Minimal rule diff to send to `gdrox-agent` when the user clicks Save.
    var pendingFolderSelectionDiff: [FolderSelectionChangeDTO] {
        guard stagedFolderSelections != nil else { return [] }
        return FolderTreeNodeDTO.computeSelectionDiff(
            roots: folderTree,
            desiredIncluded: effectiveFolderSelections
        )
    }

    var hasUnsavedFolderChanges: Bool {
        !unsavedChangedFolderIDs.isEmpty
    }

    /// Stages a tri-state checkbox toggle locally without applying to `gdrox-agent` yet.
    /// Does nothing if the target folder is currently `.partial` (derived from subfolders).
    func toggleFolderCheckbox(folderID: String) {
        let current = effectiveFolderSelections
        let updated = FolderTreeNodeDTO.toggleFolderSelection(
            folderID: folderID,
            roots: folderTree,
            currentEffective: current
        )
        guard updated != current else { return }
        folderSaveError = nil
        if FolderTreeNodeDTO.changedFolderIDs(roots: folderTree, desiredIncluded: updated).isEmpty {
            stagedFolderSelections = nil
        } else {
            stagedFolderSelections = updated
        }
    }

    /// Stages every folder as included or excluded; applied on Save like single toggles.
    func setAllFolders(included: Bool) {
        let all = effectiveFolderSelections.mapValues { _ in included }
        folderSaveError = nil
        stagedFolderSelections =
            FolderTreeNodeDTO.changedFolderIDs(roots: folderTree, desiredIncluded: all).isEmpty ? nil : all
    }

    func cancelFolderSelectionChanges() {
        stagedFolderSelections = nil
        folderSaveError = nil
        bannerMessage = nil
    }

    func saveFolderSelectionChanges() {
        let changes = pendingFolderSelectionDiff
        guard !changes.isEmpty else {
            stagedFolderSelections = nil
            return
        }
        let pid = selectedProfileID
        isSavingFolderSelections = true
        folderSaveError = nil
        Task { [weak self] in
            let result = await Task.detached {
                Result { try GdroxIPCClient(profileID: pid).applyFolderSelections(changes) }
            }.value
            guard let self, self.selectedProfileID == pid else { return }
            switch result {
            case .success(let res):
                self.isSavingFolderSelections = false
                self.stagedFolderSelections = nil
                self.bannerMessage = self.l10n.agentMessage(res.message, fallback: res.text)
                self.refreshAll()
            case .failure(let error):
                self.isSavingFolderSelections = false
                // The agent's refusal already reads as a sentence; drop the "Agent error:" prefix.
                self.folderSaveError = self.l10n.agentErrorBody(error)
                self.refreshAll()
            }
        }
    }

    func restoreHeldItem(id: Int64) {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let res = try client.restoreHolding(id: id)
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.bannerMessage = self.l10n.agentMessage(res.message, fallback: res.text)
                self.refreshAll()
            }
        }
    }

    func deleteHeldItem(id: Int64) {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let res = try client.deleteHolding(id: id)
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.bannerMessage = self.l10n.agentMessage(res.message, fallback: res.text)
                self.refreshAll()
            }
        }
    }

    func emptyHolding() {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let res = try client.emptyHolding()
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.bannerMessage = self.l10n.agentMessage(res.message, fallback: res.text)
                self.refreshAll()
            }
        }
    }

    func resolveSafetyHold(id: Int64, approve: Bool) {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let res = approve ? try client.approveSafetyHold(id: id) : try client.restoreSafetyHold(id: id)
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.bannerMessage = self.l10n.agentMessage(res.message, fallback: res.text)
                self.refreshAll()
            }
        }
    }

    func resolveConflict(id: Int64, resolution: String) {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let res = try client.resolveConflict(id: id, resolution: resolution)
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.bannerMessage = self.l10n.agentMessage(res.message, fallback: res.text)
                self.refreshAll()
            }
        }
    }

    func renameDisambiguated(fileID: String, newName: String) {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let res = try client.renameDisambiguated(fileID: fileID, newName: newName)
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.bannerMessage = self.l10n.agentMessage(res.message, fallback: res.text)
                self.refreshAll()
            }
        }
    }

    func toggleSharedDrive(driveID: String, enabled: Bool) {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let res = try client.enableSharedDrive(driveID: driveID, enabled: enabled)
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.bannerMessage = self.l10n.agentMessage(res.message, fallback: res.text)
                self.refreshAll()
            }
        }
    }

    func pollSharedDriveNow(driveID: String) {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let res = try client.pollSharedDriveNow(driveID: driveID)
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.bannerMessage = self.l10n.agentMessage(res.message, fallback: res.text)
                self.refreshAll()
            }
        }
    }

    func checkForUpdates(
        manifestURLString: String = "https://github.com/gdrox-app/Gdrox/releases/latest/download/update-manifest.json"
    ) {
        // No made-up version: an unbundled build doesn't know its own, so it can't compare (#235).
        guard let currentVersion = buildInfo.version else {
            updateStatusMessage = l10n.string("vm.update.no_version")
            return
        }
        updateStatusMessage = l10n.string("vm.update.checking")
        availableUpdate = nil
        Task.detached { [manifestURLString, currentVersion] in
            do {
                var bodies: [Data] = []
                for urlString in [manifestURLString, manifestURLString + ".sig"] {
                    let url = try UpdateManifestValidator.validateDownloadURL(urlString)
                    bodies.append(try await UpdateManifestValidator.fetch(url))
                }
                let upgrade = try UpdateManifestValidator.evaluateSigned(
                    currentVersion: currentVersion,
                    manifestData: bodies[0],
                    signatureData: bodies[1]
                )
                await MainActor.run {
                    if let upgrade, !UpdateManifestValidator.meetsMinimumMacOS(upgrade.min_macos_version) {
                        // A release this Mac can't run is not offered (#197).
                        self.updateStatusMessage = self.l10n.format(
                            "vm.update.needs_macos",
                            upgrade.version,
                            upgrade.min_macos_version ?? "?",
                            currentVersion
                        )
                    } else if let upgrade {
                        self.availableUpdate = upgrade
                        self.updateStatusMessage = self.l10n.format("vm.update.available", upgrade.version, currentVersion)
                    } else {
                        self.updateStatusMessage = self.l10n.format("vm.update.up_to_date", currentVersion)
                    }
                }
            } catch {
                await MainActor.run {
                    self.updateStatusMessage = self.l10n.format("vm.update.check_failed", self.l10n.errorDescription(error))
                }
            }
        }
    }

    /// Downloads the release named by the signed manifest, checks its SHA-256, and shows it in
    /// Finder in ~/Downloads. Installing stays the user's step (#196).
    func downloadUpdate(_ manifest: ReleaseManifestDTO) {
        updateStatusMessage = l10n.format("vm.update.downloading", manifest.version)
        Task.detached { [manifest] in
            do {
                let url = try UpdateManifestValidator.validateDownloadURL(manifest.download_url)
                let data = try await UpdateManifestValidator.fetch(url)
                try UpdateManifestValidator.verifyArtifact(data, sha256: manifest.sha256)
                let downloads = try FileManager.default.url(
                    for: .downloadsDirectory, in: .userDomainMask, appropriateFor: nil, create: true)
                var dest = downloads.appendingPathComponent(url.lastPathComponent)
                var n = 1
                while FileManager.default.fileExists(atPath: dest.path) {
                    n += 1
                    let base = url.deletingPathExtension().lastPathComponent
                    dest = downloads.appendingPathComponent("\(base) \(n).\(url.pathExtension)")
                }
                try data.write(to: dest, options: .withoutOverwriting)
                await MainActor.run {
                    self.updateStatusMessage = self.l10n.format("vm.update.downloaded", manifest.version, dest.lastPathComponent)
                    NSWorkspace.shared.activateFileViewerSelecting([dest])
                }
            } catch {
                await MainActor.run {
                    self.updateStatusMessage = self.l10n.format("vm.update.download_failed", self.l10n.errorDescription(error))
                }
            }
        }
    }

    func saveSettings(
        pauseOnMetered: Bool,
        maxDownloadKBps: UInt64?,
        maxUploadKBps: UInt64?,
        timezone: String?,
        debugAPILogging: Bool
    ) {
        let pid = selectedProfileID
        let dlBytes = maxDownloadKBps.flatMap { $0 > 0 ? $0 * 1024 : nil }
        let ulBytes = maxUploadKBps.flatMap { $0 > 0 ? $0 * 1024 : nil }
        let trimmedTZ = timezone?.trimmingCharacters(in: .whitespacesAndNewlines)
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let updated = try client.updateSettings(
                pauseOnMetered: pauseOnMetered,
                maxDownloadBytesPerSec: dlBytes,
                maxUploadBytesPerSec: ulBytes,
                timezone: (trimmedTZ?.isEmpty == false) ? trimmedTZ : nil,
                debugAPILogging: debugAPILogging
            )
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.settings = updated
                self.bannerMessage = self.l10n.string("vm.banner.settings_updated")
                self.refreshAll()
            }
        }
    }

    func runOnboardingSignIn(profileID pid: String) {
        onboardingBusy = true
        onboardingLog = profileMessage("vm.onboarding.opening_browser", pid)
        lastError = nil
        let wasSignedOut = isSignedOut(pid)
        Task.detached { [pid] in
            do {
                let output = try Self.runGdroxCLI(args: ["auth", "login", "--profile", pid])
                if wasSignedOut {
                    await self.startAgentAfterSignIn(profileID: pid)
                }
                // Signing a revoked profile back in: its agent is still running, paused. Resuming
                // makes it load the new credentials from the Keychain and sync again.
                let client = GdroxIPCClient(profileID: pid)
                if let st = try? client.status(), st.pause_reason == "auth_revoked_paused" {
                    _ = try? client.resume()
                }
                await MainActor.run {
                    self.onboardingBusy = false
                    self.refreshProfiles()
                    self.onboardingLog = output.isEmpty ? self.profileMessage("vm.onboarding.signed_in", pid) : output
                    self.selectedProfileID = pid
                }
            } catch {
                await MainActor.run {
                    self.onboardingBusy = false
                    self.onboardingLog = self.l10n.format("vm.onboarding.sign_in_failed", self.l10n.errorDescription(error))
                }
            }
        }
    }

    func runOnboardingServiceAccountSignIn(profileID pid: String, keyPath: String, subject: String) {
        let trimmedKeyPath = keyPath.trimmingCharacters(in: .whitespacesAndNewlines)
        let trimmedSubject = subject.trimmingCharacters(in: .whitespacesAndNewlines)
        let wasSignedOut = isSignedOut(pid)
        onboardingBusy = true
        onboardingLog = profileMessage("vm.onboarding.sa_authenticating", pid)
        lastError = nil
        Task.detached { [pid, trimmedKeyPath, trimmedSubject] in
            // The CLI needs the agent lock to save the key (#152): stop the agent, then start
            // it again and resume it if the old sign-in had been revoked. A failed sign-in
            // starts it again too, so the account that was syncing keeps syncing (#260).
            let wasRunning = GdroxIPCClient(profileID: pid).ping()
            do {
                var args = [
                    "auth", "login",
                    "--profile", pid,
                    "--service-account-key", trimmedKeyPath,
                ]
                if !trimmedSubject.isEmpty {
                    args.append(contentsOf: ["--subject", trimmedSubject])
                }
                let output = try await Self.runGdroxCLIWithAgentStopped(profileID: pid, args: args)
                if wasRunning {
                    await MainActor.run { self.startAgentIfNotRunning(profileID: pid, showFeedback: false) }
                    await Self.waitForAgent(profileID: pid)
                    let client = GdroxIPCClient(profileID: pid)
                    if let st = try? client.status(), st.pause_reason == "auth_revoked_paused" {
                        _ = try? client.resume()
                    }
                } else if wasSignedOut {
                    await self.startAgentAfterSignIn(profileID: pid)
                }
                await MainActor.run {
                    self.onboardingBusy = false
                    self.refreshProfiles()
                    self.onboardingLog = output.isEmpty ? self.profileMessage("vm.onboarding.sa_signed_in", pid) : output
                    self.selectedProfileID = pid
                }
            } catch {
                if wasRunning {
                    await MainActor.run { self.startAgentIfNotRunning(profileID: pid, showFeedback: false) }
                }
                await MainActor.run {
                    self.onboardingBusy = false
                    self.onboardingLog = self.l10n.format("vm.onboarding.sa_failed", self.l10n.errorDescription(error))
                }
            }
        }
    }

    /// Starts the agent again once a signed-out profile is signed in; one that had been revoked
    /// before the sign-out is resumed, as after any other sign-in.
    private func startAgentAfterSignIn(profileID pid: String) async {
        refreshProfiles()
        guard profiles.contains(where: { $0.profile_id == pid && $0.runsAgent }) else { return }
        startAgentIfNotRunning(profileID: pid, showFeedback: false)
        await Self.waitForAgent(profileID: pid)
        await Task.detached {
            let client = GdroxIPCClient(profileID: pid)
            if let st = try? client.status(), st.pause_reason == "auth_revoked_paused" {
                _ = try? client.resume()
            }
        }.value
    }

    /// Stops the profile's agent and deletes its Keychain credentials; settings, sync database
    /// and files stay (#544). If that fails, the account goes back to syncing.
    func signOut(profileID pid: String) {
        busyProfiles.insert(pid)
        lastError = nil
        signOutError = nil
        Task.detached { [pid] in
            do {
                _ = try await Self.runGdroxCLIWithAgentStopped(profileID: pid, args: ["auth", "logout", "--profile", pid])
                await MainActor.run {
                    self.busyProfiles.remove(pid)
                    self.managedAgents[pid] = nil
                    AttentionNotifier.shared.withdraw(ids: self.attentionTracker.forget(profileID: pid))
                    self.attention.removeAll { $0.profileID == pid }
                    self.refreshProfiles()
                    if self.selectedProfileID == pid {
                        self.clearActiveProfileState()
                    }
                }
            } catch {
                await MainActor.run {
                    self.busyProfiles.remove(pid)
                    self.signOutError = self.l10n.format("vm.error.sign_out_failed", self.l10n.errorDescription(error))
                    self.startAgentIfNotRunning(profileID: pid, showFeedback: false)
                }
            }
        }
    }

    /// Opens the sign-in sheet on the selected profile, to sign in or choose its sync folder.
    func finishSetup() {
        onboardingProfileID = selectedProfileID
        showOnboarding = true
    }

    /// Saves the sync folder only (fast); the dry-run report is generated later from the dashboard,
    /// since indexing a large Drive can take long. The account starts paused.
    func runOnboardingConfigure(profileID pid: String, syncRoot: String) {
        onboardingBusy = true
        onboardingLog = l10n.string("vm.onboarding.saving_folder")
        Task.detached { [pid, syncRoot] in
            do {
                _ = try await Self.runGdroxCLIWithAgentStopped(
                    profileID: pid, args: ["config", "--profile", pid, "--root", syncRoot, "--skip-report"])
                await MainActor.run {
                    self.onboardingBusy = false
                    self.onboardingLog = self.l10n.string("vm.onboarding.folder_saved")
                    self.selectedProfileID = pid
                    self.startAgentIfNotRunning(profileID: pid, showFeedback: false)
                    self.refreshAll()
                }
            } catch {
                await MainActor.run {
                    self.onboardingBusy = false
                    self.onboardingLog = self.l10n.format("vm.onboarding.config_failed", self.l10n.errorDescription(error))
                }
            }
        }
    }

    /// Indexes Drive and builds the dry-run report for the selected profile's saved folder, then
    /// shows it. Keeps folder selections made in the Folders tab.
    func generateDryRunReport() {
        let pid = selectedProfileID
        guard let root = status?.sync_root ?? profiles.first(where: { $0.profile_id == pid })?.sync_root else { return }
        busyProfiles.insert(pid)
        lastError = nil
        Task.detached { [pid, root] in
            do {
                _ = try await Self.runGdroxCLIWithAgentStopped(
                    profileID: pid, args: ["config", "--profile", pid, "--root", root])
                await MainActor.run { self.startAgentIfNotRunning(profileID: pid, showFeedback: false) }
                await Self.waitForAgent(profileID: pid)
                await MainActor.run {
                    self.busyProfiles.remove(pid)
                    // The user may have switched accounts meanwhile: show nothing on the wrong one (#196).
                    guard self.selectedProfileID == pid else { return }
                    self.refreshAll()
                    self.loadDryRunReport()
                }
            } catch {
                await MainActor.run {
                    self.busyProfiles.remove(pid)
                    self.startAgentIfNotRunning(profileID: pid, showFeedback: false)
                    self.lastError = self.profileMessage("vm.error.dry_run_failed", pid, [self.l10n.errorDescription(error)])
                }
            }
        }
    }

    /// Moves the selected profile to another local folder. What was synced is forgotten, the
    /// account goes back to dry-run review and is paused until the user resumes it.
    func changeSyncFolder(to root: String) {
        let pid = selectedProfileID
        busyProfiles.insert(pid)
        lastError = nil
        Task.detached { [pid, root] in
            do {
                _ = try await Self.runGdroxCLIWithAgentStopped(
                    profileID: pid, args: ["config", "--profile", pid, "--root", root, "--skip-report"])
                await MainActor.run {
                    self.busyProfiles.remove(pid)
                    self.startAgentIfNotRunning(profileID: pid, showFeedback: false)
                    guard self.selectedProfileID == pid else { return }
                    self.report = nil
                    self.bannerMessage = self.l10n.string("vm.banner.folder_changed")
                }
            } catch {
                await MainActor.run {
                    self.busyProfiles.remove(pid)
                    self.lastError = self.profileMessage("vm.error.change_folder_failed", pid, [self.l10n.errorDescription(error)])
                    self.startAgentIfNotRunning(profileID: pid, showFeedback: false)
                }
            }
        }
    }

    /// Stops the profile's agent and deletes its settings, database and Keychain credentials.
    /// Files in the sync folder stay.
    func removeAccount(profileID pid: String) {
        busyProfiles.insert(pid)
        lastError = nil
        Task.detached { [pid] in
            do {
                _ = try await Self.runGdroxCLIWithAgentStopped(profileID: pid, args: ["profile", "remove", "--profile", pid])
                await MainActor.run {
                    self.busyProfiles.remove(pid)
                    self.managedAgents[pid] = nil
                    // Its delivered notifications and badge items go with it (#196).
                    AttentionNotifier.shared.withdraw(ids: self.attentionTracker.forget(profileID: pid))
                    self.attention.removeAll { $0.profileID == pid }
                    if self.selectedProfileID == pid {
                        self.status = nil
                        self.report = nil
                    }
                    let removed = self.profileMessage("vm.banner.account_removed", pid)
                    self.refreshProfiles()
                    self.bannerMessage = removed
                    self.refreshAll()
                }
            } catch {
                await MainActor.run {
                    self.busyProfiles.remove(pid)
                    self.lastError = self.l10n.format("vm.error.remove_account_failed", self.l10n.errorDescription(error))
                }
            }
        }
    }

    /// Runs a `gdrox` command that needs the profile lock, which a running agent holds: asks the
    /// agent to exit, then retries while it releases the lock.
    private nonisolated static func runGdroxCLIWithAgentStopped(profileID pid: String, args: [String]) async throws -> String {
        // Keeps the Supervisor from starting the agent again while the command runs (#152).
        GdroxAgentFiles.beginMaintenance(profileID: pid)
        defer { GdroxAgentFiles.endMaintenance(profileID: pid) }
        let client = GdroxIPCClient(profileID: pid)
        if client.ping() {
            try? client.shutdown()
        }
        for attempt in 1...20 {
            do {
                return try runGdroxCLI(args: args)
            } catch let error where attempt < 20
                && error.localizedDescription.contains("locked by a running gdrox-agent") {
                try await Task.sleep(nanoseconds: 250_000_000)
            }
        }
        throw GdroxIPCError.ioFailed(GdroxL10n.current.profileMessage(
            "vm.error.profile_locked", pid,
            named: AccountRules.namesProfiles(GdroxIPCClient.discoverProfiles())))
    }

    /// Agent start can take a while (Keychain access); waits up to a minute for its socket.
    private nonisolated static func waitForAgent(profileID pid: String) async {
        for _ in 0..<120 {
            if GdroxIPCClient(profileID: pid).ping() { return }
            try? await Task.sleep(nanoseconds: 500_000_000)
        }
    }

    private nonisolated static func findBinary(_ name: String) -> URL? {
        let fm = FileManager.default
        if let bundleBin = Bundle.main.executableURL?.deletingLastPathComponent().appendingPathComponent(name),
           fm.isExecutableFile(atPath: bundleBin.path) {
            return bundleBin
        }
        let cwd = URL(fileURLWithPath: fm.currentDirectoryPath)
        for rel in [
            "target/release/\(name)",
            "target/debug/\(name)",
            "../target/release/\(name)",
            "../target/debug/\(name)",
        ] {
            let cand = cwd.appendingPathComponent(rel).standardizedFileURL
            if fm.isExecutableFile(atPath: cand.path) {
                return cand
            }
        }
        for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
            let cand = URL(fileURLWithPath: dir).appendingPathComponent(name)
            if fm.isExecutableFile(atPath: cand.path) {
                return cand
            }
        }
        return nil
    }

    private nonisolated static func runGdroxCLI(args: [String]) throws -> String {
        guard let bin = findBinary("gdrox") else {
            throw GdroxIPCError.ioFailed(GdroxL10n.current.string("vm.error.missing_cli_binary"))
        }
        // Read before the command runs: `profile remove` changes the count.
        let profiles = GdroxIPCClient.discoverProfiles()
        let (status, raw) = try GdroxIPCClient.runCapturingOutput(executableURL: bin, arguments: args)
        let text = AccountRules.cliOutput(raw, profiles: profiles)
        if status != 0 {
            throw GdroxIPCError.agentError(
                text.isEmpty ? GdroxL10n.current.format("vm.error.cli_exited", Int64(status)) : text
            )
        }
        return text
    }

    @discardableResult
    private static func spawnProfileAgent(profileID: String) throws -> Process? {
        guard let bin = findBinary("gdrox-agent") else { return nil }
        let proc = Process()
        proc.executableURL = bin
        proc.arguments = ["--profile", profileID]

        let log = GdroxAgentFiles.openAgentLog(profileID: profileID)
        proc.standardOutput = log ?? FileHandle.nullDevice
        proc.standardError = log ?? FileHandle.nullDevice
        try proc.run()
        return proc
    }

    func setWriteMode(enabled: Bool) {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let client = GdroxIPCClient(profileID: pid)
            let updated = try client.setWriteMode(enabled: enabled)
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.status = updated
                self.bannerMessage = self.l10n.string(enabled ? "vm.banner.write_mode_enabled" : "vm.banner.read_only_enabled")
            }
        }
    }

    func loadFullHoldPaths(id: Int64) {
        let pid = selectedProfileID
        runAgentAction(forProfile: pid) {
            let paths = try GdroxIPCClient(profileID: pid).safetyHoldPaths(id: id)
            await MainActor.run {
                guard self.selectedProfileID == pid else { return }
                self.fullHoldPaths[id] = paths
            }
        }
    }

    private func runAgentAction(forProfile pid: String, _ work: @escaping @Sendable () async throws -> Void) {
        isLoading = true
        lastError = nil
        bannerMessage = nil
        Task.detached { [pid] in
            do {
                try await work()
                await MainActor.run {
                    guard self.selectedProfileID == pid else { return }
                    self.isLoading = false
                }
            } catch {
                await MainActor.run {
                    guard self.selectedProfileID == pid else { return }
                    self.bannerMessage = nil
                    self.lastError = self.l10n.errorDescription(error)
                    self.isLoading = false
                }
            }
        }
    }
}
