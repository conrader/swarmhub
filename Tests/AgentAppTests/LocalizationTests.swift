import Foundation
import SwarmHubCore
import Testing
@testable import AgentApp

struct LocalizationTests {
    private static let expectedLocales: [String] = [
        "en", "pl", "de", "es", "fr", "it", "pt-BR", "nl", "uk", "ja", "ko", "zh-Hans",
    ]

    private static func loadStrings(forLocale locale: String) throws -> [String: String] {
        let localeBundle = try #require(
            L10n.bundle(forLocale: locale),
            "Missing \(locale).lproj in AgentApp bundle"
        )
        let stringsURL = try #require(
            localeBundle.url(forResource: "Localizable", withExtension: "strings"),
            "Missing Localizable.strings in \(locale).lproj"
        )
        let data = try Data(contentsOf: stringsURL)
        let plist = try PropertyListSerialization.propertyList(from: data, format: nil)
        return try #require(plist as? [String: String], "Failed to parse \(locale).lproj/Localizable.strings")
    }

    @Test func allTwelveLocalesAreBundledInAgentApp() throws {
        #expect(L10n.supportedLocales == Self.expectedLocales)
        for locale in Self.expectedLocales {
            let bundle = L10n.bundle(forLocale: locale)
            #expect(bundle != nil, "Expected \(locale).lproj to be bundled in AgentApp")
            #expect(
                bundle?.url(forResource: "Localizable", withExtension: "strings") != nil,
                "Expected Localizable.strings in \(locale).lproj"
            )
        }
    }

    @Test func allLocalesHaveKeyParityNonEmptyValuesAndMatchingPlaceholders() throws {
        let english = try Self.loadStrings(forLocale: "en")
        #expect(!english.isEmpty)

        for locale in Self.expectedLocales where locale != "en" {
            let localized = try Self.loadStrings(forLocale: locale)
            for (key, englishValue) in english {
                let translated = localized[key]
                #expect(translated != nil, "Missing key '\(key)' in \(locale).lproj")
                if let translated {
                    #expect(
                        !translated.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
                        "Empty translation for '\(key)' in \(locale).lproj"
                    )
                    let enSpecs = SwarmHubL10n.formatSpecifiers(in: englishValue)
                    let locSpecs = SwarmHubL10n.formatSpecifiers(in: translated)
                    #expect(
                        locSpecs == enSpecs,
                        "Format specifier mismatch for '\(key)' in \(locale).lproj: expected \(enSpecs), got \(locSpecs)"
                    )
                }
            }
        }
    }

    @Test func polishAndGermanRuntimeLookups() {
        #expect(L10n.tr("1 approval waiting", locale: "en") == "1 approval waiting")
        #expect(L10n.tr("1 approval waiting", locale: "pl") == "1 oczekująca akceptacja")
        #expect(L10n.tr("1 approval waiting", locale: "de") == "1 Genehmigung ausstehend")

        #expect(L10n.tr("1 bot active", locale: "pl") == "1 aktywny bot")
        #expect(L10n.tr("1 bot active", locale: "de") == "1 Bot aktiv")

        #expect(L10n.tr("%@ requests %@", "Bot", "access", locale: "pl") == "Bot prosi o access")
        #expect(L10n.tr("%@ requests %@", "Bot", "access", locale: "de") == "Bot fordert access an")

        #expect(L10n.tr("%@, %lld chats", "Alice", Int64(3), locale: "pl") == "Alice, 3 czatów")
        #expect(L10n.tr("%@, %lld chats", "Alice", Int64(3), locale: "de") == "Alice, 3 Chats")
    }
}
