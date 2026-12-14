import Foundation

/// Gemini CLI is retired. Google ended it for free, AI Pro and AI Ultra accounts in June 2026 in favour of Antigravity
/// CLI, which runs the same Gemini models, so SwarmHub keeps Antigravity only: no picker, starter, sign-in row or
/// request offers Gemini CLI, a request that names it is refused with `refusal`, and a bot that ran it moves to
/// Antigravity (`AppStore.migrateRetiredGeminiTemplates`, and on the server `migrate-retire-gemini.sql`).
/// The app's Gemini CLI code (its tool names, threads and prompts) stays compiled for one release, so an agent that
/// still runs and the chats it left read as before; removing it is a later release.
enum HerdrRetiredProgram {
    /// Gemini CLI's starter template, and the one its bots move to.
    static let template = "swarmhub-gemini"
    static let replacement = "swarmhub-antigravity"
    /// The program's full name, as the server reports a template's harness.
    static let harness = "Gemini CLI"
    /// What a request for Gemini CLI is answered with.
    static let refusal = "Gemini CLI is retired: Google ended it for free, AI Pro and AI Ultra accounts. Choose Antigravity, which runs Gemini through Antigravity CLI."

    /// A template's name is Gemini CLI's (`swarmhub-gemini`, or a bare `gemini`).
    static func isRetired(name: String) -> Bool {
        let name = name.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        return name == template || name == "gemini"
    }

    /// The template starts Gemini CLI.
    static func isRetired(_ template: HerdrClient.Template) -> Bool {
        if template.runtime?.managedAccountId != nil && template.name.hasPrefix("swarmhub-gemini-") { return false }
        return template.runtime?.harness?.caseInsensitiveCompare(harness) == .orderedSame || isRetired(name: template.name)
    }

    /// A request names Gemini CLI itself ("Gemini CLI", "gemini-cli", "swarmhub-gemini"). A plain "Gemini" is the
    /// Gemini that Antigravity runs, and is not refused.
    static func named(_ runtime: String) -> Bool {
        let compact = runtime.lowercased().filter { $0.isLetter || $0.isNumber }
        return ["geminicli", "swarmhubgemini", "geminiclibeta"].contains(compact)
    }

    /// Why a bot that moved to Antigravity cannot start: the server has no Antigravity CLI. One line, for its chat.
    static let unavailable = "Gemini CLI is retired and Antigravity CLI is not set up on this server. Install it or sign in from Settings → Your AIs."

    /// The error for a bot whose template the server does not offer: the line above for a bot on Antigravity,
    /// else `fallback`.
    static func missing(_ template: String?, else fallback: Error) -> Error {
        template == replacement ? BackendError.unavailable(unavailable) : fallback
    }

    /// What a server offers, without Gemini CLI. An older server still lists it.
    static func offered(_ templates: [HerdrClient.Template]) -> [HerdrClient.Template] { templates.filter { !isRetired($0) } }
}
