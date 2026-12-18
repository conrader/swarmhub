import Combine
import Foundation

/// One entry of the Media tab: an attachment, an image or a link found in a bot's transcripts.
struct MediaItem: Identifiable, Equatable {
    enum Kind: String, Equatable { case image, video, file, link }
    let id: String; let kind: Kind; let title: String
    /// Remote/data URL for links and Markdown images; nil for stored attachments.
    let url: String?
    let attachment: ChatAttachment?
    let messageID: UUID; let date: Date
}

enum MediaExtractor {
    /// The chat's media, newest first.
    static func items(in bot: Bot) -> [MediaItem] {
        let all = items(in: bot.messages)
        return all.enumerated().sorted { lhs, rhs in
            lhs.element.date != rhs.element.date ? lhs.element.date > rhs.element.date : lhs.offset > rhs.offset
        }.map(\.element)
    }

    static func items(in messages: [ChatMessage]) -> [MediaItem] {
        messages.flatMap { message -> [MediaItem] in
            var found: [(MediaItem.Kind, String, String?, ChatAttachment?)] = []
            for attachment in message.attachments {
                let kind: MediaItem.Kind = switch attachment.kind {
                case .image: .image
                case .video: .video
                case .text: .file
                }
                found.append((kind, attachment.name, nil, attachment))
            }
            if let published = message.publishedResults?.items {
                for item in published where item.kind != .memory && item.kind != .emailDraft {
                    let kind: MediaItem.Kind = switch item.kind == .file ? ChatMediaKind(filename: item.title) : nil {
                    case .image: .image
                    case .video: .video
                    default: .file
                    }
                    found.append((kind, item.title, nil, nil))
                }
            }
            switch message.presentation {
            case .text where message.role != .system:
                if message.role == .assistant {
                    let prose = TranscriptText(reply: message.content, segments: nil).parts.flatMap { $0 }.flatMap(\.prose)
                    for item in ReplyMediaLink.links(in: prose) where message.publishedResults?.items.contains(where: { $0.kind == .file && $0.title == item.url.lastPathComponent }) != true {
                        let kind: MediaItem.Kind = ChatMediaKind(filename: item.url.lastPathComponent) == .video ? .video : .image
                        found.append((kind, item.title, nil, nil))
                    }
                }
                for image in ChatCardParser.markdownImages(in: message.content) {
                    found.append((.image, image.alt.isEmpty ? (image.url.hasPrefix("data:") ? "Image" : ChatCardParser.pillLabel(image.url)) : image.alt, image.url, nil))
                }
                for link in ChatCardParser.links(in: message.content) { found.append((.link, ChatCardParser.pillLabel(link), link, nil)) }
            default: break
            }
            return found.enumerated().map { index, item in
                MediaItem(id: "\(message.id.uuidString)-\(index)", kind: item.0, title: item.1, url: item.2, attachment: item.3, messageID: message.id, date: message.createdAt)
            }
        }
    }
}

/// Only rebind rows when transcript membership changes. A content edit marks its own
/// entry dirty, even if it is in an older page or shares an ID with a replaced row.
final class ChatMediaIndex: ObservableObject {
    private struct Entry {
        let message: ChatMessage
        let observation: AnyCancellable
        var position: Int
        var items: [MediaItem]
    }
    private var revision: Int?
    private var entries: [UUID: Entry] = [:]
    private var dirty = Set<UUID>()
    private var ordered: [MediaItem] = []
    private(set) var extracted = 0

    func items(in bot: Bot) -> [MediaItem] {
        let membershipChanged = revision != bot.historyRevision
        var changed = Set<UUID>()
        if membershipChanged {
            revision = bot.historyRevision
            var next: [UUID: Entry] = [:]
            for (position, message) in bot.messages.enumerated() {
                let id = message.id
                if var entry = entries[id], entry.message === message {
                    entry.position = position
                    next[id] = entry
                } else {
                    let token = message.mediaDidChange.sink { [weak self] in
                        guard let self, self.dirty.insert(id).inserted else { return }
                        self.objectWillChange.send()
                    }
                    next[id] = Entry(message: message, observation: token, position: position, items: [])
                    dirty.insert(id)
                }
            }
            entries = next
        }
        for id in dirty {
            guard let entry = entries[id] else { continue }
            let items = MediaExtractor.items(in: [entry.message])
            extracted += 1
            if items != entry.items { entries[id]?.items = items; changed.insert(id) }
        }
        dirty.removeAll(keepingCapacity: true)
        func precedes(_ a: Entry, _ b: Entry) -> Bool {
            let lhs = a.message.createdAt, rhs = b.message.createdAt
            return lhs == rhs ? a.position > b.position : lhs > rhs
        }
        if membershipChanged {
            ordered = entries.values.filter { !$0.items.isEmpty }.sorted(by: precedes).flatMap { $0.items.reversed() }
        } else if !changed.isEmpty {
            ordered.removeAll { changed.contains($0.messageID) }
            for id in changed {
                guard let entry = entries[id], !entry.items.isEmpty else { continue }
                let index = ordered.firstIndex { item in
                    entries[item.messageID].map { precedes(entry, $0) } ?? false
                } ?? ordered.endIndex
                ordered.insert(contentsOf: entry.items.reversed(), at: index)
            }
        }
        return ordered
    }
}
