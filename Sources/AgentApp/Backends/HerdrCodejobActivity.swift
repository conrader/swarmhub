import Foundation

extension HerdrClient {
    struct CodejobActivity: Decodable, Equatable, Sendable {
        struct Host: Decodable, Equatable, Sendable {
            let host: String
            let complete: Bool
            let jobs: [Job]
        }

        struct Job: Decodable, Hashable, Sendable {
            enum State: String, Decodable, Hashable { case working, queued, wrapper, unknown, ended }
            enum Provider: String, Decodable, Hashable { case codex, claude, gemini, opencode }
            let owner: UUID
            let job: String
            let state: State
            let provider: Provider?
            var label: String? = nil
            /// The model id the runner recorded for the job ("gpt-6.2-astra"); nil from an older server or runner.
            var model: String? = nil
            /// An ended job (reported for 15 minutes after it ends): its exit code and run time.
            var exitCode: Int? = nil
            var minutes: Double? = nil

            var isWorking: Bool { state == .working && provider != nil }
            var failed: Bool { state == .ended && exitCode.map { $0 != 0 } == true }
            var providerLabel: String? {
                switch provider {
                case .codex: "Codex"
                case .claude: "Claude"
                case .gemini: "Gemini"
                case .opencode: "OpenCode"
                case nil: nil
                }
            }
            /// The job's model by the label a server listed for its id, else by the id, as helpers read (`runLine`).
            var modelLabel: String? {
                guard let model, !model.isEmpty else { return nil }
                return HerdrModelNames.label(model) ?? model
            }
            var title: String {
                if let label, !label.isEmpty { return label }
                return description
            }
            var description: String {
                switch state {
                case .working: providerLabel.map { "\($0) working" } ?? "Worker status unknown"
                case .queued: "Queued · waiting for a lock"
                case .wrapper: "Wrapper running · worker unconfirmed"
                case .unknown: "Worker status unknown"
                case .ended: ended
                }
            }
            private var ended: String {
                var text = exitCode.map { "Exited \($0)" } ?? "Ended"
                if let minutes, minutes.isFinite, minutes >= 0 {
                    let rounded = (minutes * 10).rounded() / 10
                    text += " after " + (rounded == rounded.rounded() ? String(Int(rounded)) : String(format: "%.1f", rounded)) + " min"
                }
                return text
            }
        }

        // An incompatible optional feed must not prevent reading the native roster.
        let hosts: [Host]?
        init(from decoder: Decoder) throws {
            hosts = try? decoder.singleValueContainer().decode([Host].self)
        }
    }
}
