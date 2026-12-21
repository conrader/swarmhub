import Foundation
import SwiftUI
import SwarmHubCore
import WebKit

/// Bundled `viewer.html` + `novnc.js` asset loader for iOS VNC fallback.
enum MobileBrowserBoxVNCAssets {
    static let loaded = Task.detached(priority: .userInitiated) { () -> (page: String, script: String)? in
        guard let pageURL = resource(named: "viewer", ext: "html"),
              let moduleURL = resource(named: "novnc", ext: "js"),
              let page = try? String(contentsOf: pageURL, encoding: .utf8),
              let module = try? String(contentsOf: moduleURL, encoding: .utf8),
              let script = BrowserBoxURL.classicScript(fromModule: module) else {
            return nil
        }
        return (page, script)
    }

    private static func resource(named name: String, ext: String) -> URL? {
        Bundle.main.url(forResource: name, withExtension: ext, subdirectory: "BrowserBox")
            ?? Bundle.main.url(forResource: name, withExtension: ext)
    }
}

/// `WKWebView` noVNC fallback view used when a server does not advertise H.264 or when H.264 decode/timeout falls back.
struct MobileBrowserBoxWebView: UIViewRepresentable {
    let model: MobileBrowserBoxModel

    func makeCoordinator() -> Coordinator {
        Coordinator(model: model)
    }

    func makeUIView(context: Context) -> WKWebView {
        context.coordinator.makeWebView()
    }

    func updateUIView(_ webView: WKWebView, context: Context) {
        context.coordinator.sync(with: model)
    }

    static func dismantleUIView(_ webView: WKWebView, coordinator: Coordinator) {
        coordinator.teardown()
    }

    @MainActor final class Coordinator: NSObject, WKNavigationDelegate, WKScriptMessageHandler {
        private weak var model: MobileBrowserBoxModel?
        private var webView: WKWebView?
        private var baseURL: URL?
        private var ready = false
        private var installedScript = false
        private var expectingLoad = false
        private var pageLoadID: UUID?
        private var navigation: WKNavigation?
        private var pendingConnect: MobileBrowserBoxModel.VNCConnection?
        private var lastAppliedAttemptID: String?

        init(model: MobileBrowserBoxModel) {
            self.model = model
            super.init()
            bindModelCallbacks(model)
        }

        func makeWebView() -> WKWebView {
            let config = WKWebViewConfiguration()
            config.websiteDataStore = .nonPersistent()
            config.userContentController.add(WeakMessageHandler(self), name: "box")
            let view = WKWebView(frame: .zero, configuration: config)
            view.navigationDelegate = self
            view.isOpaque = false
            view.backgroundColor = MobileBrowserBoxVideoSurfaceView.backgroundUIColor
            view.scrollView.isScrollEnabled = false
            view.scrollView.bounces = false
            view.scrollView.contentInsetAdjustmentBehavior = .never
            webView = view
            if let pending = model?.pendingVNCConnection {
                connect(pending)
            }
            return view
        }

        func sync(with model: MobileBrowserBoxModel) {
            self.model = model
            bindModelCallbacks(model)
            if let pending = model.pendingVNCConnection, pending.attemptID != lastAppliedAttemptID {
                connect(pending)
            }
        }

        func teardown() {
            pageLoadID = nil
            pendingConnect = nil
            ready = false
            webView?.evaluateJavaScript("window.swarmBox && window.swarmBox.disconnect()")
            webView?.configuration.userContentController.removeScriptMessageHandler(forName: "box")
            webView?.navigationDelegate = nil
            webView = nil
            if let model {
                model.onVNCConnect = nil
                model.onVNCDisconnect = nil
                model.onVNCPasteAndTrigger = nil
                model.onVNCSendCtrlShortcut = nil
            }
        }

        private func bindModelCallbacks(_ model: MobileBrowserBoxModel) {
            model.onVNCConnect = { [weak self] connection in
                self?.connect(connection)
            }
            model.onVNCDisconnect = { [weak self] in
                self?.disconnect()
            }
            model.onVNCPasteAndTrigger = { [weak self] text in
                self?.pasteFromClipboard(text)
            }
            model.onVNCSendCtrlShortcut = { [weak self] letter in
                self?.sendCtrlShortcut(letter)
            }
        }

        func connect(_ connection: MobileBrowserBoxModel.VNCConnection) {
            lastAppliedAttemptID = connection.attemptID
            pendingConnect = connection
            guard let webView else { return }
            if baseURL == connection.baseURL, ready {
                flushConnect()
                return
            }
            baseURL = connection.baseURL
            ready = false
            let loadID = UUID()
            pageLoadID = loadID
            Task { @MainActor [weak self] in
                let assets = await MobileBrowserBoxVNCAssets.loaded.value
                guard let self, self.pageLoadID == loadID, let webView = self.webView else { return }
                guard let assets else {
                    self.model?.handleVNCEvent([
                        "event": "error",
                        "detail": "The noVNC viewer resources are missing from this app.",
                        "attempt": connection.attemptID,
                    ])
                    return
                }
                if !self.installedScript {
                    webView.configuration.userContentController.addUserScript(
                        WKUserScript(source: assets.script, injectionTime: .atDocumentStart, forMainFrameOnly: true)
                    )
                    self.installedScript = true
                }
                self.expectingLoad = true
                self.navigation = webView.loadHTMLString(assets.page, baseURL: connection.baseURL)
            }
        }

        func disconnect() {
            pendingConnect = nil
            lastAppliedAttemptID = nil
            guard ready else { return }
            webView?.evaluateJavaScript("window.swarmBox && window.swarmBox.disconnect()")
        }

        func pasteFromClipboard(_ text: String) {
            guard ready, let literal = Self.jsonStringLiteral(text) else { return }
            webView?.evaluateJavaScript("window.swarmBox && window.swarmBox.pasteAndTrigger && window.swarmBox.pasteAndTrigger(\(literal), 80)")
        }

        func sendCtrlShortcut(_ letter: String) {
            guard ready, let literal = Self.jsonStringLiteral(letter) else { return }
            webView?.evaluateJavaScript("window.swarmBox && window.swarmBox.sendCtrlShortcut && window.swarmBox.sendCtrlShortcut(\(literal))")
        }

        private func flushConnect() {
            guard ready, let conn = pendingConnect,
                  let arguments = try? JSONSerialization.data(withJSONObject: [conn.path, conn.control, conn.attemptID]),
                  let list = String(data: arguments, encoding: .utf8) else { return }
            pendingConnect = nil
            webView?.evaluateJavaScript("window.swarmBox && window.swarmBox.connect.apply(null, \(list))")
        }

        // MARK: - WKScriptMessageHandler

        nonisolated func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
            guard let dict = message.body as? [String: Any] else { return }
            let event = dict["event"] as? String
            let control = dict["control"] as? Bool
            let detail = dict["detail"] as? String
            let text = dict["text"] as? String
            let attempt = dict["attempt"] as? String
            Task { @MainActor [weak self] in
                guard let self, let event else { return }
                if event == "ready" {
                    self.ready = true
                    self.flushConnect()
                    return
                }
                var forwarded: [String: Any] = ["event": event]
                if let control { forwarded["control"] = control }
                if let detail { forwarded["detail"] = detail }
                if let text { forwarded["text"] = text }
                if let attempt { forwarded["attempt"] = attempt }
                self.model?.handleVNCEvent(forwarded)
            }
        }

        // MARK: - WKNavigationDelegate

        func webView(_ webView: WKWebView, decidePolicyFor navigationAction: WKNavigationAction) async -> WKNavigationActionPolicy {
            guard expectingLoad, navigationAction.targetFrame?.isMainFrame == true,
                  navigationAction.navigationType == .other else {
                return .cancel
            }
            expectingLoad = false
            return .allow
        }

        func webView(_ webView: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: any Error) {
            handleNavFailure(navigation)
        }

        func webView(_ webView: WKWebView, didFail navigation: WKNavigation!, withError error: any Error) {
            handleNavFailure(navigation)
        }

        func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
            ready = false
            baseURL = nil
            model?.handleVNCEvent(["event": "error", "detail": "The screen viewer stopped."])
        }

        private func handleNavFailure(_ navigation: WKNavigation?) {
            guard let navigation, navigation === self.navigation else { return }
            ready = false
            baseURL = nil
            model?.handleVNCEvent(["event": "error", "detail": "The screen viewer could not load."])
        }

        private static func jsonStringLiteral(_ text: String) -> String? {
            guard let data = try? JSONSerialization.data(withJSONObject: [text]),
                  let array = String(data: data, encoding: .utf8),
                  array.count >= 2 else { return nil }
            return String(array.dropFirst().dropLast())
        }
    }

    private final class WeakMessageHandler: NSObject, WKScriptMessageHandler {
        weak var target: Coordinator?
        init(_ target: Coordinator) { self.target = target }
        func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
            target?.userContentController(userContentController, didReceive: message)
        }
    }
}
