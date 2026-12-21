import SwiftUI
import UIKit
import WebKit

/// Decision returned by `HTMLPreviewNavigationPolicy` for a `WKWebView` navigation attempt.
enum HTMLNavigationDecision: Equatable, Sendable {
    case allow
    case openExternal(URL)
    case cancel
}

/// Safe navigation policy for sandboxed in-app HTML & SVG previews.
/// Allows inline document rendering (`about:blank`, `about:srcdoc`, `data:`, `blob:`, in-page `#anchors`),
/// opens user-tapped `http`/`https` links externally when permitted, and blocks unexpected schemes or redirects.
enum HTMLPreviewNavigationPolicy {
    static func decide(
        url: URL?,
        navigationType: WKNavigationType,
        isMainFrame: Bool,
        allowsExternalLinks: Bool = true
    ) -> HTMLNavigationDecision {
        guard let url else { return .cancel }
        let scheme = url.scheme?.lowercased() ?? ""

        switch scheme {
        case "about":
            let lower = url.absoluteString.lowercased()
            if lower == "about:blank" || lower.hasPrefix("about:blank#") || lower == "about:srcdoc" {
                return .allow
            }
            return .cancel
        case "data", "blob":
            return .allow
        case "http", "https":
            if navigationType == .linkActivated && allowsExternalLinks {
                return .openExternal(url)
            }
            return .cancel
        default:
            return .cancel
        }
    }
}

/// Decoding and responsive wrapper helpers for offline HTML and SVG previews.
enum HTMLDocumentLoader {
    /// Decodes HTML bytes (UTF-8 with/without BOM, UTF-16 with BOM, or ISO-8859-1 fallback).
    static func decodeHTML(from data: Data) -> String? {
        guard !data.isEmpty else { return "" }
        if data.starts(with: [0xFF, 0xFE]) || data.starts(with: [0xFE, 0xFF]) {
            if var utf16 = String(data: data, encoding: .utf16) {
                if utf16.hasPrefix("\u{FEFF}") { utf16.removeFirst() }
                return utf16
            }
        }
        if var utf8 = String(data: data, encoding: .utf8) {
            if utf8.hasPrefix("\u{FEFF}") { utf8.removeFirst() }
            return utf8
        }
        return String(data: data, encoding: .isoLatin1)
    }

    /// True when the HTML document lacks a `<meta name="viewport" ...>` declaration.
    static func needsViewportInjection(in html: String) -> Bool {
        let pattern = #"<meta\b[^>]*\bname\s*=\s*["']?viewport["']?[^>]*>"#
        return html.range(of: pattern, options: [.regularExpression, .caseInsensitive]) == nil
    }

    /// Builds a clean responsive HTML wrapper for rendering an SVG image in a non-JS sandboxed `WKWebView`.
    static func svgDocumentHTML(for svgData: Data) -> String? {
        guard !svgData.isEmpty else { return nil }
        let base64 = svgData.base64EncodedString()
        return """
        <!doctype html>
        <html>
        <head>
        <meta charset="utf-8">
        <meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=6.0, user-scalable=yes">
        <style>
        html, body {
            margin: 0;
            padding: 0;
            width: 100%;
            height: 100%;
            background: transparent;
            display: flex;
            align-items: center;
            justify-content: center;
            color-scheme: light dark;
        }
        img {
            max-width: 100%;
            max-height: 100%;
            object-fit: contain;
            display: block;
        }
        </style>
        </head>
        <body>
        <img src="data:image/svg+xml;base64,\(base64)" alt="">
        </body>
        </html>
        """
    }

    static let viewportUserScriptSource = """
    (function() {
        if (!document.querySelector('meta[name="viewport"]')) {
            var meta = document.createElement('meta');
            meta.name = 'viewport';
            meta.content = 'width=device-width, initial-scale=1.0';
            (document.head || document.documentElement).appendChild(meta);
        }
    })();
    """
}

/// Sandboxed `WKWebView` with `.nonPersistent()` storage, responsive viewport injection,
/// and strict `HTMLPreviewNavigationPolicy` enforcement.
struct SandboxedHTMLWebView: UIViewRepresentable {
    let html: String
    var allowsJavaScript: Bool = true
    var injectViewportIfMissing: Bool = true
    var onLoadingChanged: ((Bool) -> Void)? = nil
    var onError: ((String) -> Void)? = nil
    var onExternalLink: ((URL) -> Void)? = nil

    @MainActor final class Coordinator: NSObject, WKNavigationDelegate, WKUIDelegate {
        var lastHTML: String = ""
        var allowsExternalLinks: Bool
        var onLoadingChanged: ((Bool) -> Void)?
        var onError: ((String) -> Void)?
        var onExternalLink: ((URL) -> Void)?

        init(
            allowsExternalLinks: Bool,
            onLoadingChanged: ((Bool) -> Void)?,
            onError: ((String) -> Void)?,
            onExternalLink: ((URL) -> Void)?
        ) {
            self.allowsExternalLinks = allowsExternalLinks
            self.onLoadingChanged = onLoadingChanged
            self.onError = onError
            self.onExternalLink = onExternalLink
        }

        func webView(_ webView: WKWebView, didStartProvisionalNavigation navigation: WKNavigation!) {
            onLoadingChanged?(true)
        }

        func webView(_ webView: WKWebView, didFinish navigation: WKNavigation!) {
            onLoadingChanged?(false)
        }

        func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
            onLoadingChanged?(false)
            let nsError = error as NSError
            if nsError.domain == NSURLErrorDomain && nsError.code == NSURLErrorCancelled { return }
            onError?(error.localizedDescription)
        }

        func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
            onLoadingChanged?(false)
            let nsError = error as NSError
            if nsError.domain == NSURLErrorDomain && nsError.code == NSURLErrorCancelled { return }
            onError?(error.localizedDescription)
        }

        func webView(
            _ webView: WKWebView,
            decidePolicyFor navigationAction: WKNavigationAction,
            decisionHandler: @escaping @MainActor @Sendable (WKNavigationActionPolicy) -> Void
        ) {
            let isMainFrame = navigationAction.targetFrame?.isMainFrame ?? true
            let decision = HTMLPreviewNavigationPolicy.decide(
                url: navigationAction.request.url,
                navigationType: navigationAction.navigationType,
                isMainFrame: isMainFrame,
                allowsExternalLinks: allowsExternalLinks
            )
            switch decision {
            case .allow:
                decisionHandler(.allow)
            case .openExternal(let url):
                onExternalLink?(url)
                decisionHandler(.cancel)
            case .cancel:
                decisionHandler(.cancel)
            }
        }

        func webView(
            _ webView: WKWebView,
            createWebViewWith configuration: WKWebViewConfiguration,
            for navigationAction: WKNavigationAction,
            windowFeatures: WKWindowFeatures
        ) -> WKWebView? {
            if allowsExternalLinks,
               let url = navigationAction.request.url,
               let scheme = url.scheme?.lowercased(),
               scheme == "http" || scheme == "https"
            {
                onExternalLink?(url)
            }
            return nil
        }
    }

    func makeCoordinator() -> Coordinator {
        Coordinator(
            allowsExternalLinks: allowsJavaScript,
            onLoadingChanged: onLoadingChanged,
            onError: onError,
            onExternalLink: onExternalLink
        )
    }

    func makeUIView(context: Context) -> WKWebView {
        let config = WKWebViewConfiguration()
        config.websiteDataStore = .nonPersistent()
        config.defaultWebpagePreferences.allowsContentJavaScript = allowsJavaScript
        config.allowsInlineMediaPlayback = true
        config.preferences.javaScriptCanOpenWindowsAutomatically = false

        if allowsJavaScript && injectViewportIfMissing && HTMLDocumentLoader.needsViewportInjection(in: html) {
            let script = WKUserScript(
                source: HTMLDocumentLoader.viewportUserScriptSource,
                injectionTime: .atDocumentEnd,
                forMainFrameOnly: true
            )
            config.userContentController.addUserScript(script)
        }

        let webView = WKWebView(frame: .zero, configuration: config)
        webView.navigationDelegate = context.coordinator
        webView.uiDelegate = context.coordinator
        webView.isOpaque = false
        webView.backgroundColor = .systemBackground
        webView.scrollView.backgroundColor = .systemBackground
        webView.allowsBackForwardNavigationGestures = false

        context.coordinator.lastHTML = html
        webView.loadHTMLString(html, baseURL: nil)
        return webView
    }

    func updateUIView(_ webView: WKWebView, context: Context) {
        context.coordinator.onLoadingChanged = onLoadingChanged
        context.coordinator.onError = onError
        context.coordinator.onExternalLink = onExternalLink
        guard context.coordinator.lastHTML != html else { return }
        context.coordinator.lastHTML = html
        webView.loadHTMLString(html, baseURL: nil)
    }
}
