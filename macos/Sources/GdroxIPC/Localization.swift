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
    /// Adding a new language means adding `<code>.lproj/Localizable.strings` + `.stringsdict`,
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

    /// Returns the shared App Group `UserDefaults` suite when an App Group is configured (so
    /// `GdroxApp` and the sandboxed `GdroxFinderSync.appex` share the language override), falling
    /// back to `UserDefaults.standard` in unbundled / ad-hoc local builds.
    public static func sharedDefaults(
        appGroupID: String? = nil,
        bundle: Bundle = .main
    ) -> UserDefaults {
        let envGroup = ProcessInfo.processInfo.environment["GDROX_APP_GROUP"]
        let plistGroup = bundle.infoDictionary?["GdroxAppGroup"] as? String
        let candidates = [appGroupID, envGroup, plistGroup]
        for candidate in candidates {
            if let group = candidate?.trimmingCharacters(in: .whitespacesAndNewlines),
               !group.isEmpty,
               let suite = UserDefaults(suiteName: group) {
                return suite
            }
        }
        return .standard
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
    public static func load(from defaults: UserDefaults = AppLanguage.sharedDefaults()) -> AppLanguage {
        guard let raw = defaults.string(forKey: defaultsKey),
              let parsed = AppLanguage(rawValue: raw)
        else {
            return .system
        }
        return parsed
    }

    /// Persists the preference to `defaults` (removes the key when set back to `.system`).
    public func save(to defaults: UserDefaults = AppLanguage.sharedDefaults()) {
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

    public static let defaultResourceBundleName = "GdroxMacOS_GdroxIPC.bundle"
    private static let utcCalendar: Calendar = {
        var cal = Calendar(identifier: .gregorian)
        cal.timeZone = TimeZone(secondsFromGMT: 0)!
        return cal
    }()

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
        "selection_blocked_moved",
        "selection_blocked_unreadable",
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
        "error_drive_not_indexed",
        "error_report_before_approve",
        "error_root_files_cannot_detach",
        "error_invalid_target_filename",
        "error_write_mode_required_for_rename",
        "error_shared_drive_not_found",
        "error_approve_before_write_mode",
        "error_not_exportable_document",
        "error_unsupported_export_format",
        "error_export_too_large",
    ]

    /// Every persisted message `code` stored alongside `activity_log.detail`, `safety_hold.reason`,
    /// and `held_item.reason` (mirrors `PERSISTED_MESSAGE_CODES` in `gdrox-ipc`, #363).
    public static let knownPersistedMessageCodes: [String] = [
        "safety_reason_ransomware_burst",
        "safety_reason_upload_excluded_merge",
        "safety_reason_preconditions_not_met",
        "safety_reason_top_level_folder",
        "safety_reason_shared_drive_access_lost",
        "safety_reason_workspace_stubs",
        "safety_reason_10m_count",
        "safety_reason_10m_bytes",
        "safety_reason_10m_ratio",
        "safety_reason_24h_count",
        "safety_reason_24h_ratio",
        "journal_safety_hold",
        "journal_safety_hold_approved",
        "journal_safety_hold_restored",
        "journal_renamed_local",
        "journal_renamed_remote",
        "journal_hold_local",
        "journal_selective_merge",
        "journal_replace_partial",
        "journal_download_recovery_failed",
        "journal_index_rebuilt",
        "journal_shared_drive_access_revoked",
        "journal_restore_read_only",
        "journal_restore_not_trashable",
        "journal_conflict_edit_edit_local_preserved",
        "journal_conflict_edit_vs_delete_local_kept",
        "journal_skip_symlink",
        "journal_skip_detached_collision",
        "journal_detach_moved_item",
        "journal_name_held",
        "journal_trash_denied",
        "journal_trash_aborted_remote_edited",
        "journal_trash_folder_kept_unconfirmed",
        "journal_trash_folder_kept_children",
        "journal_trashed_to_drive",
        "journal_package_note",
        "journal_stub_duplicate_local",
        "journal_conflict_upload_remote_deleted",
        "journal_conflict_remote_changed_before_upload",
        "journal_conflict_revision_race",
        "journal_edit_beat_delete",
        "journal_upload_new_recovered",
        "journal_upload_new_resumed",
        "journal_upload_update_resumed",
        "journal_download_recovery_mismatch",
        "journal_conflict_swap_race",
        "journal_conflict_swap_interrupted",
        "journal_conflict_swap_recovered",
        "journal_conflict_staging_recovery_swap",
        "journal_conflict_verified_recovery_swap",
        "journal_conflict_resolved_keep_both",
        "journal_conflict_resolved_delete_again",
        "journal_conflict_resolved_keep_remote",
        "journal_conflict_resolved_keep_local",
        "journal_holding_restored",
        "journal_holding_deleted",
        "journal_holding_returned_edit",
        "journal_selective_excluded_absent",
        "journal_selective_blocked_dirty",
        "journal_selective_removed_clean",
        "journal_selective_detached_kept_local",
        "journal_selective_detached_no_local",
        "journal_selective_saved",
        "journal_held_unchecked_temp",
        "journal_held_unchecked_changed",
        "journal_mode_approved",
        "journal_mode_changed",
        "journal_config_saved",
        "journal_settings_updated",
        "journal_rename_disambiguated",
        "journal_export_offline_copy",
        "journal_pause_root_moved",
        "journal_pause_root_unavailable",
        "journal_pause_root_marker",
        "journal_pause_db_corrupt",
        "journal_pause_auth_revoked",
        "journal_pause_disk_full",
    ]

    /// Every `conflict.kind` stored by `gdrox-core` (mirrors `CONFLICT_KINDS` in `gdrox-ipc`).
    public static let knownConflictKinds: [String] = [
        "edit_edit_conflict",
        "edit_vs_delete",
        "initial_merge_conflict",
        "pre_upload_edit_conflict",
        "revision_race_conflict",
        "swap_race_conflict",
        "swap_race_conflict_recovered",
    ]

    /// Every fixed `held_item.reason` stored by `gdrox-core` (mirrors `HELD_ITEM_REASONS` in `gdrox-ipc`).
    public static let knownHeldItemReasons: [String] = [
        "remote_deleted_or_excluded",
        "shared_access_revoked",
        "conflict_resolved_delete_again",
        "conflict_resolved_keep_remote",
        "conflict_resolved_keep_local_displaced",
        "conflict_resolved_keep_local_source",
        "replaced_version",
        "replaced_version_recovered",
    ]

    /// Every `safety_hold.status` stored by `gdrox-core` (mirrors `SAFETY_HOLD_STATUSES` in `gdrox-ipc`).
    public static let knownSafetyHoldStatuses: [String] = [
        "pending",
        "approved",
        "restored",
        "executed",
        "superseded",
    ]

    /// Every `activity_log.action` recorded by Rust (mirrors `ACTIVITY_ACTIONS` in `gdrox-ipc`).
    public static let knownActivityActions: [String] = [
        "download_new",
        "download_replace",
        "restore_deleted",
        "write_stub",
        "create_dir",
        "create_remote_dir",
        "upload_new",
        "upload_update",
        "upload_new_recovered",
        "upload_new_resumed",
        "upload_update_resumed",
        "rename_local",
        "rename_remote",
        "rename_disambiguated",
        "trash_remote",
        "trash_remote_denied",
        "trash_remote_aborted",
        "trash_remote_folder_kept",
        "hold_local",
        "holding_restored",
        "holding_delete",
        "conflict_edit_edit",
        "conflict_edit_vs_delete",
        "conflict_revision_race",
        "conflict_preserved",
        "conflict_resolved",
        "safety_hold",
        "safety_hold_approved",
        "safety_hold_restored",
        "selective_include",
        "selective_exclude",
        "selective_exclude_hold",
        "selective_detach",
        "selective_merge",
        "export_offline_copy",
        "skip_symlink",
        "stub_duplicate_local",
        "replace_partial",
        "download_recovery_failed",
        "download_recovery_mismatch",
        "index_rebuilt",
        "shared_drive_access_revoked",
        "pause",
        "resume",
        "mode_approved",
        "mode_changed",
        "settings_updated",
        "config_saved",
        "auth_revoked_paused",
        "root_unmounted_paused",
        "root_marker_mismatch",
        "disk_full_paused",
        "db_corrupt_paused",
    ]

    /// Every `activity_log.outcome` recorded by Rust (mirrors `ACTIVITY_OUTCOMES` in `gdrox-ipc`).
    public static let knownActivityOutcomes: [String] = [
        "ok",
        "error",
        "skipped",
        "held",
        "blocked",
        "conflict",
        "approved",
        "restored",
        "paused_for_review",
        "deferred",
        "quarantined",
        "paused",
        "dry_run_pending_review",
        "incomplete",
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

    /// Resolves `GdroxMacOS_GdroxIPC.bundle` safely for packaged macOS `.app` and `.appex`
    /// bundles before falling back to SwiftPM's `Bundle.module` (which only checks the bundle
    /// root and the original build directory, crashing in packaged apps on other Macs).
    public static func resourceBundle(
        mainBundle: Bundle = .main,
        bundleName: String = defaultResourceBundleName
    ) -> Bundle {
        var candidates: [URL] = []
        if let resourceURL = mainBundle.resourceURL {
            candidates.append(resourceURL.appendingPathComponent(bundleName))
        }
        candidates.append(mainBundle.bundleURL.appendingPathComponent(bundleName))
        if mainBundle.bundleURL.pathExtension == "appex" {
            // `Gdrox.app/Contents/PlugIns/GdroxFinderSync.appex` -> `Gdrox.app/Contents/Resources/`
            let hostResources = mainBundle.bundleURL
                .deletingLastPathComponent()
                .deletingLastPathComponent()
                .appendingPathComponent("Resources")
                .appendingPathComponent(bundleName)
            candidates.append(hostResources)
        }
        if let execDir = mainBundle.executableURL?.deletingLastPathComponent() {
            candidates.append(execDir.appendingPathComponent(bundleName))
        }
        for url in candidates {
            if let found = Bundle(url: url) {
                return found
            }
        }
        return Bundle.module
    }

    public static func bundle(
        for languageCode: String,
        in container: Bundle = GdroxL10n.resourceBundle()
    ) -> Bundle {
        if let path = container.path(forResource: languageCode, ofType: "lproj"),
           let sub = Bundle(path: path) {
            return sub
        }
        if languageCode != "en",
           let path = container.path(forResource: "en", ofType: "lproj"),
           let sub = Bundle(path: path) {
            return sub
        }
        return container
    }

    /// Loads the `.strings` dictionary for `languageCode` (used by localization completeness tests).
    public static func stringsTable(
        for languageCode: String,
        in container: Bundle = GdroxL10n.resourceBundle()
    ) -> [String: String]? {
        guard let url = bundle(for: languageCode, in: container).url(forResource: "Localizable", withExtension: "strings"),
              let dict = NSDictionary(contentsOf: url) as? [String: String]
        else { return nil }
        return dict
    }

    /// Loads the `.stringsdict` top-level keys for `languageCode` (used by localization tests).
    public static func stringsdictKeys(
        for languageCode: String,
        in container: Bundle = GdroxL10n.resourceBundle()
    ) -> Set<String>? {
        guard let url = bundle(for: languageCode, in: container).url(forResource: "Localizable", withExtension: "stringsdict"),
              let dict = NSDictionary(contentsOf: url) as? [String: Any]
        else { return nil }
        return Set(dict.keys)
    }

    public func string(_ key: String) -> String {
        let container = Self.resourceBundle()
        let b = Self.bundle(for: languageCode, in: container)
        let sentinel = "\u{FFFF}__MISSING__"
        let val = b.localizedString(forKey: key, value: sentinel, table: "Localizable")
        if val != sentinel {
            return val
        }
        if languageCode != "en" {
            let enVal = Self.bundle(for: "en", in: container).localizedString(forKey: key, value: sentinel, table: "Localizable")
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

    /// A message about a profile: `key` takes the profile ID first, `key_single` is the same
    /// message without it, for when there is only one account (#543).
    public func profileMessage(_ key: String, _ profileID: String, named: Bool, _ rest: [CVarArg] = []) -> String {
        String(
            format: string(named ? key : key + "_single"), locale: locale,
            arguments: named ? [profileID] + rest : rest)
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

    /// Formats a plain integer count using the active app locale.
    public func formatNumber(_ value: UInt64) -> String {
        value.formatted(.number.locale(locale))
    }

    /// Parses an agent timestamp (`YYYY-MM-DD HH:MM:SS <ABBR>`) without allocating `DateFormatter`s
    /// and renders date & time in the active app locale while preserving the configured display
    /// timezone abbreviation.
    public func formatTimestamp(_ raw: String) -> String {
        // Expected form from `gdrox_core::timezone::DisplayTimeZone::format_timestamp`:
        // "2026-12-04 21:00:00 CET" or "2026-12-05 01:30:00 UTC+05:30"
        let parts = raw.split(separator: " ", maxSplits: 2, omittingEmptySubsequences: true)
        guard parts.count == 3 else { return raw }
        let dateFields = parts[0].split(separator: "-", omittingEmptySubsequences: false)
        let timeFields = parts[1].split(separator: ":", omittingEmptySubsequences: false)
        guard dateFields.count == 3, timeFields.count == 3,
              let year = Int(dateFields[0]),
              let month = Int(dateFields[1]), (1...12).contains(month),
              let day = Int(dateFields[2]), (1...31).contains(day),
              let hour = Int(timeFields[0]), (0...23).contains(hour),
              let minute = Int(timeFields[1]), (0...59).contains(minute),
              let second = Int(timeFields[2]), (0...60).contains(second)
        else { return raw }

        let comps = DateComponents(
            calendar: Self.utcCalendar,
            timeZone: TimeZone(secondsFromGMT: 0),
            year: year,
            month: month,
            day: day,
            hour: hour,
            minute: minute,
            second: second
        )
        guard let date = comps.date else { return raw }

        let style = Date.FormatStyle(
            date: .numeric,
            time: .standard,
            locale: locale,
            calendar: Self.utcCalendar,
            timeZone: TimeZone(secondsFromGMT: 0)!
        )
        return "\(date.formatted(style)) \(parts[2])"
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

    /// Renders a persisted or agent `LocalizedMessageDTO`, falling back to `fallback`.
    public func localizedMessage(_ message: LocalizedMessageDTO?, fallback: String) -> String {
        guard let message else { return fallback }
        return renderPersistedMessage(code: message.code, args: message.args)
            ?? renderAgentMessage(code: message.code, args: message.args)
            ?? fallback
    }

    /// Renders a structured persisted message code stored in SQLite (`activity_log.detail_message_json`,
    /// `safety_hold.reason_message_json`, or `held_item.reason_message_json`).
    public func renderPersistedMessage(code: String, args: [String: String] = [:]) -> String? {
        func intArg(_ name: String) -> Int64 {
            args[name].flatMap(Int64.init) ?? 0
        }
        func strArg(_ name: String) -> String {
            args[name] ?? ""
        }

        if let reason = renderSafetyReason(code: code, args: args) {
            return reason
        }

        switch code {
        case "journal_safety_hold":
            guard let reasonCode = args["reason_code"],
                  let renderedReason = renderSafetyReason(code: reasonCode, args: args)
            else {
                return nil
            }
            return format("journal.detail.safety_hold", strArg("id"), renderedReason)
        case "journal_safety_hold_approved":
            return format(
                "journal.detail.safety_hold_approved",
                strArg("id"),
                plural("plural.items", count: intArg("count"))
            )
        case "journal_safety_hold_restored":
            return format("journal.detail.safety_hold_restored", strArg("id"))
        case "journal_restore_read_only": return string("journal.detail.restore_read_only")
        case "journal_restore_not_trashable": return string("journal.detail.restore_not_trashable")
        case "journal_conflict_edit_edit_local_preserved": return string("journal.detail.conflict_edit_edit_local_preserved")
        case "journal_conflict_edit_vs_delete_local_kept": return string("journal.detail.conflict_edit_vs_delete_local_kept")
        case "journal_skip_symlink": return string("journal.detail.skip_symlink")
        case "journal_skip_detached_collision": return string("journal.detail.skip_detached_collision")
        case "journal_detach_moved_item": return string("journal.detail.detach_moved_item")
        case "journal_name_held": return string("journal.detail.name_held")
        case "journal_trash_denied": return string("journal.detail.trash_denied")
        case "journal_trash_aborted_remote_edited": return string("journal.detail.trash_aborted_remote_edited")
        case "journal_trash_folder_kept_unconfirmed": return string("journal.detail.trash_folder_kept_unconfirmed")
        case "journal_trash_folder_kept_children": return string("journal.detail.trash_folder_kept_children")
        case "journal_trashed_to_drive": return string("journal.detail.trashed_to_drive")
        case "journal_package_note": return string("journal.detail.package_note")
        case "journal_stub_duplicate_local": return string("journal.detail.stub_duplicate_local")
        case "journal_conflict_upload_remote_deleted": return string("journal.detail.conflict_upload_remote_deleted")
        case "journal_conflict_remote_changed_before_upload": return string("journal.detail.conflict_remote_changed_before_upload")
        case "journal_conflict_revision_race": return string("journal.detail.conflict_revision_race")
        case "journal_edit_beat_delete": return string("journal.detail.edit_beat_delete")
        case "journal_upload_new_recovered": return string("journal.detail.upload_new_recovered")
        case "journal_upload_new_resumed": return string("journal.detail.upload_new_resumed")
        case "journal_upload_update_resumed": return string("journal.detail.upload_update_resumed")
        case "journal_download_recovery_mismatch": return string("journal.detail.download_recovery_mismatch")
        case "journal_conflict_swap_race": return string("journal.detail.conflict_swap_race")
        case "journal_conflict_swap_interrupted": return string("journal.detail.conflict_swap_interrupted")
        case "journal_conflict_swap_recovered": return string("journal.detail.conflict_swap_recovered")
        case "journal_conflict_staging_recovery_swap": return string("journal.detail.conflict_staging_recovery_swap")
        case "journal_conflict_verified_recovery_swap": return string("journal.detail.conflict_verified_recovery_swap")
        case "journal_conflict_resolved_keep_both": return string("journal.detail.conflict_resolved_keep_both")
        case "journal_conflict_resolved_delete_again": return string("journal.detail.conflict_resolved_delete_again")
        case "journal_conflict_resolved_keep_remote": return string("journal.detail.conflict_resolved_keep_remote")
        case "journal_conflict_resolved_keep_local": return string("journal.detail.conflict_resolved_keep_local")
        case "journal_holding_restored": return format("journal.detail.holding_restored", strArg("id"))
        case "journal_holding_deleted": return format("journal.detail.holding_deleted", strArg("id"))
        case "journal_holding_returned_edit": return string("journal.detail.holding_returned_edit")
        case "journal_selective_excluded_absent": return string("journal.detail.selective_excluded_absent")
        case "journal_selective_blocked_dirty":
            return format(
                "journal.detail.selective_blocked_dirty",
                plural("plural.journal_unsynced_items", count: intArg("count")),
                strArg("paths")
            )
        case "journal_selective_removed_clean":
            return format(
                "journal.detail.selective_removed_clean",
                plural("plural.journal_clean_items", count: intArg("count"))
            )
        case "journal_selective_detached_kept_local": return string("journal.detail.selective_detached_kept_local")
        case "journal_selective_detached_no_local": return string("journal.detail.selective_detached_no_local")
        case "journal_selective_saved": return string("journal.detail.selective_saved")
        case "journal_held_unchecked_temp":
            return format("journal.detail.held_unchecked_temp", strArg("folder"))
        case "journal_held_unchecked_changed":
            return format("journal.detail.held_unchecked_changed", strArg("paths"))
        case "journal_mode_approved":
            return format("journal.detail.mode_approved", syncModeName(strArg("mode")))
        case "journal_mode_changed":
            return format("journal.detail.mode_changed", syncModeName(strArg("mode")))
        case "journal_config_saved":
            return format("journal.detail.config_saved", strArg("root"))
        case "journal_settings_updated":
            return format(
                "journal.detail.settings_updated",
                string(args["pause_on_metered"] == "true" ? "common.yes" : "common.no"),
                rateLimitLabel(args["download_bytes_per_sec"]),
                rateLimitLabel(args["upload_bytes_per_sec"]),
                strArg("timezone"),
                string(args["debug_api_logging"] == "true" ? "common.yes" : "common.no")
            )
        case "journal_rename_disambiguated":
            return format("journal.detail.rename_disambiguated", strArg("from"), strArg("to"))
        case "journal_export_offline_copy":
            return format("journal.detail.export_offline_copy", strArg("format"), strArg("dest"))
        case "journal_pause_root_moved": return string("journal.detail.pause_root_moved")
        case "journal_pause_root_unavailable":
            return format("journal.detail.pause_root_unavailable", strArg("error"))
        case "journal_pause_root_marker":
            return format("journal.detail.pause_root_marker", strArg("error"))
        case "journal_pause_db_corrupt":
            return format("journal.detail.pause_db_corrupt", strArg("error"))
        case "journal_pause_auth_revoked": return string("journal.detail.pause_auth_revoked")
        case "journal_pause_disk_full":
            return format("journal.detail.pause_disk_full", strArg("error"))
        case "journal_renamed_local":
            return format("journal.detail.renamed_local", strArg("from"))
        case "journal_renamed_remote":
            return format("journal.detail.renamed_remote", strArg("old"), strArg("new"))
        case "journal_hold_local":
            return heldItemReason(strArg("reason"))
        case "journal_selective_merge":
            let base = string("journal.detail.selective_merge")
            let sameName = intArg("same_name")
            guard sameName > 0 else { return base }
            return format(
                "journal.detail.selective_merge_same_name",
                base,
                plural("plural.journal_same_name_files", count: sameName)
            )
        case "journal_replace_partial":
            return format("journal.detail.replace_partial", strArg("leftovers"))
        case "journal_download_recovery_failed":
            return format("journal.detail.download_recovery_failed", strArg("error"))
        case "journal_index_rebuilt":
            return format("journal.detail.index_rebuilt", plural("plural.items", count: intArg("total")))
        case "journal_shared_drive_access_revoked":
            return format(
                "journal.detail.shared_drive_access_revoked",
                strArg("drive"),
                plural("plural.items", count: intArg("items"))
            )
        default:
            return nil
        }
    }

    /// The sync mode named as elsewhere in the app (`read_only` -> "Read-Only").
    private func syncModeName(_ mode: String) -> String {
        switch mode {
        case "read_only": return string("sync_mode.read_only")
        case "read_write": return string("sync_mode.read_write")
        default: return mode
        }
    }

    /// A transfer limit in bytes per second, or "no limit" when the agent left it out.
    private func rateLimitLabel(_ raw: String?) -> String {
        guard let raw, let bytes = UInt64(raw) else { return string("journal.detail.no_limit") }
        return format("journal.detail.rate_per_second", formatBytes(bytes))
    }

    private func renderSafetyReason(code: String, args: [String: String]) -> String? {
        func intArg(_ name: String) -> Int64 {
            args[name].flatMap(Int64.init) ?? 0
        }
        func uIntArg(_ name: String) -> UInt64 {
            args[name].flatMap(UInt64.init) ?? 0
        }
        func strArg(_ name: String) -> String {
            args[name] ?? ""
        }
        func boolLabel(_ name: String) -> String {
            string(args[name] == "true" ? "common.yes" : "common.no")
        }

        switch code {
        case "safety_reason_ransomware_burst":
            return plural("plural.safety_ransomware_burst", count: intArg("count"))
        case "safety_reason_upload_excluded_merge":
            let key = intArg("folder_count") == 1
                ? "safety.reason.upload_excluded_merge_one"
                : "safety.reason.upload_excluded_merge_many"
            let base = format(
                key,
                plural("plural.items", count: intArg("items")),
                formatBytes(uIntArg("bytes")),
                strArg("folders")
            )
            let sameName = intArg("same_name")
            if sameName > 0 {
                return format(
                    "safety.reason.upload_excluded_merge_with_same_name",
                    base,
                    plural("plural.safety_merge_same_name", count: sameName)
                )
            }
            return base
        case "safety_reason_preconditions_not_met":
            return format(
                "safety.reason.preconditions_not_met",
                boolLabel("root_verified"),
                boolLabel("scan_complete"),
                boolLabel("account_matches"),
                boolLabel("rebuild")
            )
        case "safety_reason_top_level_folder":
            return string("safety.reason.top_level_folder")
        case "safety_reason_shared_drive_access_lost":
            return format(
                "safety.reason.shared_drive_access_lost",
                strArg("drives"),
                plural("plural.safety_shared_drive_local_items", count: intArg("items"))
            )
        case "safety_reason_workspace_stubs":
            return plural("plural.safety_workspace_stubs", count: intArg("count"))
        case "safety_reason_10m_count":
            return format(
                "safety.reason.10m_count",
                formatNumber(uIntArg("count")),
                formatNumber(uIntArg("limit"))
            )
        case "safety_reason_10m_bytes":
            return format(
                "safety.reason.10m_bytes",
                formatBytes(uIntArg("bytes")),
                formatBytes(uIntArg("limit_bytes"))
            )
        case "safety_reason_10m_ratio":
            return format(
                "safety.reason.10m_ratio",
                formatNumber(uIntArg("count")),
                formatNumber(uIntArg("total")),
                formatNumber(uIntArg("percent"))
            )
        case "safety_reason_24h_count":
            return format(
                "safety.reason.24h_count",
                formatNumber(uIntArg("count")),
                formatNumber(uIntArg("limit"))
            )
        case "safety_reason_24h_ratio":
            return format(
                "safety.reason.24h_ratio",
                formatNumber(uIntArg("count")),
                formatNumber(uIntArg("total")),
                formatNumber(uIntArg("percent"))
            )
        default:
            return nil
        }
    }

    public func activityDetail(_ entry: ActivityItemDTO) -> String? {
        activityDetail(message: entry.detail_message, fallback: entry.detail)
    }

    public func activityDetail(message: LocalizedMessageDTO?, fallback: String?) -> String? {
        if let message,
           let rendered = renderPersistedMessage(code: message.code, args: message.args)
               ?? renderAgentMessage(code: message.code, args: message.args) {
            return rendered
        }
        return fallback
    }

    public func safetyHoldReason(_ hold: SafetyHoldDTO) -> String {
        safetyHoldReason(message: hold.reason_message, fallback: hold.reason)
    }

    public func safetyHoldReason(message: LocalizedMessageDTO?, fallback: String) -> String {
        localizedMessage(message, fallback: fallback)
    }

    public func heldItemReason(_ item: HeldItemDTO) -> String {
        heldItemReason(message: item.reason_message, fallback: item.reason)
    }

    public func heldItemReason(message: LocalizedMessageDTO?, fallback: String) -> String {
        if let message,
           let rendered = renderPersistedMessage(code: message.code, args: message.args)
               ?? renderAgentMessage(code: message.code, args: message.args) {
            return rendered
        }
        return heldItemReason(fallback)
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
        case "selection_blocked_moved":
            return format("agent.msg.selection_blocked_moved", strArg("folders"))
        case "selection_blocked_unreadable":
            return format("agent.msg.selection_blocked_unreadable", strArg("folders"))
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
        case "error_drive_not_indexed":
            return string("agent.err.drive_not_indexed")
        case "error_report_before_approve":
            return string("agent.err.report_before_approve")
        case "error_root_files_cannot_detach":
            return string("agent.err.root_files_cannot_detach")
        case "error_invalid_target_filename":
            return format("agent.err.invalid_target_filename", strArg("name"))
        case "error_write_mode_required_for_rename":
            return string("agent.err.write_mode_required_for_rename")
        case "error_shared_drive_not_found":
            return format("agent.err.shared_drive_not_found", strArg("drive_id"))
        case "error_approve_before_write_mode":
            return string("agent.err.approve_before_write_mode")
        case "error_not_exportable_document":
            return format("agent.err.not_exportable_document", strArg("path"))
        case "error_unsupported_export_format":
            return format("agent.err.unsupported_export_format", strArg("format"))
        case "error_export_too_large":
            return format("agent.err.export_too_large", strArg("path"), strArg("url"))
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
        case "edit_edit_conflict": return string("conflicts.kind.edit_edit_conflict")
        case "edit_vs_delete": return string("conflicts.kind.edit_vs_delete")
        case "initial_merge_conflict": return string("conflicts.kind.initial_merge_conflict")
        case "pre_upload_edit_conflict": return string("conflicts.kind.pre_upload_edit_conflict")
        case "revision_race_conflict": return string("conflicts.kind.revision_race_conflict")
        case "swap_race_conflict": return string("conflicts.kind.swap_race_conflict")
        case "swap_race_conflict_recovered": return string("conflicts.kind.swap_race_conflict_recovered")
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
        case "executed": return string("safety.status.executed")
        case "superseded": return string("safety.status.superseded")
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
        case "shared_access_revoked": return string("holding.reason.shared_access_revoked")
        case "conflict_resolved_delete_again": return string("holding.reason.conflict_resolved_delete_again")
        case "conflict_resolved_keep_remote": return string("holding.reason.conflict_resolved_keep_remote")
        case "conflict_resolved_keep_local_displaced": return string("holding.reason.conflict_resolved_keep_local_displaced")
        case "conflict_resolved_keep_local_source": return string("holding.reason.conflict_resolved_keep_local_source")
        case "replaced_version": return string("holding.reason.replaced_version")
        case "replaced_version_recovered": return string("holding.reason.replaced_version_recovered")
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
        case "upload_new_recovered": return string("journal.action.upload_new_recovered")
        case "upload_new_resumed": return string("journal.action.upload_new_resumed")
        case "upload_update_resumed": return string("journal.action.upload_update_resumed")
        case "rename_local": return string("journal.action.rename_local")
        case "rename_remote": return string("journal.action.rename_remote")
        case "rename_disambiguated": return string("journal.action.rename_disambiguated")
        case "trash_remote": return string("journal.action.trash_remote")
        case "trash_remote_denied": return string("journal.action.trash_remote_denied")
        case "trash_remote_aborted": return string("journal.action.trash_remote_aborted")
        case "trash_remote_folder_kept": return string("journal.action.trash_remote_folder_kept")
        case "hold_local": return string("journal.action.hold_local")
        case "holding_restored": return string("journal.action.holding_restored")
        case "holding_delete": return string("journal.action.holding_delete")
        case "conflict_edit_edit": return string("journal.action.conflict_edit_edit")
        case "conflict_edit_vs_delete": return string("journal.action.conflict_edit_vs_delete")
        case "conflict_revision_race": return string("journal.action.conflict_revision_race")
        case "conflict_preserved": return string("journal.action.conflict_preserved")
        case "conflict_resolved": return string("journal.action.conflict_resolved")
        case "safety_hold": return string("journal.action.safety_hold")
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
        case "replace_partial": return string("journal.action.replace_partial")
        case "download_recovery_failed": return string("journal.action.download_recovery_failed")
        case "download_recovery_mismatch": return string("journal.action.download_recovery_mismatch")
        case "index_rebuilt": return string("journal.action.index_rebuilt")
        case "shared_drive_access_revoked": return string("journal.action.shared_drive_access_revoked")
        case "pause": return string("journal.action.pause")
        case "resume": return string("journal.action.resume")
        case "mode_approved": return string("journal.action.mode_approved")
        case "mode_changed": return string("journal.action.mode_changed")
        case "settings_updated": return string("journal.action.settings_updated")
        case "config_saved": return string("journal.action.config_saved")
        case "auth_revoked_paused": return string("journal.action.auth_revoked_paused")
        case "root_unmounted_paused": return string("journal.action.root_unmounted_paused")
        case "root_marker_mismatch": return string("journal.action.root_marker_mismatch")
        case "disk_full_paused": return string("journal.action.disk_full_paused")
        case "db_corrupt_paused": return string("journal.action.db_corrupt_paused")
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
        case "conflict": return string("journal.outcome.conflict")
        case "approved": return string("journal.outcome.approved")
        case "restored": return string("journal.outcome.restored")
        case "paused_for_review": return string("journal.outcome.paused_for_review")
        case "deferred": return string("journal.outcome.deferred")
        case "quarantined": return string("journal.outcome.quarantined")
        case "paused": return string("journal.outcome.paused")
        case "dry_run_pending_review": return string("journal.outcome.dry_run_pending_review")
        case "incomplete": return string("journal.outcome.incomplete")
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
