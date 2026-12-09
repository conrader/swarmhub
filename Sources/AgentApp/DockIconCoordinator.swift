import AppKit
import Foundation

/// Controls whether SwarmHub appears in the macOS Dock alongside its menu bar icon.
enum DockIconMode: String, CaseIterable, Identifiable, Sendable {
    case both = "both"
    case whenWindowOpen = "whenWindowOpen"
    case menuBarOnly = "menuBarOnly"

    static let preferenceKey = "dockIconMode"
    static let defaultMode: DockIconMode = .both

    var id: String { rawValue }

    var label: String {
        switch self {
        case .both: "Both (Dock and menu bar)"
        case .whenWindowOpen: "Dock only while a window is open"
        case .menuBarOnly: "Menu bar only"
        }
    }

    var detail: String {
        switch self {
        case .both: "Show SwarmHub in both the Dock and the menu bar."
        case .whenWindowOpen: "Show SwarmHub in the Dock while a window is open, and keep it in the menu bar when all windows are closed."
        case .menuBarOnly: "Keep SwarmHub in the menu bar without a Dock icon."
        }
    }

    static func from(rawValue: String?) -> DockIconMode {
        guard let rawValue, let mode = DockIconMode(rawValue: rawValue) else { return defaultMode }
        return mode
    }

    static func current(defaults: UserDefaults = .standard) -> DockIconMode {
        from(rawValue: defaults.string(forKey: preferenceKey))
    }

    func activationPolicy(hasVisibleWorkspaceWindow: Bool) -> NSApplication.ActivationPolicy {
        switch self {
        case .both: .regular
        case .whenWindowOpen: hasVisibleWorkspaceWindow ? .regular : .accessory
        case .menuBarOnly: .accessory
        }
    }
}

/// Snapshot of an AppKit window's properties used to decide whether it counts as an open workspace window.
struct DockWindowDescriptor: Equatable, Sendable {
    let className: String
    let isPanel: Bool
    let isVisible: Bool
    let isMiniaturized: Bool
    let isNormalLevel: Bool
    let canBecomeMain: Bool
    let canBecomeKey: Bool

    var isWorkspaceWindow: Bool {
        guard !isPanel, isNormalLevel, (isVisible || isMiniaturized), (canBecomeMain || canBecomeKey) else { return false }
        let lower = className.lowercased()
        if lower.contains("statusbar") || lower.contains("popover") || lower.contains("menu") { return false }
        return true
    }
}

extension DockWindowDescriptor {
    @MainActor init(window: NSWindow) {
        self.init(
            className: NSStringFromClass(type(of: window)),
            isPanel: window is NSPanel,
            isVisible: window.isVisible,
            isMiniaturized: window.isMiniaturized,
            isNormalLevel: window.level == .normal,
            canBecomeMain: window.canBecomeMain,
            canBecomeKey: window.canBecomeKey
        )
    }
}

/// Keeps `NSApplication.activationPolicy` synchronized with `DockIconMode` and open workspace windows.
@MainActor final class DockIconCoordinator {
    private let defaults: UserDefaults
    private let windowDescriptors: @MainActor (NSWindow?) -> [DockWindowDescriptor]
    private let setActivationPolicy: @MainActor (NSApplication.ActivationPolicy) -> Bool
    private let reapplyIcon: @MainActor () -> Void
    private let shouldApply: @MainActor () -> Bool
    private var observers: [NSObjectProtocol] = []
    private var lastObservedMode: DockIconMode?
    private(set) var appliedPolicy: NSApplication.ActivationPolicy?

    convenience init(defaults: UserDefaults = .standard, reapplyIcon: @escaping @MainActor () -> Void = {}) {
        self.init(
            defaults: defaults,
            windowDescriptors: { excluded in
                NSApplication.shared.windows
                    .filter { $0 !== excluded }
                    .map(DockWindowDescriptor.init(window:))
            },
            setActivationPolicy: { NSApplication.shared.setActivationPolicy($0) },
            reapplyIcon: reapplyIcon,
            shouldApply: { !DockIconCoordinator.isAutomatedRun() }
        )
    }

    init(
        defaults: UserDefaults,
        windowDescriptors: @escaping @MainActor (NSWindow?) -> [DockWindowDescriptor],
        setActivationPolicy: @escaping @MainActor (NSApplication.ActivationPolicy) -> Bool,
        reapplyIcon: @escaping @MainActor () -> Void = {},
        shouldApply: @escaping @MainActor () -> Bool = { true }
    ) {
        self.defaults = defaults
        self.windowDescriptors = windowDescriptors
        self.setActivationPolicy = setActivationPolicy
        self.reapplyIcon = reapplyIcon
        self.shouldApply = shouldApply
    }

    /// True during tests, benchmarks, snapshots, launch checks, or other automated/headless runs.
    static func isAutomatedRun(
        environment: [String: String] = ProcessInfo.processInfo.environment,
        arguments: [String] = CommandLine.arguments
    ) -> Bool {
        TestRunGuard.isTestRun || UpdateConfiguration.isAutomated(environment: environment, arguments: arguments)
    }

    /// Applies `.accessory` early at launch when the user chose Menu bar only, avoiding a brief Dock icon flash.
    static func applyAtLaunch(defaults: UserDefaults = .standard) {
        guard !isAutomatedRun() else { return }
        if DockIconMode.current(defaults: defaults) == .menuBarOnly {
            _ = NSApplication.shared.setActivationPolicy(.accessory)
        }
    }

    func start() {
        guard observers.isEmpty else { return }
        let center = NotificationCenter.default
        observers.append(center.addObserver(forName: UserDefaults.didChangeNotification, object: defaults, queue: .main) { [weak self] _ in
            Task { @MainActor [weak self] in
                guard let self else { return }
                let mode = DockIconMode.current(defaults: self.defaults)
                guard mode != self.lastObservedMode else { return }
                self.refreshPolicy()
            }
        })
        let refreshNames: [Notification.Name] = [
            NSWindow.didBecomeKeyNotification,
            NSWindow.didBecomeMainNotification,
            NSWindow.didDeminiaturizeNotification,
            NSApplication.didBecomeActiveNotification
        ]
        for name in refreshNames {
            observers.append(center.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                Task { @MainActor [weak self] in self?.refreshPolicy() }
            })
        }
        observers.append(center.addObserver(forName: NSWindow.willCloseNotification, object: nil, queue: .main) { [weak self] note in
            let closing = note.object as? NSWindow
            Task { @MainActor [weak self] in self?.refreshPolicy(excluding: closing) }
        })
        refreshPolicy()
    }

    func stop() {
        let center = NotificationCenter.default
        for observer in observers { center.removeObserver(observer) }
        observers.removeAll()
    }

    func refreshPolicy(excluding closingWindow: NSWindow? = nil) {
        guard shouldApply() else { return }
        let mode = DockIconMode.current(defaults: defaults)
        lastObservedMode = mode
        let hasWindow = windowDescriptors(closingWindow).contains(where: \.isWorkspaceWindow)
        let desired = mode.activationPolicy(hasVisibleWorkspaceWindow: hasWindow)
        guard appliedPolicy != desired else { return }
        if setActivationPolicy(desired) {
            appliedPolicy = desired
            if desired == .regular {
                reapplyIcon()
            }
        }
    }
}
