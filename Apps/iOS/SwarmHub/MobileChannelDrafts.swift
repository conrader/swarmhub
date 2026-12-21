import Foundation
import SwiftUI
import UIKit

/// Messaging integrations that support server-backed outbound draft approvals.
enum MessagingChannel: String, CaseIterable, Codable, Hashable, Sendable, Identifiable {
    case whatsapp
    case telegram
    case line
    case messenger
    case wechat

    var id: String { rawValue }

    var displayName: String {
        switch self {
        case .whatsapp: "WhatsApp"
        case .telegram: "Telegram"
        case .line: "LINE"
        case .messenger: "Messenger"
        case .wechat: "WeChat"
        }
    }

    var brand: ChannelBrand {
        switch self {
        case .whatsapp: .whatsapp
        case .telegram: .telegram
        case .line: .line
        case .messenger: .messenger
        case .wechat: .wechat
        }
    }

    var accountsPath: String {
        "/api/integrations/\(rawValue)/accounts"
    }

    func approvePath(draftID: String) -> String {
        "/api/integrations/\(rawValue)/drafts/\(WorkspaceAPI.segment(draftID))/approve"
    }

    func rejectPath(draftID: String) -> String {
        "/api/integrations/\(rawValue)/drafts/\(WorkspaceAPI.segment(draftID))/reject"
    }

    func dismissPath(draftID: String) -> String? {
        self == .messenger
            ? "/api/integrations/messenger/drafts/\(WorkspaceAPI.segment(draftID))/dismiss"
            : nil
    }

    static func from(brand: ChannelBrand) -> MessagingChannel? {
        switch brand {
        case .whatsapp: .whatsapp
        case .telegram: .telegram
        case .line: .line
        case .messenger: .messenger
        case .wechat: .wechat
        default: nil
        }
    }
}

/// Composite key so draft IDs from different channels never collide in store dictionaries.
struct ChannelDraftKey: Hashable, Sendable {
    let channel: MessagingChannel
    let id: String
}

enum ChannelDraftActionKind: Equatable, Sendable {
    case approving
    case rejecting
    case dismissing
}

/// Normalized pending outbound draft across WhatsApp, Telegram, LINE, Messenger, and WeChat.
struct PendingChannelDraft: Identifiable, Equatable, Sendable {
    static let inFlightErrorPrefix = "Delivery in flight"

    let channel: MessagingChannel
    let draftID: String
    let accountID: String
    let accountLabel: String
    let botName: String
    let chatID: String
    let recipientName: String
    let body: String
    let replyTo: String?
    let status: String
    let cardID: String?
    let providerMsgID: String?
    let error: String?
    let createdMs: Int64
    let updatedMs: Int64

    var id: String { "\(channel.rawValue):\(draftID)" }
    var key: ChannelDraftKey { ChannelDraftKey(channel: channel, id: draftID) }

    var recipientTitle: String {
        let name = recipientName.trimmingCharacters(in: .whitespacesAndNewlines)
        if !name.isEmpty { return name }
        let chat = chatID.trimmingCharacters(in: .whitespacesAndNewlines)
        return chat.isEmpty ? "Recipient" : chat
    }

    var secondaryChatIdentifier: String? {
        let name = recipientName.trimmingCharacters(in: .whitespacesAndNewlines)
        let chat = chatID.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !chat.isEmpty, chat.caseInsensitiveCompare(name) != .orderedSame else { return nil }
        return chat
    }

    var canApprove: Bool {
        status == "pending"
    }

    var isInFlight: Bool {
        guard status == "approved" else { return false }
        guard let trimmed = error?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
            return true
        }
        return trimmed.hasPrefix(Self.inFlightErrorPrefix)
    }

    var canDismiss: Bool {
        guard status == "approved" else { return false }
        switch channel {
        case .whatsapp, .telegram:
            return true
        case .line, .messenger, .wechat:
            return !isInFlight
        }
    }

    var isActionableOrPending: Bool {
        status == "pending" || status == "approved"
    }

    var statusBadgeTitle: String {
        switch status {
        case "pending": "Pending"
        case "approved": isInFlight ? "Sending…" : "Needs review"
        case "sent": "Sent"
        case "rejected": "Rejected"
        default: status.capitalized
        }
    }

    var createdAt: Date {
        Date(timeIntervalSince1970: Double(createdMs) / 1_000)
    }

    var copyText: String {
        var lines: [String] = ["Channel: \(channel.displayName)"]
        if !accountLabel.isEmpty { lines.append("From: \(accountLabel)") }
        lines.append("To: \(recipientTitle)")
        lines.append("")
        lines.append(body)
        return lines.joined(separator: "\n")
    }

    func updating(from wire: ChannelDraftWire) -> PendingChannelDraft {
        PendingChannelDraft(
            channel: channel,
            draftID: wire.id,
            accountID: wire.accountId,
            accountLabel: accountLabel,
            botName: wire.botName,
            chatID: wire.resolvedChatID,
            recipientName: wire.recipientName,
            body: wire.body,
            replyTo: wire.replyTo,
            status: wire.status,
            cardID: wire.cardId,
            providerMsgID: wire.providerMsgId,
            error: wire.error,
            createdMs: wire.createdMs,
            updatedMs: wire.updatedMs
        )
    }
}

// MARK: - Wire Decoding

struct ChannelAccountsResponse: Decodable, Sendable {
    let accounts: [ChannelAccountSummary]
}

struct ChannelAccountSummary: Decodable, Sendable {
    let id: String
    var label: String = ""
    var displayName: String? = nil
    var username: String? = nil
    var phoneNumber: String? = nil
    var jid: String? = nil
    var accountHandle: String? = nil
    var basicId: String? = nil
    var channelId: String? = nil
    var corpId: String? = nil
    var pageId: String? = nil
    var status: String? = nil
    var pendingDrafts: [ChannelDraftWire] = []

    enum CodingKeys: String, CodingKey {
        case id, label, displayName, username, phoneNumber, jid
        case accountHandle, basicId, channelId, corpId, pageId, status, pendingDrafts
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(String.self, forKey: .id)
        label = try c.decodeIfPresent(String.self, forKey: .label) ?? ""
        displayName = try c.decodeIfPresent(String.self, forKey: .displayName)
        username = try c.decodeIfPresent(String.self, forKey: .username)
        phoneNumber = try c.decodeIfPresent(String.self, forKey: .phoneNumber)
        jid = try c.decodeIfPresent(String.self, forKey: .jid)
        accountHandle = try c.decodeIfPresent(String.self, forKey: .accountHandle)
        basicId = try c.decodeIfPresent(String.self, forKey: .basicId)
        channelId = try c.decodeIfPresent(String.self, forKey: .channelId)
        corpId = try c.decodeIfPresent(String.self, forKey: .corpId)
        pageId = try c.decodeIfPresent(String.self, forKey: .pageId)
        status = try c.decodeIfPresent(String.self, forKey: .status)
        pendingDrafts = try c.decodeIfPresent([ChannelDraftWire].self, forKey: .pendingDrafts) ?? []
    }

    func resolvedLabel(for channel: MessagingChannel) -> String {
        let trimmedLabel = label.trimmingCharacters(in: .whitespacesAndNewlines)
        if !trimmedLabel.isEmpty { return trimmedLabel }
        if let displayName {
            let clean = displayName.trimmingCharacters(in: .whitespacesAndNewlines)
            if !clean.isEmpty { return clean }
        }
        if let username {
            let clean = username.trimmingCharacters(in: .whitespacesAndNewlines)
            if !clean.isEmpty { return clean.hasPrefix("@") ? clean : "@\(clean)" }
        }
        if let accountHandle {
            let clean = accountHandle.trimmingCharacters(in: .whitespacesAndNewlines)
            if !clean.isEmpty { return clean }
        }
        if let phoneNumber {
            let clean = phoneNumber.trimmingCharacters(in: .whitespacesAndNewlines)
            if !clean.isEmpty { return clean }
        }
        if let basicId {
            let clean = basicId.trimmingCharacters(in: .whitespacesAndNewlines)
            if !clean.isEmpty { return clean.hasPrefix("@") ? clean : "@\(clean)" }
        }
        if let jid {
            let clean = jid.trimmingCharacters(in: .whitespacesAndNewlines)
            if !clean.isEmpty { return clean }
        }
        return channel.displayName
    }
}

/// Wire representation shared by WhatsApp (`chat_jid`) and Telegram/LINE/Messenger/WeChat (`chat_id`).
struct ChannelDraftWire: Decodable, Sendable, Equatable {
    let id: String
    let accountId: String
    let botName: String
    let chatId: String?
    let chatJid: String?
    let recipientName: String
    let body: String
    let replyTo: String?
    let status: String
    let cardId: String?
    let providerMsgId: String?
    let error: String?
    let createdMs: Int64
    let updatedMs: Int64

    var resolvedChatID: String {
        chatId ?? chatJid ?? ""
    }

    func toPendingDraft(channel: MessagingChannel, accountLabel: String) -> PendingChannelDraft {
        PendingChannelDraft(
            channel: channel,
            draftID: id,
            accountID: accountId,
            accountLabel: accountLabel,
            botName: botName,
            chatID: resolvedChatID,
            recipientName: recipientName,
            body: body,
            replyTo: replyTo,
            status: status,
            cardID: cardId,
            providerMsgID: providerMsgId,
            error: error,
            createdMs: createdMs,
            updatedMs: updatedMs
        )
    }
}

/// Decodes either a direct `ChannelDraftWire` (WhatsApp/Telegram/LINE/WeChat) or `{"draft": ...}` (Messenger).
private struct ChannelDraftActionResponse: Decodable, Sendable {
    let draft: ChannelDraftWire

    private enum EnvelopeKeys: String, CodingKey { case draft }

    init(from decoder: Decoder) throws {
        if let container = try? decoder.container(keyedBy: EnvelopeKeys.self),
           let wrapped = try? container.decode(ChannelDraftWire.self, forKey: .draft) {
            self.draft = wrapped
            return
        }
        self.draft = try ChannelDraftWire(from: decoder)
    }
}

// MARK: - WorkspaceAPI Channel Drafts

extension WorkspaceAPI {
    /// Fetches pending outbound drafts for one messaging integration; 404/unconfigured returns `[]`.
    func pendingChannelDrafts(for channel: MessagingChannel) async throws -> [PendingChannelDraft] {
        do {
            let response: ChannelAccountsResponse = try await get(channel.accountsPath, timeout: 10)
            var result: [PendingChannelDraft] = []
            for account in response.accounts {
                let label = account.resolvedLabel(for: channel)
                for wire in account.pendingDrafts where wire.status == "pending" || wire.status == "approved" {
                    result.append(wire.toPendingDraft(channel: channel, accountLabel: label))
                }
            }
            return result
        } catch Failure.http(404, _) {
            return []
        }
    }

    /// Fetches pending outbound drafts concurrently across all configured messaging channels.
    /// Channels that return 404 or are unconfigured are ignored cleanly without failing other channels.
    func pendingChannelDrafts(
        channels: [MessagingChannel] = MessagingChannel.allCases
    ) async -> [PendingChannelDraft] {
        await withTaskGroup(of: [PendingChannelDraft].self) { group in
            for channel in channels {
                group.addTask {
                    (try? await self.pendingChannelDrafts(for: channel)) ?? []
                }
            }
            var combined: [PendingChannelDraft] = []
            for await batch in group {
                combined.append(contentsOf: batch)
            }
            // Deduplicate by composite key and sort newest first.
            var seen = Set<ChannelDraftKey>()
            let unique = combined.filter { seen.insert($0.key).inserted }
            return unique.sorted {
                if $0.createdMs != $1.createdMs { return $0.createdMs > $1.createdMs }
                return $0.id < $1.id
            }
        }
    }

    /// Approves and dispatches a pending messaging channel draft (`POST /api/integrations/{channel}/drafts/{id}/approve`).
    func approveChannelDraft(_ draft: PendingChannelDraft) async throws -> PendingChannelDraft {
        let response: ChannelDraftActionResponse = try await post(
            draft.channel.approvePath(draftID: draft.draftID),
            json: [String: String](),
            timeout: 35
        )
        return draft.updating(from: response.draft)
    }

    /// Rejects a pending draft or dismisses an approved draft.
    func rejectChannelDraft(
        _ draft: PendingChannelDraft,
        reason: String? = nil,
        dismissApproved: Bool = false
    ) async throws -> PendingChannelDraft {
        var body: [String: Any] = [:]
        if let reason {
            let trimmed = reason.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty { body["reason"] = trimmed }
        }
        let path: String
        if dismissApproved, let dismissPath = draft.channel.dismissPath(draftID: draft.draftID) {
            path = dismissPath
        } else {
            if dismissApproved {
                body["dismiss_approved"] = true
            }
            path = draft.channel.rejectPath(draftID: draft.draftID)
        }
        let response: ChannelDraftActionResponse = try await post(path, json: body, timeout: 15)
        return draft.updating(from: response.draft)
    }
}

// MARK: - MobileStore Channel Drafts

extension MobileStore {
    /// Refreshes pending outbound drafts across all 5 messaging channels without flashing errors for unconfigured channels.
    func refreshChannelDrafts(in connection: UUID) async {
        guard !Task.isCancelled, let api = apiForChannelDrafts(in: connection) else { return }
        let fetched = await api.pendingChannelDrafts()
        guard !Task.isCancelled, connection == connectionID else { return }
        if pendingChannelDrafts != fetched {
            pendingChannelDrafts = fetched
        }
        let liveKeys = Set(fetched.map(\.key))
        channelDraftErrors = channelDraftErrors.filter { liveKeys.contains($0.key) }
    }

    @discardableResult
    func approveChannelDraft(
        _ draft: PendingChannelDraft,
        in connection: UUID
    ) async -> Result<PendingChannelDraft, Error> {
        guard let api = apiForChannelDrafts(in: connection) else {
            return .failure(WorkspaceAPI.Failure.unreachable("Not connected to the workspace server."))
        }
        let key = draft.key
        guard channelDraftActing[key] == nil else {
            return .failure(WorkspaceAPI.Failure.http(409, "This draft is already being processed."))
        }
        channelDraftActing[key] = .approving
        channelDraftErrors.removeValue(forKey: key)
        defer {
            if connection == connectionID {
                channelDraftActing.removeValue(forKey: key)
            }
        }
        do {
            let updated = try await api.approveChannelDraft(draft)
            guard connection == connectionID else { return .success(updated) }
            reconcilePendingChannelDraft(updated)
            return .success(updated)
        } catch {
            guard connection == connectionID else { return .failure(error) }
            channelDraftErrors[key] = error.localizedDescription
            if case WorkspaceAPI.Failure.http(let status, _) = error, status == 409 || status == 502 {
                await refreshChannelDrafts(in: connection)
            }
            return .failure(error)
        }
    }

    @discardableResult
    func rejectChannelDraft(
        _ draft: PendingChannelDraft,
        reason: String? = nil,
        dismissApproved: Bool = false,
        in connection: UUID
    ) async -> Result<PendingChannelDraft, Error> {
        guard let api = apiForChannelDrafts(in: connection) else {
            return .failure(WorkspaceAPI.Failure.unreachable("Not connected to the workspace server."))
        }
        let key = draft.key
        guard channelDraftActing[key] == nil else {
            return .failure(WorkspaceAPI.Failure.http(409, "This draft is already being processed."))
        }
        channelDraftActing[key] = dismissApproved ? .dismissing : .rejecting
        channelDraftErrors.removeValue(forKey: key)
        defer {
            if connection == connectionID {
                channelDraftActing.removeValue(forKey: key)
            }
        }
        do {
            let updated = try await api.rejectChannelDraft(draft, reason: reason, dismissApproved: dismissApproved)
            guard connection == connectionID else { return .success(updated) }
            reconcilePendingChannelDraft(updated)
            return .success(updated)
        } catch {
            guard connection == connectionID else { return .failure(error) }
            channelDraftErrors[key] = error.localizedDescription
            if case WorkspaceAPI.Failure.http(409, _) = error {
                await refreshChannelDrafts(in: connection)
            }
            return .failure(error)
        }
    }

    /// Finds a matching server-backed pending channel draft for an inline fenced draft card in chat.
    func matchingPendingChannelDraft(
        for card: ChannelDraftCard,
        botName: String? = nil
    ) -> PendingChannelDraft? {
        guard !card.isInbound, !card.isEmail else { return nil }
        let brand = ChannelBrand.detect(channel: card.channel, from: card.from, isEmail: false)
        guard let channel = MessagingChannel.from(brand: brand) else { return nil }
        let normalizedCardBody = Self.normalizedDraftText(card.body)
        guard !normalizedCardBody.isEmpty else { return nil }
        let normalizedRecipient = card.to.map(Self.normalizedDraftText) ?? ""
        let normalizedBot = botName.map(Self.normalizedDraftText) ?? ""

        let candidates = pendingChannelDrafts.filter { draft in
            guard draft.channel == channel, draft.isActionableOrPending else { return false }
            guard Self.normalizedDraftText(draft.body) == normalizedCardBody else { return false }
            if !normalizedRecipient.isEmpty {
                let draftRecipient = Self.normalizedDraftText(draft.recipientName)
                let draftChat = Self.normalizedDraftText(draft.chatID)
                let recipientMatch = draftRecipient == normalizedRecipient
                    || draftChat == normalizedRecipient
                    || draftRecipient.contains(normalizedRecipient)
                    || normalizedRecipient.contains(draftRecipient)
                if !recipientMatch { return false }
            }
            return true
        }

        if !normalizedBot.isEmpty,
           let botMatched = candidates.first(where: { Self.normalizedDraftText($0.botName) == normalizedBot }) {
            return botMatched
        }
        return candidates.first
    }

    private func reconcilePendingChannelDraft(_ updated: PendingChannelDraft) {
        channelDraftErrors.removeValue(forKey: updated.key)
        if !updated.isActionableOrPending {
            pendingChannelDrafts.removeAll { $0.key == updated.key }
            return
        }
        if let idx = pendingChannelDrafts.firstIndex(where: { $0.key == updated.key }) {
            pendingChannelDrafts[idx] = updated
        }
    }

    private func apiForChannelDrafts(in connection: UUID) -> WorkspaceAPI? {
        connection == connectionID ? api : nil
    }

    private nonisolated static func normalizedDraftText(_ text: String) -> String {
        text
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .split(whereSeparator: \.isWhitespace)
            .joined(separator: " ")
            .lowercased()
    }
}

// MARK: - ApprovalsView Card

struct PendingChannelDraftCardView: View {
    let draft: PendingChannelDraft
    let connection: UUID

    @Environment(MobileStore.self) private var store
    @Environment(\.colorScheme) private var colorScheme
    @State private var showsApproveConfirmation = false
    @State private var bodyExpanded = false
    @State private var copied = false

    private var brand: ChannelBrand { draft.channel.brand }
    private var activeAction: ChannelDraftActionKind? { store.channelDraftActing[draft.key] }
    private var errorMessage: String? { store.channelDraftErrors[draft.key] ?? draft.error }
    private var isActing: Bool { activeAction != nil }

    private var shouldCollapseBody: Bool {
        draft.body.count > 320 || draft.body.components(separatedBy: .newlines).count > 7
    }

    private var accentColor: Color {
        if draft.status == "approved" && !draft.isInFlight {
            return .orange
        }
        return brand.accentColor
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            headerBar
            Divider()
            metadataSection
            if !draft.body.isEmpty {
                Divider()
                VStack(alignment: .leading, spacing: 6) {
                    Text(draft.body)
                        .font(.subheadline)
                        .lineLimit(shouldCollapseBody && !bodyExpanded ? 6 : nil)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    if shouldCollapseBody {
                        Button(bodyExpanded ? "Show less" : "Show full message") {
                            bodyExpanded.toggle()
                        }
                        .font(.caption.weight(.medium))
                        .buttonStyle(.plain)
                        .foregroundStyle(Color.accentColor)
                    }
                }
                .padding(12)
            }
            Divider()
            footerSection
        }
        .background(Color(.secondarySystemGroupedBackground))
        .overlay(alignment: .leading) {
            Rectangle()
                .fill(accentColor)
                .frame(width: 3.5)
        }
        .clipShape(RoundedRectangle(cornerRadius: 14, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .stroke(
                    draft.status == "approved" && !draft.isInFlight
                        ? Color.orange.opacity(0.55)
                        : brand.borderColor(for: colorScheme),
                    lineWidth: 1
                )
        )
        .confirmationDialog(
            "Send \(draft.channel.displayName) message?",
            isPresented: $showsApproveConfirmation,
            titleVisibility: .visible
        ) {
            Button("Approve & Send to \(draft.recipientTitle)") {
                Task { _ = await store.approveChannelDraft(draft, in: connection) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This sends the drafted reply via \(draft.accountLabel).")
        }
    }

    private var headerBar: some View {
        HStack(spacing: 10) {
            ChannelBadge(brand: brand, size: 24)
            VStack(alignment: .leading, spacing: 1) {
                Text("\(draft.channel.displayName) draft")
                    .font(.subheadline.weight(.semibold))
                    .foregroundStyle(brand.accentColor)
                if !draft.botName.isEmpty {
                    Text(draft.botName)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
            }
            Spacer(minLength: 6)
            statusBadge
            Button {
                UIPasteboard.general.string = draft.copyText
                copied = true
                Task {
                    try? await Task.sleep(for: .seconds(1.5))
                    copied = false
                }
            } label: {
                Image(systemName: copied ? "checkmark" : "doc.on.doc")
                    .font(.caption)
            }
            .buttonStyle(.bordered)
            .controlSize(.mini)
            .accessibilityLabel("Copy \(draft.channel.displayName) draft")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .background(brand.headerTint(for: colorScheme))
    }

    private var statusBadge: some View {
        let label: String = {
            if activeAction == .approving { return "Sending…" }
            if activeAction == .rejecting { return "Rejecting…" }
            if activeAction == .dismissing { return "Dismissing…" }
            return draft.statusBadgeTitle
        }()
        let tint: Color = {
            if activeAction == .approving || draft.isInFlight { return .blue }
            if draft.status == "approved" { return .orange }
            return brand.accentColor
        }()
        return Text(label)
            .font(.caption2.weight(.semibold))
            .foregroundStyle(tint)
            .padding(.horizontal, 7)
            .padding(.vertical, 3)
            .background(tint.opacity(0.14), in: Capsule())
    }

    private var metadataSection: some View {
        VStack(alignment: .leading, spacing: 5) {
            metadataRow("To", value: draft.recipientTitle, bold: true)
            if let chatID = draft.secondaryChatIdentifier {
                metadataRow("Chat", value: chatID, bold: false)
            }
            if !draft.accountLabel.isEmpty {
                metadataRow("Account", value: draft.accountLabel, bold: false)
            }
        }
        .font(.caption)
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
    }

    private func metadataRow(_ label: String, value: String, bold: Bool) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 6) {
            Text(label)
                .foregroundStyle(.secondary)
                .frame(width: 56, alignment: .leading)
            Text(value)
                .fontWeight(bold ? .semibold : .regular)
                .foregroundStyle(bold ? .primary : .secondary)
                .lineLimit(2)
        }
    }

    private var footerSection: some View {
        VStack(alignment: .leading, spacing: 8) {
            if let errorMessage, !errorMessage.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                Label(errorMessage, systemImage: draft.isInFlight ? "clock.arrow.circlepath" : "exclamationmark.triangle")
                    .font(.caption)
                    .foregroundStyle(draft.isInFlight ? Color.secondary : Color.orange)
            }

            HStack(spacing: 8) {
                if draft.canApprove {
                    Button {
                        showsApproveConfirmation = true
                    } label: {
                        HStack(spacing: 6) {
                            if activeAction == .approving {
                                ProgressView().controlSize(.small)
                            }
                            Text(activeAction == .approving ? "Sending…" : "Approve & Send")
                        }
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(brand.accentColor)
                    .controlSize(.small)
                    .disabled(isActing)

                    Button(role: .destructive) {
                        Task { _ = await store.rejectChannelDraft(draft, in: connection) }
                    } label: {
                        HStack(spacing: 6) {
                            if activeAction == .rejecting {
                                ProgressView().controlSize(.small)
                            }
                            Text("Reject")
                        }
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .disabled(isActing)
                } else if draft.canDismiss {
                    Button(role: .destructive) {
                        Task { _ = await store.rejectChannelDraft(draft, dismissApproved: true, in: connection) }
                    } label: {
                        HStack(spacing: 6) {
                            if activeAction == .dismissing {
                                ProgressView().controlSize(.small)
                            }
                            Text("Dismiss")
                        }
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .disabled(isActing)
                } else if draft.isInFlight {
                    HStack(spacing: 6) {
                        ProgressView().controlSize(.small)
                        Text("Delivery in flight…")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer()
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
    }
}

/// Inline Approve/Reject footer shown inside `ChannelDraftCardView` when a chat fence matches a pending server draft.
struct ChannelDraftInlineActionsView: View {
    let draft: PendingChannelDraft
    let connection: UUID

    @Environment(MobileStore.self) private var store: MobileStore?
    @State private var showsApproveConfirmation = false

    private var activeAction: ChannelDraftActionKind? { store?.channelDraftActing[draft.key] }
    private var errorMessage: String? { store?.channelDraftErrors[draft.key] ?? draft.error }
    private var isActing: Bool { activeAction != nil }

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if let errorMessage, !errorMessage.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                Label(errorMessage, systemImage: "exclamationmark.triangle")
                    .font(.caption)
                    .foregroundStyle(.orange)
            }
            HStack(spacing: 8) {
                if draft.canApprove {
                    Button {
                        showsApproveConfirmation = true
                    } label: {
                        HStack(spacing: 5) {
                            if activeAction == .approving {
                                ProgressView().controlSize(.small)
                            }
                            Text(activeAction == .approving ? "Sending…" : "Approve & Send")
                        }
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(draft.channel.brand.accentColor)
                    .controlSize(.small)
                    .disabled(isActing)

                    Button(role: .destructive) {
                        Task { _ = await store?.rejectChannelDraft(draft, in: connection) }
                    } label: {
                        HStack(spacing: 5) {
                            if activeAction == .rejecting {
                                ProgressView().controlSize(.small)
                            }
                            Text("Reject")
                        }
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .disabled(isActing)
                } else if draft.canDismiss {
                    Button(role: .destructive) {
                        Task { _ = await store?.rejectChannelDraft(draft, dismissApproved: true, in: connection) }
                    } label: {
                        Text("Dismiss")
                    }
                    .buttonStyle(.bordered)
                    .controlSize(.small)
                    .disabled(isActing)
                }
                Spacer()
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 9)
        .confirmationDialog(
            "Send \(draft.channel.displayName) message?",
            isPresented: $showsApproveConfirmation,
            titleVisibility: .visible
        ) {
            Button("Approve & Send to \(draft.recipientTitle)") {
                Task { _ = await store?.approveChannelDraft(draft, in: connection) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This sends the drafted reply via \(draft.accountLabel).")
        }
    }
}
