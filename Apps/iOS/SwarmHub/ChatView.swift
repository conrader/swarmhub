import SwiftUI

/// A bot's conversation: its newest session on the server, what the person wrote and what the bot answered, with
/// the workspace's own lines between. Question cards answer with a tap.
struct ChatView: View {
    @EnvironmentObject private var store: MobileStore
    let bot: Bot
    @State private var draft = ""
    @State private var showsMission = false
    @FocusState private var typing: Bool

    private var chat: MobileStore.Chat { store.chats[bot.id] ?? .init() }

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 10) {
                    if chat.before != nil {
                        Button("Earlier messages") { Task { await store.loadOlder(bot) } }
                            .font(.footnote).frame(maxWidth: .infinity)
                    }
                    if chat.loaded && chat.lines.isEmpty {
                        EmptyDestination(title: "No messages yet", symbol: "bubble.left", description: "Write to \(bot.name). Its agent starts on the server if it is not running.")
                            .padding(.top, 60)
                    }
                    ForEach(ChatTimeline.entries(chat.lines)) { entry in
                        if let day = entry.dayTitle {
                            DayLine(title: day)
                        } else if let line = entry.line {
                            LineView(line: line, time: entry.time) { option, choices in
                                Task { await store.answer(option, to: choices, from: bot) }
                            }
                            .id(line.id)
                        }
                    }
                    Color.clear.frame(height: 1).id("end")
                }
                .padding(.horizontal, 14).padding(.vertical, 10)
            }
            .scrollDismissesKeyboard(.interactively)
            .onChange(of: chat.lines.count) { _, _ in withAnimation { proxy.scrollTo("end", anchor: .bottom) } }
            .onAppear { proxy.scrollTo("end", anchor: .bottom) }
        }
        .safeAreaInset(edge: .top) {
            if let mission = store.missions[bot.id], mission.state != "stopped" {
                Button { showsMission = true } label: { MissionStrip(mission: mission) }
                    .buttonStyle(.plain)
            }
        }
        .safeAreaInset(edge: .bottom) { composer }
        .navigationTitle(bot.name)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar {
            ToolbarItem(placement: .primaryAction) {
                Button { showsMission = true } label: { Image(systemName: "flag") }
                    .accessibilityLabel("Mission")
            }
        }
        .sheet(isPresented: $showsMission) { MissionView(bot: bot) }
        .task(id: bot.id) {
            // The open chat follows its session while it is on screen.
            while !Task.isCancelled {
                await store.loadChat(bot)
                try? await Task.sleep(for: .seconds(chat.sending ? 2 : 4))
            }
        }
    }

    private var composer: some View {
        VStack(spacing: 6) {
            if let problem = chat.problem {
                Label(problem, systemImage: "exclamationmark.triangle").font(.footnote).foregroundStyle(.orange)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            HStack(alignment: .bottom, spacing: 8) {
                TextField("Message \(bot.name)", text: $draft, axis: .vertical)
                    .lineLimit(1...6).focused($typing)
                    .padding(.horizontal, 12).padding(.vertical, 8)
                    .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 18))
                    .accessibilityIdentifier("chat.input")
                Button {
                    let text = draft
                    draft = ""
                    Task { await store.send(text, to: bot) }
                } label: {
                    Image(systemName: chat.sending ? "ellipsis.circle.fill" : "arrow.up.circle.fill").font(.system(size: 30))
                }
                .disabled(draft.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || chat.sending)
                .accessibilityLabel("Send").accessibilityIdentifier("chat.send")
            }
        }
        .padding(.horizontal, 12).padding(.vertical, 8)
        .background(.bar)
    }
}

/// "Today", "Yesterday" or the date, where a chat's lines move to another day.
struct DayLine: View {
    let title: String
    var body: some View {
        Text(title).font(.caption.weight(.semibold)).foregroundStyle(.secondary)
            .padding(.horizontal, 10).padding(.vertical, 3)
            .background(.quaternary.opacity(0.5), in: Capsule())
            .frame(maxWidth: .infinity).padding(.vertical, 4)
            .accessibilityAddTraits(.isHeader)
    }
}

struct LineView: View {
    let line: ChatLine
    /// The line's time ("14:05"), shown small under it.
    var time: String = ""
    let choose: (String, ChatLine.Choices) -> Void

    private var stamp: some View {
        Text(time).font(.caption2).foregroundStyle(.tertiary).monospacedDigit()
    }

    var body: some View {
        switch line.role {
        case .system:
            Text(time.isEmpty ? line.text : "\(line.text) · \(time)").font(.caption).foregroundStyle(.secondary)
                .frame(maxWidth: .infinity).multilineTextAlignment(.center).padding(.vertical, 2)
        case .person:
            VStack(alignment: .trailing, spacing: 3) {
                if let answering = line.answering {
                    Text("In reply to “\(answering)”").font(.caption2).foregroundStyle(.secondary).lineLimit(2)
                }
                Text(line.text).textSelection(.enabled)
                    .padding(.horizontal, 12).padding(.vertical, 8)
                    .background(Color.accentColor.opacity(line.pending ? 0.45 : 0.9), in: RoundedRectangle(cornerRadius: 16))
                    .foregroundStyle(.white)
                if !time.isEmpty { stamp }
            }
            .frame(maxWidth: .infinity, alignment: .trailing).padding(.leading, 40)
        case .bot:
            VStack(alignment: .leading, spacing: 8) {
                if !line.text.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(Array(Transcript.blocks(line.text).enumerated()), id: \.offset) { _, block in
                            switch block {
                            case .heading(let text): Text(markdown(text)).font(.headline)
                            case .item(let text): HStack(alignment: .firstTextBaseline, spacing: 6) { Text("•"); Text(markdown(text)) }
                            case .text(let text): Text(markdown(text))
                            case .code(let text):
                                Text(text).font(.system(.footnote, design: .monospaced))
                                    .padding(8).frame(maxWidth: .infinity, alignment: .leading)
                                    .background(.black.opacity(0.25), in: RoundedRectangle(cornerRadius: 8))
                            }
                        }
                    }
                    .textSelection(.enabled)
                    .padding(.horizontal, 12).padding(.vertical, 8)
                    .background(.quaternary.opacity(0.55), in: RoundedRectangle(cornerRadius: 16))
                }
                if let choices = line.choices {
                    VStack(alignment: .leading, spacing: 6) {
                        if !choices.prompt.isEmpty { Text(choices.prompt).font(.subheadline.weight(.semibold)) }
                        ForEach(choices.options, id: \.self) { option in
                            Button(option) { choose(option, choices) }
                                .buttonStyle(.bordered).frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                    .padding(12).background(.quaternary.opacity(0.35), in: RoundedRectangle(cornerRadius: 14))
                }
                if !time.isEmpty { stamp.padding(.leading, 4) }
            }
            .frame(maxWidth: .infinity, alignment: .leading).padding(.trailing, 30)
        }
    }

    private func markdown(_ text: String) -> AttributedString {
        (try? AttributedString(markdown: text, options: .init(interpretedSyntax: .inlineOnlyPreservingWhitespace))) ?? AttributedString(text)
    }
}
