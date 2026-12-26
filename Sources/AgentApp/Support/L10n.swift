import Foundation
import SwarmHubCore

/// Localization helper for the macOS `AgentApp` target.
/// Resolves `Bundle.main` in packaged `SwarmHub.app` (where `scripts/package-release.sh` copies
/// `<lang>.lproj/` directly into `Contents/Resources/`) and `Bundle.module` in SwiftPM `swift build` / `swift test`.
enum L10n {
    static let supportedLocales = SwarmHubL10n.supportedLocales

    static let bundle: Bundle = {
        if Bundle.main.bundleURL.pathExtension == "app",
           Bundle.main.path(forResource: "en", ofType: "lproj") != nil {
            return .main
        }
        let executableDir = Bundle.main.executableURL?.deletingLastPathComponent()
        let candidates: [URL?] = [
            executableDir?.appendingPathComponent("AgentApp_AgentApp.bundle"),
            executableDir?.appendingPathComponent("AgentApp.resources"),
            Bundle.main.resourceURL?.appendingPathComponent("AgentApp_AgentApp.bundle"),
            Bundle.main.resourceURL,
        ]
        for case let url? in candidates {
            if let resolved = Bundle(url: url),
               resolved.path(forResource: "en", ofType: "lproj") != nil {
                return resolved
            }
        }
        #if SWIFT_PACKAGE
        if Bundle.main.bundleURL.pathExtension != "app" {
            return .module
        }
        #endif
        return .main
    }()

    static func bundle(forLocale locale: String) -> Bundle? {
        SwarmHubL10n.bundle(forLocale: locale, in: bundle)
    }

    /// `--render-setup --language <code>`: the language of the pictures. Set once before anything is drawn.
    nonisolated(unsafe) static var renderLocale: String?

    static func tr(_ key: String, table: String? = nil, locale: String? = nil) -> String {
        SwarmHubL10n.localized(key, in: bundle, table: table, locale: locale ?? renderLocale)
    }

    static func tr(_ key: String, _ args: CVarArg..., table: String? = nil, locale: String? = nil) -> String {
        SwarmHubL10n.format(key, in: bundle, table: table, locale: locale ?? renderLocale, arguments: args)
    }
}
