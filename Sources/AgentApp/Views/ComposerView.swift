import AppKit
import SwiftUI

/// The active composer submits guidance to its current turn. Stop is a separate control.
struct ComposerView: View {
    @State private var showOverflowBudget = false
    @Environment(\.displayScale) private var displayScale
    @Binding var text: String; @Binding var attachments: [ChatAttachment]
    var jump: JumpToLatestButton? = nil
    let isStreaming: Bool; var canStop = false; var isStopping = false; var canSteer = false; var awaitingSteer = false
    /// P28 D2: a one-time caption under the composer after the first steer.
    var hint: String? = nil
    let send: () -> Void; let stop: () -> Void
    var queueFollowUp: (() -> Void)? = nil
    var workspaceQueued = false
    var deliveryNotice: String? = nil
    var dismissDeliveryNotice: (() -> Void)? = nil
    var openDeliveryTerminal: (() -> Void)? = nil
    var dock: ChatComposerDock? = nil
    @Environment(\.chatChoiceKeys) private var choiceKeys
    var replyPreview: String? = nil
    var clearReply: () -> Void = {}
    var hasQueuedChain = false
    var hasBlockingOverlay = false
    var hasActiveSelection: () -> Bool = { false }
    var cancelChain: (() -> String?)? = nil
    var attach: ([URL]) -> Void = { _ in }; var pasteImage: (Data, String) -> Void = { _, _ in }
    /// P19: files still being read ("Reading PDF…" chips; Send waits for them) and chip removal.
    var reading: [AttachmentIntake.Reading] = []; var cancelReading: (UUID) -> Void = { _ in }
    var removeAttachment: ((ChatAttachment) -> Void)? = nil
    /// Bots offered when the user types `@`.
    var mentionMembers: [GroupRouting.Member] = []
    /// Todo items offered when the user types `#`.
    var todoMentionItems: [TodoMentionItem] = []
    var onTodoMentionTrigger: (() -> Void)? = nil
    var isGroupChat = false
    @State var mentionMenu = MentionMenu()
    @State var todoMentionMenu = TodoMentionMenu()
    /// P22: the manager bot's chat offers the Manage bots menu (each item fills this composer with a plain request).
    var manageActions: [ManageBotsAction] = []; var manage: (ManageBotsAction) -> Void = { _ in }
    /// Request keyboard focus for the editor when the destination opens or its sidebar row is selected again.
    var wantsFocus = false; var focusRequestID: UInt64 = 0; var tookFocus: () -> Void = {}
    /// Who the message goes to (a bot's or a group's name), for the placeholder.
    var recipient: String? = nil
    var offersGoal = false
    /// The suggested next message, shown as ghost text in an empty composer; Tab inserts it (Enter never sends it).
    var suggestion: String? = nil
    var sampleChat = false
    var makeSampleScreenshot: (() -> ChatAttachment?)?
    @State private var sampleScreenshotID: UUID?
    var goalCommand: (SlashCommand) -> String? = { _ in "Goals require a writable workspace bot chat." }
    var voiceMemo: QuickVoiceMemoController? = nil
    var voiceMemoTargetBotID: UUID? = nil
    var onDeliverVoiceMemo: ((QuickVoiceMemoResult) -> Void)? = nil
    var voiceMessage: VoiceMessageController? = nil
    var voiceMessageTarget: VoiceMessageTarget? = nil
    var voiceMessageTargetName: ((VoiceMessageTarget) -> String?)? = nil
    /// Permanent compact bottom bar rendered inside the composer card (selected model + live AI quota).
    var statusBar: AnyView? = nil
    @State private var slashMenu = SlashMenu()
    @State private var commandNotice: String?
    @State private var cancelNotice: String?
    @State private var noticeDraft: String?
    @State private var imagePicker = false
    @Environment(\.pooledHostActive) private var envHostActive
    @Environment(\.pooledHostActiveBox) private var activeBox
    private var isHostActive: Bool { activeBox?.isActive ?? envHostActive }
    @State private var importing = false; @State private var editorMonitorBox = EditorMonitorBox(); @State private var focused = false
    @State private var hostWindow: NSWindow?
    @State private var focusRequestToken = 0
    private func requestEditorFocus() { focusRequestToken &+= 1 }
    private var hasContent: Bool { !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || !attachments.isEmpty }
    private var actions: ComposerActions {
        ComposerActions(streaming: isStreaming, hasQueue: queueFollowUp != nil, workspaceQueued: workspaceQueued,
                        canStop: canStop, stopping: isStopping, canSteer: canSteer,
                        hasContent: hasContent, reading: !reading.isEmpty)
    }
    private var separatesFollowUps: Bool { actions.separatesFollowUps }
    private var showsStop: Bool { actions.showsStop }
    private var dockState: ChatComposerDockState {
        ChatComposerDockState(waitingCount: dock?.queue.waiting.count ?? 0,
                              hasDecision: dock?.decision != nil, hasNotice: deliveryNotice != nil)
    }
    var placeholder: String {
        if canSteer { return SteerCopy.placeholder }
        if separatesFollowUps { return L10n.tr("Queue the next message…") }
        if isStreaming && awaitingSteer { return L10n.tr("Add a follow-up…") }
        if isStreaming && !isGroupChat { return L10n.tr("Queue the next message…") }
        // The bot is at a turn that takes no further message: what is written now waits for its end.
        if canStop && queueFollowUp != nil { return L10n.tr("Queue the next message…") }
        return L10n.tr("Message %@…", recipient ?? AppConstants.name)
    }
    var followUpHelp: String {
        if isGroupChat { return L10n.tr("Send follow-up to the selected group members") }
        if awaitingSteer { return L10n.tr("Send follow-up when the bot starts") }
        return canSteer ? L10n.tr("Send into the current answer") : L10n.tr("Queue as the next message")
    }
    var suggestions: [GroupRouting.Member] {
        guard !mentionMembers.isEmpty, mentionMenu.dismissed != text,
              let partial = GroupRouting.typedMention(in: text) else { return [] }
        return Array(mentionMembers.lazy.filter {
            $0.name.lowercased().hasPrefix(partial.lowercased()) && $0.name.caseInsensitiveCompare(partial) != .orderedSame
        }.prefix(6))
    }
    private var selectedMember: GroupRouting.Member? {
        suggestions.first { $0.id == mentionMenu.active } ?? suggestions.first
    }
    private func complete(_ member: GroupRouting.Member) {
        text = GroupRouting.complete(text, with: member.name)
        requestEditorFocus()
    }
    var todoSuggestions: [TodoMentionItem] {
        guard !todoMentionItems.isEmpty, todoMentionMenu.dismissed != text,
              let query = TodoMention.typedQuery(in: text) else { return [] }
        return TodoMention.suggestions(for: query, in: todoMentionItems)
    }
    private var selectedTodoItem: TodoMentionItem? {
        todoSuggestions.first { $0.id == todoMentionMenu.active } ?? todoSuggestions.first
    }
    private func completeTodo(_ item: TodoMentionItem) {
        text = TodoMention.complete(text, with: item)
        todoMentionMenu.reset()
        requestEditorFocus()
    }
    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if !slashMenu.choices(for: text).isEmpty {
                VStack(alignment: .leading, spacing: 2) {
                    ForEach(slashMenu.choices(for: text), id: \.self) { command in
                        let selected = command == slashMenu.selection(for: text)
                        Button { insert(command) } label: {
                            HStack {
                                Text(command.rawValue).bold()
                                Text(command.usage)
                            }
                            .padding(6).frame(maxWidth: .infinity, alignment: .leading).contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .background(selected ? Color.accentColor.opacity(0.18) : Color.clear, in: RoundedRectangle(cornerRadius: 6))
                        .accessibilityLabel(command.rawValue + " " + command.usage)
                        .accessibilityAddTraits(selected ? .isSelected : [])
                        .accessibilityHint("Insert into message")
                    }
                }.font(.callout).padding(4)
                    .background(AppColor.card, in: RoundedRectangle(cornerRadius: 9))
                    .overlay(RoundedRectangle(cornerRadius: 9).stroke(AppColor.separator, lineWidth: 0.5))
                    .frame(maxWidth: 420)
                    .accessibilityElement(children: .contain).accessibilityLabel("Chat commands")
            } else if !suggestions.isEmpty {
                VStack(alignment: .leading, spacing: 2) {
                    ForEach(suggestions) { member in
                        let selected = member.id == selectedMember?.id
                        Button { complete(member) } label: { Text("@" + member.name).lineLimit(1).truncationMode(.middle).font(.system(size: 12, weight: .medium)).padding(.horizontal, 8).frame(maxWidth: .infinity, minHeight: 24, alignment: .leading).contentShape(Rectangle()) }
                            .accessibilityLabel("@" + member.name).accessibilityAddTraits(selected ? .isSelected : [])
                            .buttonStyle(.plain).foregroundStyle(selected ? AnyShapeStyle(AppColor.onAccent) : AnyShapeStyle(.primary))
                            .background(selected ? AnyShapeStyle(TintShapeStyle()) : AnyShapeStyle(.clear), in: RoundedRectangle(cornerRadius: 6))
                    }
                }.padding(4).background(AppColor.card, in: RoundedRectangle(cornerRadius: 9)).overlay(RoundedRectangle(cornerRadius: 9).stroke(AppColor.separator, lineWidth: 0.5)).frame(maxWidth: 260)
            } else if !todoSuggestions.isEmpty {
                VStack(alignment: .leading, spacing: 2) {
                    ForEach(todoSuggestions) { item in
                        let selected = item.id == selectedTodoItem?.id
                        Button { completeTodo(item) } label: {
                            HStack(spacing: 6) {
                                Image(systemName: item.symbol)
                                    .font(.system(size: 11))
                                    .foregroundStyle(selected ? AnyShapeStyle(AppColor.onAccent) : AnyShapeStyle(.secondary))
                                    .frame(width: 14, alignment: .center)
                                    .accessibilityHidden(true)
                                Text(verbatim: item.token)
                                    .font(.system(size: 11, weight: .semibold, design: .monospaced))
                                    .fixedSize()
                                Text(verbatim: item.title)
                                    .font(.system(size: 12, weight: .medium))
                                    .lineLimit(1)
                                    .truncationMode(.tail)
                                Spacer(minLength: 4)
                                if let subtitle = item.subtitle, !subtitle.isEmpty {
                                    Text(verbatim: subtitle)
                                        .font(.system(size: 10.5))
                                        .foregroundStyle(selected ? AnyShapeStyle(AppColor.onAccent.opacity(0.85)) : AnyShapeStyle(.secondary))
                                        .lineLimit(1)
                                }
                            }
                            .padding(.horizontal, 8)
                            .frame(maxWidth: .infinity, minHeight: 24, alignment: .leading)
                            .contentShape(Rectangle())
                        }
                        .accessibilityLabel("\(item.token) \(item.title)")
                        .accessibilityAddTraits(selected ? .isSelected : [])
                        .buttonStyle(.plain)
                        .foregroundStyle(selected ? AnyShapeStyle(AppColor.onAccent) : AnyShapeStyle(.primary))
                        .background(selected ? AnyShapeStyle(TintShapeStyle()) : AnyShapeStyle(.clear), in: RoundedRectangle(cornerRadius: 6))
                    }
                }
                .padding(4)
                .background(AppColor.card, in: RoundedRectangle(cornerRadius: 9))
                .overlay(RoundedRectangle(cornerRadius: 9).stroke(AppColor.separator, lineWidth: 0.5))
                .frame(maxWidth: 380)
                .accessibilityElement(children: .contain)
                .accessibilityLabel("Todo mentions")
                .accessibilityIdentifier("composer.todoMentions")
            }
            VStack(spacing: 0) {
                if dockState.isJoined {
                    VStack(alignment: .leading, spacing: 0) {
                        dock
                        if let deliveryNotice {
                            HStack(spacing: 8) {
                                Label(deliveryNotice, systemImage: "info.circle")
                                    .foregroundStyle(AppColor.secondaryText)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    .accessibilityIdentifier("composer.deliveryStatus")
                                if let openDeliveryTerminal {
                                    Button("Open terminal", action: openDeliveryTerminal).buttonStyle(.link)
                                }
                                if let dismissDeliveryNotice {
                                    Button("Dismiss", action: dismissDeliveryNotice).buttonStyle(.link)
                                }
                            }
                            .font(.caption).padding(.horizontal, 12).padding(.vertical, 7)
                        }
                    }
                    .background(Color.primary.opacity(0.035), in: dockState.dockShape)
                    Rectangle().fill(AppColor.separator).frame(height: 1 / displayScale)
                        .accessibilityHidden(true)
                }
                composerCard
                if let statusBar {
                    Rectangle().fill(AppColor.separator).frame(height: 1 / displayScale)
                        .accessibilityHidden(true)
                    statusBar
                        .background(
                            Color.primary.opacity(0.025),
                            in: UnevenRoundedRectangle(
                                topLeadingRadius: 0,
                                bottomLeadingRadius: ReadingMetrics.editorRadius,
                                bottomTrailingRadius: ReadingMetrics.editorRadius,
                                topTrailingRadius: 0,
                                style: .continuous
                            )
                        )
                        .chromeProbe("composer_status_bar")
                }
            }
            .background(AppColor.raised, in: RoundedRectangle(cornerRadius: ReadingMetrics.editorRadius, style: .continuous))
            .shadow(color: .black.opacity(0.07), radius: 10, y: 3)
            .overlay {
                RoundedRectangle(cornerRadius: ReadingMetrics.editorRadius, style: .continuous)
                    .strokeBorder(focused ? Color.accentColor : AppColor.separator, lineWidth: focused ? 1.5 : 1 / displayScale)
                    .allowsHitTesting(false)
            }
        }
        .background {
            ComposerHostActiveObserver(activeBox: activeBox, envHostActive: envHostActive) { active in
                if active {
                    installEditorMonitor()
                    if wantsFocus {
                        requestEditorFocus()
                        DispatchQueue.main.async {
                            if isHostActive, wantsFocus { tookFocus() }
                        }
                    }
                } else {
                    focused = false
                    removeEditorMonitor()
                    if wantsFocus { tookFocus() }
                }
            }
        }
        .padding(.top, 10).padding(.bottom, 14).modifier(ReadingInset())
        .fileImporter(isPresented: $importing, allowedContentTypes: imagePicker ? [.image] : DocumentKind.officeContentTypes + [.item], allowsMultipleSelection: true) { result in
            guard case .success(let urls) = result else { return }
            let scoped = urls.filter { $0.startAccessingSecurityScopedResource() }
            attach(urls); scoped.forEach { $0.stopAccessingSecurityScopedResource() }
        }
        .onAppear(perform: installEditorMonitor).onDisappear { removeEditorMonitor() }
        .onChange(of: deliveryNotice) { _, notice in
            guard isHostActive, focused, let notice, let editor = hostWindow?.firstResponder as? NSTextView else { return }
            NSAccessibility.post(element: editor, notification: .announcementRequested,
                                 userInfo: [.announcement: notice, .priority: NSAccessibilityPriorityLevel.medium.rawValue])
        }
        .onChange(of: mentionMembers) { installEditorMonitor() }
        .onChange(of: todoMentionItems) { installEditorMonitor() }
        .onChange(of: text) { _, draft in
            mentionMenu.reset()
            todoMentionMenu.reset()
            slashMenu.reset()
            cancelNotice = nil
            if draft != noticeDraft { commandNotice = nil }
            if TodoMention.typedQuery(in: draft) != nil { onTodoMentionTrigger?() }
        }
        .task(id: cancelNotice) {
            guard cancelNotice != nil else { return }
            try? await Task.sleep(for: .milliseconds(2500))
            guard !Task.isCancelled else { return }
            cancelNotice = nil
        }
    }

    private var composerCard: some View {
        VStack(alignment: .leading, spacing: 5) {
            if let replyPreview {
                HStack(spacing: 6) {
                    Label(replyPreview, systemImage: "arrowshape.turn.up.left")
                        .lineLimit(1).frame(maxWidth: .infinity, alignment: .leading)
                    Button(action: clearReply) { Image(systemName: "xmark") }
                        .buttonStyle(.plain).accessibilityLabel("Cancel reply")
                }
                .font(.caption).foregroundStyle(.secondary)
                .padding(6).background(Color.primary.opacity(0.055), in: RoundedRectangle(cornerRadius: 6))
            }
            if !attachments.isEmpty || !reading.isEmpty {
                ScrollView(.horizontal) {
                    HStack(spacing: 6) {
                        ForEach(attachments) { attachment in
                            AttachmentTile(attachment: attachment, imageBounds: CGSize(width: 80, height: 54)) {
                                if let removeAttachment { removeAttachment(attachment) }
                                else { attachments.removeAll { $0.id == attachment.id } }
                            }
                        }
                        ForEach(reading) { item in ReadingChip(label: item.label) { cancelReading(item.id) } }
                    }
                }
            }
            if let voiceMessage, let voiceMessageTarget {
                VoiceMessageActiveBar(
                    controller: voiceMessage,
                    currentTarget: voiceMessageTarget,
                    targetName: voiceMessageTargetName
                )
            }
            if let voiceMemo {
                QuickVoiceMemoComposerControl(voiceMemo: voiceMemo, targetBotID: voiceMemoTargetBotID, onDeliver: onDeliverVoiceMemo)
            }
            HStack(alignment: .bottom, spacing: ComposerMetrics.spacing) {
                addMenu
                input.chromeProbe("composer_input")
                if !actions.showsFollowUpChoices {
                    jump
                    primaryActions
                }
            }
            if actions.showsFollowUpChoices {
                HStack(spacing: ComposerMetrics.spacing) {
                    jump
                    Spacer(minLength: 0)
                    primaryActions
                }
            }
            if actions.reading {
                Text("Preparing attachment…").font(.caption).foregroundStyle(.secondary)
            }
            if let voiceMemo {
                QuickVoiceMemoStatusBanner(voiceMemo: voiceMemo, onRetryDeliver: onDeliverVoiceMemo)
            }
            if let commandNotice, noticeDraft == text { Text(commandNotice).font(.callout).textSelection(.enabled) }
            if let cancelNotice { Text(cancelNotice).font(.caption).foregroundStyle(AppColor.secondaryText) }
            if let hint, hint != SteerCopy.hint || canSteer {
                Text(hint).font(.caption).foregroundStyle(AppColor.secondaryText)
            }
        }
        .padding(12)
    }

    private var addMenu: some View {
        Menu {
            Button("Attach files…", systemImage: "paperclip") {
                imagePicker = false
                importing = true
            }
            Button(screenshotLabel, systemImage: "camera", action: toggleScreenshot)
            ForEach(manageActions) { action in Button(action.title, systemImage: action.systemImage) { manage(action) } }
            if offersGoal {
                Button("/goal", action: insertGoal)
                if SlashCommand.editableGoal(in: text) != nil {
                    Button("Budget…") { showOverflowBudget = true }
                }
            }
            if let voiceMemo {
                QuickVoiceMemoOverflowActions(voiceMemo: voiceMemo, targetBotID: voiceMemoTargetBotID, onDeliver: onDeliverVoiceMemo)
            }
        } label: {
            Image(systemName: "plus").font(.system(size: 16, weight: .medium))
                .frame(width: ComposerMetrics.control, height: ComposerMetrics.control)
                .contentShape(Rectangle())
        }
        .menuStyle(.button).buttonStyle(.plain).menuIndicator(.hidden)
        .accessibilityLabel("Add").help("Attach files or add to this message")
        .composerSlot("composer_attach")
        .modifier(GoalBudgetPopover(draft: $text, sample: sampleChat, showing: $showOverflowBudget, focusComposer: requestEditorFocus))
    }

    private var screenshotLabel: String {
        attachments.contains { $0.id == sampleScreenshotID } ? "Remove ui-bug.png" : "Screenshot"
    }

    private func toggleScreenshot() {
        if let makeSampleScreenshot {
            if let example = attachments.first(where: { $0.id == sampleScreenshotID }) {
                if let removeAttachment { removeAttachment(example) } else { attachments.removeAll { $0.id == example.id } }
                sampleScreenshotID = nil
            } else if let image = makeSampleScreenshot() {
                attachments.append(image)
                sampleScreenshotID = image.id
                if text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { text = SampleScreenshot.prompt }
                requestEditorFocus()
            }
        } else {
            imagePicker = true
            importing = true
        }
    }

    private func insertGoal() {
        if !text.hasPrefix("/goal ") { text = "/goal " + text }
        requestEditorFocus()
    }

    private func submitHelp(_ title: String) -> String {
        actions.reading ? "Preparing attachment…" : title
    }

    private var primaryActions: some View {
        HStack(spacing: ComposerMetrics.spacing) {
            if let voiceMessage, let voiceMessageTarget {
                VoiceMessageMicButton(controller: voiceMessage, target: voiceMessageTarget)
            }
            if actions.showsFollowUpChoices {
                if actions.showsSteerPill {
                    Button("Steer now") { submit() }
                        .help(submitHelp("Send into the current answer (↩)"))
                        .controlSize(.small).fixedSize().frame(height: ComposerMetrics.control)
                        .disabled(actions.reading).chromeProbe("composer_steer")
                }
                if actions.showsQueuePill {
                    Button("Queue") { submit(explicitQueue: true) }
                        .help(submitHelp(canSteer ? "Queue as the next message (⌘↩)" : "Queue as the next message (↩)"))
                        .controlSize(.small).fixedSize().frame(height: ComposerMetrics.control)
                        .disabled(actions.reading).chromeProbe("composer_queue")
                }
            } else if showsStop && hasContent {
                Button(action: { submit() }) { Image(systemName: "arrow.turn.down.right").font(.system(size: 11, weight: .semibold)) }
                    .buttonStyle(ComposerRoundButtonStyle(prominent: false)).accessibilityLabel(followUpHelp).help(submitHelp(followUpHelp))
                    .disabled(actions.reading).composerSlot("composer_steer")
            }
            if showsStop {
                Button(action: stop) { Image(systemName: "stop.fill").font(.system(size: 10, weight: .semibold)) }
                    .buttonStyle(ComposerRoundButtonStyle(prominent: true)).accessibilityLabel("Stop response").help("Stop")
                    .disabled(isStopping)
                    .composerSlot("composer_send")
            } else {
                let defaultsToQueue = actions.routesToQueue(explicitQueue: false)
                Button(action: { submit() }) { Image(systemName: defaultsToQueue ? "text.badge.plus" : "arrow.up").font(.system(size: 12, weight: .semibold)) }
                    .buttonStyle(ComposerRoundButtonStyle(prominent: true))
                    .accessibilityLabel(actions.roundButtonAccessibilityLabel)
                    .help(submitHelp(actions.roundButtonHelp)).disabled(!actions.canSubmit)
                    .composerSlot("composer_send")
            }
        }.fixedSize()
    }

    /// The hidden sizing text starts at one line, keeps the first line
    /// at the top, more lines grow it up to `ComposerMetrics.maxInput`, then the editor scrolls. The placeholder sits where
    /// the first typed line does.
    private var input: some View {
        Text(ComposerMetrics.sizingText(text)).font(.system(size: ReadingMetrics.typeSize))
            .frame(maxWidth: .infinity, alignment: .leading).padding(.horizontal, ComposerMetrics.linePadding)
            .padding(.vertical, ComposerMetrics.textInset).hidden()
            .frame(minHeight: ComposerMetrics.minInput, maxHeight: ComposerMetrics.maxInput).fixedSize(horizontal: false, vertical: true)
            .overlay {
                TextEditor(text: $text).font(.system(size: ReadingMetrics.typeSize)).scrollContentBackground(.hidden)
                    .background {
                        ComposerEditorFocusBridge(
                            focusRequestToken: focusRequestToken,
                            isHostActive: isHostActive,
                            activeBox: activeBox,
                            onFocusChange: { focused = $0 },
                            onWindowChange: { hostWindow = $0 },
                            onDismantle: { editorMonitorBox.tearDown() }
                        )
                    }
                    .overlay(alignment: .topLeading) {
                        if text.isEmpty {
                            if let ghost = ComposerSuggestion.ghost(text: text, suggestion: suggestion, streaming: isStreaming) {
                                HStack(spacing: 8) {
                                    Text(ghost).font(.system(size: ReadingMetrics.typeSize)).foregroundStyle(.secondary).lineLimit(1).truncationMode(.tail)
                                    Spacer(minLength: 0)
                                    Text("Tab").font(.caption.monospaced()).foregroundStyle(.secondary)
                                        .padding(.horizontal, 4).overlay(RoundedRectangle(cornerRadius: 4).stroke(AppColor.separator, lineWidth: 0.5))
                                }
                                .accessibilityElement(children: .ignore)
                                .accessibilityLabel("Suggested message: " + ghost).accessibilityIdentifier("chat.suggestion")
                                .allowsHitTesting(false).padding(.top, ComposerMetrics.editorInset).padding(.leading, ComposerMetrics.linePadding).padding(.trailing, 4)
                            } else {
                                Text(placeholder).font(.system(size: ReadingMetrics.typeSize)).foregroundStyle(AppColor.mark).lineLimit(1)
                                    .accessibilityHidden(true)
                                    .allowsHitTesting(false).padding(.top, ComposerMetrics.editorInset).padding(.leading, ComposerMetrics.linePadding)
                            }
                        }
                    }
                    .padding(.vertical, ComposerMetrics.textInset - ComposerMetrics.editorInset)
                    .background {
                        Color.clear
                            .contentShape(Rectangle())
                            .onTapGesture { requestEditorFocus() }
                    }
                    .onChange(of: wantsFocus, initial: true) { _, requested in
                        if requested, isHostActive { requestEditorFocus() }
                    }
                    .onChange(of: focusRequestID) { _, next in
                        if next > 0, isHostActive { requestEditorFocus() }
                    }
                    .task(id: "\(wantsFocus)-\(focusRequestID)-\(isHostActive)") {
                        guard wantsFocus, isHostActive else { return }
                        await Task.yield()
                        guard !Task.isCancelled, isHostActive else { return }
                        requestEditorFocus()
                        tookFocus()
                    }
                    .accessibilityLabel("Message")
                    .accessibilityHint(slashMenu.selection(for: text).map { "Selected " + $0.rawValue + ". Use the arrows to choose, then Tab or Return to insert." } ?? "Type / to list chat commands.")
                    .onKeyPress(.return, phases: .down) { press in
                        if (NSApp.keyWindow?.firstResponder as? NSTextView)?.hasMarkedText() == true || press.modifiers.contains(.shift) { return .ignored }
                        if let choice = slashMenu.selection(for: text) { insert(choice); return .handled }
                        if let member = selectedMember { complete(member); return .handled }
                        if let todo = selectedTodoItem { completeTodo(todo); return .handled }
                        if reading.isEmpty { submit() }; return .handled
                    }
                    .onKeyPress(.tab, phases: .down) { press in
                        guard press.modifiers.isEmpty, (NSApp.keyWindow?.firstResponder as? NSTextView)?.hasMarkedText() != true else { return .ignored }
                        if let choice = slashMenu.selection(for: text) { insert(choice); return .handled }
                        if let member = selectedMember { complete(member); return .handled }
                        if let todo = selectedTodoItem { completeTodo(todo); return .handled }
                        guard !isStreaming, let line = ComposerSuggestion.tabInsertion(text: text, suggestion: suggestion, menuOpen: !slashMenu.choices(for: text).isEmpty || !suggestions.isEmpty || !todoSuggestions.isEmpty) else { return .ignored }
                        text = line
                        return .handled
                    }
            }
    }

    private func insert(_ command: SlashCommand.Name) {
        commandNotice = nil
        text = command.insertion
        requestEditorFocus()
    }

    private func submit(explicitQueue: Bool = false) {
        guard !actions.reading, actions.hasContent else { return }
        if let choice = slashMenu.selection(for: text) { insert(choice); return }
        commandNotice = nil
        cancelNotice = nil
        switch ComposerSubmission(draft: text, hasAttachments: !attachments.isEmpty) {
        case .message:
            if actions.routesToQueue(explicitQueue: explicitQueue), let queueFollowUp { queueFollowUp() } else { send() }
            if text.isEmpty { ComposerComposition.discard(in: hostWindow) }
        case .edit(let draft, let hint):
            slashMenu.reset()
            text = draft
            commandNotice = hint
            requestEditorFocus()
        case .notice(let notice): commandNotice = notice
        case .goal(let command):
            commandNotice = goalCommand(command)
            if commandNotice == nil || command == .status { text = "" }
        }
        noticeDraft = text
    }

    /// Intercept menu keys before NSTextView uses them for caret movement, tabbing
    /// or newline insertion, and handle Escape with Priority 1 (popups/menus/selection)
    /// before Priority 2 (cancel active turn + queued follow-up chain).
    private func installEditorMonitor() {
        guard isHostActive else { return }
        editorMonitorBox.install { event, eventWindow in
            guard isHostActive, let window = eventWindow, window.isKeyWindow else { return event }
            let modifiers = event.modifierFlags.intersection([.command, .control, .option, .shift])
            if event.keyCode == 53, modifiers.isEmpty {
                let responderTextView = window.firstResponder as? NSTextView
                let matchesHostWindow = hostWindow == nil || window === hostWindow
                let outcome = ComposerEscapePolicy.decide(
                    isHostActive: isHostActive,
                    isKeyWindow: window.isKeyWindow,
                    matchesHostWindow: matchesHostWindow,
                    hasModalOrSheet: window.attachedSheet != nil || NSApp.modalWindow != nil,
                    hasVisiblePopover: ComposerEscapePolicy.hasVisiblePopover(in: window),
                    hasBlockingOverlay: hasBlockingOverlay,
                    hasMarkedText: responderTextView?.hasMarkedText() == true,
                    isFieldEditor: responderTextView?.isFieldEditor == true,
                    hasSlashMenu: slashMenu.selection(for: text) != nil,
                    hasMentionMenu: selectedMember != nil,
                    hasTodoMenu: selectedTodoItem != nil,
                    hasActiveSelection: hasActiveSelection(),
                    canCancelChain: isStreaming || canStop || isStopping || hasQueuedChain
                )
                switch outcome {
                case .ignore, .deferToSelectionOrPopup:
                    return event
                case .dismissSlashMenu:
                    slashMenu.dismiss(text)
                    return nil
                case .dismissMentionMenu:
                    if let member = selectedMember {
                        _ = mentionMenu.handle(key: event.keyCode, choices: suggestions, selected: member, draft: text)
                    }
                    return nil
                case .dismissTodoMenu:
                    if let todo = selectedTodoItem {
                        _ = todoMentionMenu.handle(key: event.keyCode, choices: todoSuggestions, selected: todo, draft: text)
                    }
                    return nil
                case .cancelChain:
                    if let cancelChain {
                        cancelNotice = cancelChain()
                    } else {
                        stop()
                        cancelNotice = "Stopped"
                    }
                    return nil
                }
            }
            guard focused,
                  let editor = window.firstResponder as? NSTextView,
                  editor.isEditable, !editor.isFieldEditor, !editor.isHiddenOrHasHiddenAncestor,
                  !editor.hasMarkedText() else { return event }
            if modifiers.isEmpty, let choice = slashMenu.selection(for: text) {
                switch event.keyCode {
                case 125, 126: // Down, Up
                    _ = slashMenu.move(event.keyCode == 125 ? 1 : -1, draft: text)
                    if let selected = slashMenu.selection(for: text) {
                        NSAccessibility.post(element: editor, notification: .announcementRequested,
                                             userInfo: [.announcement: selected.rawValue + " " + selected.usage,
                                                        .priority: NSAccessibilityPriorityLevel.medium.rawValue])
                    }
                case 36, 76, 48: // Return, keypad Enter, Tab
                    if !event.isARepeat { insert(choice) }
                case 53: slashMenu.dismiss(text)
                default: return event
                }
                return nil
            }
            if modifiers.isEmpty, let member = selectedMember {
                switch mentionMenu.handle(key: event.keyCode, choices: suggestions, selected: member, draft: text) {
                case .highlight(let next):
                    NSAccessibility.post(element: editor, notification: .announcementRequested,
                                         userInfo: [.announcement: next.name, .priority: NSAccessibilityPriorityLevel.medium.rawValue])
                case .insert(let selection): if !event.isARepeat { complete(selection) }
                case .dismiss: break
                case .unhandled: return event
                }
                return nil
            }
            if modifiers.isEmpty, let todo = selectedTodoItem {
                switch todoMentionMenu.handle(key: event.keyCode, choices: todoSuggestions, selected: todo, draft: text) {
                case .highlight(let next):
                    NSAccessibility.post(element: editor, notification: .announcementRequested,
                                         userInfo: [.announcement: "\(next.token) \(next.title)",
                                                    .priority: NSAccessibilityPriorityLevel.medium.rawValue])
                case .insert(let selection): if !event.isARepeat { completeTodo(selection) }
                case .dismiss: break
                case .unhandled: return event
                }
                return nil
            }
            if modifiers == .command && (event.keyCode == 36 || event.keyCode == 76) {
                guard !event.isARepeat && reading.isEmpty else { return nil }
                // With nothing written, Command-Return answers the question that is open. Return alone never does.
                if !actions.hasContent { if let window = event.window { _ = choiceKeys?.answerFromMessageBox(in: window) } }
                else { submit(explicitQueue: true) }
                return nil
            }
            guard modifiers == .command, event.charactersIgnoringModifiers == "v",
                  let item = PasteboardAttachments.item() else { return event }
            switch item {
            case .files(let urls): attach(urls)
            case .images(let images):
                for image in images { pasteImage(image.data, image.name) }
            }
            return nil
        }
    }
    private func removeEditorMonitor() { editorMonitorBox.tearDown() }
}

/// When the suggested next message shows and when Tab may take it (it is only ever inserted, never sent).
enum ComposerSuggestion {
    static func ghost(text: String, suggestion: String?, streaming: Bool) -> String? {
        guard text.isEmpty, !streaming, let line = suggestion?.trimmingCharacters(in: .whitespacesAndNewlines), !line.isEmpty else { return nil }
        return line
    }
    /// The text Tab puts in the composer, or nil when Tab keeps its usual meaning.
    static func tabInsertion(text: String, suggestion: String?, menuOpen: Bool) -> String? {
        guard !menuOpen, text.isEmpty else { return nil }
        return ghost(text: text, suggestion: suggestion, streaming: false)
    }
}

/// The composer row's geometry (`ComposerLayoutTests` checks it on rendered pixels).
struct ComposerActions {
    let streaming: Bool
    let hasQueue: Bool
    let workspaceQueued: Bool
    let canStop: Bool
    let stopping: Bool
    let canSteer: Bool
    let hasContent: Bool
    let reading: Bool

    var separatesFollowUps: Bool { (streaming || canSteer) && hasQueue }
    var showsStop: Bool { (streaming && !workspaceQueued) || canStop || stopping }
    var showsFollowUpChoices: Bool { separatesFollowUps && hasContent }
    var showsSteerPill: Bool { showsFollowUpChoices && canSteer && showsStop }
    var showsQueuePill: Bool { showsFollowUpChoices && (showsStop || canSteer) }
    var canSubmit: Bool { hasContent && !reading }
    var roundButtonAccessibilityLabel: String {
        if routesToQueue(explicitQueue: false) { return "Queue message" }
        return canSteer ? "Steer message" : "Send message"
    }
    var roundButtonHelp: String {
        if routesToQueue(explicitQueue: false) { return "Queue as the next message" }
        return canSteer ? "Send into the current answer" : "Send message"
    }
    var keyboardHint: String {
        guard separatesFollowUps else { return "↩ send" }
        return canSteer ? "↩ steer · ⌘↩ queue" : "↩ queue"
    }

    func routesToQueue(explicitQueue: Bool = false) -> Bool {
        guard separatesFollowUps else { return false }
        return explicitQueue || !canSteer
    }
}

enum ComposerMetrics {
    /// Every control's slot, and the draft's height at one line.
    static let control: CGFloat = 28
    static let spacing: CGFloat = 7
    static let minLines = 1
    static let minInput = control
    /// Fixed height of the permanent bottom model + quota bar, keeping transitions from loading to live % jitter-free.
    static let statusBarHeight: CGFloat = 28
    /// The draft's tallest size (about eight lines); beyond it the editor scrolls.
    static let maxInput: CGFloat = 140
    static let textInset: CGFloat = 4.5
    /// Where the editor's text view draws its first line below its own top, and the gap before each line (NSTextView's
    /// line fragment padding); the placeholder and the sizing text use the same offsets.
    static let editorInset: CGFloat = 0
    static let linePadding: CGFloat = 5

    /// What the hidden sizing text shows: an empty draft still takes one line, and a trailing newline its own line.
    static func sizingText(_ text: String) -> String { text.isEmpty || text.hasSuffix("\n") ? text + " " : text }
}

/// Send, Stop and Add to this answer: a 28 pt circle drawn here, so it fills its slot exactly (the AppKit round bezels
/// size themselves and overflowed it). Prominent is the accent with a glyph in the colour that reads on it.
struct ComposerRoundButtonStyle: ButtonStyle {
    let prominent: Bool
    @Environment(\.isEnabled) private var isEnabled
    @Environment(\.chatBotTint) private var botTint
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .foregroundStyle(prominent ? AnyShapeStyle(AppColor.onMain) : AnyShapeStyle(.primary))
            .frame(width: ComposerMetrics.control, height: ComposerMetrics.control)
            .background(Circle().fill(prominent ? AnyShapeStyle(botTint?.send ?? AppColor.main) : AnyShapeStyle(.quaternary)))
            .contentShape(Circle())
            .opacity(isEnabled ? (configuration.isPressed ? 0.7 : 1) : 0.3)
    }
}

/// A fixed control slot, reported to `--ui-smoke` and the layout tests as `probe`.
private extension View {
    func composerSlot(_ probe: String) -> some View {
        frame(width: ComposerMetrics.control, height: ComposerMetrics.control).chromeProbe(probe)
    }
}

/// A file still being read: text only (no spinner, no animation); the remove button cancels the read.
private struct ReadingChip: View {
    let label: String; let cancel: () -> Void
    var body: some View {
        HStack(spacing: 7) {
            Image(systemName: "doc.richtext").foregroundStyle(.secondary)
            Text(label).font(.caption.weight(.medium)).foregroundStyle(.secondary)
            Button(action: cancel) { Image(systemName: "xmark.circle.fill").font(.system(size: 13)).foregroundStyle(.secondary) }.buttonStyle(.plain).help("Stop reading")
        }.padding(.horizontal, 10).padding(.vertical, 7)
            .background(AppColor.card, in: RoundedRectangle(cornerRadius: 9)).overlay(RoundedRectangle(cornerRadius: 9).stroke(AppColor.separator, lineWidth: 0.5))
    }
}


@Observable final class MentionMenu {
    enum Action: Equatable {
        case highlight(GroupRouting.Member), insert(GroupRouting.Member), dismiss, unhandled
    }
    private(set) var active: UUID?
    private(set) var dismissed: String?

    func reset() { active = nil; dismissed = nil }

    func handle(key: UInt16, choices: [GroupRouting.Member], selected: GroupRouting.Member, draft: String) -> Action {
        switch key {
        case 125, 126:
            guard let index = choices.firstIndex(of: selected) else { return .unhandled }
            let step = key == 125 ? 1 : choices.count - 1
            let next = choices[(index + step) % choices.count]
            active = next.id
            return .highlight(next)
        case 36, 76, 48: return .insert(selected)
        case 53: dismissed = draft; return .dismiss
        default: return .unhandled
        }
    }
}

enum ComposerEscapeOutcome: Equatable {
    case ignore
    case dismissSlashMenu
    case dismissMentionMenu
    case dismissTodoMenu
    case deferToSelectionOrPopup
    case cancelChain
}

@MainActor enum ComposerEscapePolicy {
    static func hasVisiblePopover(in window: NSWindow) -> Bool {
        window.childWindows?.contains(where: { child in
            child.isVisible && String(describing: type(of: child)).contains("Popover")
        }) == true
    }

    static func decide(
        isHostActive: Bool,
        isKeyWindow: Bool,
        matchesHostWindow: Bool,
        hasModalOrSheet: Bool,
        hasVisiblePopover: Bool,
        hasBlockingOverlay: Bool,
        hasMarkedText: Bool,
        isFieldEditor: Bool,
        hasSlashMenu: Bool,
        hasMentionMenu: Bool,
        hasTodoMenu: Bool,
        hasActiveSelection: Bool,
        canCancelChain: Bool
    ) -> ComposerEscapeOutcome {
        guard isHostActive, isKeyWindow, matchesHostWindow else { return .ignore }
        guard !hasMarkedText, !isFieldEditor else { return .ignore }

        // Priority 1: popups, sheets, alerts, overlays, autocomplete menus, or active selection.
        if hasModalOrSheet || hasVisiblePopover || hasBlockingOverlay {
            return .deferToSelectionOrPopup
        }
        if hasSlashMenu { return .dismissSlashMenu }
        if hasMentionMenu { return .dismissMentionMenu }
        if hasTodoMenu { return .dismissTodoMenu }
        if hasActiveSelection { return .deferToSelectionOrPopup }

        // Priority 2: cancel active turn + queued follow-up chain.
        if canCancelChain { return .cancelChain }
        return .ignore
    }
}

@MainActor final class EditorMonitorBox {
    private final class WeakBox {
        weak var box: EditorMonitorBox?
        init(_ box: EditorMonitorBox) { self.box = box }
    }
    private static var activeBoxes: [WeakBox] = []

    nonisolated(unsafe) private var monitor: Any?
    private var onKeyDown: ((NSEvent, NSWindow?) -> NSEvent?)?

    deinit {
        if let monitor {
            NSEvent.removeMonitor(monitor)
        }
    }

    func install(handler: @escaping (NSEvent, NSWindow?) -> NSEvent?) {
        onKeyDown = handler
        Self.activeBoxes.removeAll { $0.box == nil || $0.box === self }
        Self.activeBoxes.append(WeakBox(self))
        guard monitor == nil else { return }
        monitor = NSEvent.addLocalMonitorForEvents(matching: .keyDown) { [weak self] event in
            self?.onKeyDown?(event, event.window) ?? event
        }
    }

    func tearDown() {
        onKeyDown = nil
        Self.activeBoxes.removeAll { $0.box == nil || $0.box === self }
        if let monitor {
            NSEvent.removeMonitor(monitor)
            self.monitor = nil
        }
    }

    static func dispatchForTesting(_ event: NSEvent, in window: NSWindow? = nil) -> NSEvent? {
        activeBoxes.removeAll { $0.box == nil }
        var current: NSEvent? = event
        for entry in activeBoxes {
            guard let next = current else { break }
            current = entry.box?.onKeyDown?(next, window ?? next.window)
        }
        return current
    }
}

private struct ComposerHostActiveObserver: View {
    let activeBox: PooledHostActiveBox?
    let envHostActive: Bool
    let onChange: (Bool) -> Void

    var body: some View {
        let active = activeBox?.isActive ?? envHostActive
        Color.clear.onChange(of: active) { _, next in
            onChange(next)
        }
    }
}

/// Scoped `NSTextView` lookup for `ComposerEditorFocusBridge` that never crosses `NSHostingView`,
/// `PoolableHostingView`, or `WarmPoolContainerNSView` boundaries and ignores hidden views.
@MainActor enum ComposerFocusBridgeLookup {
    static func isHostingBoundary(_ view: NSView) -> Bool {
        view is PoolableHostingView || String(describing: type(of: view)).hasPrefix("NSHostingView<")
    }

    static func hostingBoundary(for view: NSView) -> NSView? {
        var current: NSView? = view
        while let node = current {
            if node is WarmPoolContainerNSView { return nil }
            if isHostingBoundary(node) { return node }
            current = node.superview
        }
        return nil
    }

    static func isView(_ candidate: NSView, insideSameHostingBoundaryAs anchor: NSView) -> Bool {
        if let anchorBoundary = hostingBoundary(for: anchor) {
            return candidate.isDescendant(of: anchorBoundary)
                && hostingBoundary(for: candidate) === anchorBoundary
        }
        var current: NSView? = candidate
        while let node = current {
            if node is WarmPoolContainerNSView || isHostingBoundary(node) { return false }
            if node === anchor || anchor.isDescendant(of: node) { return true }
            current = node.superview
        }
        return false
    }

    static func isValidCachedTextView(_ tv: NSTextView, for bridge: NSView) -> Bool {
        guard let bridgeWindow = bridge.window,
              tv.window === bridgeWindow,
              tv.isEditable,
              !tv.isFieldEditor,
              !tv.isHiddenOrHasHiddenAncestor else {
            return false
        }
        return isView(tv, insideSameHostingBoundaryAs: bridge)
    }

    static func findTextView(for bridge: NSView) -> NSTextView? {
        guard bridge.window != nil, !bridge.isHiddenOrHasHiddenAncestor else { return nil }
        var ancestor = bridge.superview
        for _ in 0..<6 {
            guard let current = ancestor else { break }
            if current is WarmPoolContainerNSView { break }
            if !current.isHidden, let tv = matchingEditableTextView(in: current, near: bridge) {
                return tv
            }
            if isHostingBoundary(current) { break }
            ancestor = current.superview
        }
        return nil
    }

    private static func matchingEditableTextView(in root: NSView, near bridge: NSView) -> NSTextView? {
        var candidates: [NSTextView] = []
        collectEditableTextViews(in: root, root: root, into: &candidates)
        guard !candidates.isEmpty else { return nil }
        if candidates.count == 1 { return candidates[0] }
        let bridgeRect = bridge.convert(bridge.bounds, to: root)
        if !bridgeRect.isEmpty {
            if let overlapping = candidates.first(where: { tv in
                let tvRect = (tv.enclosingScrollView ?? tv).convert((tv.enclosingScrollView ?? tv).bounds, to: root)
                return tvRect.intersects(bridgeRect)
            }) {
                return overlapping
            }
        }
        return candidates.last
    }

    private static func collectEditableTextViews(in node: NSView, root: NSView, into result: inout [NSTextView]) {
        guard !node.isHidden, node.alphaValue > 0.01 else { return }
        if node !== root, (node is WarmPoolContainerNSView || isHostingBoundary(node)) { return }
        if let tv = node as? NSTextView,
           tv.isEditable,
           !tv.isFieldEditor,
           tv.window != nil,
           !tv.isHiddenOrHasHiddenAncestor {
            result.append(tv)
            return
        }
        for subview in node.subviews {
            collectEditableTextViews(in: subview, root: root, into: &result)
        }
    }
}

/// Ends what a dictation or an input method still composes in the message editor once its message has been sent.
/// Emptying the draft alone can leave those words in the editor, where the next key would make them a draft again.
@MainActor enum ComposerComposition {
    static func discard(in window: NSWindow?) {
        guard let editor = (window ?? NSApp.keyWindow)?.firstResponder as? NSTextView,
              editor.isEditable, !editor.isFieldEditor, editor.hasMarkedText() else { return }
        editor.inputContext?.discardMarkedText()
        editor.unmarkText()
        editor.string = ""
        editor.didChangeText()
    }
}

/// Manages AppKit first-responder focus for `TextEditor` directly without SwiftUI `@FocusState`,
/// preventing SwiftUI AttributeGraph focus cycles across pooled `NSHostingView`s and `NavigationSplitView`.
private struct ComposerEditorFocusBridge: NSViewRepresentable {
    let focusRequestToken: Int
    let isHostActive: Bool
    let activeBox: PooledHostActiveBox?
    let onFocusChange: (Bool) -> Void
    var onWindowChange: (NSWindow?) -> Void = { _ in }
    let onDismantle: () -> Void

    final class BridgeView: NSView {
        var onWindowChange: ((NSWindow?) -> Void)?
        var onUnhide: (() -> Void)?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            onWindowChange?(window)
        }

        override func viewDidUnhide() {
            super.viewDidUnhide()
            onUnhide?()
        }
    }

    @MainActor final class Coordinator {
        var lastFocusToken = 0
        var lastHostActive = true
        var pendingFocusRequest = false
        var reportedFocused = false
        var onFocusChange: (Bool) -> Void = { _ in }
        var onWindowChange: (NSWindow?) -> Void = { _ in }
        var onDismantle: () -> Void = {}
        weak var activeBox: PooledHostActiveBox?
        weak var bridgeView: BridgeView?
        weak var resolvedTextView: NSTextView?
        private weak var observedWindow: NSWindow?
        private var responderObserver: NSKeyValueObservation?
        private var focusScheduled = false

        /// Reads live pool active state synchronously when inside a warm pool so responder
        /// notifications or focus retries never see a stale `false` across hide/reveal transitions.
        private var isEffectivelyActive: Bool {
            activeBox?.isActive ?? lastHostActive
        }

        deinit {
            responderObserver?.invalidate()
        }

        func handleWindowChange(_ window: NSWindow?) {
            onWindowChange(window)
            if observedWindow !== window {
                responderObserver?.invalidate()
                responderObserver = nil
                observedWindow = window
                if let window {
                    responderObserver = window.observe(\.firstResponder, options: [.initial, .new]) { [weak self] window, _ in
                        Task { @MainActor [weak self, weak window] in
                            guard let self, let window else { return }
                            self.syncFocusedState(in: window)
                        }
                    }
                } else {
                    resolvedTextView = nil
                    reportFocused(false)
                }
            }
            if window != nil, pendingFocusRequest, isEffectivelyActive {
                scheduleMakeFirstResponder()
            }
        }

        func handleUnhide() {
            guard isEffectivelyActive, let window = bridgeView?.window else { return }
            syncFocusedState(in: window)
            if pendingFocusRequest {
                scheduleMakeFirstResponder()
            }
        }

        func update(
            focusRequestToken: Int,
            isHostActive: Bool,
            activeBox: PooledHostActiveBox?,
            onFocusChange: @escaping (Bool) -> Void
        ) {
            self.activeBox = activeBox
            self.onFocusChange = onFocusChange
            let wasHostActive = lastHostActive
            let becameInactive = wasHostActive && !isHostActive
            let becameActive = !wasHostActive && isHostActive
            lastHostActive = isHostActive

            if focusRequestToken != lastFocusToken {
                lastFocusToken = focusRequestToken
                pendingFocusRequest = true
            }

            if becameInactive {
                pendingFocusRequest = false
                if let bridge = bridgeView,
                   let window = bridge.window,
                   let responder = window.firstResponder as? NSView,
                   responder !== window,
                   ComposerFocusBridgeLookup.isView(responder, insideSameHostingBoundaryAs: bridge),
                   (responder === resolvedTextView || ((responder as? NSTextView)?.isEditable == true && (responder as? NSTextView)?.isFieldEditor == false)) {
                    Task { @MainActor [weak self, weak window, weak responder] in
                        guard let self, !self.isEffectivelyActive,
                              let window, let responder,
                              window.firstResponder === responder else { return }
                        window.makeFirstResponder(nil)
                    }
                }
                reportFocused(false)
            } else if isHostActive {
                if becameActive, let window = bridgeView?.window {
                    syncFocusedState(in: window)
                }
                if pendingFocusRequest, bridgeView?.window != nil {
                    scheduleMakeFirstResponder()
                }
            }
        }

        func teardown() {
            responderObserver?.invalidate()
            responderObserver = nil
            observedWindow = nil
            resolvedTextView = nil
            bridgeView = nil
            pendingFocusRequest = false
        }

        private func scheduleMakeFirstResponder() {
            guard !focusScheduled else { return }
            focusScheduled = true
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.focusScheduled = false
                self.attemptFocus(retriesRemaining: 8)
            }
        }

        private func attemptFocus(retriesRemaining: Int) {
            guard pendingFocusRequest, isEffectivelyActive, let bridge = bridgeView, let window = bridge.window else { return }
            guard !bridge.isHiddenOrHasHiddenAncestor,
                  let tv = findTextView(),
                  !tv.isHiddenOrHasHiddenAncestor,
                  tv.acceptsFirstResponder else {
                if retriesRemaining > 0 {
                    DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(10)) { [weak self] in
                        self?.attemptFocus(retriesRemaining: retriesRemaining - 1)
                    }
                }
                return
            }
            if window.firstResponder !== tv {
                _ = window.makeFirstResponder(tv)
            }
            // Only clear `pendingFocusRequest` once AppKit actually granted first responder;
            // if a concurrent unfreeze/layout transition deferred responder acceptance, retry cleanly.
            if window.firstResponder === tv {
                pendingFocusRequest = false
                syncFocusedState(in: window)
            } else if retriesRemaining > 0 {
                DispatchQueue.main.asyncAfter(deadline: .now() + .milliseconds(10)) { [weak self] in
                    self?.attemptFocus(retriesRemaining: retriesRemaining - 1)
                }
            }
        }

        private func syncFocusedState(in window: NSWindow) {
            guard isEffectivelyActive, let tv = findTextView() else {
                reportFocused(false)
                return
            }
            reportFocused(window.firstResponder === tv)
        }

        private func reportFocused(_ next: Bool) {
            guard reportedFocused != next else { return }
            reportedFocused = next
            DispatchQueue.main.async { [weak self] in
                guard let self else { return }
                self.onFocusChange(self.reportedFocused)
            }
        }

        private func findTextView() -> NSTextView? {
            guard let bridge = bridgeView else { return nil }
            if let tv = resolvedTextView, ComposerFocusBridgeLookup.isValidCachedTextView(tv, for: bridge) {
                return tv
            }
            resolvedTextView = nil
            guard let found = ComposerFocusBridgeLookup.findTextView(for: bridge) else {
                return nil
            }
            resolvedTextView = found
            return found
        }
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeNSView(context: Context) -> BridgeView {
        let view = BridgeView(frame: .zero)
        let coordinator = context.coordinator
        coordinator.bridgeView = view
        coordinator.onWindowChange = onWindowChange
        coordinator.onDismantle = onDismantle
        view.onWindowChange = { [weak coordinator] window in
            coordinator?.handleWindowChange(window)
        }
        view.onUnhide = { [weak coordinator] in
            coordinator?.handleUnhide()
        }
        coordinator.update(focusRequestToken: focusRequestToken, isHostActive: isHostActive, activeBox: activeBox, onFocusChange: onFocusChange)
        return view
    }

    func updateNSView(_ nsView: BridgeView, context: Context) {
        context.coordinator.onWindowChange = onWindowChange
        context.coordinator.onDismantle = onDismantle
        context.coordinator.update(focusRequestToken: focusRequestToken, isHostActive: isHostActive, activeBox: activeBox, onFocusChange: onFocusChange)
    }

    static func dismantleNSView(_ nsView: BridgeView, coordinator: Coordinator) {
        nsView.onWindowChange = nil
        nsView.onUnhide = nil
        coordinator.onDismantle()
        coordinator.teardown()
    }
}
