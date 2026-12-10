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

import Darwin
import Foundation

/// Per-profile files shared by the app and the Supervisor, so both start agents the same way.
public enum GdroxAgentFiles {
    /// A maintenance sentinel older than this is left over from a crashed app and is ignored.
    public static let maintenanceMaxAge: TimeInterval = 600

    static func profileDirectory(_ profileID: String) -> URL {
        URL(fileURLWithPath: NSHomeDirectory())
            .appendingPathComponent("Library/Application Support/Gdrox/profiles")
            .appendingPathComponent(profileID)
    }

    public static func maintenanceSentinel(profileID: String) -> URL {
        profileDirectory(profileID).appendingPathComponent("maintenance")
    }

    /// Written while the app runs a `gdrox` command that needs the agent stopped: the Supervisor
    /// must not start the agent again until it is removed (#152).
    public static func beginMaintenance(profileID: String) {
        let url = maintenanceSentinel(profileID: profileID)
        try? FileManager.default.createDirectory(
            at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        FileManager.default.createFile(atPath: url.path, contents: nil)
    }

    public static func endMaintenance(profileID: String) {
        try? FileManager.default.removeItem(at: maintenanceSentinel(profileID: profileID))
    }

    public static func isUnderMaintenance(profileID: String, now: Date = Date()) -> Bool {
        sentinelIsFresh(at: maintenanceSentinel(profileID: profileID), now: now)
    }

    static func sentinelIsFresh(at url: URL, now: Date) -> Bool {
        let path = url.path
        guard let attrs = try? FileManager.default.attributesOfItem(atPath: path),
              let modified = attrs[.modificationDate] as? Date else { return false }
        return now.timeIntervalSince(modified) < maintenanceMaxAge
    }

    /// True while an agent or an offline `gdrox` command holds the profile's `agent.lock` (#152).
    public static func isProfileLocked(profileID: String) -> Bool {
        lockIsHeld(at: profileDirectory(profileID).appendingPathComponent("agent.lock"))
    }

    /// Probes the `flock` that `ProfileLock` takes, releasing it at once. A missing lock file
    /// means nobody holds it.
    static func lockIsHeld(at url: URL) -> Bool {
        let fd = open(url.path, O_RDONLY | O_CLOEXEC)
        guard fd >= 0 else { return false }
        defer { close(fd) }
        if flock(fd, LOCK_EX | LOCK_NB) == 0 {
            flock(fd, LOCK_UN)
            return false
        }
        return errno == EWOULDBLOCK
    }

    public static func agentLogURL(profileID: String) -> URL {
        URL(fileURLWithPath: NSHomeDirectory()).appendingPathComponent("Library/Logs/Gdrox/agent-\(profileID).log")
    }

    /// Appends to `~/Library/Logs/Gdrox/agent-<id>.log`, or nil if it can't be opened.
    public static func openAgentLog(profileID: String) -> FileHandle? {
        let logFile = agentLogURL(profileID: profileID)
        try? FileManager.default.createDirectory(at: logFile.deletingLastPathComponent(), withIntermediateDirectories: true)
        if !FileManager.default.fileExists(atPath: logFile.path) {
            FileManager.default.createFile(atPath: logFile.path, contents: nil)
        }
        guard let fh = try? FileHandle(forWritingTo: logFile) else { return nil }
        _ = try? fh.seekToEnd()
        return fh
    }
}
