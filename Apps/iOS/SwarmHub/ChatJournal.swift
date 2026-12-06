import CryptoKit
import Foundation

/// One atomic snapshot per server and pairing. A pairing token is high entropy and
/// only participates in deriving the opaque filename. History pages are never archived.
@MainActor final class ChatJournal {
    struct Saved: Codable, Equatable {
        var session: SessionRef?
        var draft: String
        var draftRevision: Int
        var outbox: [MobileStore.Chat.Outgoing]
        var dismissedSendFailures: Set<String>?

        init(_ chat: MobileStore.Chat) {
            session = chat.session
            draft = chat.draft
            draftRevision = chat.draftRevision
            outbox = chat.outbox
            dismissedSendFailures = chat.dismissedSendFailures.isEmpty ? nil : chat.dismissedSendFailures
        }

        func restored(interrupted: Bool = true) -> MobileStore.Chat {
            var chat = MobileStore.Chat()
            chat.select(session)
            chat.draft = draft
            chat.draftRevision = draftRevision
            chat.dismissedSendFailures = dismissedSendFailures ?? []
            chat.outbox = outbox.map { original in
                guard interrupted else { return original }
                var item = original
                switch item.delivery {
                case .waiting: item.delivery = .failed("Sending was interrupted before the request started.")
                case .sending: item.delivery = .uncertain("The request may have started before the app closed.")
                default: break
                }
                return item
            }
            chat.rebuild()
            return chat
        }
    }

    static func file(for api: WorkspaceAPI, directory: URL) -> URL {
        let identity = api.base.absoluteString + "\u{0}" + api.token
        let key = SHA256.hash(data: Data(identity.utf8)).map { String(format: "%02x", $0) }.joined()
        return directory.appendingPathComponent(key + ".json")
    }

    let file: URL
    private(set) var saved: [String: Saved] = [:]
    private var dirty = false
    private(set) var loaded = false

    init(file: URL) { self.file = file }

    func read() throws {
        guard !loaded else { return }
        var disk: [String: Saved]
        do { disk = try JSONDecoder().decode([String: Saved].self, from: Data(contentsOf: file)) }
        catch let error as CocoaError where error.code == .fileReadNoSuchFile { disk = [:] }

        // If protection or a read error kept the file closed, merge anything typed
        // in the meantime before allowing writes. Retain both versions of a draft.
        for (id, edits) in saved {
            var chat = disk[id]?.restored() ?? MobileStore.Chat()
            if edits.draftRevision > 0 {
                if !chat.draft.isEmpty && chat.draft != edits.draft {
                    chat.outbox.append(.init(id: "local" + UUID().uuidString, text: chat.draft,
                                             atMs: Int64(Date.now.timeIntervalSince1970 * 1000),
                                             draftRevision: chat.draftRevision, delivery: .failed(MessageDelivery.recoveredDraft)))
                }
                chat.draft = edits.draft
                chat.draftRevision += edits.draftRevision
            }
            chat.outbox += edits.outbox
            chat.dismissedSendFailures.formUnion(edits.dismissedSendFailures ?? [])
            disk[id] = Saved(chat)
            dirty = true
        }
        saved = disk
        loaded = true
    }

    func save(_ chat: MobileStore.Chat, for botID: String) throws {
        let entry = Saved(chat)
        guard loaded else {
            if chat.draftRevision > 0 || !chat.outbox.isEmpty { saved[botID] = entry }
            throw CocoaError(.fileReadUnknown)
        }
        if saved[botID] != entry {
            saved[botID] = entry
            dirty = true
        }
        try flush()
    }

    func flush() throws {
        guard dirty else { return }
        var directory = file.deletingLastPathComponent()
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true,
                                              attributes: [.protectionKey: FileProtectionType.complete])
        var values = URLResourceValues()
        values.isExcludedFromBackup = true
        try directory.setResourceValues(values)
        try JSONEncoder().encode(saved).write(to: file, options: [.atomic, .completeFileProtection])
        dirty = false
    }
}
