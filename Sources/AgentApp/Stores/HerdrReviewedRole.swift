import Foundation

/// A specific launch the person can approve. The inventory names the installed program and the
/// workspace template identifies the wrapper capable of enforcing review, independently of catalog labels.
struct HerdrReviewedRuntime: Equatable, Sendable {
    let server: HerdrServer
    let core: String
    let defaultTemplate: String?
    let template: HerdrClient.Template
    let program: String
    let label: String
    var model: String? = nil

    func binding(for id: UUID) -> HerdrClient.BotAgentSettings.ReviewedRole? {
        guard let command = template.toolReviewCommandSha256, !command.isEmpty else { return nil }
        return .init(bot: id.uuidString.lowercased(), template: template.name, program: program, core: core, commandSha256: command)
    }

    func matches(_ requested: String?) -> Bool {
        guard let requested else { return false }
        let friendly = HerdrProgramName.friendly(display: nil, program: requested) ?? requested
        return template.name.caseInsensitiveCompare(requested) == .orderedSame
            || [program, label].contains { $0.caseInsensitiveCompare(friendly) == .orderedSame }
    }
}

extension AppStore {
    func reviewedRuntimes(on server: HerdrServer) async throws -> [HerdrReviewedRuntime] {
        let client = try herdrClient(for: server)
        let workspace = try await client.workspace()
        guard let core = workspace.core, !core.isEmpty else {
            throw BackendError.unavailable("The workspace could not identify its running Core.")
        }
        let capable = workspace.templates.filter { $0.error == nil && $0.supportsToolReview == true }
        guard !capable.isEmpty else { return [] }
        guard workspace.botWorkspaces == true, workspace.reviewedRolesV1 == true else {
            throw BackendError.unavailable("The workspace cannot confirm guarded role creation. Update the workspace server.")
        }
        let programs = try await client.serverAIs().programs
        return capable.compactMap { template in
            guard template.toolReviewCommandSha256?.isEmpty == false,
                  let program = programs.first(where: { $0.id == template.toolReviewProgram }),
                  program.installed, program.templateWritten == true else { return nil }
            return HerdrReviewedRuntime(server: server, core: core, defaultTemplate: workspace.launchTemplate(named: nil)?.name,
                                        template: template, program: program.id, label: program.name)
        }
    }

    func reviewedRuntime(for request: HerdrBotRequest, manager: Bot, in offers: [HerdrReviewedRuntime]) -> HerdrReviewedRuntime? {
        guard request.reviewReason != nil, request.documentReadOnly != true, request.sessionCapCents == nil,
              request.runtime.map(HerdrRetiredProgram.named) != true else { return nil }
        let available = offers.filter { $0.server == herdrServer(for: manager) }
        let wanted = request.runtime ?? herdrTemplate(for: manager) ?? available.first?.defaultTemplate
        guard var offer = available.first(where: { $0.matches(wanted) }) ?? available.first else { return nil }
        offer.model = offer.matches(wanted) ? request.model : nil
        return offer
    }
}
