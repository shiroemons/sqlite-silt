// swift-tools-version: 5.9
import Foundation
import PackageDescription

let packageRoot = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
let xcframeworkPath = packageRoot
    .appendingPathComponent("Artifacts/SiltFFI.xcframework")
    .path
let useXCFramework = FileManager.default.fileExists(atPath: xcframeworkPath)

let workspaceRoot = packageRoot
    .deletingLastPathComponent()
    .deletingLastPathComponent()
let releaseLibDir = workspaceRoot.appendingPathComponent("target/release-ext").path
let debugLibDir = workspaceRoot.appendingPathComponent("target/debug").path
// `just test-swift` names the build it just made, as an older release build may still be around.
let localLibDir = Context.environment["SILT_FFI_LIB_DIR"]
    ?? (FileManager.default.fileExists(atPath: "\(releaseLibDir)/libsilt_ffi.a")
        ? releaseLibDir
        : debugLibDir)

var targets: [Target] = []

if useXCFramework {
    targets.append(
        .binaryTarget(
            name: "CSilt",
            path: "Artifacts/SiltFFI.xcframework"
        )
    )
} else {
    targets.append(
        .target(
            name: "CSilt",
            path: "Sources/CSilt",
            publicHeadersPath: "include",
            linkerSettings: [
                .unsafeFlags(["-L\(localLibDir)"]),
                .linkedLibrary("silt_ffi"),
            ]
        )
    )
}

targets.append(
    .target(
        name: "Silt",
        dependencies: ["CSilt"],
        path: "Sources/Silt"
    )
)

targets.append(
    .executableTarget(
        name: "SiltSmokeTest",
        dependencies: ["Silt"],
        path: "Sources/SiltSmokeTest"
    )
)

targets.append(
    .testTarget(
        name: "SiltTests",
        dependencies: ["Silt"],
        path: "Tests/SiltTests"
    )
)

let package = Package(
    name: "Silt",
    platforms: [
        .iOS(.v15),
        .macOS(.v13),
    ],
    products: [
        .library(
            name: "Silt",
            targets: ["Silt"]
        ),
    ],
    targets: targets
)
