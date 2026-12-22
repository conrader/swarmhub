import Foundation

/// Shared localization lookup and bundle resolution for `SwarmHubCore` (and `SwarmHubUI`),
/// plus reusable locale-resolution and placeholder-validation helpers for macOS and iOS apps.
public enum SwarmHubL10n {
    /// Canonical list of the 12 supported Apple localizations (base `en` first).
    public static let supportedLocales: [String] = [
        "en",
        "pl",
        "de",
        "es",
        "fr",
        "it",
        "pt-BR",
        "nl",
        "uk",
        "ja",
        "ko",
        "zh-Hans",
    ]

    private final class BundleFinder: NSObject {}

    /// Safely resolves the `SwarmHubCore` localization bundle across:
    /// 1. Packaged macOS `.app` (`Contents/Resources/SwarmHubCoreL10n`, avoiding unsealed root bundles and `Bundle.module` traps)
    /// 2. Packaged iOS `.app` / embedded SwiftPM resource bundle (`SwarmHubCore_SwarmHubCore.bundle`)
    /// 3. SwiftPM `swift build` / `swift test` (`Bundle.module`)
    public static let bundle: Bundle = {
        let bundleName = "SwarmHubCore_SwarmHubCore"
        let executableDir = Bundle.main.executableURL?.deletingLastPathComponent()
        let candidates: [URL?] = [
            Bundle.main.resourceURL?.appendingPathComponent("SwarmHubCoreL10n"),
            Bundle.main.resourceURL?.appendingPathComponent("\(bundleName).bundle"),
            Bundle.main.bundleURL.appendingPathComponent("\(bundleName).bundle"),
            executableDir?.appendingPathComponent("AgentApp.resources/SwarmHubCoreL10n"),
            executableDir?.appendingPathComponent("\(bundleName).bundle"),
            Bundle(for: BundleFinder.self).resourceURL?.appendingPathComponent("\(bundleName).bundle"),
            Bundle(for: BundleFinder.self).bundleURL.appendingPathComponent("\(bundleName).bundle"),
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

    /// Resolves a specific `<locale>.lproj` sub-bundle inside `baseBundle`.
    public static func bundle(forLocale locale: String, in baseBundle: Bundle = SwarmHubL10n.bundle) -> Bundle? {
        let candidates = [
            locale,
            locale.replacingOccurrences(of: "_", with: "-"),
            locale.lowercased(),
        ]
        for candidate in candidates {
            if let path = baseBundle.path(forResource: candidate, ofType: "lproj"),
               let localizedBundle = Bundle(path: path) {
                return localizedBundle
            }
        }
        return nil
    }

    /// Looks up a localized string in `baseBundle` (or a forced `locale` for tests/previews).
    public static func localized(
        _ key: String,
        in baseBundle: Bundle = SwarmHubL10n.bundle,
        table: String? = nil,
        locale: String? = nil
    ) -> String {
        if let locale, let lproj = bundle(forLocale: locale, in: baseBundle) {
            return lproj.localizedString(forKey: key, value: key, table: table)
        }
        return baseBundle.localizedString(forKey: key, value: key, table: table)
    }

    /// Formats a localized string in `baseBundle` using printf-style format specifiers (`%@`, `%lld`, `%d`, etc.).
    public static func format(
        _ key: String,
        in baseBundle: Bundle = SwarmHubL10n.bundle,
        table: String? = nil,
        locale: String? = nil,
        arguments: [CVarArg]
    ) -> String {
        let template = localized(key, in: baseBundle, table: table, locale: locale)
        guard !arguments.isEmpty else { return template }
        let formatLocale = locale.map(Locale.init(identifier:)) ?? Locale.current
        return String(format: template, locale: formatLocale, arguments: arguments)
    }

    /// Translates `key` from `SwarmHubCore`'s localization bundle.
    public static func tr(_ key: String, table: String? = nil, locale: String? = nil) -> String {
        localized(key, in: bundle, table: table, locale: locale)
    }

    /// Translates and formats `key` from `SwarmHubCore`'s localization bundle.
    public static func tr(_ key: String, _ args: CVarArg..., table: String? = nil, locale: String? = nil) -> String {
        format(key, in: bundle, table: table, locale: locale, arguments: args)
    }

    /// Extracts normalized printf/Cocoa format specifiers from a localized format template,
    /// ignoring escaped literal `%%`. Used by localization test suites to verify placeholder parity.
    public static func formatSpecifiers(in template: String) -> [String] {
        // Matches e.g. %@, %1$@, %d, %lld, %ld, %.1f, %2$.2f, %u, %zu, etc., while skipping %%.
        let pattern = #"%(?:%|(?:\d+\$)?[-+#0 ]*(?:\d+|\*)?(?:\.(?:\d+|\*))?(?:hh|h|ll|l|q|L|z|t|j)?[@dDiouxXfFeEgGaAcCsSp])"#
        guard let regex = try? NSRegularExpression(pattern: pattern) else { return [] }
        let nsRange = NSRange(template.startIndex..<template.endIndex, in: template)
        var specs: [String] = []
        for match in regex.matches(in: template, range: nsRange) {
            guard let range = Range(match.range, in: template) else { continue }
            let token = String(template[range])
            if token == "%%" { continue }
            // Strip positional index (e.g. %1$@ -> %@) when comparing multiset of placeholders,
            // because some languages reorder arguments while preserving exact types.
            let normalized = token.replacingOccurrences(of: #"^%\d+\$"#, with: "%", options: .regularExpression)
            specs.append(normalized)
        }
        return specs.sorted()
    }
}
