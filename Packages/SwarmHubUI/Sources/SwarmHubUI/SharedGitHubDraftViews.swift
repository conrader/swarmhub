import SwarmHubCore
import SwiftUI

/// Everything a person must see before a bot posts on GitHub in their name. Only the text can be edited.
public struct GitHubDraftCard: View {
    private let draft: GitHubDraft
    private let store: GitHubDraftStore
    private let l10n: IntegrationsLocalizer
    @State private var text: String

    public init(draft: GitHubDraft, store: GitHubDraftStore, l10n: IntegrationsLocalizer = IntegrationsLocalizer()) {
        self.draft = draft
        self.store = store
        self.l10n = l10n
        _text = State(initialValue: draft.body)
    }

    private var isBusy: Bool { store.busyIDs.contains(draft.id) }

    public var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 10) {
                SharedIntegrationLogo(provider: .github, size: 28)
                VStack(alignment: .leading, spacing: 1) {
                    Text(l10n.tr(draft.action.labelKey)).font(.callout.weight(.semibold))
                    Text(l10n.trString("Posts as %@", "@\(draft.accountLogin)"))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer(minLength: 8)
                Text(l10n.tr(draft.status.labelKey))
                    .font(.caption.weight(.medium))
                    .foregroundStyle(draft.status == .failed || draft.status == .unknown ? Color.orange : Color.secondary)
            }
            HStack(spacing: 8) {
                Text(draft.target)
                    .font(.subheadline.monospaced())
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                GitHubVisibilityBadge(isPrivate: draft.repoPrivate, l10n: l10n)
            }
            if let title = draft.title, !title.isEmpty {
                Text(title).font(.headline).fixedSize(horizontal: false, vertical: true)
            }
            if let base = draft.base, let head = draft.head {
                Label("\(head) → \(base)", systemImage: "arrow.triangle.branch")
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
            }
            if let sha = draft.shortHeadSHA {
                Text(l10n.trString("Commit %@", sha)).font(.caption.monospaced()).foregroundStyle(.secondary)
            }
            if draft.canApprove {
                TextEditor(text: $text)
                    .font(.callout)
                    .frame(minHeight: 90, maxHeight: 260)
                    .padding(6)
                    .overlay {
                        RoundedRectangle(cornerRadius: 8, style: .continuous).strokeBorder(Color.primary.opacity(0.15))
                    }
                    .disabled(isBusy)
                    .accessibilityLabel(l10n.tr("Text to post"))
                    .accessibilityIdentifier("github.draft.body.\(draft.id)")
            } else {
                Text(draft.body).font(.callout).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
            }
            if let problem = store.problem(with: draft) {
                Label(problem, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
            }
            if draft.status == .unknown {
                Text(l10n.tr("GitHub may have accepted this. Look there before asking the bot to propose it again."))
                    .font(.footnote)
                    .foregroundStyle(.secondary)
            }
            if let url = draft.postedURL {
                Link(l10n.tr("Open on GitHub"), destination: url).font(.footnote)
            }
            if draft.canReject { actions }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        // A changed draft is a new proposal: text typed for the old one must not go out under it.
        .onChange(of: draft.payloadDigest) { text = draft.body }
    }

    private var actions: some View {
        HStack(spacing: 10) {
            // Nothing is left to refuse when the outcome is unknown: the person looked and puts it aside.
            Button(l10n.tr(draft.status == .unknown ? "Dismiss" : "Reject"), role: .destructive) {
                Task { await store.reject(draft) }
            }
            .buttonStyle(.bordered)
            .accessibilityIdentifier("github.draft.reject.\(draft.id)")
            if draft.canApprove {
                Button(l10n.tr(draft.action.approveKey)) {
                    let shown = text
                    Task { await store.approve(draft, text: shown) }
                }
                .buttonStyle(.borderedProminent)
                .disabled(text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                .accessibilityIdentifier("github.draft.approve.\(draft.id)")
                if text != draft.body { Button(l10n.tr("Reset")) { text = draft.body }.buttonStyle(.borderless) }
            }
            if isBusy { ProgressView().controlSize(.small) }
        }
        .disabled(isBusy)
    }
}

/// The open drafts of one account or bot, kept current while visible. Shows nothing when there are none.
public struct GitHubDraftList: View {
    @State private var store: GitHubDraftStore
    private let title: String?
    private let matching: @MainActor (GitHubDraft) -> Bool
    private let l10n: IntegrationsLocalizer

    public init(
        backend: any GitHubIntegrationsBackend,
        accountID: String? = nil,
        botName: String? = nil,
        title: String? = nil,
        l10n: IntegrationsLocalizer = IntegrationsLocalizer(),
        matching: @escaping @MainActor (GitHubDraft) -> Bool = { _ in true }
    ) {
        _store = State(initialValue: GitHubDraftStore(backend: backend, accountID: accountID, botName: botName))
        self.title = title
        self.l10n = l10n
        self.matching = matching
    }

    public var body: some View {
        let drafts = store.open.filter(matching)
        VStack(alignment: .leading, spacing: 10) {
            if let title, !drafts.isEmpty {
                Text(title).font(.footnote.weight(.semibold)).foregroundStyle(.secondary)
            }
            ForEach(drafts) { GitHubDraftCard(draft: $0, store: store, l10n: l10n) }
            if let error = store.loadError {
                Label(error, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
            }
        }
        .task {
            while !Task.isCancelled {
                await store.load()
                try? await Task.sleep(for: .seconds(20))
            }
        }
    }
}
