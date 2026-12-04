import Foundation

extension AppStore {
    /// Gemini CLI is retired (`HerdrRetiredProgram`): each bot that ran it moves to Antigravity, on that program's own
    /// default model, keeping its name, chat, notes, goals and avatar. The move is a program change like one made in a
    /// bot's Details (`setHerdrTemplate` marks it), so the bot's next agent starts on Antigravity and reads the chat so
    /// far first (`AppStore+HerdrCarryOver.swift`); the old session cannot carry over. A choice for new bots that named
    /// Gemini CLI is forgotten. Runs at every launch and moves a bot once. Returns the bots that moved.
    @discardableResult func migrateRetiredGeminiTemplates() -> [Bot] {
        var moved: [Bot] = []
        for bot in bots where bot.backend == .herdr && HerdrRetiredProgram.isRetired(name: herdrTemplate(for: bot) ?? "") {
            setHerdrTemplate(HerdrRetiredProgram.replacement, for: bot)
            setHerdrModel("", for: bot)
            moved.append(bot)
        }
        if HerdrRetiredProgram.isRetired(name: defaults.string(forKey: HerdrBackend.templateKey) ?? "") {
            defaults.removeObject(forKey: HerdrBackend.templateKey)
        }
        return moved
    }
}
