import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// Identity switch scope regressions: identity is (serverHost, deviceId).
/// Switching host or device must not carry the previous identity's
/// cached session rows or picker config into the new one; the new
/// identity's project config is read exactly once; same-identity
/// reconnect keeps it; back on identity A its draft is intact.
@Suite("identity switch scope regressions")
@MainActor
struct IdentityScopeTests {

    /// Parameterized over both identity changes — another host, and
    /// another device on the same host. B carries the SAME project key
    /// as A with its own empty session list and its own "B config":
    /// bleed-through needs identical keys to be provable.
    @Test(arguments: [
        (host: "b.ts.net", deviceId: "dev-test"),
        (host: "m.ts.net", deviceId: "other-device"),
    ])
    func newIdentityInheritsNoSessionsOrProjectPicker(host: String, deviceId: String) async throws {
        let (model, store, factory, log) = makeHarness()

        // Identity A: connect, install picker config, leave a draft.
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.setProjectVisible(PK, true)
        await model.openProject(PK)
        await model.loadProjectConfig(PK)
        await expectPublished("A picker config installed", model.$projectModels) {
            $0[PK] != nil
        }
        // The list write commits on its own async path, independent of
        // the picker publication — wait for the rows themselves so the
        // leak check below can never pass on an uncommitted empty read.
        await expectPublished("A session rows committed", model.$sessions) {
            $0[PK]?.contains(where: { $0.id == SID }) == true
        }
        try #require(model.sessions[PK]?.isEmpty == false,
                     "the fixture project's rows exist on identity A")
        model.saveCreateDraft(projectKey: PK, text: "draft-A")

        // Identity B answers the same key with an empty list and its
        // own config display name.
        try store.save("token.\(host).\(deviceId)", value: "tok-B")
        let fixture = fixtureRoutes()
        factory.route = { method, params in
            if method == "session/window" {
                return .object(["ids": .array([]), "rows": .array([])])
            }
            if method == "project/config",
               case var .object(config) = fixture(method, params) {
                config["displayName"] = .string("B config")
                return .object(config)
            }
            return fixture(method, params)
        }

        await model.reconnect(host: host, deviceId: deviceId)
        await expectPublished("B grant verified", model.$grantVerified) {
            $0.contains(PK)
        }
        #expect(model.sessions[PK] == nil,
                "identity A's session rows must not survive into B")
        #expect(model.projectModels[PK] == nil,
                "identity A's picker config must not survive into B")
        #expect(model.createDraft(for: PK)?.text != "draft-A")

        // Opening the project on B invests exactly ONE config read on
        // B's connection and installs B's config.
        let bConn = factory.connection(1)
        await model.setProjectVisible(PK, true)
        await model.openProject(PK)
        await model.loadProjectConfig(PK)
        await expectPublished("B picker config installed", model.$projectModels) {
            $0[PK]?.displayName == "B config"
        }
        // B's own list read must COMMIT before counting config reads
        // or judging re-entry: config publication and list write are
        // separate async paths, so wait for the key to be present and
        // explicitly empty — B's routed answer — not merely non-nil.
        await expectPublished("B empty session list committed", model.$sessions) {
            $0[PK]?.isEmpty == true
        }
        let bConfigReads = log.snapshot().filter {
            $0.method == "project/config" && $0.stage == "sent"
                && $0.connectionOrdinal == bConn.ordinal
        }
        #expect(bConfigReads.count == 1,
                "B's project config is read exactly once on B's connection: \(bConfigReads.count)")
        #expect(model.sessions[PK]?.contains(where: { $0.id == SID }) == false,
                "identity A's session never re-enters B's list")

        // Same-identity reconnect keeps B's picker config — the wipe is
        // scoped to the identity change, not every reconnect.
        await model.setProjectVisible(PK, false)
        await model.reconnect(host: host, deviceId: deviceId)
        #expect(model.projectModels[PK]?.displayName == "B config",
                "same-identity reconnect must not clear B's picker config")

        // Back on A the original draft survives: scoping is per
        // identity, never destructive across the key.
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        #expect(model.createDraft(for: PK)?.text == "draft-A",
                "identity A's create draft survives the round trip")
    }
}
