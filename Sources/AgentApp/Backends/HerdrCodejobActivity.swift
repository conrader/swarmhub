import Foundation

extension HerdrClient {
    struct CodejobActivity: Decodable, Equatable, Sendable {
        struct Host: Decodable, Equatable, Sendable {
            let host: String
            let complete: Bool
            let jobs: [Job]
        }

        struct Job: Decodable, Hashable, Sendable {
            enum State: String, Decodable, Hashable { case working, queued, wrapper, unknown }
            enum Provider: String, Decodable, Hashable { case codex, claude, gemini, opencode }
            let owner: UUID
            let job: String
            let state: State
            let provider: Provider?
            var label: String? = nil

            var isWorking: Bool { state == .working && provider != nil }
            var providerLabel: String? {
                switch provider {
                case .codex: "Codex"
                case .claude: "Claude"
                case .gemini: "Gemini"
                case .opencode: "OpenCode"
                case nil: nil
                }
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
                }
            }
        }

        // An incompatible optional feed must not prevent reading the native roster.
        let hosts: [Host]?
        init(from decoder: Decoder) throws {
            hosts = try? decoder.singleValueContainer().decode([Host].self)
        }
    }
}
