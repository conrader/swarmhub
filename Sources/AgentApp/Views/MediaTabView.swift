import SwiftUI

/// Every attachment, image and link in the bot's chat and threads, newest first; click jumps to the message.
struct MediaTabView: View {
    let bot: Bot
    var body: some View {
        BotStoreAware(bot: bot) { relay in
            MediaTabViewBody(store: relay.store, bot: bot)
        }
    }
}

private struct MediaTabViewBody: View {
    @Environment(\.timeZone) private var timeZone
    let store: AppStore
    let bot: Bot
    @ObservedObject private var index: ChatMediaIndex
    init(store: AppStore, bot: Bot) {
        self.store = store
        self.bot = bot
        index = bot.mediaIndex
    }

    @State private var browsingPages = false
    @State private var browsingNotes = false
    var body: some View {
        let items = index.items(in: bot)
        VStack(alignment: .leading, spacing: 6) {
            if (bot.backend == .herdr && !bot.isDemo) || bot.sampleProfile != nil {
                Button("Browse published Pages…") { browsingPages = true }
            }
            if bot.backend == .herdr && !bot.isDemo && bot.sampleProfile == nil {
                Button("Browse project notes…") { browsingNotes = true }
            }
            // P38: saved documents first; the chat's images, files and links below.
            if !bot.isDemo { ArtifactLibraryView(bot: bot).padding(.bottom, 12); Text("In this chat").font(WorkspaceType.heading).accessibilityAddTraits(.isHeader) }
            if items.isEmpty {
                WorkspaceStatus(title: "No shared media", symbol: "photo.on.rectangle",
                                detail: "Images, files and links shared in this chat will appear here.")
            }
            ForEach(items) { item in
                HStack(spacing: 10) {
                    Button { store.jump(to: item) } label: {
                        HStack(spacing: 10) {
                            thumbnail(item).frame(width: 40, height: 40).background(AppColor.panel, in: RoundedRectangle(cornerRadius: 7)).clipShape(RoundedRectangle(cornerRadius: 7))
                            VStack(alignment: .leading, spacing: 2) {
                                Text(item.title).font(WorkspaceType.detail.weight(.medium)).lineLimit(1)
                                Text("\(item.kind.rawValue.capitalized) · \(item.date.formatted(Date.FormatStyle(date: .abbreviated, time: .shortened, timeZone: timeZone)))").font(.callout).foregroundStyle(AppColor.secondaryText)
                            }
                            Spacer(minLength: 0)
                        }.contentShape(Rectangle())
                    }.buttonStyle(.plain).help("Show in chat")
                    if item.kind == .link, let link = item.url.flatMap(URL.init(string:)) { Button { ExternalLink.open(link) } label: { Image(systemName: "arrow.up.right.square") }.buttonStyle(.plain).foregroundStyle(AppColor.secondaryText).help(link.absoluteString) }
                }.inspectorCard(padding: 8)
            }
        }
        .sheet(isPresented: $browsingNotes) {
            ProjectNoteLibrary(server: store.herdrServer(for: bot))
        }
        .sheet(isPresented: $browsingPages) {
            WorkspacePageLibrary(serverID: store.herdrServer(for: bot).id, query: "")
        }
    }
    @ViewBuilder private func thumbnail(_ item: MediaItem) -> some View {
        if let attachment = item.attachment, attachment.kind == .image, let url = store.attachmentURL(attachment) {
            PreparedImage(source: .file(url), bounds: CGSize(width: 40, height: 40))
        } else if item.kind == .image, let url = item.url {
            RemoteOrDataImage(url: url, maxWidth: 40, maxHeight: 40)
        } else if item.kind == .video {
            Image(systemName: "film").foregroundStyle(AppColor.secondaryText)
        } else {
            Image(systemName: item.kind == .link ? "link" : item.kind == .image ? "photo" : item.attachment.map { DocumentKind(mimeType: $0.mimeType) != nil } == true ? "doc.richtext" : "doc").foregroundStyle(AppColor.secondaryText)
        }
    }
}
