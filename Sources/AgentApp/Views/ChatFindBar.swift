import Combine
import SwiftUI

func chatFindContentUpdates(_ content: Published<String>.Publisher) -> some Publisher<String, Never> {
    content.dropFirst().throttle(for: .milliseconds(150), scheduler: RunLoop.main, latest: true)
}

struct ChatFindMatches: Equatable {
    struct Match: Equatable {
        let row: UUID
        let range: NSRange
    }

    private(set) var matches: [Match] = []
    private(set) var index: Int?
    var current: Match? { index.map { matches[$0] } }
    var countLabel: String { "\(index.map { $0 + 1 } ?? 0) of \(matches.count)" }

    mutating func update(query: String, rows: [(UUID, String)], keepingCurrent: Bool = false) {
        let previous = keepingCurrent ? current : nil
        matches = query.isEmpty ? [] : rows.flatMap { row, text in
            let string = text as NSString
            var start = 0
            var found: [Match] = []
            while start < string.length {
                let range = string.range(of: query, options: [.caseInsensitive], range: NSRange(location: start, length: string.length - start))
                guard range.location != NSNotFound, range.length > 0 else { break }
                found.append(Match(row: row, range: range))
                start = NSMaxRange(range)
            }
            return found
        }
        index = previous.flatMap { matches.firstIndex(of: $0) } ?? (matches.isEmpty ? nil : 0)
    }

    mutating func step(_ direction: Int) {
        guard let index else { return }
        self.index = (index + direction + matches.count) % matches.count
    }
}

struct ChatFindHighlights: Equatable {
    let ranges: [NSRange]
    let current: NSRange?

    func inRun(offset: Int, length: Int) -> [(range: NSRange, current: Bool)] {
        ranges.compactMap { range in
            let intersection = NSIntersectionRange(range, NSRange(location: offset, length: length))
            guard intersection.length > 0 else { return nil }
            return (NSRange(location: intersection.location - offset, length: intersection.length), range == current)
        }
    }
}

extension EnvironmentValues {
    @Entry var chatFindHighlights: ChatFindHighlights? = nil
}

@MainActor struct ChatTranscriptActions: DynamicProperty {
    @State private var findVisible = false
    @State private var query = ""
    @State private(set) var matches = ChatFindMatches()
    @State private(set) var choiceKeys = ChatChoiceKeys()
    @FocusState private var findFocused: Bool

    func handleKey(_ event: NSEvent, window: NSWindow, selection: MessageSelection, viewport: ChatViewport) -> Bool {
        guard window.isKeyWindow, window.attachedSheet == nil else { return false }
        let flags = event.modifierFlags.intersection([.command, .option, .control, .shift])
        if flags == .command, event.charactersIgnoringModifiers?.lowercased() == "f" {
            if !event.isARepeat {
                if findVisible { dismiss() } else { findVisible = true }
            }
            return true
        }
        if findVisible {
            if flags.isEmpty, event.keyCode == 53 {
                dismiss()
                return true
            }
            if (flags.isEmpty || flags == .shift), [36, 76].contains(event.keyCode), findFocused {
                step(flags == .shift ? -1 : 1, viewport: viewport)
                return true
            }
            return false
        }
        guard !event.isARepeat, flags.isEmpty, selection.canRouteChoiceKeys(in: window) else { return false }
        return choiceKeys.handle(event, in: window)
    }

    func dismiss() {
        findVisible = false
        findFocused = false
        query = ""
        matches = ChatFindMatches()
    }

    @ViewBuilder func bar(rows: [ChatMessage], revision: Int, store: AppStore, viewport: ChatViewport) -> some View {
        if findVisible {
            ChatFindBar(query: $query, focused: $findFocused, matches: matches,
                        step: { step($0, viewport: viewport) }, dismiss: dismiss)
                .onChange(of: query) { _, _ in update(rows, store: store, viewport: viewport, keepingCurrent: false) }
                .onChange(of: revision) { _, _ in update(rows, store: store, viewport: viewport, keepingCurrent: true) }
                .background {
                    if let tail = rows.last, !query.isEmpty {
                        Color.clear.onReceive(chatFindContentUpdates(tail.$content)) { _ in
                            update(rows, store: store, viewport: viewport, keepingCurrent: true)
                        }.id(tail.id)
                    }
                }
        }
    }

    private func update(_ rows: [ChatMessage], store: AppStore, viewport: ChatViewport, keepingCurrent: Bool) {
        let previous = matches.current
        let text = query.isEmpty ? [] : rows.map { ($0.id, store.transcriptBody($0)) }
        matches.update(query: query, rows: text, keepingCurrent: keepingCurrent)
        if let match = matches.current, !keepingCurrent || previous != match {
            viewport.jump(to: match.row)
        }
    }

    private func step(_ direction: Int, viewport: ChatViewport) {
        matches.step(direction)
        if let match = matches.current { viewport.jump(to: match.row) }
    }
}

extension View {
    func chatFindRow(_ row: UUID, matches: [ChatFindMatches.Match]?, current: ChatFindMatches.Match?, deferText: Bool) -> some View {
        let active = current?.row == row
        return environment(\.deferTranscriptTextViews, !active && deferText)
            .environment(\.chatFindHighlights, matches.map {
                ChatFindHighlights(ranges: $0.map(\.range), current: active ? current?.range : nil)
            })
    }
}

struct ChatFindBar: View {
    @Binding var query: String
    let focused: FocusState<Bool>.Binding
    let matches: ChatFindMatches
    let step: (Int) -> Void
    let dismiss: () -> Void

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "magnifyingglass").foregroundStyle(.secondary).accessibilityHidden(true)
            TextField("Find in chat", text: $query)
                .textFieldStyle(.plain)
                .logsSearchTyping(query)
                .focused(focused)
                .onAppear { focused.wrappedValue = true }
            Text(matches.countLabel).monospacedDigit().foregroundStyle(.secondary)
                .fixedSize()
            Button { step(-1) } label: { Image(systemName: "chevron.up") }
                .help("Previous match (⇧↩)").accessibilityLabel("Previous match")
                .disabled(matches.current == nil)
            Button { step(1) } label: { Image(systemName: "chevron.down") }
                .help("Next match (↩)").accessibilityLabel("Next match")
                .disabled(matches.current == nil)
            Button(action: dismiss) { Image(systemName: "xmark") }
                .help("Close Find (Esc)").accessibilityLabel("Close Find")
        }
        .buttonStyle(.borderless)
        .controlSize(.small)
        .padding(9)
        .frame(maxWidth: 350)
        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 10))
        .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(.primary.opacity(0.12)))
        .shadow(color: .black.opacity(0.15), radius: 5, y: 2)
        .padding(10)
    }
}
