// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "GdroxMacOS",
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
            path: "Sources/GdroxIPC"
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
