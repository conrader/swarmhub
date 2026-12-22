import Foundation
import Testing
@testable import SwarmHubCore

struct SwarmHubL10nTests {
    private static let expectedLocales: [String] = [
        "en", "pl", "de", "es", "fr", "it", "pt-BR", "nl", "uk", "ja", "ko", "zh-Hans",
    ]

    private static func loadStrings(forLocale locale: String) throws -> [String: String] {
        let localeBundle = try #require(
            SwarmHubL10n.bundle(forLocale: locale),
            "Missing \(locale).lproj in SwarmHubCore bundle"
        )
        let stringsURL = try #require(
            localeBundle.url(forResource: "Localizable", withExtension: "strings"),
            "Missing Localizable.strings in \(locale).lproj"
        )
        let data = try Data(contentsOf: stringsURL)
        let plist = try PropertyListSerialization.propertyList(from: data, format: nil)
        return try #require(plist as? [String: String], "Failed to parse \(locale).lproj/Localizable.strings")
    }

    @Test func allTwelveLocalesAreBundled() throws {
        #expect(SwarmHubL10n.supportedLocales == Self.expectedLocales)
        for locale in Self.expectedLocales {
            let bundle = SwarmHubL10n.bundle(forLocale: locale)
            #expect(bundle != nil, "Expected \(locale).lproj to be bundled in SwarmHubCore")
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
        #expect(SwarmHubL10n.tr("All done", locale: "en") == "All done")
        #expect(SwarmHubL10n.tr("All done", locale: "pl") == "Wszystko gotowe")
        #expect(SwarmHubL10n.tr("All done", locale: "de") == "Alles erledigt")

        #expect(SwarmHubL10n.tr("Allow once", locale: "pl") == "Zezwól raz")
        #expect(SwarmHubL10n.tr("Allow once", locale: "de") == "Einmal erlauben")

        #expect(SwarmHubL10n.tr("%lld days", Int64(5), locale: "pl") == "5 dni")
        #expect(SwarmHubL10n.tr("%lld days", Int64(5), locale: "de") == "5 Tage")

        #expect(SwarmHubL10n.tr("%@ to %@", "Alice", "Bob", locale: "pl") == "Alice do Bob")
        #expect(SwarmHubL10n.tr("%@ to %@", "Alice", "Bob", locale: "de") == "Alice an Bob")
    }
}
