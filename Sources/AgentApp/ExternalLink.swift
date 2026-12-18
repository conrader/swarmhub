import AppKit
import SwiftUI

/// The app's only way to open something outside itself: a page in the browser, a file in Finder, another app. In a test
/// run nothing is opened; the call is reported to the test bundle's sentinel as production access, so a test that would
/// put a browser tab on the screen fails instead. `probe` is the guard test's marker: its deliberate call is only logged.
@MainActor enum ExternalLink {

    /// macOS `NSWorkspace.shared.open` fails with `OSStatus -50` (`paramErr`) when given a scheme-less relative URL
    /// or malformed URL. Only URLs with a valid scheme and target may leave the app.
    nonisolated static func canOpenURL(_ url: URL) -> Bool {
        guard let rawScheme = url.scheme?.trimmingCharacters(in: .whitespacesAndNewlines),
              !rawScheme.isEmpty,
              let first = rawScheme.unicodeScalars.first,
              ("A"..."Z").contains(first) || ("a"..."z").contains(first),
              rawScheme.unicodeScalars.allSatisfy({
                  ("A"..."Z").contains($0) || ("a"..."z").contains($0) || ("0"..."9").contains($0)
                      || $0 == "+" || $0 == "-" || $0 == "."
              }) else {
            return false
        }
        let scheme = rawScheme.lowercased()
        if scheme == "http" || scheme == "https" {
            guard let host = url.host, !host.isEmpty else { return false }
            return true
        }
        if scheme == "file" {
            let path = url.path(percentEncoded: false)
            return path.hasPrefix("/") && !path.contains("\0")
        }
        let raw = url.absoluteString
        return raw.count > rawScheme.count + 1
    }

    @discardableResult static func open(_ url: URL, probe: String? = nil) -> Bool {
        guard canOpenURL(url) else { return false }
        if TestRunGuard.refuses("open \(url.absoluteString)", probe: probe) { return false }
        return NSWorkspace.shared.open(url)
    }

    static func action(probe: String? = nil) -> OpenURLAction {
        OpenURLAction { url in open(url, probe: probe) ? .handled : .discarded }
    }

    static func revealInFinder(_ url: URL) {
        revealInFinder([url])
    }

    static func revealInFinder(_ urls: [URL]) {
        guard let first = urls.first, !TestRunGuard.refuses("reveal \(first.path)") else { return }
        NSWorkspace.shared.activateFileViewerSelecting(urls)
    }

    static func openApplication(at url: URL, probe: String? = nil) {
        if TestRunGuard.refuses("open app \(url.path)", probe: probe) { return }
        NSWorkspace.shared.openApplication(at: url, configuration: NSWorkspace.OpenConfiguration())
    }
}

extension View {
    /// Install at window roots so SwiftUI links and actions captured by AppKit share the guarded opener.
    func openingExternalLinks(probe: String? = nil) -> some View {
        environment(\.openURL, ExternalLink.action(probe: probe))
    }

    /// A reply handles its own media links inside the window. Other links keep the enclosing view's policy.
    func previewReplyLinks(_ preview: @escaping (URL) -> Bool) -> some View {
        transformEnvironment(\.openURL) { action in
            let inherited = action
            action = OpenURLAction { url in
                if !preview(url) { inherited(url) }
                return .handled
            }
        }
    }
}
