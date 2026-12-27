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

/// What the About tab knows about the selected profile's agent (#235).
public enum AgentVersionState: Sendable, Equatable {
    /// Not asked yet.
    case checking
    /// Nothing accepts a connection on the profile's socket.
    case notRunning
    /// The agent accepts the connection but doesn't answer a status request in time, or answers
    /// with an error or a bad reply.
    case notReachable
    /// The agent answered; both are nil for an agent older than build numbers (#272).
    case running(version: String?, build: String?)

    /// Reads a status request's outcome. Only a failed connection means nothing is running, as
    /// for the stub opener; an agent that connects but times out or answers badly is there but
    /// not reachable.
    public static func from(_ result: Result<ProfileStatusDTO, Error>) -> AgentVersionState {
        switch result {
        case let .success(status):
            return .running(version: status.agent_version, build: status.agent_build)
        case .failure(GdroxIPCError.connectFailed), .failure(GdroxIPCError.socketPathTooLong):
            return .notRunning
        case .failure:
            return .notReachable
        }
    }

    public var displayText: String {
        switch self {
        case .checking: return "checking…"
        case .notRunning: return "not running"
        case .notReachable: return "not reachable"
        case let .running(version, build):
            guard version != nil || build != nil else { return "an older build (no version reported)" }
            return "\(version ?? "unknown") (build \(build ?? "unknown"))"
        }
    }

    /// The build warning for a running agent, as in the Dashboard banner (#272).
    public func warning(app: GdroxBuildInfo) -> String? {
        guard case let .running(_, build) = self else { return nil }
        return app.agentBuildWarning(agentBuild: build)
    }
}

/// Plain-text versions for a bug report (#235). Built only from versions and system facts, so
/// it never carries an account email or a path.
public enum GdroxDiagnostics {
    public static func text(
        app: GdroxBuildInfo,
        agent: AgentVersionState,
        protocolVersion: UInt32 = GdroxProtocol.version,
        macOS: String = ProcessInfo.processInfo.operatingSystemVersionString,
        architecture: String = currentArchitecture
    ) -> String {
        var lines = [
            "Gdrox diagnostics",
            "App: \(app.displayText)",
            "Agent: \(agent.displayText)",
        ]
        if let warning = agent.warning(app: app) {
            lines.append("Agent mismatch: \(warning)")
        }
        lines += [
            "IPC protocol: \(protocolVersion)",
            "macOS: \(macOS)",
            "Architecture: \(architecture)",
        ]
        return lines.joined(separator: "\n")
    }

    /// The architecture this app was built for: `arm64` or `x86_64`.
    public static var currentArchitecture: String {
        #if arch(arm64)
        return "arm64"
        #elseif arch(x86_64)
        return "x86_64"
        #else
        return "unknown"
        #endif
    }
}

/// Links and legal text for the About tab (#235).
public enum GdroxAbout {
    public static let repositoryURL = URL(string: "https://github.com/gdrox-app/Gdrox")!
    public static let userGuideURL = URL(string: "https://github.com/gdrox-app/Gdrox/blob/main/docs/user-guide.md")!
    public static let reportIssueURL = URL(string: "https://github.com/gdrox-app/Gdrox/issues/new/choose")!
    public static let licenseURL = URL(string: "https://github.com/gdrox-app/Gdrox/blob/main/LICENSE")!
    public static let thirdPartyPolicyURL = URL(string: "https://github.com/gdrox-app/Gdrox/blob/main/deny.toml")!

    /// `NOTICE` or `TRADEMARKS.md`, which `scripts/build-macos-app.sh` copies into the app's
    /// Resources; nil outside a built app bundle.
    public static func legalText(_ name: String, in bundle: Bundle = .main) -> String? {
        guard let url = bundle.url(forResource: name, withExtension: nil),
              let text = try? String(contentsOf: url, encoding: .utf8)
        else { return nil }
        return text
    }
}
