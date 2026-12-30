import SwiftUI

struct ProjectNoteStats: Decodable, Sendable {
    struct DbstatTable: Decodable, Sendable, Identifiable {
        let table: String
        let bytes: Int64
        let mib: Double
        var id: String { table }
    }

    struct BotActivity: Decodable, Sendable, Identifiable {
        enum CodingKeys: String, CodingKey {
            case actorName
            case writes24h = "writes24H"
            case reads24h = "reads24H"
            case searches24h = "searches24H"
            case writesWindow, readsWindow, searchesWindow, lastSeenMs
        }

        let actorName: String
        let writes24h: Int
        let reads24h: Int
        let searches24h: Int
        let writesWindow: Int
        let readsWindow: Int
        let searchesWindow: Int
        let lastSeenMs: Int64
        var id: String { actorName }
        var totalWindow: Int { writesWindow + readsWindow + searchesWindow }
        var total24h: Int { writes24h + reads24h + searches24h }
    }

    struct NoteEventRow: Decodable, Sendable, Identifiable {
        let id: Int64
        let eventType: String
        let actorName: String
        let noteId: Int?
        let noteTitle: String?
        let queryText: String?
        let confidence: String?
        let hitCount: Int?
        let latencyMs: Int?
        let createdMs: Int64
    }

    struct TopReadNote: Decodable, Sendable, Identifiable {
        let noteId: Int
        let title: String
        let readCount: Int
        let lastReadMs: Int64
        var id: Int { noteId }
    }

    struct WeakQuery: Decodable, Sendable, Identifiable {
        let queryText: String
        let actorName: String
        let confidence: String?
        let hitCount: Int?
        let latencyMs: Int?
        let createdMs: Int64
        var id: String { "\(createdMs)-\(actorName)-\(queryText)" }
    }

    struct HubNode: Decodable, Sendable, Identifiable {
        let noteId: Int
        let title: String
        let inboundLinks: Int
        let outboundLinks: Int
        let totalDegree: Int
        var id: Int { noteId }
    }

    struct GraphNode: Decodable, Sendable, Identifiable {
        let id: Int
        let title: String
        let degree: Int
        let inbound: Int
        let outbound: Int
        let archived: Bool
        let folder: String
    }

    struct GraphEdge: Decodable, Sendable {
        let source: Int
        let target: Int
    }

    struct GraphData: Decodable, Sendable {
        let nodes: [GraphNode]
        let edges: [GraphEdge]
    }

    enum CodingKeys: String, CodingKey {
        case projectId, days, generatedMs
        case activeNotes, archivedNotes, totalNotes, totalRevisions, pendingProposals
        case totalChunks, embeddedChunks, embeddedNotes, embedModel
        case bgeM3CoveragePct, vectorCoveragePct
        case dbstatAvailable, dbstatTotalBytes, dbstatTotalMib, dbstatTables
        case writes24h = "writes24H"
        case reads24h = "reads24H"
        case searches24h = "searches24H"
        case writesWindow, readsWindow, searchesWindow
        case perBot, recentEvents, recentWrites, recentReads
        case topReadNotes, weakQueries, topHubs, graph
    }

    let projectId: Int
    let days: Int
    let generatedMs: Int64
    let activeNotes: Int
    let archivedNotes: Int
    let totalNotes: Int
    let totalRevisions: Int
    let pendingProposals: Int
    let totalChunks: Int
    let embeddedChunks: Int
    let embeddedNotes: Int
    let embedModel: String
    let bgeM3CoveragePct: Double
    let vectorCoveragePct: Double
    let dbstatAvailable: Bool
    let dbstatTotalBytes: Int64
    let dbstatTotalMib: Double
    let dbstatTables: [DbstatTable]
    let writes24h: Int
    let reads24h: Int
    let searches24h: Int
    let writesWindow: Int
    let readsWindow: Int
    let searchesWindow: Int
    let perBot: [BotActivity]
    let recentEvents: [NoteEventRow]
    let recentWrites: [NoteEventRow]
    let recentReads: [NoteEventRow]
    let topReadNotes: [TopReadNote]
    let weakQueries: [WeakQuery]
    let topHubs: [HubNode]
    let graph: GraphData
}

enum WikilinkGraphLayout {
    /// Computes deterministic normalized `[0.08, 0.92] x [0.12, 0.88]` coordinates for a wikilink graph.
    static func positions(
        nodes: [ProjectNoteStats.GraphNode],
        edges: [ProjectNoteStats.GraphEdge]
    ) -> [Int: CGPoint] {
        guard !nodes.isEmpty else { return [:] }
        if nodes.count == 1 {
            return [nodes[0].id: CGPoint(x: 0.5, y: 0.5)]
        }

        let ordered = nodes.sorted {
            if $0.degree != $1.degree { return $0.degree > $1.degree }
            return $0.id < $1.id
        }
        var indexById: [Int: Int] = [:]
        for (idx, node) in ordered.enumerated() {
            indexById[node.id] = idx
        }

        let n = ordered.count
        var px = [Double](repeating: 0, count: n)
        var py = [Double](repeating: 0, count: n)

        // Concentric radial seed: top hub near center, subsequent rings ordered by degree + folder.
        for i in 0..<n {
            if i == 0 {
                px[i] = 0
                py[i] = 0
            } else {
                let ring: Double
                let angle: Double
                if i <= 6 {
                    ring = 0.42
                    angle = (Double(i - 1) / Double(min(6, n - 1))) * 2.0 * .pi - .pi / 2.0
                } else {
                    let outerIdx = i - 7
                    let outerCount = max(1, n - 7)
                    ring = outerIdx % 2 == 0 ? 0.78 : 0.98
                    angle = (Double(outerIdx) / Double(outerCount)) * 2.0 * .pi + 0.35
                }
                px[i] = cos(angle) * ring
                py[i] = sin(angle) * ring
            }
        }

        let edgePairs: [(Int, Int)] = edges.compactMap { edge in
            guard let u = indexById[edge.source], let v = indexById[edge.target], u != v else { return nil }
            return (u, v)
        }

        // Deterministic force-directed relaxation.
        let k = sqrt(3.2 / Double(n))
        let iterations = 45
        for step in 0..<iterations {
            var dx = [Double](repeating: 0, count: n)
            var dy = [Double](repeating: 0, count: n)

            for i in 0..<n {
                for j in (i + 1)..<n {
                    let vx = px[i] - px[j]
                    let vy = py[i] - py[j]
                    let distSq = vx * vx + vy * vy + 0.0004
                    let dist = sqrt(distSq)
                    let repulse = (k * k) / dist
                    let fx = (vx / dist) * repulse
                    let fy = (vy / dist) * repulse
                    dx[i] += fx
                    dy[i] += fy
                    dx[j] -= fx
                    dy[j] -= fy
                }
            }

            for (u, v) in edgePairs {
                let vx = px[u] - px[v]
                let vy = py[u] - py[v]
                let dist = sqrt(vx * vx + vy * vy + 0.0004)
                let attract = (dist * dist) / max(k, 0.05) * 0.45
                let fx = (vx / dist) * attract
                let fy = (vy / dist) * attract
                dx[u] -= fx
                dy[u] -= fy
                dx[v] += fx
                dy[v] += fy
            }

            // Gentle gravity toward center (stronger for higher-degree hubs).
            let temp = 0.18 * (1.0 - Double(step) / Double(iterations + 5))
            for i in 0..<n {
                let pull = i == 0 ? 0.18 : 0.04
                dx[i] -= px[i] * pull
                dy[i] -= py[i] * pull
                let mag = sqrt(dx[i] * dx[i] + dy[i] * dy[i])
                if mag > 1e-6 {
                    let stepLen = min(mag, temp)
                    px[i] += (dx[i] / mag) * stepLen
                    py[i] += (dy[i] / mag) * stepLen
                }
            }
        }

        let minX = px.min() ?? -1
        let maxX = px.max() ?? 1
        let minY = py.min() ?? -1
        let maxY = py.max() ?? 1
        let spanX = max(maxX - minX, 0.001)
        let spanY = max(maxY - minY, 0.001)

        var out: [Int: CGPoint] = [:]
        out.reserveCapacity(n)
        for (i, node) in ordered.enumerated() {
            let nx = 0.08 + ((px[i] - minX) / spanX) * 0.84
            let ny = 0.12 + ((py[i] - minY) / spanY) * 0.76
            out[node.id] = CGPoint(x: nx, y: ny)
        }
        return out
    }
}

struct ProjectNoteStatsView: View {
    private enum TimeWindow: Int, CaseIterable, Identifiable {
        case day = 1
        case week = 7
        case month = 30
        var id: Int { rawValue }
        var label: String {
            switch self {
            case .day: "24h"
            case .week: "7d"
            case .month: "30d"
            }
        }
    }

    private enum FeedFilter: Hashable {
        case all, writes, reads
    }

    @EnvironmentObject private var store: AppStore
    let server: HerdrServer
    let project: Int
    let onOpenNote: (Int, String) -> Void

    @State private var window: TimeWindow = .week
    @State private var refreshNonce = 0
    @State private var stats: ProjectNoteStats?
    @State private var error: String?
    @State private var loading = false
    @State private var feedFilter: FeedFilter = .all
    @State private var showDbstatTables = false
    @State private var selectedNodeId: Int?

    private var statsPath: String {
        "/api/projects/\(project)/notes/stats?days=\(window.rawValue)"
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            controlsBar
            if let error {
                VStack(alignment: .leading, spacing: 8) {
                    Text(error).foregroundStyle(AppColor.failure).textSelection(.enabled)
                    Button("Retry") { refreshNonce += 1 }
                }
            } else if let stats {
                ScrollView {
                    VStack(alignment: .leading, spacing: 14) {
                        kpiStrip(stats)
                        if showDbstatTables && !stats.dbstatTables.isEmpty {
                            dbstatBreakdownCard(stats)
                        }
                        perBotCard(stats)
                        wikilinkGraphCard(stats)
                        insightsColumns(stats)
                        activityFeedCard(stats)
                    }
                    .padding(.vertical, 2)
                }
            } else {
                WorkspaceStatus(title: "Loading Second Brain stats…")
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .task(id: "\(project)/\(window.rawValue)/\(refreshNonce)") {
            loading = true
            error = nil
            do {
                let loaded: ProjectNoteStats = try await store.herdrClient(for: server).get(statsPath)
                try Task.checkCancellation()
                stats = loaded
                if let sel = selectedNodeId, !loaded.graph.nodes.contains(where: { $0.id == sel }) {
                    selectedNodeId = nil
                }
            } catch {
                if !Task.isCancelled { self.error = error.localizedDescription }
            }
            loading = false
        }
    }

    private var controlsBar: some View {
        HStack(spacing: 10) {
            Picker("Window", selection: $window) {
                ForEach(TimeWindow.allCases) { item in
                    Text(item.label).tag(item)
                }
            }
            .pickerStyle(.segmented)
            .frame(maxWidth: 190)

            Spacer()

            if let stats {
                Text("Updated \(formatShortTime(stats.generatedMs))")
                    .font(.caption)
                    .foregroundStyle(AppColor.secondaryText)
            }
            Button {
                refreshNonce += 1
            } label: {
                Label("Refresh", systemImage: "arrow.clockwise")
            }
            .disabled(loading)
        }
    }

    private func kpiStrip(_ stats: ProjectNoteStats) -> some View {
        let columns = [GridItem(.adaptive(minimum: 165), spacing: 10)]
        return LazyVGrid(columns: columns, spacing: 10) {
            kpiCard(
                title: "Notes",
                value: "\(stats.activeNotes)",
                subtitle: "\(stats.archivedNotes) archived · \(stats.pendingProposals) pending",
                tint: .blue
            )
            VStack(alignment: .leading, spacing: 5) {
                Text("Vector Coverage")
                    .font(.caption)
                    .foregroundStyle(AppColor.secondaryText)
                Text(String(format: "%.1f%%", stats.bgeM3CoveragePct))
                    .font(.title2.weight(.semibold))
                    .monospacedDigit()
                ProgressView(value: min(max(stats.bgeM3CoveragePct / 100.0, 0), 1))
                    .tint(stats.bgeM3CoveragePct >= 90 ? .green : (stats.bgeM3CoveragePct >= 50 ? .orange : .red))
                Text("\(stats.embeddedChunks) chunks · \(stats.embedModel)")
                    .font(.caption2)
                    .foregroundStyle(AppColor.secondaryText)
                    .lineLimit(1)
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background { InspectorSurface() }

            Button {
                showDbstatTables.toggle()
            } label: {
                VStack(alignment: .leading, spacing: 5) {
                    HStack {
                        Text("SQLite note_*")
                            .font(.caption)
                            .foregroundStyle(AppColor.secondaryText)
                        Spacer()
                        Image(systemName: showDbstatTables ? "chevron.up" : "chevron.down")
                            .font(.caption2)
                            .foregroundStyle(AppColor.secondaryText)
                    }
                    Text(String(format: "%.2f MiB", stats.dbstatTotalMib))
                        .font(.title2.weight(.semibold))
                        .monospacedDigit()
                    Text(stats.dbstatAvailable ? "SQLite dbstat (\(stats.dbstatTables.count) tables)" : "Estimated size")
                        .font(.caption2)
                        .foregroundStyle(AppColor.secondaryText)
                        .lineLimit(1)
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background { InspectorSurface() }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            kpiCard(
                title: "Activity (24h / \(stats.days)d)",
                value: "\(stats.writes24h)W · \(stats.reads24h)R · \(stats.searches24h)S",
                subtitle: "\(stats.days)d: \(stats.writesWindow)W · \(stats.readsWindow)R · \(stats.searchesWindow)S",
                tint: .purple
            )
        }
    }

    private func kpiCard(title: String, value: String, subtitle: String, tint: Color) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            HStack(spacing: 5) {
                Circle().fill(tint.opacity(0.8)).frame(width: 6, height: 6)
                Text(title).font(.caption).foregroundStyle(AppColor.secondaryText)
            }
            Text(value)
                .font(.title3.weight(.semibold))
                .monospacedDigit()
                .lineLimit(1)
                .minimumScaleFactor(0.75)
            Text(subtitle)
                .font(.caption2)
                .foregroundStyle(AppColor.secondaryText)
                .lineLimit(1)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background { InspectorSurface() }
    }

    private func dbstatBreakdownCard(_ stats: ProjectNoteStats) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text("Storage breakdown by table")
                .font(WorkspaceType.heading).accessibilityAddTraits(.isHeader)
            let maxBytes = max(stats.dbstatTables.map(\.bytes).max() ?? 1, 1)
            ForEach(stats.dbstatTables) { item in
                HStack(spacing: 8) {
                    Text(item.table)
                        .font(.caption.monospaced())
                        .frame(width: 150, alignment: .leading)
                        .lineLimit(1)
                    GeometryReader { geo in
                        let fraction = CGFloat(item.bytes) / CGFloat(maxBytes)
                        RoundedRectangle(cornerRadius: 3)
                            .fill(Color.accentColor.opacity(0.65))
                            .frame(width: max(4, geo.size.width * fraction), height: 8)
                            .frame(maxHeight: .infinity, alignment: .center)
                    }
                    .frame(height: 12)
                    Text(String(format: "%.3f MiB", item.mib))
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(AppColor.secondaryText)
                        .frame(width: 78, alignment: .trailing)
                }
            }
        }
        .padding(12)
        .background { InspectorSurface() }
    }

    private func perBotCard(_ stats: ProjectNoteStats) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Per-bot read / write breakdown (\(stats.days)d)")
                    .font(WorkspaceType.heading).accessibilityAddTraits(.isHeader)
                Spacer()
                HStack(spacing: 10) {
                    legendDot("Writes", color: .orange)
                    legendDot("Reads", color: .blue)
                    legendDot("Searches", color: .teal)
                }
                .font(.caption2)
                .foregroundStyle(AppColor.secondaryText)
            }

            if stats.perBot.isEmpty {
                Text("No recorded bot or operator activity in the last \(stats.days)d.")
                    .font(.caption)
                    .foregroundStyle(AppColor.secondaryText)
                    .padding(.vertical, 6)
            } else {
                let maxTotal = max(stats.perBot.map(\.totalWindow).max() ?? 1, 1)
                VStack(spacing: 7) {
                    ForEach(stats.perBot) { bot in
                        HStack(spacing: 10) {
                            Text(bot.actorName)
                                .font(.caption.weight(.medium))
                                .frame(width: 110, alignment: .leading)
                                .lineLimit(1)
                            GeometryReader { geo in
                                let width = geo.size.width
                                let scale = CGFloat(bot.totalWindow) / CGFloat(maxTotal)
                                let barWidth = max(4, width * scale)
                                let total = max(1, bot.totalWindow)
                                let wFrac = CGFloat(bot.writesWindow) / CGFloat(total)
                                let rFrac = CGFloat(bot.readsWindow) / CGFloat(total)
                                let sFrac = CGFloat(bot.searchesWindow) / CGFloat(total)
                                HStack(spacing: 1) {
                                    if bot.writesWindow > 0 {
                                        Rectangle().fill(Color.orange).frame(width: max(2, barWidth * wFrac))
                                    }
                                    if bot.readsWindow > 0 {
                                        Rectangle().fill(Color.blue).frame(width: max(2, barWidth * rFrac))
                                    }
                                    if bot.searchesWindow > 0 {
                                        Rectangle().fill(Color.teal).frame(width: max(2, barWidth * sFrac))
                                    }
                                }
                                .frame(height: 10)
                                .clipShape(Capsule())
                                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .leading)
                            }
                            .frame(height: 14)

                            Text("\(bot.writesWindow)W · \(bot.readsWindow)R · \(bot.searchesWindow)S")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(AppColor.secondaryText)
                                .frame(width: 116, alignment: .trailing)

                            Text(formatRelativeTime(bot.lastSeenMs, nowMs: stats.generatedMs))
                                .font(.caption2)
                                .foregroundStyle(AppColor.secondaryText)
                                .frame(width: 56, alignment: .trailing)
                        }
                    }
                }
            }
        }
        .padding(12)
        .background { InspectorSurface() }
    }

    private func legendDot(_ label: String, color: Color) -> some View {
        HStack(spacing: 4) {
            Circle().fill(color).frame(width: 7, height: 7)
            Text(label)
        }
    }

    private func wikilinkGraphCard(_ stats: ProjectNoteStats) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text("Wikilink Hub & Cluster Graph")
                    .font(WorkspaceType.heading).accessibilityAddTraits(.isHeader)
                Spacer()
                Text("\(stats.graph.nodes.count) nodes · \(stats.graph.edges.count) edges")
                    .font(.caption2)
                    .foregroundStyle(AppColor.secondaryText)
            }

            if stats.graph.nodes.isEmpty {
                Text("No wikilink connections yet. Add [[Note Title]] links between approved notes to explore hubs and clusters.")
                    .font(.caption)
                    .foregroundStyle(AppColor.secondaryText)
                    .padding(.vertical, 8)
            } else {
                WikilinkGraphInteractiveView(
                    nodes: stats.graph.nodes,
                    edges: stats.graph.edges,
                    selectedNodeId: $selectedNodeId,
                    onOpenNote: onOpenNote
                )
            }

            if !stats.topHubs.isEmpty {
                VStack(alignment: .leading, spacing: 5) {
                    Text("Top Hubs")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(AppColor.secondaryText)
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 6) {
                            ForEach(stats.topHubs.prefix(12)) { hub in
                                let isSelected = selectedNodeId == hub.noteId
                                Button {
                                    selectedNodeId = (selectedNodeId == hub.noteId) ? nil : hub.noteId
                                } label: {
                                    HStack(spacing: 4) {
                                        Text(hub.title)
                                            .lineLimit(1)
                                        Text("↓\(hub.inboundLinks) ↑\(hub.outboundLinks)")
                                            .font(.caption2.monospacedDigit())
                                            .foregroundStyle(AppColor.secondaryText)
                                    }
                                    .font(.caption)
                                    .padding(.horizontal, 8)
                                    .padding(.vertical, 4)
                                    .background(
                                        isSelected ? Color.accentColor.opacity(0.22) : Color.secondary.opacity(0.12),
                                        in: Capsule()
                                    )
                                }
                                .buttonStyle(.plain)
                            }
                        }
                    }
                }
            }
        }
        .padding(12)
        .background { InspectorSurface() }
    }

    private func insightsColumns(_ stats: ProjectNoteStats) -> some View {
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 320), spacing: 12, alignment: .top)], spacing: 12) {
            VStack(alignment: .leading, spacing: 8) {
                Text("Top Read Notes (\(stats.days)d)")
                    .font(WorkspaceType.heading).accessibilityAddTraits(.isHeader)
                if stats.topReadNotes.isEmpty {
                    Text("No note reads in this window.")
                        .font(.caption)
                        .foregroundStyle(AppColor.secondaryText)
                } else {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(stats.topReadNotes.prefix(10)) { item in
                            Button {
                                onOpenNote(item.noteId, item.title)
                            } label: {
                                HStack(spacing: 8) {
                                    Text(item.title)
                                        .font(.caption.weight(.medium))
                                        .lineLimit(1)
                                    Spacer()
                                    Text("\(item.readCount) reads")
                                        .font(.caption2.monospacedDigit())
                                        .padding(.horizontal, 6)
                                        .padding(.vertical, 2)
                                        .background(Color.blue.opacity(0.15), in: Capsule())
                                    Text(formatRelativeTime(item.lastReadMs, nowMs: stats.generatedMs))
                                        .font(.caption2)
                                        .foregroundStyle(AppColor.secondaryText)
                                        .frame(width: 48, alignment: .trailing)
                                }
                                .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            }
            .padding(12)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background { InspectorSurface() }

            VStack(alignment: .leading, spacing: 8) {
                Text("Weak / Missed Queries (\(stats.days)d)")
                    .font(WorkspaceType.heading).accessibilityAddTraits(.isHeader)
                if stats.weakQueries.isEmpty {
                    Text("No 0-hit or weak-confidence queries in this window.")
                        .font(.caption)
                        .foregroundStyle(AppColor.secondaryText)
                } else {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(stats.weakQueries.prefix(10)) { q in
                            VStack(alignment: .leading, spacing: 2) {
                                Text(q.queryText)
                                    .font(.caption.weight(.medium))
                                    .lineLimit(1)
                                HStack(spacing: 6) {
                                    badge(q.actorName, color: .secondary)
                                    if let hits = q.hitCount {
                                        badge("\(hits) hits", color: hits == 0 ? .red : .orange)
                                    }
                                    if let conf = q.confidence {
                                        badge(conf, color: confidenceColor(conf))
                                    }
                                    if let ms = q.latencyMs {
                                        Text("\(ms) ms")
                                            .font(.caption2.monospacedDigit())
                                            .foregroundStyle(AppColor.secondaryText)
                                    }
                                    Spacer()
                                    Text(formatRelativeTime(q.createdMs, nowMs: stats.generatedMs))
                                        .font(.caption2)
                                        .foregroundStyle(AppColor.secondaryText)
                                }
                            }
                        }
                    }
                }
            }
            .padding(12)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background { InspectorSurface() }
        }
    }

    private func activityFeedCard(_ stats: ProjectNoteStats) -> some View {
        let events: [ProjectNoteStats.NoteEventRow] = switch feedFilter {
        case .all: stats.recentEvents
        case .writes: stats.recentWrites
        case .reads: stats.recentReads
        }

        return VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("Activity Feed")
                    .font(WorkspaceType.heading).accessibilityAddTraits(.isHeader)
                Spacer()
                Picker("Feed", selection: $feedFilter) {
                    Text("All").tag(FeedFilter.all)
                    Text("Writes").tag(FeedFilter.writes)
                    Text("Reads & Searches").tag(FeedFilter.reads)
                }
                .pickerStyle(.segmented)
                .frame(maxWidth: 260)
            }

            if events.isEmpty {
                Text("No matching events in this time window.")
                    .font(.caption)
                    .foregroundStyle(AppColor.secondaryText)
                    .padding(.vertical, 6)
            } else {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(events) { ev in
                        HStack(alignment: .center, spacing: 8) {
                            badge(eventLabel(ev.eventType), color: eventColor(ev.eventType))
                                .frame(width: 78, alignment: .leading)
                            badge(ev.actorName, color: .secondary)

                            if let noteId = ev.noteId {
                                let title = ev.noteTitle ?? "Note #\(noteId)"
                                Button {
                                    onOpenNote(noteId, title)
                                } label: {
                                    Text(title)
                                        .font(.caption.weight(.medium))
                                        .lineLimit(1)
                                }
                                .buttonStyle(.link)
                            } else if let q = ev.queryText, !q.isEmpty {
                                Text("“\(q)”")
                                    .font(.caption)
                                    .lineLimit(1)
                            } else {
                                Text("Browse / batch")
                                    .font(.caption)
                                    .foregroundStyle(AppColor.secondaryText)
                            }

                            Spacer(minLength: 4)

                            if let hits = ev.hitCount {
                                Text("\(hits) hits")
                                    .font(.caption2.monospacedDigit())
                                    .foregroundStyle(AppColor.secondaryText)
                            }
                            if let conf = ev.confidence {
                                badge(conf, color: confidenceColor(conf))
                            }
                            if let ms = ev.latencyMs {
                                badge("\(ms) ms", color: .indigo)
                            }
                            Text(formatRelativeTime(ev.createdMs, nowMs: stats.generatedMs))
                                .font(.caption2)
                                .foregroundStyle(AppColor.secondaryText)
                                .frame(width: 50, alignment: .trailing)
                        }
                        .padding(.vertical, 2)
                        Divider().opacity(0.35)
                    }
                }
            }
        }
        .padding(12)
        .background { InspectorSurface() }
    }

    private func badge(_ text: String, color: Color) -> some View {
        Text(text)
            .font(.caption2.weight(.medium))
            .padding(.horizontal, 6)
            .padding(.vertical, 2)
            .background(color.opacity(0.16), in: Capsule())
            .foregroundStyle(.primary)
    }

    private func eventLabel(_ raw: String) -> String {
        switch raw {
        case "context_pack": "pack"
        default: raw
        }
    }

    private func eventColor(_ raw: String) -> Color {
        switch raw {
        case "write", "import": .orange
        case "archive": .brown
        case "read": .blue
        case "search": .teal
        case "context_pack": .purple
        default: .secondary
        }
    }

    private func confidenceColor(_ conf: String) -> Color {
        switch conf.lowercased() {
        case "strong": .green
        case "moderate": .orange
        case "weak": .red
        default: .secondary
        }
    }

    private func formatShortTime(_ ms: Int64) -> String {
        let date = Date(timeIntervalSince1970: TimeInterval(ms) / 1000.0)
        return date.formatted(date: .omitted, time: .shortened)
    }

    private func formatRelativeTime(_ ms: Int64, nowMs: Int64) -> String {
        let deltaSec = max(0, (nowMs - ms) / 1000)
        if deltaSec < 60 { return "\(deltaSec)s ago" }
        if deltaSec < 3600 { return "\(deltaSec / 60)m ago" }
        if deltaSec < 86_400 { return "\(deltaSec / 3600)h ago" }
        return "\(deltaSec / 86_400)d ago"
    }
}

private struct WikilinkGraphInteractiveView: View {
    let nodes: [ProjectNoteStats.GraphNode]
    let edges: [ProjectNoteStats.GraphEdge]
    @Binding var selectedNodeId: Int?
    let onOpenNote: (Int, String) -> Void

    @State private var zoom: CGFloat = 1.0
    @State private var pan: CGSize = .zero
    @State private var dragStartPan: CGSize?

    private var layout: [Int: CGPoint] {
        WikilinkGraphLayout.positions(nodes: nodes, edges: edges)
    }

    private var nodeById: [Int: ProjectNoteStats.GraphNode] {
        Dictionary(uniqueKeysWithValues: nodes.map { ($0.id, $0) })
    }

    private func neighbors(of nodeId: Int) -> Set<Int> {
        var result: Set<Int> = []
        for edge in edges {
            if edge.source == nodeId { result.insert(edge.target) }
            if edge.target == nodeId { result.insert(edge.source) }
        }
        return result
    }

    private func screenPoint(_ norm: CGPoint, in size: CGSize) -> CGPoint {
        let cx = size.width / 2
        let cy = size.height / 2
        let x = (norm.x * size.width - cx) * zoom + cx + pan.width
        let y = (norm.y * size.height - cy) * zoom + cy + pan.height
        return CGPoint(x: x, y: y)
    }

    private func nodeRadius(_ node: ProjectNoteStats.GraphNode) -> CGFloat {
        min(18, 5.5 + sqrt(CGFloat(max(1, node.degree))) * 2.4)
    }

    private func folderColor(_ folder: String) -> Color {
        if folder.isEmpty { return .blue }
        let palette: [Color] = [.blue, .teal, .indigo, .purple, .orange, .pink, .mint, .cyan]
        var hash = 5381
        for byte in folder.utf8 {
            hash = ((hash << 5) &+ hash) &+ Int(byte)
        }
        return palette[abs(hash) % palette.count]
    }

    var body: some View {
        let positions = layout
        let selectedNeighbors = selectedNodeId.map(neighbors(of:)) ?? []
        let topLabelIds = Set(nodes.prefix(6).map(\.id))

        VStack(alignment: .leading, spacing: 8) {
            ZStack(alignment: .topTrailing) {
                GeometryReader { geo in
                    Canvas { context, size in
                        // Draw edges first.
                        for edge in edges {
                            guard let p1Norm = positions[edge.source],
                                  let p2Norm = positions[edge.target] else { continue }
                            let p1 = screenPoint(p1Norm, in: size)
                            let p2 = screenPoint(p2Norm, in: size)
                            let highlighted = selectedNodeId == edge.source || selectedNodeId == edge.target
                            let strokeColor: Color = if selectedNodeId == nil {
                                Color.secondary.opacity(0.32)
                            } else if highlighted {
                                Color.accentColor.opacity(0.85)
                            } else {
                                Color.secondary.opacity(0.10)
                            }
                            var path = Path()
                            path.move(to: p1)
                            path.addLine(to: p2)
                            context.stroke(path, with: .color(strokeColor), lineWidth: highlighted ? 1.8 : 1.0)
                        }

                        // Draw nodes & labels.
                        for node in nodes {
                            guard let pNorm = positions[node.id] else { continue }
                            let pt = screenPoint(pNorm, in: size)
                            let r = nodeRadius(node)
                            let isSelected = selectedNodeId == node.id
                            let isNeighbor = selectedNeighbors.contains(node.id)
                            let dimmed = selectedNodeId != nil && !isSelected && !isNeighbor

                            let rect = CGRect(x: pt.x - r, y: pt.y - r, width: r * 2, height: r * 2)
                            let fill = folderColor(node.folder).opacity(dimmed ? 0.22 : (isSelected ? 1.0 : 0.85))
                            context.fill(Path(ellipseIn: rect), with: .color(fill))
                            if isSelected || isNeighbor {
                                context.stroke(
                                    Path(ellipseIn: rect.insetBy(dx: -1.5, dy: -1.5)),
                                    with: .color(isSelected ? Color.primary : Color.accentColor),
                                    lineWidth: isSelected ? 2.0 : 1.2
                                )
                            }

                            let showLabel = isSelected || isNeighbor || (selectedNodeId == nil && topLabelIds.contains(node.id))
                            if showLabel {
                                let label = node.title.count > 22 ? String(node.title.prefix(21)) + "…" : node.title
                                let text = Text(label)
                                    .font(.system(size: isSelected ? 11 : 10, weight: isSelected ? .semibold : .regular))
                                    .foregroundStyle(dimmed ? .secondary : .primary)
                                context.draw(text, at: CGPoint(x: pt.x, y: pt.y + r + 8), anchor: .center)
                            }
                        }
                    }
                    .contentShape(Rectangle())
                    .gesture(
                        DragGesture(minimumDistance: 4)
                            .onChanged { value in
                                let base = dragStartPan ?? pan
                                if dragStartPan == nil { dragStartPan = pan }
                                pan = CGSize(
                                    width: base.width + value.translation.width,
                                    height: base.height + value.translation.height
                                )
                            }
                            .onEnded { _ in
                                dragStartPan = nil
                            }
                    )
                    .onTapGesture { location in
                        var bestId: Int?
                        var bestDist: CGFloat = 22
                        for node in nodes {
                            guard let pNorm = positions[node.id] else { continue }
                            let pt = screenPoint(pNorm, in: geo.size)
                            let dist = hypot(location.x - pt.x, location.y - pt.y)
                            let threshold = max(14, nodeRadius(node) + 6)
                            if dist <= threshold && dist < bestDist {
                                bestDist = dist
                                bestId = node.id
                            }
                        }
                        selectedNodeId = bestId
                    }
                }
                .frame(height: 240)
                .background(Color(nsColor: .textBackgroundColor).opacity(0.65), in: RoundedRectangle(cornerRadius: 8))
                .overlay(RoundedRectangle(cornerRadius: 8).stroke(Color.secondary.opacity(0.2)))

                HStack(spacing: 4) {
                    Button { zoom = max(0.5, zoom - 0.25) } label: { Image(systemName: "minus.magnifyingglass") }.help("Zoom out").accessibilityLabel("Zoom out")
                    Button { zoom = min(2.5, zoom + 0.25) } label: { Image(systemName: "plus.magnifyingglass") }.help("Zoom in").accessibilityLabel("Zoom in")
                    Button("Reset") {
                        zoom = 1.0
                        pan = .zero
                        selectedNodeId = nil
                    }
                    .font(.caption2)
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .padding(8)
            }

            if let selId = selectedNodeId, let node = nodeById[selId] {
                let connected = neighbors(of: selId)
                    .compactMap { nodeById[$0] }
                    .sorted { $0.degree > $1.degree || ($0.degree == $1.degree && $0.id < $1.id) }
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(node.title).font(.caption.weight(.semibold))
                            Text(
                                [
                                    node.folder.isEmpty ? nil : node.folder,
                                    "Degree \(node.degree) (↓\(node.inbound) in · ↑\(node.outbound) out)"
                                ].compactMap { $0 }.joined(separator: " · ")
                            )
                            .font(.caption2)
                            .foregroundStyle(AppColor.secondaryText)
                        }
                        Spacer()
                        Button("Open note") {
                            onOpenNote(node.id, node.title)
                        }
                        .controlSize(.small)
                    }
                    if !connected.isEmpty {
                        ScrollView(.horizontal, showsIndicators: false) {
                            HStack(spacing: 5) {
                                Text("Connected:")
                                    .font(.caption2)
                                    .foregroundStyle(AppColor.secondaryText)
                                ForEach(connected.prefix(8)) { neighbor in
                                    Button(neighbor.title) {
                                        selectedNodeId = neighbor.id
                                    }
                                    .font(.caption2)
                                    .buttonStyle(.bordered)
                                    .controlSize(.mini)
                                }
                            }
                        }
                    }
                }
                .padding(8)
                .background { InspectorSurface() }
            } else {
                Text("Click any node to inspect links and open the note · Drag to pan.")
                    .font(.caption2)
                    .foregroundStyle(AppColor.secondaryText)
            }
        }
    }
}
