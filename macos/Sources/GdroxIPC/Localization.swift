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

/// User-selectable UI language for the Gdrox macOS app (#264).
///
/// Defaults to `.system`, which follows macOS's `Locale.preferredLanguages` (matching the
/// first supported language in priority order and falling back to English). Explicit choices
/// override the OS language immediately without restarting the app.
public enum AppLanguage: String, CaseIterable, Identifiable, Codable, Sendable {
    case system = "system"
    case english = "en"
    case french = "fr"
    case spanish = "es"

    public var id: String { rawValue }

    /// Language codes shipped as `.lproj` catalogs in `GdroxIPC`.
    /// Adding a new language means adding `<code >.lproj/Localizable.strings` + `.stringsdict`,
    /// registering a case here, and adding the code to `CFBundleLocalizations` in `Info.plist`.
    public static let supportedCodes: [String] = ["en", "fr", "es"]

    /// `UserDefaults` key storing the user's explicit language override (absent = `.system`).
    public static let defaultsKey = "gdrox.appLanguage"

    /// Endonym shown in the language picker so users can always recognize their own language.
    public var nativeName: String {
        switch self {
        case .system: return "System"
        case .english: return "English"
        case .french: return "Français"
        case .spanish: return "Español"
        }
    }

    /// Resolves to one of `supportedCodes` (`"en"`, `"fr"`, `"es"`).
    public func resolvedLanguageCode(
        preferredLanguages: [String] = Locale.preferredLanguages
    ) -> String {
        switch self {
        case .english: return "en"
        case .french: return "fr"
        case .spanish: return "es"
        case .system:
            for candidate in preferredLanguages {
                if let matched = Self.matchSupportedCode(candidate) {
                    return matched
                }
            }
            return "en"
        }
    }

    /// Resolves a `Locale` for number, byte-count, and date formatting.
    public func locale(
        preferredLanguages: [String] = Locale.preferredLanguages
    ) -> Locale {
        let code = resolvedLanguageCode(preferredLanguages: preferredLanguages)
        if self == .system {
            for candidate in preferredLanguages {
                if Self.matchSupportedCode(candidate) == code {
                    return Locale(identifier: candidate)
                }
            }
        }
        return Locale(identifier: code)
    }

    /// Loads the saved preference from `defaults`, defaulting to `.system`.
    public static func load(from defaults: UserDefaults = .standard) -> AppLanguage {
        guard let raw = defaults.string(forKey: defaultsKey),
              let parsed = AppLanguage(rawValue: raw)
        else {
            return .system
        }
        return parsed
    }

    /// Persists the preference to `defaults` (removes the key when set back to `.system`).
    public func save(to defaults: UserDefaults = .standard) {
        if self == .system {
            defaults.removeObject(forKey: Self.defaultsKey)
        } else {
            defaults.set(rawValue, forKey: Self.defaultsKey)
        }
    }

    /// Maps a BCP-47 tag (e.g. `"fr-CA"`, `"es_419"`, `"en-GB"`) to a supported language code.
    public static func matchSupportedCode(_ identifier: String) -> String? {
        let normalized = identifier.replacingOccurrences(of: "_", with: "-").lowercased()
        let primary = normalized.split(separator: "-").first.map(String.init) ?? normalized
        return supportedCodes.contains(primary) ? primary : nil
    }
}

/// Pure, `Sendable` localization engine backed by `GdroxIPC`'s `.lproj` string catalogs (#264).
///
/// Shared by `GdroxApp`, `GdroxIPC`, and `GdroxFinderSync` so every window, popover, banner,
/// notification, error, and Finder menu renders in the active language and updates immediately
/// when the user changes languages in Settings.
public struct GdroxL10n: Equatable, Sendable {
    public let language: AppLanguage
    public let languageCode: String
    public let locale: Locale

    /// Every `sync_phase_code` emitted by `gdrox-agent` (mirrors `SYNC_PHASE_CODES` in `gdrox-ipc`).
    public static let knownSyncPhaseCodes: [String] = [
        "refreshing_initial_status",
        "refreshing_status",
        "checking_interrupted_transfers",
        "checking_drive_changes",
        "comparing_local_and_drive",
        "syncing_changes",
    ]

    /// Every `LocalizedMessage.code` emitted by `gdrox-agent` (mirrors `AGENT_MESSAGE_CODES` in `gdrox-ipc`).
    public static let knownAgentMessageCodes: [String] = [
        "selection_no_changes",
        "selection_applied",
        "selection_blocked_dirty",
        "selection_detached_kept",
        "selection_detached_no_local",
        "holding_restored",
        "holding_deleted",
        "holding_emptied",
        "safety_hold_approved",
        "safety_hold_restored",
        "conflict_resolved_keep_both",
        "conflict_resolved_keep_remote",
        "conflict_resolved_keep_local",
        "conflict_resolved_delete_again",
        "disambiguated_renamed",
        "shared_drive_enabled",
        "shared_drive_disabled",
        "shared_drive_polled",
        "offline_copy_exported",
        "shutting_down",
    ]

    public init(
        language: AppLanguage = .system,
        preferredLanguages: [String] = Locale.preferredLanguages
    ) {
        self.language = language
        self.languageCode = language.resolvedLanguageCode(preferredLanguages: preferredLanguages)
        self.locale = language.locale(preferredLanguages: preferredLanguages)
    }

    public init(languageCode: String) {
        let code = AppLanguage.matchSupportedCode(languageCode) ?? "en"
        self.language = AppLanguage(rawValue: code) ?? .english
        self.languageCode = code
        self.locale = Locale(identifier: code)
    }

    public static var current: GdroxL10n {
        GdroxL10n(language: AppLanguage.load())
    }

    // MARK: - Bundle & Catalog Lookup

    public static func bundle(for languageCode: String) -> Bundle {
        if let path = Bundle.module.path(forResource: languageCode, ofType: "lproj"),
           let sub = Bundle(path: path) {
            return sub
        }
        if languageCode != "en",
           let path = Bundle.module.path(forResource: "en", ofType: "lproj"),
           let sub = Bundle(path: path) {
            return sub
        }
        return Bundle.module
    }

    /// Loads the `.strings` dictionary for `languageCode` (used by localization completeness tests).
    public static func stringsTable(for languageCode: String) -> [String: String]? {
        guard let url = bundle(for: languageCode).url(forResource: "Localizable", withExtension: "strings"),
              let dict = NSDictionary(contentsOf: url) as? [String: String]
        else { return nil }
        return dict
    }

    /// Loads the `.stringsdict` top-level keys for `languageCode` (used by localization tests).
    public static func stringsdictKeys(for languageCode: String) -> Set<String>? {
        guard let url = bundle(for: languageCode).url(forResource: "Localizable", withExtension: "stringsdict"),
              let dict = NSDictionary(contentsOf: url) as? [String: Any]
        else { return nil }
        return Set(dict.keys)
    }

    public func string(_ key: String) -> String {
        let b = Self.bundle(for: languageCode)
        let sentinel = "\u{FFFF}__MISSING__"
        let val = b.localizedString(forKey: key, value: sentinel, table: "Localizable")
        if val != sentinel {
            return val
        }
        if languageCode != "en" {
            let enVal = Self.bundle(for: "en").localizedString(forKey: key, value: sentinel, table: "Localizable")
            if enVal != sentinel {
                return enVal
            }
        }
        return key
    }

    public func format(_ key: String, _ args: CVarArg...) -> String {
        let template = string(key)
        return String(format: template, locale: locale, arguments: args)
    }

    /// Looks up a pluralized entry from `Localizable.stringsdict` and formats it with `count`.
    public func plural(_ key: String, count: Int64) -> String {
        let template = string(key)
        return String(format: template, locale: locale, count)
    }

    public func plural(_ key: String, count: UInt64) -> String {
        plural(key, count: Int64(clamping: count))
    }

    public func plural(_ key: String, count: Int) -> String {
        plural(key, count: Int64(count))
    }

    /// Human-readable label for a language option in the Settings picker.
    public func languageOptionLabel(_ option: AppLanguage, preferredLanguages: [String] = Locale.preferredLanguages) -> String {
        switch option {
        case .system:
            let resolvedCode = AppLanguage.system.resolvedLanguageCode(preferredLanguages: preferredLanguages)
            let resolvedName = (AppLanguage(rawValue: resolvedCode) ?? .english).nativeName
            return format("settings.language.system_default_format", resolvedName)
        case .english, .french, .spanish:
            return option.nativeName
        }
    }

    // MARK: - Locale-Aware Formats

    /// Formats a byte count using the active app locale (e.g. `1.5 MB` in en, `1,5 Mo` in fr, `1,5 MB` in es).
    public func formatBytes(_ bytes: UInt64) -> String {
        Int64(clamping: bytes).formatted(.byteCount(style: .file).locale(locale))
    }

    /// Parses an agent timestamp (`YYYY-MM-DD HH:MM:SS <ABBR>`) and renders date & time in the
    /// active app locale while preserving the configured display timezone abbreviation.
    public func formatTimestamp(_ raw: String) -> String {
        // Expected form from `gdrox_core::timezone::DisplayTimeZone::format_timestamp`:
        // "2026-12-04 21:00:00 CET" or "2026-12-05 01:30:00 UTC+05:30"
        let parts = raw.split(separator: " ", maxSplits: 2, omittingEmptySubsequences: true)
        guard parts.count == 3 else { return raw }
        let dateTimeText = "\(parts[0]) \(parts[1])"
        let tzAbbr = String(parts[2])

        let parser = DateFormatter()
        parser.locale = Locale(identifier: "en_US_POSIX")
        parser.timeZone = TimeZone(secondsFromGMT: 0)
        parser.dateFormat = "yyyy-MM-dd HH:mm:ss"
        guard let date = parser.date(from: dateTimeText) else { return raw }

        let out = DateFormatter()
        out.locale = locale
        out.timeZone = TimeZone(secondsFromGMT: 0)
        out.dateStyle = .short
        out.timeStyle = .medium
        return "\(out.string(from: date)) \(tzAbbr)"
    }

    // MARK: - Domain & Agent Translations

    public func syncMode(_ mode: String) -> String {
        switch mode {
        case "Unconfigured": return string("sync_mode.unconfigured")
        case "DryRunPendingReview": return string("sync_mode.dry_run_pending_review")
        case "ReadOnly": return string("sync_mode.read_only")
        case "ReadWrite": return string("sync_mode.read_write")
        default: return mode
        }
    }

    public func syncPhase(code: String?, fallback: String?) -> String? {
        if let code, !code.isEmpty, let translated = syncPhaseForCode(code) {
            return translated
        }
        if let fallback, !fallback.isEmpty {
            // Fallback mapping for older agents that only send English `sync_phase` text.
            switch fallback {
            case "Refreshing initial status…": return string("sync_phase.refreshing_initial_status")
            case "Refreshing status…": return string("sync_phase.refreshing_status")
            case "Checking interrupted transfers…": return string("sync_phase.checking_interrupted_transfers")
            case "Checking Google Drive changes…": return string("sync_phase.checking_drive_changes")
            case "Comparing local files with Google Drive…": return string("sync_phase.comparing_local_and_drive")
            case "Syncing changes…": return string("sync_phase.syncing_changes")
            default: return fallback
            }
        }
        return nil
    }

    public func syncPhaseForCode(_ code: String) -> String? {
        switch code {
        case "refreshing_initial_status": return string("sync_phase.refreshing_initial_status")
        case "refreshing_status": return string("sync_phase.refreshing_status")
        case "checking_interrupted_transfers": return string("sync_phase.checking_interrupted_transfers")
        case "checking_drive_changes": return string("sync_phase.checking_drive_changes")
        case "comparing_local_and_drive": return string("sync_phase.comparing_local_and_drive")
        case "syncing_changes": return string("sync_phase.syncing_changes")
        default: return nil
        }
    }

    /// Renders a structured `LocalizedMessageDTO` from `gdrox-agent`, falling back to `fallback`.
    public func agentMessage(_ message: LocalizedMessageDTO?, fallback: String) -> String {
        guard let message else { return fallback }
        return renderAgentMessage(code: message.code, args: message.args) ?? fallback
    }

    public func renderAgentMessage(code: String, args: [String: String] = [:]) -> String? {
        func intArg(_ name: String) -> Int64 {
            args[name].flatMap(Int64.init) ?? 0
        }
        func uIntArg(_ name: String) -> UInt64 {
            args[name].flatMap(UInt64.init) ?? 0
        }
        func strArg(_ name: String) -> String {
            args[name] ?? ""
        }

        switch code {
        case "selection_no_changes":
            return string("agent.msg.selection_no_changes")
        case "selection_applied":
            return formatSelectionApplied(
                changes: intArg("changes"),
                purged: intArg("purged"),
                held: intArg("held")
            )
        case "selection_blocked_dirty":
            let prefix = plural("plural.agent_selection_blocked_prefix", count: intArg("count"))
            let folders = strArg("folders")
            let suffix = string("agent.msg.selection_blocked_dirty_suffix")
            return "\(prefix) \(folders). \(suffix)"
        case "selection_detached_kept":
            return format("agent.msg.selection_detached_kept", strArg("name"))
        case "selection_detached_no_local":
            return format("agent.msg.selection_detached_no_local", strArg("name"))
        case "holding_restored":
            return format("agent.msg.holding_restored", strArg("id"), strArg("path"))
        case "holding_deleted":
            return format("agent.msg.holding_deleted", strArg("id"), strArg("path"))
        case "holding_emptied":
            return plural("plural.agent_holding_emptied", count: intArg("count"))
        case "safety_hold_approved":
            return format("agent.msg.safety_hold_approved", strArg("id"))
        case "safety_hold_restored":
            return format("agent.msg.safety_hold_restored", strArg("id"))
        case "conflict_resolved_keep_both":
            return format("agent.msg.conflict_resolved_keep_both", strArg("id"))
        case "conflict_resolved_keep_remote":
            return format("agent.msg.conflict_resolved_keep_remote", strArg("id"))
        case "conflict_resolved_keep_local":
            return format("agent.msg.conflict_resolved_keep_local", strArg("id"))
        case "conflict_resolved_delete_again":
            return format("agent.msg.conflict_resolved_delete_again", strArg("id"))
        case "disambiguated_renamed":
            return format("agent.msg.disambiguated_renamed", strArg("name"))
        case "shared_drive_enabled":
            return format("agent.msg.shared_drive_enabled", strArg("drive_id"))
        case "shared_drive_disabled":
            let summary = formatSelectionApplied(
                changes: intArg("changes"),
                purged: intArg("purged"),
                held: intArg("held")
            )
            return format("agent.msg.shared_drive_disabled", strArg("drive_id"), summary)
        case "shared_drive_polled":
            return format("agent.msg.shared_drive_polled", strArg("drive_id"))
        case "offline_copy_exported":
            return format("agent.msg.offline_copy_exported", formatBytes(uIntArg("bytes")), strArg("dest_path"))
        case "shutting_down":
            return string("agent.msg.shutting_down")
        default:
            return nil
        }
    }

    private func formatSelectionApplied(changes: Int64, purged: Int64, held: Int64) -> String {
        var parts = [plural("plural.agent_selection_saved", count: changes)]
        if purged > 0 {
            parts.append(plural("plural.agent_selection_purged", count: purged))
        }
        if held > 0 {
            parts.append(plural("plural.agent_selection_held", count: held))
        }
        return parts.joined(separator: " ")
    }

    public func folderDisplayName(folderID: String, name: String) -> String {
        if folderID == "gdrox:root-files" {
            return string("folders.root_files_row")
        }
        return name
    }

    public func conflictKind(_ kind: String) -> String {
        switch kind {
        case "edit_vs_edit": return string("conflicts.kind.edit_vs_edit")
        case "edit_vs_delete": return string("conflicts.kind.edit_vs_delete")
        default: return kind
        }
    }

    public func conflictStatus(_ status: String) -> String {
        switch status {
        case "open": return string("conflicts.status.open")
        case "resolved_keep_both": return string("conflicts.status.resolved_keep_both")
        case "resolved_keep_remote": return string("conflicts.status.resolved_keep_remote")
        case "resolved_keep_local": return string("conflicts.status.resolved_keep_local")
        case "resolved_delete_again": return string("conflicts.status.resolved_delete_again")
        default: return status
        }
    }

    public func safetyHoldStatus(_ status: String) -> String {
        switch status {
        case "pending": return string("safety.status.pending")
        case "approved": return string("safety.status.approved")
        case "restored": return string("safety.status.restored")
        case "expired": return string("safety.status.expired")
        default: return status
        }
    }

    public func safetyHoldDirection(_ dir: String) -> String {
        switch dir {
        case "local_to_remote": return string("safety.direction.local_to_remote")
        case "remote_to_local": return string("safety.direction.remote_to_local")
        case "upload_ransomware_guard": return string("safety.direction.upload_ransomware_guard")
        case "upload_merge_guard": return string("safety.direction.upload_merge_guard")
        default: return dir
        }
    }

    public func safetyHoldRestoreHelp(_ dir: String) -> String {
        switch dir {
        case "local_to_remote": return string("safety.restore_help.local_to_remote")
        case "remote_to_local": return string("safety.restore_help.remote_to_local")
        case "upload_ransomware_guard", "upload_merge_guard": return string("safety.restore_help.upload_guard")
        default: return string("safety.restore_help.default")
        }
    }

    public func safetyHoldApproveLabel(_ dir: String) -> String {
        switch dir {
        case "local_to_remote": return string("safety.approve.local_to_remote")
        case "upload_ransomware_guard", "upload_merge_guard": return string("safety.approve.upload_guard")
        default: return string("safety.approve.default")
        }
    }

    public func heldItemReason(_ reason: String) -> String {
        switch reason {
        case "remote_deleted_or_excluded": return string("holding.reason.remote_deleted_or_excluded")
        case "conflict_discarded_copy": return string("holding.reason.conflict_discarded_copy")
        case "conflict_replaced_original": return string("holding.reason.conflict_replaced_original")
        case "shared_access_revoked": return string("holding.reason.shared_access_revoked")
        case "selective_exclude_temp": return string("holding.reason.selective_exclude_temp")
        case "displaced_local": return string("holding.reason.displaced_local")
        default: return reason
        }
    }

    public func activityAction(_ action: String) -> String {
        switch action {
        case "download_new": return string("journal.action.download_new")
        case "download_replace": return string("journal.action.download_replace")
        case "restore_deleted": return string("journal.action.restore_deleted")
        case "write_stub": return string("journal.action.write_stub")
        case "create_dir": return string("journal.action.create_dir")
        case "create_remote_dir": return string("journal.action.create_remote_dir")
        case "upload_new": return string("journal.action.upload_new")
        case "upload_update": return string("journal.action.upload_update")
        case "rename_local": return string("journal.action.rename_local")
        case "rename_remote": return string("journal.action.rename_remote")
        case "trash_remote": return string("journal.action.trash_remote")
        case "trash_remote_denied": return string("journal.action.trash_remote_denied")
        case "trash_remote_aborted": return string("journal.action.trash_remote_aborted")
        case "trash_remote_folder_kept": return string("journal.action.trash_remote_folder_kept")
        case "hold_local": return string("journal.action.hold_local")
        case "holding_restored": return string("journal.action.holding_restored")
        case "holding_delete": return string("journal.action.holding_delete")
        case "conflict_edit_edit": return string("journal.action.conflict_edit_edit")
        case "conflict_edit_vs_delete": return string("journal.action.conflict_edit_vs_delete")
        case "conflict_resolved": return string("journal.action.conflict_resolved")
        case "safety_hold_created": return string("journal.action.safety_hold_created")
        case "safety_hold_approved": return string("journal.action.safety_hold_approved")
        case "safety_hold_restored": return string("journal.action.safety_hold_restored")
        case "selective_include": return string("journal.action.selective_include")
        case "selective_exclude": return string("journal.action.selective_exclude")
        case "selective_exclude_hold": return string("journal.action.selective_exclude_hold")
        case "selective_detach": return string("journal.action.selective_detach")
        case "selective_merge": return string("journal.action.selective_merge")
        case "export_offline_copy": return string("journal.action.export_offline_copy")
        case "skip_symlink": return string("journal.action.skip_symlink")
        case "stub_duplicate_local": return string("journal.action.stub_duplicate_local")
        default: return action
        }
    }

    public func activityOutcome(_ outcome: String) -> String {
        switch outcome {
        case "ok": return string("journal.outcome.ok")
        case "error": return string("journal.outcome.error")
        case "skipped": return string("journal.outcome.skipped")
        case "held": return string("journal.outcome.held")
        case "blocked": return string("journal.outcome.blocked")
        default: return outcome
        }
    }

    public func idleReason(for status: ProfileStatusDTO) -> String? {
        if status.paused { return string("status.state.paused") }
        if status.isSetupUnfinished { return string("status.state.setup_unfinished") }
        if status.sync_mode == "DryRunPendingReview" { return string("status.state.dry_run_pending") }
        return nil
    }

    public func menuBarSubtitle(for status: ProfileStatusDTO) -> String? {
        if status.isSetupUnfinished {
            return string("menubar.subtitle.setup_unfinished")
        }
        if status.sync_mode == "DryRunPendingReview" {
            return string("menubar.subtitle.dry_run_pending")
        }
        if let last = status.last_sync_pst {
            return format("menubar.subtitle.last_sync", formatTimestamp(last))
        }
        guard !status.paused else { return nil }
        let totalQueued = status.queue.queued_downloads + status.queue.queued_uploads
        if status.queue.active_transfers > 0 {
            let active = plural("plural.active_transfers", count: status.queue.active_transfers)
            return format("menubar.subtitle.initial_sync_active", active)
        }
        if totalQueued > 0 || status.sync_phase_code == "syncing_changes" || status.sync_phase == "Syncing changes…" {
            return string("menubar.subtitle.initial_sync")
        }
        return string("menubar.subtitle.initial_comparison")
    }

    public func attentionMessage(for item: AttentionItem) -> String {
        switch item.kind {
        case .safetyHold:
            let what: String
            switch item.safetyHoldDirection {
            case "local_to_remote":
                what = plural("plural.attention_deletions_drive", count: item.count)
            case "remote_to_local":
                what = plural("plural.attention_deletions_mac", count: item.count)
            case "upload_ransomware_guard":
                what = plural("plural.attention_ransomware_burst", count: item.count)
            case "upload_merge_guard":
                what = plural("plural.attention_merge_guard", count: item.count)
            default:
                let holdCount = item.safetyHoldCount > 0 ? item.safetyHoldCount : item.count
                what = plural("plural.attention_safety_holds", count: holdCount)
            }
            return format("attention.safety_hold_waiting", what)
        case .authRevoked:
            return string("attention.auth_revoked")
        case .rootUnavailable:
            return string("attention.root_unavailable")
        case .diskFull:
            return string("attention.disk_full")
        case .conflicts:
            return plural("plural.attention_conflicts", count: item.count)
        }
    }

    public func buildInfoDisplayText(_ info: GdroxBuildInfo) -> String {
        let unknown = string("common.unknown")
        return format("about.version_format", info.version ?? unknown, info.build ?? unknown)
    }

    public func agentVersionText(_ state: AgentVersionState) -> String {
        switch state {
        case .checking:
            return string("about.agent.checking")
        case .notRunning:
            return string("about.agent.not_running")
        case .notReachable:
            return string("about.agent.not_reachable")
        case let .running(version, build):
            guard version != nil || build != nil else {
                return string("about.agent.older_build")
            }
            let unknown = string("common.unknown")
            return format("about.version_format", version ?? unknown, build ?? unknown)
        }
    }

    public func agentBuildWarning(app: GdroxBuildInfo, agentBuild: String?) -> String? {
        guard let build = app.build, agentBuild != build else { return nil }
        let agent = agentBuild.map { format("about.build_number", $0) } ?? string("about.an_older_build")
        return format("about.agent_mismatch_warning", agent, build)
    }

    public func errorDescription(_ error: Error) -> String {
        guard let ipcErr = error as? GdroxIPCError else {
            return error.localizedDescription
        }
        switch ipcErr {
        case let .socketPathTooLong(path, len):
            return format("error.ipc.socket_path_too_long", Int64(len), path)
        case let .connectFailed(msg):
            return format("error.ipc.connect_failed", msg)
        case let .ioFailed(msg):
            return format("error.ipc.io_failed", msg)
        case let .agentError(msg):
            return format("error.ipc.agent_error", msg)
        case let .localizedAgentError(locMsg, fallback):
            let rendered = agentMessage(locMsg, fallback: fallback)
            return format("error.ipc.agent_error", rendered)
        case let .invalidResponse(msg):
            return format("error.ipc.invalid_response", msg)
        case let .disallowedURL(msg):
            return format("error.ipc.disallowed_url", msg)
        }
    }

    /// Renders an agent error directly without the `"Agent error:"` prefix (used for folder save refusals).
    public func agentErrorBody(_ error: Error) -> String {
        if case let GdroxIPCError.localizedAgentError(locMsg, fallback) = error {
            return agentMessage(locMsg, fallback: fallback)
        }
        if case let GdroxIPCError.agentError(msg) = error {
            return msg
        }
        return errorDescription(error)
    }
}
