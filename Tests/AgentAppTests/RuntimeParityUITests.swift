import Foundation
import Testing
@testable import AgentApp

@Suite struct RuntimeParityUITests {
    private func template(
        name: String,
        harness: String,
        display: String? = nil,
        modelAgent: String? = nil,
        models: [HerdrClient.Template.Model]? = nil,
        supportsToolReview: Bool? = nil,
        error: String? = nil
    ) -> HerdrClient.Template {
        HerdrClient.Template(
            name: name,
            description: nil,
            error: error,
            runtime: .init(harness: harness, provider: nil, model: nil, displayName: display),
            supportsToolReview: supportsToolReview,
            modelAgent: modelAgent,
            models: models
        )
    }

    private func decodeSettings(_ json: String) throws -> HerdrClient.BotAgentSettings {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(HerdrClient.BotAgentSettings.self, from: Data(json.utf8))
    }

    private func decodeApproval(
        tool: String,
        arguments: String,
        provider: String = "Codex",
        reviewerJSON: String? = nil
    ) throws -> HerdrClient.Approval {
        var payload: [String: Any] = [
            "id": 7,
            "agent": "worker",
            "provider": provider,
            "tool": tool,
            "cwd": "/work",
            "arguments": arguments,
            "core": "c1",
            "address": "t1",
            "created_ms": 100
        ]
        if let reviewerJSON,
           let obj = try JSONSerialization.jsonObject(with: Data(reviewerJSON.utf8)) as? [String: Any] {
            payload["reviewer"] = obj
        }
        let data = try JSONSerialization.data(withJSONObject: payload)
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return try decoder.decode(HerdrClient.Approval.self, from: data)
    }

    // MARK: - HerdrHelperModelSection

    @Test func toolReviewDetailDerivesSupportedRuntimesWithoutHardcodingClaude() {
        let claude = template(name: "t-claude", harness: "Claude Code", display: "Claude", supportsToolReview: true)
        let codex = template(name: "t-codex", harness: "Codex", display: "Codex", supportsToolReview: true)
        let antigravity = template(name: "t-agy", harness: "Antigravity CLI", display: "Antigravity", supportsToolReview: true)
        let unsupported = template(name: "t-open", harness: "OpenCode", display: "OpenCode", supportsToolReview: false)

        let empty = HerdrHelperModelSection.toolReviewDetail(templates: [])
        #expect(!empty.contains("Claude"))
        #expect(empty.contains("New sessions and their helpers"))

        let codexOnly = HerdrHelperModelSection.toolReviewDetail(templates: [codex, unsupported])
        #expect(codexOnly.contains("(Codex)"))
        #expect(!codexOnly.contains("Claude"))
        #expect(!codexOnly.contains("OpenCode"))

        let two = HerdrHelperModelSection.toolReviewDetail(templates: [codex, antigravity, unsupported])
        #expect(two.contains("(Codex and Antigravity)"))
        #expect(!two.contains("Claude"))

        let allThree = HerdrHelperModelSection.toolReviewDetail(templates: [claude, codex, antigravity, codex])
        #expect(allThree.contains("(Claude, Codex, and Antigravity)"))
    }

    @Test func commandReviewerCopyAndOptionsComeFromServerCatalogOnly() throws {
        #expect(!HerdrHelperModelSection.commandReviewerDetail.contains("Claude"))

        let emptySettings = try decodeSettings(#"{"choice":null,"auto_mode":true,"command_reviewer":"off"}"#)
        #expect(HerdrHelperModelSection.commandReviewerOptions(saved: emptySettings, templates: []).isEmpty)

        let serverOffered = try decodeSettings("""
        {
            "choice": null,
            "auto_mode": true,
            "command_reviewer": "model-b",
            "command_reviewer_models": [
                {"id": "model-a", "label": "Alpha Reviewer"},
                {"id": "model-b", "label": "Beta Reviewer"}
            ]
        }
        """)
        #expect(HerdrHelperModelSection.commandReviewerOptions(saved: serverOffered, templates: []) == [
            .init(id: "model-a", label: "Alpha Reviewer"),
            .init(id: "model-b", label: "Beta Reviewer")
        ])

        let codex = template(
            name: "tpl-codex",
            harness: "Codex",
            display: "Codex",
            modelAgent: "Codex",
            models: [.init(id: "model-codex-1", label: "Fast Runner")]
        )
        let antigravity = template(
            name: "tpl-agy",
            harness: "Antigravity CLI",
            display: "Antigravity",
            modelAgent: "Antigravity CLI",
            models: [.init(id: "model-agy-1", label: "Antigravity Quick")]
        )
        let singleRuntime = HerdrHelperModelSection.commandReviewerOptions(
            saved: emptySettings,
            templates: [codex],
            selectedTemplate: codex
        )
        #expect(singleRuntime == [.init(id: "model-codex-1", label: "Fast Runner")])

        let multiRuntime = HerdrHelperModelSection.commandReviewerOptions(
            saved: emptySettings,
            templates: [codex, antigravity],
            selectedTemplate: antigravity
        )
        #expect(multiRuntime == [
            .init(id: "model-agy-1", label: "Antigravity Quick"),
            .init(id: "model-codex-1", label: "Codex · Fast Runner")
        ])

        // Empty, "off", and "bot:"-prefixed IDs are filtered out in both server-offered and template fallback modes.
        #expect(HerdrHelperModelSection.normalizedCommandReviewer("") == "off")
        #expect(HerdrHelperModelSection.normalizedCommandReviewer("off") == "off")
        #expect(HerdrHelperModelSection.normalizedCommandReviewer("model-a") == "model-a")

        let noisyServer = try decodeSettings("""
        {
            "choice": null,
            "auto_mode": true,
            "command_reviewer": "",
            "command_reviewer_models": [
                {"id": "", "label": "Blank"},
                {"id": "   ", "label": "Spaces"},
                {"id": "off", "label": "Off duplicate"},
                {"id": "bot:b1", "label": "Spoofed bot"},
                {"id": "model-ok", "label": "Valid Model"}
            ]
        }
        """)
        #expect(HerdrHelperModelSection.commandReviewerOptions(saved: noisyServer, templates: []) == [
            .init(id: "model-ok", label: "Valid Model")
        ])

        let noisyTemplate = template(
            name: "tpl-noisy",
            harness: "Codex",
            display: "Codex",
            modelAgent: "Codex",
            models: [
                .init(id: "", label: "Blank"),
                .init(id: "off", label: "Off"),
                .init(id: "bot:spoof", label: "Bot"),
                .init(id: "model-clean", label: "Clean")
            ]
        )
        #expect(HerdrHelperModelSection.commandReviewerOptions(saved: emptySettings, templates: [noisyTemplate]) == [
            .init(id: "model-clean", label: "Clean")
        ])
    }

    // MARK: - BotAgentSettings & Approval Reviewer Badges

    @Test func reviewerLabelsUseNeutralDefaultAndNeverPrependClaude() throws {
        let candidateDefault = try decodeSettings("""
        {
            "choice": null,
            "auto_mode": true,
            "command_reviewer": "off",
            "reviewer_bot_id": "b1",
            "reviewer_bots": [
                {"id": "b1", "name": "Sentinel", "model": "@provider-default"}
            ]
        }
        """)
        #expect(candidateDefault.reviewerBots?.first?.label == "Sentinel · Default")
        #expect(candidateDefault.reviewerLabel == "Sentinel · Default")

        let structuredModel = try decodeSettings(#"{"choice":null,"auto_mode":true,"command_reviewer":"model-fast-1"}"#)
        #expect(structuredModel.reviewerLabel == "model-fast-1")
        #expect(!structuredModel.reviewerLabel.contains("Claude"))

        let providerDefault = try decodeSettings(#"{"choice":null,"auto_mode":true,"command_reviewer":"@provider-default"}"#)
        #expect(providerDefault.reviewerLabel == "Default")

        let matchedCatalog = try decodeSettings("""
        {
            "choice": null,
            "auto_mode": true,
            "command_reviewer": "rev-1",
            "command_reviewer_models": [{"id": "rev-1", "label": "Workspace Fast"}]
        }
        """)
        #expect(matchedCatalog.reviewerLabel == "Workspace Fast")

        let off = try decodeSettings(#"{"choice":null,"auto_mode":true,"command_reviewer":"off"}"#)
        #expect(off.reviewerLabel == "Off")
    }

    @Test func approvalReviewerBadgesAreNeutralOrUsePayloadProvider() throws {
        let neutralBot = HerdrClient.Approval.Reviewer(model: "rev-1", assessment: "Looks safe.", botName: "Scout")
        #expect(neutralBot.resultTitle == "Reviewed by Scout")
        #expect(neutralBot.title == "Scout · Command review")
        #expect(!neutralBot.resultTitle.contains("Claude"))
        #expect(!neutralBot.title.contains("Claude"))

        let codexBot = HerdrClient.Approval.Reviewer(model: "rev-1", assessment: "Looks safe.", botName: "Scout", provider: "Codex")
        #expect(codexBot.resultTitle == "Reviewed by Scout (Codex)")
        #expect(codexBot.title == "Scout · Codex review")

        let problemBot = HerdrClient.Approval.Reviewer(model: "rev-1", assessment: nil, botName: "Scout", problem: "Timed out.", provider: "Antigravity")
        #expect(problemBot.resultTitle == "Scout · Antigravity review")

        let neutralModel = HerdrClient.Approval.Reviewer(model: "fast-1", assessment: "Read-only command.")
        #expect(neutralModel.title == "fast-1 review")
        #expect(neutralModel.resultTitle == "fast-1 review")

        let providerModel = HerdrClient.Approval.Reviewer(model: "fast-1", assessment: "Read-only command.", provider: "Antigravity")
        #expect(providerModel.title == "Antigravity fast-1 review")

        // Invisible/control-only provider strings sanitize to nil instead of rendering empty parens or leading spaces.
        let controlProviderBot = HerdrClient.Approval.Reviewer(
            model: "rev-1",
            assessment: "Looks safe.",
            botName: "Scout",
            provider: "\u{0000}\u{0007}\u{200B}\u{202E} "
        )
        #expect(controlProviderBot.resultTitle == "Reviewed by Scout")
        #expect(controlProviderBot.title == "Scout · Command review")

        let controlProviderModel = HerdrClient.Approval.Reviewer(
            model: "fast-1",
            assessment: "Read-only command.",
            provider: "\u{0007}\u{001B}"
        )
        #expect(controlProviderModel.title == "fast-1 review")

        let decoded = try decodeApproval(
            tool: "run_command",
            arguments: #"{"CommandLine":"git status"}"#,
            provider: "Antigravity",
            reviewerJSON: #"{"model":"rev-2","assessment":"Clean","bot_name":"Guard","provider":"Antigravity"}"#
        )
        #expect(decoded.reviewer?.provider == "Antigravity")
        #expect(decoded.reviewer?.resultTitle == "Reviewed by Guard (Antigravity)")
    }

    // MARK: - Shell / Command Approval Previews

    @Test func commandPreviewAndInboxArgumentsRecognizeClaudeCodexAndAntigravityTools() throws {
        let bash = try decodeApproval(tool: "Bash", arguments: #"{"command":"git status"}"#, provider: "Claude")
        #expect(bash.commandPreview == "git status")
        #expect(bash.inboxArguments == "git status")

        let agyRunCommand = try decodeApproval(tool: "run_command", arguments: #"{"CommandLine":"swift test"}"#, provider: "Antigravity")
        #expect(agyRunCommand.commandPreview == "swift test")
        #expect(agyRunCommand.inboxArguments == "swift test")

        let agySnake = try decodeApproval(tool: "run_command", arguments: #"{"command_line":"ls -la","cwd":"/tmp"}"#, provider: "Antigravity")
        #expect(agySnake.commandPreview == "ls -la")
        #expect(agySnake.inboxArguments.contains("\"cwd\""))

        let codexExec = try decodeApproval(tool: "exec_command", arguments: #"{"cmd":"cargo test"}"#, provider: "Codex")
        #expect(codexExec.commandPreview == "cargo test")
        #expect(codexExec.inboxArguments == "cargo test")

        let codexShellArray = try decodeApproval(tool: "shell", arguments: #"{"command":["bash","-lc","echo ok"]}"#, provider: "Codex")
        #expect(codexShellArray.commandPreview == "bash -lc echo ok")
        #expect(codexShellArray.inboxArguments == "bash -lc echo ok")

        let patch = try decodeApproval(tool: "apply_patch", arguments: #"{"command":"*** Begin Patch\n*** End Patch"}"#, provider: "Codex")
        #expect(patch.commandPreview == "*** Begin Patch\n*** End Patch")
        #expect(patch.inboxArguments == "*** Begin Patch\n*** End Patch")

        let read = try decodeApproval(tool: "Read", arguments: #"{"command":"should-not-preview"}"#, provider: "Claude")
        #expect(read.commandPreview == nil)
        #expect(read.inboxArguments == #"{"command":"should-not-preview"}"#)
    }

    // MARK: - Live /model Switch Allowlist

    @Test func antigravityIsIncludedInLiveModelSwitchAndTerminalPickerAllowlists() {
        for program in ["Claude Code", "Codex", "Antigravity", "Antigravity CLI"] {
            #expect(HerdrAgentControls.supportsLiveModelSwitch(program), "\(program)")
            #expect(HerdrAgentControls.supportsTerminalModelPicker(program), "\(program)")
        }
        #expect(HerdrAgentControls.supportsLiveModelSwitch("OpenCode"))
        #expect(!HerdrAgentControls.supportsTerminalModelPicker("OpenCode"))
        #expect(!HerdrAgentControls.supportsLiveModelSwitch("Unknown"))
        #expect(!HerdrAgentControls.supportsLiveModelSwitch(nil))
    }

    // MARK: - NativeStepRow Cross-Runtime Tool Prefix Formatting

    @Test func nativeStepRowFormatsToolPrefixesAcrossAllRuntimes() {
        let editStep = HerdrClient.ThreadActivity.Details.Step(text: "Edit Sources/App.swift", state: "completed")
        let runCommandStep = HerdrClient.ThreadActivity.Details.Step(text: "run_command swift test", state: "running")
        let execStep = HerdrClient.ThreadActivity.Details.Step(text: "exec_command git status", state: "completed")
        let patchStep = HerdrClient.ThreadActivity.Details.Step(text: "apply_patch Sources/App.swift", state: "completed")
        let toolTagged = HerdrClient.ThreadActivity.Details.Step(text: "cargo check", state: "running", tool: "run_command")

        for runtime in [HerdrClient.ChildRuntime.claude, .codex, .gemini, .opencode] {
            let edit = NativeStepRow.parts(editStep, runtime: runtime, command: nil, running: false)
            #expect(edit.label == ActivityCopy.label("edit_file") && edit.detail == "Sources/App.swift", "\(runtime)")

            let runCmd = NativeStepRow.parts(runCommandStep, runtime: runtime, command: nil, running: true)
            #expect(runCmd.label == "Running command" && runCmd.detail == "swift test", "\(runtime)")

            let exec = NativeStepRow.parts(execStep, runtime: runtime, command: nil, running: false)
            #expect(exec.label == "Command" && exec.detail == "git status", "\(runtime)")

            let patch = NativeStepRow.parts(patchStep, runtime: runtime, command: nil, running: false)
            #expect(patch.label == ActivityCopy.label("edit_file") && patch.detail == "Sources/App.swift", "\(runtime)")

            let tagged = NativeStepRow.parts(toolTagged, runtime: runtime, command: nil, running: true)
            #expect(tagged.label == "Running command" && tagged.detail == "cargo check", "\(runtime)")
        }

        let opencode = NativeStepRow.parts(
            .init(text: "Read · README.md", state: "completed"),
            runtime: .opencode,
            command: nil,
            running: false
        )
        #expect(opencode.label == "Read" && opencode.detail == "README.md")
    }

    // MARK: - Antigravity Prompts, Display Provider & ManagementIntent

    @Test func antigravityIncludedInPromptsTemplateMatchingProviderDisplayAndIntent() {
        let botNote = HerdrBotRequest.note(shapes: ["star"], colours: ["blue"])
        #expect(botNote.contains("Antigravity"))
        #expect(botNote.utf8.count < 2_400)

        #expect(HerdrModelRequest.how.contains("Antigravity"))

        let agyTemplate = template(name: "swarmhub-antigravity", harness: "Antigravity CLI", display: "Gemini (Antigravity)")
        #expect(HerdrBotRequest.template(for: "agy", in: [agyTemplate]) == agyTemplate)
        #expect(HerdrBotRequest.template(for: "Antigravity", in: [agyTemplate]) == agyTemplate)

        #expect(ChatGoal.SubtaskSummary.displayProvider("antigravity") == "Antigravity")
        #expect(ChatGoal.SubtaskSummary.displayProvider("Antigravity CLI") == "Antigravity")
        #expect(ChatGoal.SubtaskSummary.displayProvider("agy") == "Antigravity")

        for phrase in [
            "set all bots to Antigravity",
            "switch Legal to agy",
            "wszystkie boty na Antigravity",
            "przestaw na agy",
            "Antigravity"
        ] {
            #expect(ManagementIntent.changesModel(phrase), "\(phrase)")
        }
        for nonMatch in [
            "How does Antigravity work?",
            "Run the agy check"
        ] {
            #expect(!ManagementIntent.changesModel(nonMatch), "\(nonMatch)")
        }
    }
}
