import AppKit
import SwiftUI

/// The app's only way to open something outside itself: a page in the browser, a file in Finder, another app. In a test
/// run nothing is opened; the call is reported to the test bundle's sentinel as production access, so a test that would
/// put a browser tab on the screen fails instead. `probe` is the guard test's marker: its deliberate call is only logged.
@MainActor enum ExternalLink {

    @discardableResult static func open(_ url: URL, probe: String? = nil) -> Bool {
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
