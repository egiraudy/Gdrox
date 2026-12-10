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

import Dispatch
import Foundation
import GdroxIPC

/// Lightweight `SMAppService` LaunchAgent supervisor.
///
/// Spawns and monitors one isolated `gdrox-agent --profile <id>` child process per
/// configured profile, terminates children cleanly on `SIGTERM`/`SIGINT`, stops agents
/// for removed profiles, and backs off on rapid crash loops. It leaves a profile alone while
/// another agent (the app's own) or a `gdrox` command holds its lock, or while the app has
/// stopped the agent to run a `gdrox` command (#152).
@main
struct GdroxSupervisorMain {
    static func main() {
        let agentBinary = resolveAgentBinary()
        var children: [String: Process] = [:]
        var nextAllowedRestart: [String: Date] = [:]
        var consecutiveFastExits: [String: Int] = [:]
        var lastSpawnedAt: [String: Date] = [:]

        // Use DispatchSource signals so shutdown runs cleanly in the main loop and terminates all children.
        signal(SIGTERM, SIG_IGN)
        signal(SIGINT, SIG_IGN)

        let stopFlag = StopFlag()
        let sigQueue = DispatchQueue(label: "com.gdrox.supervisor.signals")
        let termSource = DispatchSource.makeSignalSource(signal: SIGTERM, queue: sigQueue)
        termSource.setEventHandler { stopFlag.requestStop() }
        termSource.resume()

        let intSource = DispatchSource.makeSignalSource(signal: SIGINT, queue: sigQueue)
        intSource.setEventHandler { stopFlag.requestStop() }
        intSource.resume()

        while !stopFlag.shouldStop {
            // Only profiles with a sync folder: an unconfigured agent does nothing, and would
            // hold the profile lock that finishing setup (`gdrox config`) needs.
            let profiles = GdroxIPCClient.discoverProfiles().filter { $0.account_email != nil && $0.sync_root != nil }
            let activeIDs = Set(profiles.map(\.profile_id))

            // Stop agents for profiles that were removed.
            for (pid, proc) in children where !activeIDs.contains(pid) {
                if proc.isRunning {
                    proc.terminate()
                }
                children.removeValue(forKey: pid)
                nextAllowedRestart.removeValue(forKey: pid)
                consecutiveFastExits.removeValue(forKey: pid)
                lastSpawnedAt.removeValue(forKey: pid)
            }

            let now = Date()
            for profile in profiles {
                let pid = profile.profile_id
                if let existing = children[pid] {
                    if existing.isRunning {
                        continue
                    }
                    // Child exited: apply exponential crash-loop backoff (up to 60s) if it died within 15s.
                    if let spawned = lastSpawnedAt[pid], now.timeIntervalSince(spawned) < 15.0 {
                        let count = (consecutiveFastExits[pid] ?? 0) + 1
                        consecutiveFastExits[pid] = count
                        let delay = min(pow(2.0, Double(min(count, 6))), 60.0)
                        nextAllowedRestart[pid] = now.addingTimeInterval(delay)
                    } else {
                        consecutiveFastExits[pid] = 0
                    }
                    children.removeValue(forKey: pid)
                }

                if let earliest = nextAllowedRestart[pid], now < earliest {
                    continue
                }
                if GdroxAgentFiles.isUnderMaintenance(profileID: pid, now: now) {
                    continue
                }
                // Another agent (the app's own) or an offline `gdrox` command holds the profile.
                if GdroxAgentFiles.isProfileLocked(profileID: pid) {
                    continue
                }

                let proc = Process()
                proc.executableURL = URL(fileURLWithPath: agentBinary)
                proc.arguments = ["--profile", pid]
                let log = GdroxAgentFiles.openAgentLog(profileID: pid)
                proc.standardOutput = log ?? FileHandle.nullDevice
                proc.standardError = log ?? FileHandle.nullDevice
                do {
                    try proc.run()
                    children[pid] = proc
                    lastSpawnedAt[pid] = now
                } catch {
                    fputs("GdroxSupervisor: failed to spawn agent for \(pid): \(error)\n", stderr)
                }
            }

            // Sleep in short slices so SIGTERM stops promptly.
            for _ in 0..<25 {
                if stopFlag.shouldStop { break }
                Thread.sleep(forTimeInterval: 0.2)
            }
        }

        // Cleanly terminate all child `gdrox-agent` processes before exiting.
        for (_, proc) in children where proc.isRunning {
            proc.terminate()
        }
        let deadline = Date().addingTimeInterval(3.0)
        while Date() < deadline && children.values.contains(where: \.isRunning) {
            Thread.sleep(forTimeInterval: 0.1)
        }
        for (_, proc) in children where proc.isRunning {
            kill(proc.processIdentifier, SIGKILL)
        }
        termSource.cancel()
        intSource.cancel()
    }

    private static func resolveAgentBinary() -> String {
        if let envPath = ProcessInfo.processInfo.environment["GDROX_AGENT_BIN"], !envPath.isEmpty {
            return envPath
        }
        // Inside Gdrox.app/Contents/MacOS/GdroxSupervisor -> sibling `gdrox-agent`.
        let selfURL = URL(fileURLWithPath: CommandLine.arguments[0]).deletingLastPathComponent()
        let sibling = selfURL.appendingPathComponent("gdrox-agent").path
        if FileManager.default.isExecutableFile(atPath: sibling) {
            return sibling
        }
        return "/usr/local/bin/gdrox-agent"
    }
}

private final class StopFlag: @unchecked Sendable {
    private let lock = NSLock()
    private var stopped = false

    var shouldStop: Bool {
        lock.lock()
        defer { lock.unlock() }
        return stopped
    }

    func requestStop() {
        lock.lock()
        stopped = true
        lock.unlock()
    }
}
