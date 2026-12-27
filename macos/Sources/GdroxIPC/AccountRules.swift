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

/// The app works with one Google account (#543). Installs that already have several profiles
/// keep seeing them until one is left; the app never adds another.
public enum AccountRules {
    /// The ID of a new account: the profile `gdrox` uses without `--profile`.
    public static let newProfileID = "default"

    public static func canAddAccount(_ profiles: [ProfileMetadataFile]) -> Bool {
        !profiles.contains { $0.account_email != nil }
    }

    /// Whether to show the profile switcher and name the profile in messages.
    public static func namesProfiles(_ profiles: [ProfileMetadataFile]) -> Bool {
        profiles.count > 1
    }

    /// The profile the sign-in sheet works on: the one asked for, else an existing one, so
    /// signing in never creates a second profile.
    public static func signInProfileID(requested: String?, selected: String, profiles: [ProfileMetadataFile]) -> String {
        if let requested { return requested }
        if profiles.contains(where: { $0.profile_id == selected }) { return selected }
        return profiles.first?.profile_id ?? newProfileID
    }

    /// What the app shows of `gdrox`'s output, success or failure: with one account, the lines
    /// that only name the Gdrox profile go, and a failure keeps its reason without the name.
    public static func cliOutput(_ output: String, profiles: [ProfileMetadataFile]) -> String {
        if namesProfiles(profiles) { return output }
        let progress = ["Profile:", "Authenticating profile '", "Opening your default browser for Google sign-in"]
        return output.split(separator: "\n", omittingEmptySubsequences: false)
            .filter { line in
                let text = line.drop(while: \.isWhitespace)
                return !progress.contains { text.hasPrefix($0) } && !text.contains("(service: com.gdrox.profile.")
            }
            .joined(separator: "\n")
            .replacingOccurrences(of: "add a new profile for this account", with: "remove this account first")
            .replacingOccurrences(of: "profile '[^']*'", with: "this account", options: .regularExpression)
    }
}
