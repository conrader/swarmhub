import Foundation
import SwarmHubCore

extension AppStore {
    /// Refreshes `GET /api/fleet/board` for `server` and stores the read-only snapshot in `fleetBoardByServer`.
    /// Only invoked while the Message board view is open (never polled while hidden).
    @discardableResult
    func refreshFleetBoard(for server: HerdrServer) async -> Bool {
        guard fleetBoardInFlight[server.id] == nil else { return false }
        let requestID = UUID()
        fleetBoardInFlight[server.id] = requestID
        defer {
            if fleetBoardInFlight[server.id] == requestID {
                fleetBoardInFlight.removeValue(forKey: server.id)
            }
        }
        do {
            let client = try herdrClient(for: server)
            let response = try await client.fleetBoard()
            guard !Task.isCancelled, fleetBoardInFlight[server.id] == requestID else { return false }
            if let existing = fleetBoardByServer[server.id], existing.contentEquals(response) {
                // Keep snapshot up to date without unnecessary UI churn when entries are unchanged.
                if existing.generatedMs != response.generatedMs {
                    fleetBoardByServer[server.id] = response
                }
            } else {
                fleetBoardByServer[server.id] = response
            }
            fleetBoardUnsupported.remove(server.id)
            fleetBoardErrors.removeValue(forKey: server.id)
            return true
        } catch HerdrClient.Failure.http(404, _) {
            guard !Task.isCancelled, fleetBoardInFlight[server.id] == requestID else { return false }
            fleetBoardUnsupported.insert(server.id)
            fleetBoardByServer.removeValue(forKey: server.id)
            fleetBoardErrors.removeValue(forKey: server.id)
            return false
        } catch is CancellationError {
            return false
        } catch {
            guard !Task.isCancelled, fleetBoardInFlight[server.id] == requestID else { return false }
            fleetBoardErrors[server.id] = error.localizedDescription
            UIClickDiagnostics.shared.recordUIError(
                domain: "fleet_board",
                error: error.localizedDescription,
                action: "refresh_fleet_board",
                userVisible: false
            )
            return false
        }
    }

    /// Fetches `GET /api/fleet/board/{id}` (entry + change history) on `server`.
    func fetchFleetBoardEntry(id: Int64, on server: HerdrServer) async throws -> FleetBoardEntryDetail {
        let client = try herdrClient(for: server)
        return try await client.fleetBoardEntry(id: id)
    }
}
