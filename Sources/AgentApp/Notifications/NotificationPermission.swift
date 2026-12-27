import Foundation
import UserNotifications

/// The one time the app itself asks macOS whether it may notify: right after a bot's first answer, when the person has
/// seen what they would be told about. Asked at most once per install; Settings → Notifications asks when it is used.
struct NotificationPermission {
    static let askedKey = "notificationPermissionAsked"

    var status: @Sendable () async -> UNAuthorizationStatus
    var request: @Sendable () async throws -> Bool

    /// nil where macOS cannot be asked: outside an app bundle, and in test, render and check runs.
    @MainActor static var system: NotificationPermission? {
        guard Bundle.main.bundleIdentifier != nil, !DockIconCoordinator.isAutomatedRun() else { return nil }
        return NotificationPermission(
            status: { await UNUserNotificationCenter.current().notificationSettings().authorizationStatus },
            request: { try await UNUserNotificationCenter.current().requestAuthorization(options: [.alert, .sound]) }
        )
    }
}

extension AppStore {
    /// Called when a bot's reply arrived. Does nothing for sample bots, when notifications are off in Settings, or once
    /// the question was asked or answered, whatever the answer was.
    @discardableResult func askToNotifyAfterReply(from bot: Bot) -> Task<Void, Never>? {
        guard !bot.isDemo, bot.backend == .herdr, !notificationBook.askingPermission,
              !defaults.bool(forKey: NotificationPermission.askedKey), NotificationLevel.current(in: defaults) != .off,
              let permission = notificationBook.permission ?? NotificationPermission.system else { return nil }
        notificationBook.askingPermission = true
        return Task {
            let undecided = await permission.status() == .notDetermined
            // Written before the question: quitting while it is on screen must not bring it back.
            defaults.set(true, forKey: NotificationPermission.askedKey)
            if undecided { _ = try? await permission.request() }
            notificationBook.askingPermission = false
        }
    }
}
