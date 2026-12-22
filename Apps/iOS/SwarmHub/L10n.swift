import Foundation
import SwarmHubCore

/// Localization helper for the iOS `SwarmHub` app target.
/// Reads `<lang>.lproj/Localizable.strings` bundled into `SwarmHub.app` by Xcode.
enum L10n {
    static let supportedLocales = SwarmHubL10n.supportedLocales
    static let bundle: Bundle = .main

    static func bundle(forLocale locale: String) -> Bundle? {
        SwarmHubL10n.bundle(forLocale: locale, in: bundle)
    }

    static func tr(_ key: String, table: String? = nil, locale: String? = nil) -> String {
        SwarmHubL10n.localized(key, in: bundle, table: table, locale: locale)
    }

    static func tr(_ key: String, _ args: CVarArg..., table: String? = nil, locale: String? = nil) -> String {
        SwarmHubL10n.format(key, in: bundle, table: table, locale: locale, arguments: args)
    }
}
