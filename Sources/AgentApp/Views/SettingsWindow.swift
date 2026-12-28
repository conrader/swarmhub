import AppKit
import SwiftUI

/// The Settings window's sizes. The tests hold them to the panes the sidebar lists and to the smallest MacBook screen.
enum SettingsWindowMetrics {
    /// The window's own title row holds the pane's name, level with the traffic lights; there is no second header.
    static let titleBarHeight: CGFloat = ChromeMetrics.titleRow
    /// Fixed: the sidebar has no divider to drag, so nothing can narrow or collapse it. Leaves the panes 540 pt at the least.
    static let sidebarWidth: CGFloat = 220
    /// Every pane in the sidebar shows without scrolling.
    static let minimum = CGSize(width: 760, height: 580)
    /// Fits a 13-inch MacBook at 1280 × 800, under the menu bar and over the Dock.
    static let standard = CGSize(width: 860, height: 700)

    /// The frame to give a window that opens with `frame` on a screen with `visible` room. A side saved below the minimum
    /// (by a version that allowed it) goes to the standard size, not just to the minimum; no side is larger than the
    /// screen. The top left corner stays unless the window would leave the screen. A frame that is fine is returned as it is.
    static func fitted(_ frame: CGRect, in visible: CGRect) -> CGRect {
        let width = min(frame.width < minimum.width ? standard.width : frame.width, visible.width)
        let height = min(frame.height < minimum.height ? standard.height : frame.height, visible.height)
        guard width != frame.width || height != frame.height else { return frame }
        return CGRect(x: max(visible.minX, min(frame.minX, visible.maxX - width)),
                      y: max(visible.minY, min(frame.maxY - height, visible.maxY - height)),
                      width: width, height: height)
    }
}

/// Makes the title bar part of the content, as `.hiddenTitleBar` does for the main window. SwiftUI gives a Settings window
/// the `.preference` toolbar style, which stacks a toolbar under the title; that was the empty band over every pane.
@MainActor enum SettingsWindowChrome {
    static func apply(to window: NSWindow) {
        // Renders and tests mount Settings in a borderless window, which has no title bar to hide.
        guard window.styleMask.contains(.titled) else { return }
        window.styleMask.insert(.fullSizeContentView)
        window.titlebarAppearsTransparent = true
        window.titleVisibility = .hidden
        window.titlebarSeparatorStyle = .none
        window.toolbarStyle = .unifiedCompact
        guard let visible = (window.screen ?? NSScreen.main)?.visibleFrame else { return }
        let frame = SettingsWindowMetrics.fitted(window.frame, in: visible)
        if frame != window.frame { window.setFrame(frame, display: window.isVisible) }
    }
}

/// Sets up the window Settings is shown in.
struct SettingsWindowSetup: NSViewRepresentable {
    func makeNSView(context: Context) -> SettingsWindowSetupView { SettingsWindowSetupView() }
    func updateNSView(_ view: SettingsWindowSetupView, context: Context) {}
}

final class SettingsWindowSetupView: NSView {
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
    override func isAccessibilityElement() -> Bool { false }
    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        guard let window else { return }
        SettingsWindowChrome.apply(to: window)
        // The saved frame may be restored after the content is in the window.
        DispatchQueue.main.async { [weak self] in
            if let window = self?.window { SettingsWindowChrome.apply(to: window) }
        }
    }
}

/// The pane's name in the window's title row: the one header of a pane, and where the window is dragged by.
struct SettingsTitleBar: View {
    let title: String

    var body: some View {
        VStack(spacing: 0) {
            Text(title).font(.headline).lineLimit(1).accessibilityAddTraits(.isHeader)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, FrameMetrics.padX)
                .frame(height: SettingsWindowMetrics.titleBarHeight)
                .windowDragStrip(probe: "settings_header")
            Rectangle().fill(AppColor.separator).frame(height: 0.5).accessibilityHidden(true)
        }
    }
}
