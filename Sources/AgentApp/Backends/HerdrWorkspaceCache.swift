import Foundation

/// Per-server short-TTL cache and in-flight request coalescer for expensive Herdr read endpoints
/// (`GET /api/workspace` and `GET /api/profiles`).
///
/// Any non-GET request on a `HerdrClient` sharing this cache invalidates it immediately via
/// `invalidate()` so subsequent reads after mutations (`warm`, `deliver`, `end`, etc.) never
/// observe pre-mutation state. Foundation only so it builds cleanly on Linux too.
actor HerdrWorkspaceCache {
    static let defaultTTL: Duration = .seconds(3)

    let deliveryHistory = HerdrDeliveryHistory()
    let ttl: Duration
    private let now: @Sendable () -> ContinuousClock.Instant

    private var generation: UInt64 = 0
    private var cachedWorkspace: (value: HerdrClient.Workspace, at: ContinuousClock.Instant)?
    private var inFlightWorkspace: (generation: UInt64, task: Task<HerdrClient.Workspace, Error>)?
    private var cachedProfiles: (value: [HerdrClient.Profile], at: ContinuousClock.Instant)?
    private var inFlightProfiles: (generation: UInt64, task: Task<[HerdrClient.Profile], Error>)?

    init(ttl: Duration = defaultTTL, now: @escaping @Sendable () -> ContinuousClock.Instant = { .now }) {
        self.ttl = ttl
        self.now = now
    }

    func currentGeneration() -> UInt64 {
        generation
    }

    /// Seeds the workspace cache from an already-completed `/api/workspace?helper_parents=true` read
    /// as long as no mutation invalidated the cache while the read was in flight.
    func recordWorkspace(_ workspace: HerdrClient.Workspace, ifGeneration expectedGeneration: UInt64) {
        guard generation == expectedGeneration else { return }
        cachedWorkspace = (workspace, now())
    }

    /// Invalidates all cached snapshots and detaches in-flight tasks so pre-mutation reads
    /// cannot repopulate the cache after a write.
    func invalidate() {
        generation &+= 1
        cachedWorkspace = nil
        inFlightWorkspace = nil
        cachedProfiles = nil
        inFlightProfiles = nil
    }

    func freshWorkspace() -> HerdrClient.Workspace? {
        guard let cachedWorkspace, now() - cachedWorkspace.at < min(ttl, .seconds(3)) else { return nil }
        return cachedWorkspace.value
    }

    func workspace(useCache: Bool = false, fetch: @escaping @Sendable () async throws -> HerdrClient.Workspace) async throws -> HerdrClient.Workspace {
        if useCache {
            if let cached = cachedWorkspace, now() - cached.at < ttl {
                return cached.value
            }
            if let existing = inFlightWorkspace, existing.generation == generation {
                return try await existing.task.value
            }
        }
        let startGen = generation
        let task = Task { try await fetch() }
        if useCache {
            inFlightWorkspace = (startGen, task)
        }
        do {
            let value = try await task.value
            if inFlightWorkspace?.task == task { inFlightWorkspace = nil }
            if generation == startGen {
                cachedWorkspace = (value, now())
            }
            return value
        } catch {
            if inFlightWorkspace?.task == task { inFlightWorkspace = nil }
            throw error
        }
    }

    func profiles(useCache: Bool = false, fetch: @escaping @Sendable () async throws -> [HerdrClient.Profile]) async throws -> [HerdrClient.Profile] {
        if useCache {
            if let cached = cachedProfiles, now() - cached.at < ttl {
                return cached.value
            }
            if let existing = inFlightProfiles, existing.generation == generation {
                return try await existing.task.value
            }
        }
        let startGen = generation
        let task = Task { try await fetch() }
        if useCache {
            inFlightProfiles = (startGen, task)
        }
        do {
            let value = try await task.value
            if inFlightProfiles?.task == task { inFlightProfiles = nil }
            if generation == startGen {
                cachedProfiles = (value, now())
            }
            return value
        } catch {
            if inFlightProfiles?.task == task { inFlightProfiles = nil }
            throw error
        }
    }
}
