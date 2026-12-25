// swift-tools-version: 5.10
import PackageDescription

let package = Package(
    name: "OpenLapwing",
    platforms: [
        .macOS(.v14)
    ],
    products: [
        .library(name: "LapwingClient", targets: ["LapwingClient"]),
        .executable(name: "OpenLapwingTray", targets: ["OpenLapwingTray"]),
        .executable(name: "OpenLapwingUI", targets: ["OpenLapwingUI"])
    ],
    targets: [
        .target(
            name: "LapwingClient",
            path: "Sources/LapwingClient"
        ),
        .executableTarget(
            name: "OpenLapwingTray",
            dependencies: ["LapwingClient"],
            path: "Sources/OpenLapwingTray"
        ),
        .executableTarget(
            name: "OpenLapwingUI",
            dependencies: ["LapwingClient"],
            path: "Sources/OpenLapwingUI"
        )
    ]
)
