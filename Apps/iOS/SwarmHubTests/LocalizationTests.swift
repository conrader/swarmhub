import Foundation
import SwarmHubCore
import Testing
@testable import SwarmHub

struct LocalizationTests {
    private static let expectedLocales: [String] = [
        "en", "pl", "de", "es", "fr", "it", "pt-BR", "nl", "uk", "ja", "ko", "zh-Hans",
    ]

    private static func loadStrings(forLocale locale: String) throws -> [String: String] {
        let localeBundle = try #require(
            L10n.bundle(forLocale: locale),
            "Missing \(locale).lproj in iOS SwarmHub bundle"
        )
        let stringsURL = try #require(
            localeBundle.url(forResource: "Localizable", withExtension: "strings"),
            "Missing Localizable.strings in \(locale).lproj"
        )
        let data = try Data(contentsOf: stringsURL)
        let plist = try PropertyListSerialization.propertyList(from: data, format: nil)
        return try #require(plist as? [String: String], "Failed to parse \(locale).lproj/Localizable.strings")
    }

    @Test func allTwelveLocalesAreBundledInIOSApp() throws {
        #expect(L10n.supportedLocales == Self.expectedLocales)
        for locale in Self.expectedLocales {
            let bundle = L10n.bundle(forLocale: locale)
            #expect(bundle != nil, "Expected \(locale).lproj to be bundled in iOS SwarmHub")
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

    @Test func placesAndBotStatesAreTranslatedInEveryLanguage() throws {
        let words = ["Needs you", "Working", "Finished", "Resting", "Sleeping", "Pinned", "Waiting for you", "%@ waits for you", "%@ is ready",
                     "%@ is asleep and wakes when you write", "Its helpers are working", "Server status", "Usage limits", "Server load", "%lld%% used"]
        let english = try Self.loadStrings(forLocale: "en")
        for word in words { #expect(english[word] == word) }
        for locale in Self.expectedLocales where locale != "en" {
            let strings = try Self.loadStrings(forLocale: locale)
            for word in words { #expect(strings[word] != nil, "Missing '\(word)' in \(locale).lproj") }
            #expect(strings["Needs you"] != "Needs you" && strings["Working"] != "Working", "\(locale) says it in English")
        }
        #expect(L10n.tr("Needs you", locale: "pl") == "Czeka na ciebie")
        #expect(L10n.tr("%lld%% used", Int64(41), locale: "pl") == "Wykorzystano 41%")
    }

    @Test func polishAndGermanRuntimeLookups() {
        #expect(L10n.tr("About", locale: "en") == "About")
        #expect(L10n.tr("About", locale: "pl") == "O aplikacji")
        #expect(L10n.tr("About", locale: "de") == "Über")

        #expect(L10n.tr("Access duration", locale: "pl") == "Czas dostępu")
        #expect(L10n.tr("Access duration", locale: "de") == "Zugriffsdauer")

        #expect(L10n.tr("Activity", locale: "pl") == "Aktywność")
        #expect(L10n.tr("Activity", locale: "de") == "Aktivität")

        #expect(
            L10n.tr("This replaces the server this iPhone is connected to with %@.", "office.local", locale: "pl")
                == "Zastąpi to serwer, z którym obecnie połączony jest ten iPhone, serwerem office.local."
        )
        #expect(
            L10n.tr("This replaces the server this iPhone is connected to with %@.", "office.local", locale: "de")
                == "Dadurch wird der aktuell mit diesem iPhone verbundene Server durch office.local ersetzt."
        )
    }
}
