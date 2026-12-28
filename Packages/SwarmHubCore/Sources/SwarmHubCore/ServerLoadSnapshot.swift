import Foundation

/// Live server load and process telemetry reported by `GET /api/server-load` and optionally embedded
/// in `GET /api/workspace` (`server_load`). Every field is optional so older `HerdrWorkspace` builds
/// degrade gracefully without breaking decoding.
public struct ServerLoadSnapshot: Decodable, Sendable, Equatable {
    public var oneMinuteLoadAverage: Double? = nil
    public var fiveMinuteLoadAverage: Double? = nil
    public var fifteenMinuteLoadAverage: Double? = nil
    public var cpuCores: Int? = nil
    public var memoryTotalBytes: UInt64? = nil
    public var memoryUsedBytes: UInt64? = nil
    public var coreRssBytes: UInt64? = nil
    public var activeBots: Int? = nil
    public var activeHelpers: Int? = nil
    public var hostname: String? = nil

    public init(oneMinuteLoadAverage: Double? = nil,
                fiveMinuteLoadAverage: Double? = nil,
                fifteenMinuteLoadAverage: Double? = nil,
                cpuCores: Int? = nil,
                memoryTotalBytes: UInt64? = nil,
                memoryUsedBytes: UInt64? = nil,
                coreRssBytes: UInt64? = nil,
                activeBots: Int? = nil,
                activeHelpers: Int? = nil,
                hostname: String? = nil) {
        self.oneMinuteLoadAverage = oneMinuteLoadAverage
        self.fiveMinuteLoadAverage = fiveMinuteLoadAverage
        self.fifteenMinuteLoadAverage = fifteenMinuteLoadAverage
        self.cpuCores = cpuCores
        self.memoryTotalBytes = memoryTotalBytes
        self.memoryUsedBytes = memoryUsedBytes
        self.coreRssBytes = coreRssBytes
        self.activeBots = activeBots
        self.activeHelpers = activeHelpers
        self.hostname = hostname
    }

    public var hasAnyTelemetry: Bool {
        oneMinuteLoadAverage != nil
            || fiveMinuteLoadAverage != nil
            || fifteenMinuteLoadAverage != nil
            || cpuCores != nil
            || memoryTotalBytes != nil
            || memoryUsedBytes != nil
            || coreRssBytes != nil
            || activeBots != nil
            || activeHelpers != nil
            || (hostname?.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty == false)
    }

    /// Approximate CPU utilization percentage from 1-minute load average divided by logical CPU cores.
    public var cpuLoadPercent: Int? {
        guard let load = oneMinuteLoadAverage, let cores = cpuCores, cores > 0 else { return nil }
        return max(0, Int((load / Double(cores) * 100.0).rounded()))
    }

    public var memoryUsedPercent: Int? {
        guard let used = memoryUsedBytes, let total = memoryTotalBytes, total > 0 else { return nil }
        return min(100, max(0, Int((Double(used) / Double(total) * 100.0).rounded())))
    }
}

/// Pure, unit-testable display projection for the compact "Server Load" section inside the quota popover.
public struct ServerLoadDisplay: Equatable, Sendable {
    public let hostLabel: String?
    public let cpuLine: String?
    public let memoryLine: String?
    public let activityLine: String?
    /// The app's own count of who works. It takes the place of `activityLine`, the server's count of busy sessions.
    public let workingLine: String?

    public var isVisible: Bool {
        cpuLine != nil || memoryLine != nil || activityLine != nil || workingLine != nil
    }

    public static func project(
        snapshot: ServerLoadSnapshot?,
        fallbackServerName: String?,
        fallbackActiveBots: Int? = nil,
        fallbackActiveHelpers: Int? = nil,
        working: WorkingAgentCounts? = nil,
        locale: String? = nil
    ) -> ServerLoadDisplay {
        let host: String? = {
            if let raw = snapshot?.hostname?.trimmingCharacters(in: .whitespacesAndNewlines), !raw.isEmpty {
                return raw
            }
            if let name = fallbackServerName?.trimmingCharacters(in: .whitespacesAndNewlines), !name.isEmpty {
                return name
            }
            return nil
        }()

        let cpuLine: String? = {
            guard let snap = snapshot else { return nil }
            let fmt = { (v: Double) in String(format: "%.2f", v) }
            var parts: [String] = []
            if let l1 = snap.oneMinuteLoadAverage {
                if let l5 = snap.fiveMinuteLoadAverage, let l15 = snap.fifteenMinuteLoadAverage {
                    parts.append("\(fmt(l1)) / \(fmt(l5)) / \(fmt(l15))")
                } else {
                    parts.append("1m \(fmt(l1))")
                }
            }
            if let pct = snap.cpuLoadPercent, let cores = snap.cpuCores {
                parts.append("\(pct)% (\(cores)c)")
            } else if let cores = snap.cpuCores {
                parts.append("\(cores) cores")
            }
            return parts.isEmpty ? nil : parts.joined(separator: " · ")
        }()

        let memoryLine: String? = {
            guard let snap = snapshot else { return nil }
            var parts: [String] = []
            if let used = snap.memoryUsedBytes, let total = snap.memoryTotalBytes, total > 0 {
                let pct = snap.memoryUsedPercent.map { " (\($0)%)" } ?? ""
                parts.append("\(formatBytes(used)) / \(formatBytes(total))\(pct)")
            } else if let total = snap.memoryTotalBytes, total > 0 {
                parts.append("\(formatBytes(total)) RAM")
            }
            if let rss = snap.coreRssBytes, rss > 0 {
                parts.append("Core \(formatBytes(rss))")
            }
            return parts.isEmpty ? nil : parts.joined(separator: " · ")
        }()

        let bots = snapshot?.activeBots ?? fallbackActiveBots
        let helpers = snapshot?.activeHelpers ?? fallbackActiveHelpers
        let activityLine: String? = {
            guard working == nil else { return nil }
            var parts: [String] = []
            if let bots {
                parts.append("\(bots) \(bots == 1 ? "bot" : "bots")")
            }
            if let helpers {
                parts.append("\(helpers) \(helpers == 1 ? "helper" : "helpers")")
            }
            return parts.isEmpty ? nil : parts.joined(separator: " · ")
        }()

        return ServerLoadDisplay(
            hostLabel: host,
            cpuLine: cpuLine,
            memoryLine: memoryLine,
            activityLine: activityLine,
            workingLine: working?.breakdown(locale: locale)
        )
    }

    public static func formatBytes(_ bytes: UInt64) -> String {
        let gib = 1024.0 * 1024.0 * 1024.0
        let mib = 1024.0 * 1024.0
        let value = Double(bytes)
        if value >= gib {
            return String(format: "%.1f GB", value / gib)
        }
        return String(format: "%.0f MB", max(1.0, (value / mib).rounded()))
    }
}
