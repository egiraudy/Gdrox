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

/// The app's version and build number (#272), read once from its Info.plist.
///
/// `scripts/build-macos-app.sh` stamps `GdroxBuild` with the same string `gdrox-ipc` compiles into
/// the agent (`139`, or `138-dev.1a2b3c4` off `main`), so the two compare exactly.
/// `CFBundleVersion` holds only its number, as macOS requires.
public struct GdroxBuildInfo: Sendable, Equatable {
    /// `CFBundleShortVersionString`, e.g. `0.1.0`; nil outside a built app bundle.
    public let version: String?
    /// `GdroxBuild`; nil outside a built app bundle (e.g. `swift run`).
    public let build: String?

    public init(version: String?, build: String?) {
        self.version = version.flatMap { $0.isEmpty ? nil : $0 }
        self.build = build.flatMap { $0.isEmpty ? nil : $0 }
    }

    public init(infoDictionary: [String: Any]?) {
        self.init(
            version: infoDictionary?["CFBundleShortVersionString"] as? String,
            build: infoDictionary?["GdroxBuild"] as? String
        )
    }

    public static let main = GdroxBuildInfo(infoDictionary: Bundle.main.infoDictionary)

    /// `0.1.0 (build 139)`, with "unknown" for what the bundle doesn't say.
    public var displayText: String {
        "\(version ?? "unknown") (build \(build ?? "unknown"))"
    }

    /// The warning to show when the connected agent is another build, or nil when it is the same
    /// build or this app doesn't know its own (an unbundled development run). An agent that
    /// reports no build predates build numbers, so it is older.
    public func agentBuildWarning(agentBuild: String?) -> String? {
        guard let build, agentBuild != build else { return nil }
        let agent = agentBuild.map { "build \($0)" } ?? "an older build"
        return "The agent is \(agent); this app is build \(build). Restart the agent to finish updating."
    }
}
