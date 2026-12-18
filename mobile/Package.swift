// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "RuagentMobile",
    platforms: [
        // iOS 17+ for NavigationStack / Observation; macOS so `swift test`
        // and `swift build` can run headless (no iOS SDK needed).
        .iOS(.v17),
        .macOS(.v14),
    ],
    products: [
        .library(name: "RuagentCore", targets: ["RuagentCore"]),
        .library(name: "RuagentMobile", targets: ["RuagentMobile"]),
        .executable(name: "ruagent-driver", targets: ["OfflineDriver"]),
    ],
    dependencies: [
        // iphone-chat-mac-parity-1126 errata §2: Markdown rendering is a
        // mature parser/renderer, not a hand-rolled one. Exact pins.
        //   swift-markdown-ui 2.4.1 (MIT, cmark-gfm — tables, strikethrough,
        //     task lists, autolinks; NetworkImage is never exercised: both
        //     image providers are replaced with offline placeholders).
        //   HighlightSwift v1.2.0 (MIT, highlight.js over JavaScriptCore —
        //     no web engine, github light/dark themes) for fenced code.
        .package(url: "https://github.com/gonzalezreal/swift-markdown-ui", exact: "2.4.1"),
        .package(url: "https://github.com/appstefan/HighlightSwift", exact: "1.2.0"),
    ],
    targets: [
        .target(name: "RuagentCore"),
        .target(
            name: "RuagentMobile",
            dependencies: [
                "RuagentCore",
                .product(name: "MarkdownUI", package: "swift-markdown-ui"),
                .product(name: "HighlightSwift", package: "HighlightSwift"),
            ]
        ),
        // Offline fixture driver built through SwiftPM. `live/` is the
        // interactive loopback driver and stays OUT of this target.
        .executableTarget(
            name: "OfflineDriver",
            dependencies: ["RuagentCore", "RuagentMobile"],
            path: "driver",
            exclude: ["live"]
        ),
        .target(
            name: "TestSupport",
            dependencies: ["RuagentCore"],
            path: "Tests/TestSupport"
        ),
        .testTarget(
            name: "RuagentCoreTests",
            // RuagentMobile is here for the worker/activity wire
            // roundtrip: the byte-exact server fixture must survive
            // the real merger + projection machine, and that machine
            // lives in the mobile target. No production dependency
            // changes — test targets only.
            dependencies: ["RuagentCore", "RuagentMobile", "TestSupport"]
        ),
        .testTarget(
            name: "RuagentMobileTests",
            dependencies: ["RuagentMobile", "RuagentCore", "TestSupport"]
        ),
    ]
)
