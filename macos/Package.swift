// swift-tools-version: 6.0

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

import PackageDescription

let package = Package(
    name: "GdroxMacOS",
    defaultLocalization: "en",
    platforms: [
        .macOS(.v14)
    ],
    products: [
        .library(name: "GdroxIPC", targets: ["GdroxIPC"]),
        .library(name: "GdroxFinderSync", targets: ["GdroxFinderSync"]),
        .executable(name: "GdroxApp", targets: ["GdroxApp"]),
        .executable(name: "GdroxSupervisor", targets: ["GdroxSupervisor"]),
    ],
    targets: [
        .target(
            name: "GdroxIPC",
            path: "Sources/GdroxIPC",
            resources: [.process("Resources")]
        ),
        .target(
            name: "GdroxFinderSync",
            dependencies: ["GdroxIPC"],
            path: "Sources/GdroxFinderSync"
        ),
        .executableTarget(
            name: "GdroxApp",
            dependencies: ["GdroxIPC"],
            path: "Sources/GdroxApp",
            resources: [.process("Resources")]
        ),
        .executableTarget(
            name: "GdroxSupervisor",
            dependencies: ["GdroxIPC"],
            path: "Sources/GdroxSupervisor"
        ),
        .testTarget(
            name: "GdroxIPCTests",
            dependencies: ["GdroxIPC"],
            path: "Tests/GdroxIPCTests"
        ),
    ]
)
