import Foundation
import Testing
@testable import AgentApp

@Suite("ProjectNoteStats")
struct ProjectNoteStatsTests {
    @Test("Decodes snake_case /notes/stats payload cleanly")
    func decodesStatsPayload() throws {
        let json = """
        {
          "project_id": 1,
          "days": 7,
          "generated_ms": 1750000000000,
          "active_notes": 12,
          "archived_notes": 3,
          "total_notes": 15,
          "total_revisions": 20,
          "pending_proposals": 1,
          "total_chunks": 48,
          "embedded_chunks": 46,
          "embedded_notes": 11,
          "embed_model": "bge-m3",
          "bge_m3_coverage_pct": 91.7,
          "vector_coverage_pct": 91.7,
          "dbstat_available": true,
          "dbstat_total_bytes": 2097152,
          "dbstat_total_mib": 2.0,
          "dbstat_tables": [
            { "table": "note_chunk_vectors", "bytes": 1572864, "mib": 1.5 },
            { "table": "note_events", "bytes": 524288, "mib": 0.5 }
          ],
          "writes_24h": 4,
          "reads_24h": 9,
          "searches_24h": 14,
          "writes_window": 18,
          "reads_window": 42,
          "searches_window": 67,
          "per_bot": [
            {
              "actor_name": "Writer",
              "writes_24h": 2,
              "reads_24h": 5,
              "searches_24h": 8,
              "writes_window": 10,
              "reads_window": 25,
              "searches_window": 40,
              "last_seen_ms": 1750000000000
            }
          ],
          "recent_events": [
            {
              "id": 101,
              "event_type": "search",
              "actor_name": "Writer",
              "note_id": null,
              "note_title": null,
              "query_text": "deployment checklist",
              "confidence": "strong",
              "hit_count": 3,
              "latency_ms": 12,
              "created_ms": 1750000000000
            }
          ],
          "recent_writes": [],
          "recent_reads": [],
          "top_read_notes": [
            {
              "note_id": 7,
              "title": "Architecture Hub",
              "read_count": 15,
              "last_read_ms": 1750000000000
            }
          ],
          "weak_queries": [
            {
              "query_text": "missing topic",
              "actor_name": "Writer",
              "confidence": "weak",
              "hit_count": 0,
              "latency_ms": 19,
              "created_ms": 1749999000000
            }
          ],
          "top_hubs": [
            {
              "note_id": 7,
              "title": "Architecture Hub",
              "inbound_links": 4,
              "outbound_links": 2,
              "total_degree": 6
            }
          ],
          "graph": {
            "nodes": [
              { "id": 7, "title": "Architecture Hub", "degree": 6, "inbound": 4, "outbound": 2, "archived": false, "folder": "wiki/projects" },
              { "id": 8, "title": "Service Alpha", "degree": 1, "inbound": 1, "outbound": 0, "archived": false, "folder": "wiki/services" }
            ],
            "edges": [
              { "source": 7, "target": 8 }
            ]
          }
        }
        """
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        let stats = try decoder.decode(ProjectNoteStats.self, from: Data(json.utf8))
        #expect(stats.projectId == 1)
        #expect(stats.bgeM3CoveragePct == 91.7)
        #expect(stats.writes24h == 4)
        #expect(stats.reads24h == 9)
        #expect(stats.searches24h == 14)
        #expect(stats.perBot.first?.actorName == "Writer")
        #expect(stats.perBot.first?.totalWindow == 75)
        #expect(stats.topHubs.first?.totalDegree == 6)
        #expect(stats.graph.nodes.count == 2)
        #expect(stats.graph.edges.count == 1)
    }

    @Test("WikilinkGraphLayout produces deterministic bounded coordinates")
    func graphLayoutIsDeterministicAndBounded() {
        let nodes = [
            ProjectNoteStats.GraphNode(id: 1, title: "Hub", degree: 3, inbound: 2, outbound: 1, archived: false, folder: "wiki/hub"),
            ProjectNoteStats.GraphNode(id: 2, title: "Leaf A", degree: 1, inbound: 1, outbound: 0, archived: false, folder: "wiki/leaf"),
            ProjectNoteStats.GraphNode(id: 3, title: "Leaf B", degree: 1, inbound: 0, outbound: 1, archived: false, folder: "wiki/leaf"),
        ]
        let edges = [
            ProjectNoteStats.GraphEdge(source: 1, target: 2),
            ProjectNoteStats.GraphEdge(source: 3, target: 1),
        ]
        let first = WikilinkGraphLayout.positions(nodes: nodes, edges: edges)
        let second = WikilinkGraphLayout.positions(nodes: nodes, edges: edges)
        #expect(first == second)
        #expect(first.count == 3)
        for pt in first.values {
            #expect(pt.x >= 0.07 && pt.x <= 0.93)
            #expect(pt.y >= 0.11 && pt.y <= 0.89)
        }
    }
}
