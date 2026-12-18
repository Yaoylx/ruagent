import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// Panel cache lifetimes and cross-page history merging — every count
/// assertion is on exact request events from the shared log, observed
/// after causally-complete states (the reply of the very request in
/// question), never after sleeps.

@Suite("panel cache discipline")
@MainActor
struct PanelCacheTests {

    private func boot(_ harness: (model: AppModel, store: MemorySecretStore,
                                factory: ConnectionFactory, log: EventLog)) async {
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("attached", harness.model.$engines) { $0[SID] != nil }
    }

    /// The workers panel's pass semantics (fixed server ordering, targeted
    /// rows, reconcile and revocation) live in WorkerWindowTests — the
    /// whole-table `worker/list` cache and its staleness/catch-up machine
    /// no longer exist, so no test may count it here.
    @Test func workersPanelNeverReadsWorkerList() async throws {
        let harness = makeHarness()
        await boot(harness)
        harness.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
        await harness.model.loadWorkersPanel(sessionId: SID)
        #expect(harness.log.count(of: "worker/list") == 0,
                "the panel never reads the whole-table list")
        #expect(harness.log.count(of: "worker/window") == 1,
                "entry is exactly one fixed-ordering window")
        harness.model.endWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    }

    /// Plan bodies: unchanged manifest ⇒ re-expansion reads NOTHING;
    /// a changed stamp observed by a list refresh refetches exactly once.
    @Test func planBodyStampGating() async throws {
        let harness = makeHarness()
        await boot(harness)
        await harness.model.loadPlansPanel(sessionId: SID)
        await harness.model.loadPlanText(sessionId: SID, name: "fixture-plan.md")
        let reads = harness.log.count(of: "plans/read")
        #expect(reads == 1)

        // Re-expand with the SAME manifest stamp: zero body RPCs.
        await harness.model.loadPlanText(sessionId: SID, name: "fixture-plan.md")
        #expect(harness.log.count(of: "plans/read") == reads,
                "unchanged stamp never rereads")

        // The manifest changes (same name, new modifiedMs): the next
        // expansion reads exactly once, then settles.
        let conn = harness.factory.connection(0)
        let original = conn.route
        conn.route = { method, params in
            if method == "plans/list" {
                return .array([.object([
                    "name": .string("fixture-plan.md"),
                    "bytes": .number(42),
                    "modifiedMs": .number(999999),
                ])])
            }
            return original(method, params)
        }
        await harness.model.loadPlansPanel(sessionId: SID, force: true)
        await harness.model.loadPlanText(sessionId: SID, name: "fixture-plan.md")
        #expect(harness.log.count(of: "plans/read") == reads + 1,
                "changed stamp refetches exactly once")
        await harness.model.loadPlanText(sessionId: SID, name: "fixture-plan.md")
        #expect(harness.log.count(of: "plans/read") == reads + 1)
    }

    /// Manual refresh bypasses the stamp even when nothing changed.
    @Test func manualRefreshBypassesStamp() async throws {
        let harness = makeHarness()
        await boot(harness)
        await harness.model.loadPlansPanel(sessionId: SID)
        await harness.model.loadPlanText(sessionId: SID, name: "fixture-plan.md")
        let reads = harness.log.count(of: "plans/read")
        await harness.model.loadPlanText(sessionId: SID, name: "fixture-plan.md", force: true)
        #expect(harness.log.count(of: "plans/read") == reads + 1,
                "explicit user refresh always rereads")
    }

    /// Memory list cache + staleness mirror the workers discipline;
    /// search results never overwrite the plain list cache.
    @Test func memoryCacheAndSearchKeys() async throws {
        let harness = makeHarness()
        await boot(harness)
        await harness.model.loadMemoryPanel(sessionId: SID)
        #expect(harness.log.count(of: "memory/list") == 1)
        await harness.model.loadMemoryPanel(sessionId: SID)
        #expect(harness.log.count(of: "memory/list") == 1,
                "unstaled memory cache re-issues nothing")

        await harness.model.searchMemoryPanel(sessionId: SID, query: "rule")
        #expect(harness.log.count(of: "memory/search") == 1)
        // The search result lives under its own key; the list cache is
        // untouched — returning to the list costs nothing.
        #expect(harness.model.panelData[SID]?["memory"] != nil)
        #expect(harness.model.panelData[SID]?["memory:search:rule"] != nil)
        await harness.model.loadMemoryPanel(sessionId: SID)
        #expect(harness.log.count(of: "memory/list") == 1)
    }
}

@Suite("cross-page history")
@MainActor
struct CrossPageHistoryTests {

    /// Two synthesized pages: newest covers messages 100–102, the older
    /// page covers 97–99. The oldest-end cursor/hasMore advance ONLY
    /// from older pages; a following newest refresh must not clobber
    /// the paged-out state, and rows merge by identity with no
    /// duplication across the overlap-free boundary.
    @Test func olderPagesAdvanceOldestEndOnly() async throws {
        let harness = makeHarness()
        let conn0pages = harness.factory
        func pageRows(_ ids: [UInt64]) -> JSONValue {
            .array(ids.map { id in
                .object([
                    "kind": .string("assistantText"),
                    "messageId": .number(Double(id)),
                    "text": .string("message \(id)"),
                ])
            })
        }
        conn0pages.route = { method, params in
            if method == "session/history" {
                if let before = params?["beforeMessageId"]?.number {
                    // Older page: ids below `before`.
                    let end = UInt64(before) - 1
                    return .object([
                        "rows": pageRows([end - 2, end - 1, end]),
                        "firstMessageId": .number(Double(end - 2)),
                        "lastMessageId": .number(Double(end)),
                        "hasMoreBefore": .bool(false),
                        "legacyFormat": .bool(false),
                    ])
                }
                return .object([
                    "rows": pageRows([100, 101, 102]),
                    "firstMessageId": .number(100),
                    "lastMessageId": .number(102),
                    "hasMoreBefore": .bool(true),
                    "legacyFormat": .bool(false),
                ])
            }
            return fixtureRoutes()(method, params)
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("newest page", harness.model.$history) {
            ($0[SID] ?? []).count == 3
        }
        #expect(harness.model.historyHasMore[SID] == true)
        #expect(harness.model.historyCursors[SID] == 100)

        await harness.model.loadOlderHistory(sessionId: SID)
        await expectPublished("older merged", harness.model.$history) {
            ($0[SID] ?? []).count == 6
        }
        // Oldest end advanced: cursor 97, hasMore exhausted.
        #expect(harness.model.historyCursors[SID] == 97)
        #expect(harness.model.historyHasMore[SID] == false)

        // A newest refresh (turn/finished would trigger one) overlaps
        // the window top — merges in place and must NOT overwrite the
        // exhausted hasMore of the oldest end.
        harness.factory.connection(0).emit(.sessionEvent(
            sessionEvent("turn/finished", seq: SNAPSEQ + 1,
                         payload: "\"turnId\":\"t\",\"outcome\":\"completed\",\"messageIds\":{\"from\":100,\"to\":102}")))
        await expectPublished("refresh landed", harness.model.$history) {
            // content same but the refresh completes: rows stay 6.
            ($0[SID] ?? []).count == 6
        }
        #expect(harness.model.historyHasMore[SID] == false,
                "newest refresh must not resurrect hasMore of the oldest end")
        // No duplicated rows.
        let ids = (harness.model.history[SID] ?? []).map(\.stableId)
        #expect(Set(ids).count == ids.count)
    }
}
