import Foundation

/// Sample chats in every state, for the test build "SwarmHub Preview" and for pictures. All names and texts are made up.
/// Nothing here reads or writes the person's own chats, settings or servers.
@MainActor enum PreviewTeam {
    /// Set in the Info.plist of the test build only.
    static let infoKey = "SwarmHubPreviewTeam"
    static var isPreviewBuild: Bool { Bundle.main.object(forInfoDictionaryKey: infoKey) as? Bool == true }

    private struct Sample {
        let name: String, job: String, shape: String, colour: String, ask: String, answer: String, minutes: Double
    }

    private static let samples: [Sample] = [
        .init(name: "Quill", job: "Finance", shape: "circle", colour: "blue", ask: "Sort the November expenses.",
              answer: "I sorted 41 of 44 expenses. Three need the bank export.", minutes: 12),
        .init(name: "Patch", job: "Engineering", shape: "hex", colour: "cyan", ask: "Great. Does the export have the same problem?",
              answer: "", minutes: 4),
        .init(name: "Mira", job: "Purchasing", shape: "star", colour: "violet", ask: "Compare the three offers for the new chairs.",
              answer: "I read all three offers.\n\n```choices\nWhich matters more to you?\n- The lowest price\n- The shortest delivery\n- The longest warranty\n```", minutes: 2),
        .init(name: "Scout", job: "Travel", shape: "squircle", colour: "green", ask: "Find a quiet hotel near the old town.",
              answer: "Found three quiet hotels near the old town, all under 140 a night.", minutes: 20),
        .init(name: "Atlas", job: "Events", shape: "teardrop", colour: "orange", ask: "When does the open day fit?",
              answer: "The open day fits on Saturday the 14th. The hall is free until six.", minutes: 126),
        .init(name: "Nova", job: "Design", shape: "cloud", colour: "magenta", ask: "Write the text for the poster.",
              answer: "Three versions of the poster text are ready. The second one is the shortest.", minutes: 2 * 1440 + 30),
        .init(name: "Fern", job: "Garden", shape: "clover", colour: "yellow", ask: "What can go out already?",
              answer: "Peas and spinach can go out from the first week of March.", minutes: 3 * 1440 + 30)
    ]

    private static let longNames = ["Quarterly report and tax documents", "Übersetzungen und Korrespondenz", "Ola", "Customer questions from the web form", "Lesson plans for the spring term"]
    private static let shapes = ["circle", "hex", "star", "squircle", "teardrop", "cloud", "clover", "pebble", "flower", "gem"]

    /// Fills an empty store. `count` above seven adds resting, working and finished bots, some with long names.
    static func fill(_ store: AppStore, count: Int = 7, now: Date = .now) {
        var bots: [Bot] = []
        for (index, sample) in samples.prefix(count).enumerated() {
            let at = now.addingTimeInterval(-sample.minutes * 60)
            let bot = make(sample.name, sample.job, sample.shape, sample.colour, asks: index == 0)
            let ask = ChatMessage(role: .user, content: sample.ask, createdAt: at.addingTimeInterval(-40))
            bot.messages = index == 1 ? earlier(at) + [ask] : [ask]
            if !sample.answer.isEmpty { bot.messages.append(ChatMessage(role: .assistant, content: sample.answer, createdAt: at)) }
            bots.append(bot)
        }
        for index in samples.count..<max(count, samples.count) {
            let name = index % 4 == 0 ? longNames[(index / 4) % longNames.count] + (index > 26 ? " \(index)" : "") : "Helper \(index - 6)"
            let bot = make(name, "Team", shapes[index % shapes.count], AvatarColour.allCases[index % AvatarColour.allCases.count].rawValue, asks: false)
            let at = now.addingTimeInterval(-Double(index) * 5400)
            bot.messages = [ChatMessage(role: .user, content: "Please check the list.", createdAt: at.addingTimeInterval(-60)),
                            ChatMessage(role: .assistant, content: "The list is checked. Two entries were out of date and are corrected now.", createdAt: at)]
            if index % 9 == 0 { bot.unreadCount = 1 }
            bots.append(bot)
        }
        store.bots = bots
        guard bots.count >= 4 else { return }
        bots[3].unreadCount = 1
        store.herdrPrompts[bots[0].id] = HerdrPrompt(program: nil, question: "May I read your bank export for November?", since: now.addingTimeInterval(-720))
        startWork(bots[1], in: store, now: now.addingTimeInterval(-240))
        for index in bots.indices where index > 6 && index % 11 == 0 { startWork(bots[index], in: store, now: now.addingTimeInterval(-90)) }
    }

    private static func make(_ name: String, _ job: String, _ shape: String, _ colour: String, asks: Bool) -> Bot {
        let bot = Bot(name: name, title: job, backend: asks ? .herdr : .mock)
        bot.avatarMark = AvatarMark(shape: shape, colour: colour)
        return bot
    }

    private static func earlier(_ at: Date) -> [ChatMessage] {
        [ChatMessage(role: .user, content: "Empty titles still get through the import. Can you fix that?", createdAt: at.addingTimeInterval(-900)),
         ChatMessage(role: .assistant, content: """
         Fixed. An empty title is now rejected with a clear message.

         - A title is trimmed before the check for empty.
         - Three new tests cover spaces, tabs and quoted empty fields.

         All 214 tests pass. The sample file has 1,204 rows, and 3 of them are now rejected.
         """, createdAt: at.addingTimeInterval(-700))]
    }

    static let jobs = ["Looking for places that write titles", "Reading the export", "Comparing both paths", "Running the tests"]

    private static func startWork(_ bot: Bot, in store: AppStore, now: Date) {
        let reply = ChatMessage(role: .assistant, content: "", createdAt: now, isStreaming: true)
        reply.authorID = bot.id
        var activity = ToolActivity()
        activity.apply(.init(phase: .started, name: "read_file", preview: jobs[0], callID: "0"), at: now)
        reply.activity = activity
        bot.messages.append(reply)
        store.beginTurn(in: bot, bot: bot, assistant: reply)
    }

    /// The store of the test build: its own throwaway folder and settings, no server, nothing saved.
    static func makeStore() -> AppStore {
        let store = SetupPreview.makeStore()
        store.isSetupPreview = false
        store.launchWorkEnabled = false
        store.defaults.set("Light", forKey: "appearance")
        fill(store, count: 12)
        if let patch = store.bots.dropFirst().first { store.open(patch, remember: false) }
        keepWorking(store)
        return store
    }

    /// Patch finishes a step every few seconds, and starts again after a pause, so that the hops can be seen.
    private static func keepWorking(_ store: AppStore) {
        Task { @MainActor [weak store] in
            var step = 0
            while let bot = store?.bots.dropFirst().first {
                try? await Task.sleep(for: .seconds(7))
                guard let store, let reply = store.turn(in: bot)?.assistant, var activity = reply.activity else { return }
                activity.apply(.init(phase: .completed, name: "read_file", callID: "\(step)"), at: .now)
                step += 1
                activity.apply(.init(phase: .started, name: "read_file", preview: jobs[step % jobs.count], callID: "\(step)"), at: .now)
                reply.activity = activity
                AvatarReactions.shared.stepFinished(bot.id)
                store.objectWillChange.send()
            }
        }
    }
}
