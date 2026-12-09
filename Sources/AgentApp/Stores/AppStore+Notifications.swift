import AppKit
import Foundation

extension AppStore {
    /// Unified macOS notification entry point: enforces `NotificationPolicy` and delivers with the bot's avatar + color.
    func notify(
        bot: Bot,
        group: GroupChat? = nil,
        kind: NotificationKind,
        body: String,
        bypassesConversationMute: Bool = false
    ) {
        let trimmed = body.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        let isViewing = group.map(showsGroupChat) ?? showsDirectChat(bot)
        let decision = NotificationDecisionInput(
            level: NotificationLevel.current(in: defaults),
            kind: kind,
            botNotificationsEnabled: bot.notificationsEnabled,
            groupIsMuted: group?.isMuted ?? false,
            isSilentReply: SilentReply.isSilent(trimmed),
            isAppActive: NSApp?.isActive ?? false,
            isViewingConversation: isViewing,
            bypassesConversationMute: bypassesConversationMute
        )
        guard NotificationPolicy.shouldNotify(decision) else { return }

        let header = NotificationPolicy.header(botName: bot.name, groupName: group?.name, kind: kind)
        let payload = BotNotificationPayload(
            botID: bot.id,
            botName: bot.name,
            groupID: group?.id,
            groupName: group?.name,
            kind: kind,
            title: header.title,
            subtitle: header.subtitle,
            body: String(trimmed.prefix(180)),
            threadIdentifier: (group?.id ?? bot.id).uuidString.lowercased()
        )
        if let deliver = notificationBook.deliver {
            deliver(payload)
            return
        }
        BotNotificationAvatar.deliver(payload, bot: bot, group: group)
    }

    func notifyIfNeeded(bot: Bot, message: String) {
        let kind: NotificationKind = bot.promotedHelper != nil ? .backgroundUpdate : .routineReply
        notify(bot: bot, kind: kind, body: message)
    }

    func notifyIfNeeded(group: GroupChat, bot: Bot, message: String) {
        notify(bot: bot, group: group, kind: .routineReply, body: message)
    }

    /// Mirrors a polled workspace approval inbox onto the store and notifies once per newly arrived approval.
    func updateWorkspaceApprovalInbox(_ inbox: WorkspaceApprovalInbox, for serverID: String) {
        if workspaceApprovalInboxes[serverID] != inbox {
            workspaceApprovalInboxes[serverID] = inbox
        }
        guard !inbox.unavailable else { return }

        let prefix = "\(serverID):"
        var activeKeys: Set<String> = []
        var fresh: [HerdrClient.Approval] = []
        for approvals in inbox.requests.values {
            for approval in approvals {
                let key = "\(prefix)\(approval.id)"
                activeKeys.insert(key)
                if notificationBook.notifiedApprovalKeys.insert(key).inserted {
                    fresh.append(approval)
                }
            }
        }
        notificationBook.notifiedApprovalKeys = notificationBook.notifiedApprovalKeys.filter {
            !$0.hasPrefix(prefix) || activeKeys.contains($0)
        }

        for approval in fresh {
            guard let destination = approvalDestination(for: approval, on: inbox.server) else { continue }
            let tool = HerdrClient.Approval.visible(approval.tool)
            let detail = approval.commandPreview ?? approval.inboxArguments
            let summary = detail.isEmpty ? "Approve \(tool)" : "Approve \(tool): \(detail)"
            notify(bot: destination.bot, group: destination.group, kind: .approval, body: summary)
        }
    }

    /// Notifies once per newly arrived Vault approval request.
    func notifyVaultRequestsIfNew(_ requests: [HerdrVault.Request], serverID: String) {
        let prefix = "\(serverID):"
        let activeKeys = Set(requests.map { "\(prefix)\($0.id)" })
        notificationBook.notifiedVaultKeys = notificationBook.notifiedVaultKeys.filter {
            !$0.hasPrefix(prefix) || activeKeys.contains($0)
        }
        for request in requests {
            let key = "\(prefix)\(request.id)"
            guard notificationBook.notifiedVaultKeys.insert(key).inserted else { continue }
            guard let bot = bots.first(where: { $0.herdrAgentName == request.bot || $0.name == request.bot }) else { continue }
            let itemName = request.label.isEmpty ? request.name : request.label
            let body = request.description.isEmpty
                ? "Vault access requested for \(itemName)."
                : "Vault access requested for \(itemName): \(request.description)"
            notify(bot: bot, kind: .approval, body: body)
        }
    }

    private func approvalDestination(for approval: HerdrClient.Approval, on server: HerdrServer) -> (bot: Bot, group: GroupChat?)? {
        for bot in bots where bot.backend == .herdr && herdrServer(for: bot) == server {
            if bot.herdrAgentName == approval.agent {
                return (bot, nil)
            }
        }
        for group in groups {
            for memberID in group.memberIDs {
                guard let bot = bots.first(where: { $0.id == memberID }),
                      bot.backend == .herdr, herdrServer(for: bot) == server else { continue }
                if approvalAgentNames(for: bot, in: group).contains(approval.agent) {
                    return (bot, group)
                }
            }
        }
        return nil
    }
}
