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
import UserNotifications

/// Posts one macOS notification per attention item and routes clicks back to the app.
@MainActor
final class AttentionNotifier: NSObject, UNUserNotificationCenterDelegate {
    static let shared = AttentionNotifier()

    /// Called with (profileID, kind raw value) when the user clicks a notification.
    var onOpen: ((String, String) -> Void)?

    /// UNUserNotificationCenter aborts outside an app bundle (e.g. `swift run`), so stay silent there.
    private let center: UNUserNotificationCenter? =
        Bundle.main.bundleURL.pathExtension == "app" ? .current() : nil

    func install() {
        center?.delegate = self
    }

    func post(_ items: [AttentionItem], l10n: GdroxL10n, namesProfile: Bool) {
        guard let center, !items.isEmpty else { return }
        let requests = items.map { item in
            let content = UNMutableNotificationContent()
            content.title = l10n.profileMessage("notification.attention.title", item.profileID, named: namesProfile)
            content.body = l10n.attentionMessage(for: item)
            content.sound = .default
            content.userInfo = ["profile": item.profileID, "kind": item.kind.rawValue]
            // Same identifier per (profile, kind): a newer notification replaces the older one.
            return UNNotificationRequest(identifier: item.id, content: content, trigger: nil)
        }
        Task {
            // Prompts only the first time; afterwards returns the user's stored choice.
            guard (try? await center.requestAuthorization(options: [.alert, .sound])) == true else { return }
            for request in requests {
                try? await center.add(request)
            }
        }
    }

    func withdraw(ids: [String]) {
        guard let center, !ids.isEmpty else { return }
        center.removeDeliveredNotifications(withIdentifiers: ids)
        center.removePendingNotificationRequests(withIdentifiers: ids)
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification
    ) async -> UNNotificationPresentationOptions {
        [.banner, .list, .sound]
    }

    nonisolated func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse
    ) async {
        let info = response.notification.request.content.userInfo
        guard let profile = info["profile"] as? String, let kind = info["kind"] as? String else { return }
        await MainActor.run { self.onOpen?(profile, kind) }
    }
}
