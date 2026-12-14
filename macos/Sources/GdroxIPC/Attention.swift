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

/// Something a profile is waiting on the user for (drives notifications and the menu bar).
public struct AttentionItem: Equatable, Sendable, Identifiable {
    public enum Kind: String, Sendable, CaseIterable {
        case safetyHold, authRevoked, rootUnavailable, diskFull, conflicts
    }

    public let profileID: String
    public let kind: Kind
    /// Grows when the situation gets worse; a notification is re-sent only when it grows.
    public let count: UInt64
    public let message: String
    /// Structured metadata for live localization when UI language changes (#264).
    public let safetyHoldDirection: String?
    public let safetyHoldCount: UInt64

    public init(
        profileID: String,
        kind: Kind,
        count: UInt64,
        message: String,
        safetyHoldDirection: String? = nil,
        safetyHoldCount: UInt64 = 0
    ) {
        self.profileID = profileID
        self.kind = kind
        self.count = count
        self.message = message
        self.safetyHoldDirection = safetyHoldDirection
        self.safetyHoldCount = safetyHoldCount
    }

    public var id: String { "\(profileID).\(kind.rawValue)" }
}

extension ProfileStatusDTO {
    /// `holds` is the pending Safety Gate list, used to describe direction; may be empty.
    public func attentionItems(holds: [SafetyHoldDTO]) -> [AttentionItem] {
        var out: [AttentionItem] = []
        func add(
            _ kind: AttentionItem.Kind,
            _ count: UInt64,
            _ message: String,
            safetyHoldDirection: String? = nil,
            safetyHoldCount: UInt64 = 0
        ) {
            out.append(AttentionItem(
                profileID: profile_id,
                kind: kind,
                count: count,
                message: message,
                safetyHoldDirection: safetyHoldDirection,
                safetyHoldCount: safetyHoldCount
            ))
        }
        if pending_safety_holds > 0 {
            let pending = holds.filter { $0.status == "pending" }
            let items = pending.reduce(UInt64(0)) { $0 + $1.item_count }
            let directions = Set(pending.map(\.direction))
            let singleDirection = directions.count == 1 ? directions.first : nil
            let what: String
            switch directions {
            case ["local_to_remote"]: what = "\(items) deletion\(items == 1 ? "" : "s") on Google Drive"
            case ["remote_to_local"]: what = "\(items) deletion\(items == 1 ? "" : "s") on this Mac"
            case ["upload_ransomware_guard"]: what = "a burst of \(items) changed file\(items == 1 ? "" : "s")"
            case ["upload_merge_guard"]: what = "\(items) upload\(items == 1 ? "" : "s") into an excluded Drive folder"
            default:
                what = "\(pending_safety_holds) Safety Gate hold\(pending_safety_holds == 1 ? "" : "s")"
            }
            add(
                .safetyHold,
                max(items, pending_safety_holds),
                "\(what) waiting for your review. Sync of these items is paused.",
                safetyHoldDirection: singleDirection,
                safetyHoldCount: pending_safety_holds
            )
        }
        switch pause_reason {
        case "auth_revoked_paused":
            add(.authRevoked, 1, "Google sign-in expired or was revoked. Sign in again, then resume.")
        case "root_unmounted_paused", "root_marker_mismatch":
            add(.rootUnavailable, 1, "The sync folder is missing or its volume is unmounted. Sync is paused.")
        case "disk_full_paused":
            add(.diskFull, 1, "This Mac's disk is full. Free up space, then resume.")
        default:
            break
        }
        if open_conflicts > 0 {
            add(.conflicts, open_conflicts, "\(open_conflicts) conflict\(open_conflicts == 1 ? "" : "s") kept both versions and need a decision.")
        }
        return out
    }
}

/// Decides which attention items deserve a (new) notification and which delivered ones to withdraw.
public struct AttentionTracker: Sendable {
    private var notified: [String: UInt64] = [:]

    public init() {}

    /// `current` must hold every item for `profileID`. Returns items to notify and ids to withdraw.
    public mutating func update(profileID: String, current: [AttentionItem]) -> (post: [AttentionItem], withdraw: [String]) {
        let prefix = "\(profileID)."
        let currentIDs = Set(current.map(\.id))
        let withdraw = notified.keys.filter { $0.hasPrefix(prefix) && !currentIDs.contains($0) }.sorted()
        for id in withdraw { notified[id] = nil }
        let post = current.filter { (notified[$0.id] ?? 0) < $0.count }
        for item in current { notified[item.id] = max(notified[item.id] ?? 0, item.count) }
        return (post, withdraw)
    }

    /// Forgets a removed profile; returns its delivered notification ids to withdraw (#196).
    public mutating func forget(profileID: String) -> [String] {
        let prefix = "\(profileID)."
        let ids = notified.keys.filter { $0.hasPrefix(prefix) }.sorted()
        for id in ids { notified[id] = nil }
        return ids
    }
}
