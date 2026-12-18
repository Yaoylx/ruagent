import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// Model-switch surface tests (iphone-brand-and-model-1127): wire
/// shapes, reply classification, epoch guards and the no-resend /
/// no-optimism contract — all against scripted connections with
/// deterministic inputs.

@Suite("model switch surface")
@MainActor
struct ModelSwitchTests {

    /// `model/list` entries carry current+efforts; `project/config`
    /// entries do not — ONE struct decodes both without loss.
    @Test func wireShapesDecodeBothForms() throws {
        let listJson = #"""
        [{"providerId":"local","modelId":"first","name":"First",
          "contextWindow":110000,"efforts":[null,"high"],
          "defaultEffort":null,"current":true},
         {"providerId":"local","modelId":"second","name":"Second",
          "contextWindow":110000,"efforts":[null],
          "defaultEffort":null,"current":false}]
        """#
        let list = try JSONDecoder().decode([Wire.ModelOption].self,
                                            from: Data(listJson.utf8))
        #expect(list.count == 2)
        #expect(list[0].current == true)
        #expect(list[0].efforts?.count == 2)
        #expect(list[1].current == false)

        let configJson = #"""
        {"projectKey":"k","displayName":"d",
         "models":[{"providerId":"local","modelId":"first","name":"First"}]}
        """#
        let config = try JSONDecoder().decode(Wire.RemoteProjectConfig.self,
                                              from: Data(configJson.utf8))
        #expect(config.models.first?.current == nil)
        #expect(config.models.first?.efforts == nil)

        // ModelSwitchParams serializes confirmed verbatim (the
        // confirmation flow depends on it not being massaged).
        let params = try JSONValue(encoding: Wire.ModelSwitchParams(
            sessionId: "s", providerId: "p", modelId: "m", confirmed: true))
        #expect(params["confirmed"] == .bool(true))
        #expect(params["sessionId"] == .string("s"))
    }

    /// Happy path: list reflects exactly one current; switch returns
    /// the new identity — and the AppModel never touches engine.model
    /// itself (the durable model/changed owns the label).
    @Test func listAndSwitchHappyPath() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        // The routing catalog (projectOf) is only proven when sessions
        // are listed — grantedProjects alone does not imply rowsVisible.
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        #expect(harness.model.rowsVisible(sessionId: SID))
        let options = try await harness.model.modelList(sessionId: SID)
        #expect(options.filter { $0.current == true }.count == 1)
        let identity = try await harness.model.modelSwitch(
            sessionId: SID, providerId: "local", modelId: "second",
            confirmed: false)
        #expect(identity.modelId == "second")
        // The engine's label is NOT updated by the reply: only the
        // durable event may move it.
        #expect(harness.model.engines[SID]?.model?.modelId != "second")
    }

    /// A mid-switch connection drop throws disconnected — the caller
    /// records 结果未知 — and NO second model/switch is ever issued by
    /// the model. Asserted on the shared event log after a full
    /// recovery cycle causally completed (replacement catalog landed):
    /// any resend machinery would have fired within it.
    @Test func dropMidSwitchNeverResends() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        // The routing catalog is only proven when sessions are listed —
        // without rowsVisible the write entry refuses BEFORE sending and
        // no `sent` event could ever arrive.
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        #expect(harness.model.rowsVisible(sessionId: SID))
        let first = harness.factory.connection(0)
        first.gate("model/switch")
        async let switchTask = harness.model.modelSwitch(
            sessionId: SID, providerId: "local", modelId: "second",
            confirmed: false) as Wire.ModelIdentity
        let sentEvent = await harness.log.nextBounded(after: 0) {
            $0.method == "model/switch" && $0.stage == "sent"
        }
        if sentEvent == nil {
            // The observation failed: release every input so the suite
            // never carries a parked gate into the next test.
            first.ungate()
            first.drop()
            Issue.record("model/switch was never sent — the write entry refused it")
            return
        }
        first.drop()
        await expectPublished("recovered", harness.model.$phase) {
            if case .connected = $0 { return true }
            return false
        }
        await expectPublished("replacement catalog",
                              harness.model.$grantedProjects) { !$0.isEmpty }
        // The parked switch task died with the connection.
        _ = try? await switchTask
        let switches = harness.log.snapshot().filter {
            $0.method == "model/switch" && $0.stage == "sent"
        }
        #expect(switches.count == 1,
                "exactly one model/switch ever — never resent, got \(switches.count)")
    }

    /// CONFIRMATION_REQUIRED reaches the caller verbatim WITH the
    /// exact impact counts (nonzero and nil shapes); the answer is
    /// never automatic — the confirmation flow issues exactly one
    /// confirmed write and the cancellation none.
    @Test func confirmationCarriesExactCounts() async throws {
        let harness = makeHarness()
        harness.factory.errorRoute = { method, params in
            guard method == "model/switch" else { return nil }
            // Unconfirmed attempts are challenged with real counts;
            // confirmed=true passes through to the success route.
            if params?["confirmed"] == .bool(true) { return nil }
            return rpcErrorWithCounts(
                message: "switch would hide records",
                dataCode: "CONFIRMATION_REQUIRED",
                hiddenThinking: 3, hiddenReasoning: nil)
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        await harness.model.view(session: harness.model.sessions[PK]!.first!,
                                 projectKey: PK)
        do {
            _ = try await harness.model.modelSwitch(
                sessionId: SID, providerId: "local", modelId: "second",
                confirmed: false)
            Issue.record("confirmation challenge must throw")
        } catch let KernelError.rpc(_, _, data) {
            #expect(data?.code.rawValue == "CONFIRMATION_REQUIRED")
            // Exact nonzero count survives; the absent one stays nil —
            // never a fabricated zero.
            #expect(data?.hiddenThinking == 3)
            #expect(data?.hiddenReasoning == nil)
        } catch {
            Issue.record("wrong error: \(error)")
        }
        // Cancellation = no write at all: exactly ONE switch request
        // has been sent so far (the challenged one), and since a
        // cancelled challenge issues nothing, a subsequent confirmed
        // write must be request #2 — not a replay.
        let before = harness.log.snapshot().filter {
            $0.method == "model/switch" && $0.stage == "sent"
        }.count
        #expect(before == 1, "only the challenged attempt so far")
        let identity = try await harness.model.modelSwitch(
            sessionId: SID, providerId: "local", modelId: "second",
            confirmed: true)
        #expect(identity.modelId == "second")
        let after = harness.log.snapshot().filter {
            $0.method == "model/switch" && $0.stage == "sent"
        }.count
        #expect(after == 2, "exactly one confirmed write — cancellation of the first issued nothing and nothing replayed")
    }

    /// The write entry is not "any connected socket": a session whose
    /// grant never verified on this connection cannot be switched even
    /// though the socket is alive.
    @Test func unverifiedGrantNeverWrites() async throws {
        let harness = makeHarness()
        // Gate project/list forever: the catalog never verifies.
        harness.factory.onMint = { conn in
            conn.gate("project/list")
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        // The connection is UP (initialize answered) — proof that the
        // refusal below is the grant gate, not disconnected.
        #expect(harness.factory.mintedCount == 1)
        do {
            _ = try await harness.model.modelSwitch(
                sessionId: SID, providerId: "local", modelId: "second",
                confirmed: false)
            Issue.record("unverified grant must refuse the write")
        } catch let KernelError.rpc(_, message, _) {
            #expect(message == "授权未核验")
        } catch {
            Issue.record("wrong error: \(error)")
        }
        let sent = harness.log.snapshot().filter {
            $0.method == "model/switch" && $0.stage == "sent"
        }
        #expect(sent.isEmpty, "no model/switch ever left the client")
        // The forever-gated project/list must not outlive the test:
        // drop the connection so nothing hangs in the background.
        harness.factory.connection(0).drop()
    }

    /// A reply of the dead connection never lands: epoch guard throws
    /// disconnected even though the request technically answered on
    /// the old socket after a replacement adopted.
    @Test func lateReplyAcrossReconnectIsVoid() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        #expect(harness.model.rowsVisible(sessionId: SID))
        let first = harness.factory.connection(0)
        first.gate("model/switch")
        async let switchTask = harness.model.modelSwitch(
            sessionId: SID, providerId: "local", modelId: "second",
            confirmed: false) as Wire.ModelIdentity
        let sentEvent = await harness.log.nextBounded(after: 0) {
            $0.method == "model/switch" && $0.stage == "sent"
        }
        if sentEvent == nil {
            first.ungate()
            first.drop()
            Issue.record("model/switch was never sent — the write entry refused it")
            return
        }
        first.drop()
        await expectPublished("recovered", harness.model.$phase) {
            if case .connected = $0 { return true }
            return false
        }
        // The old socket's late answer is released — the task must end
        // in disconnected, never in a phantom success.
        first.ungate("model/switch")
        do {
            _ = try await switchTask
            Issue.record("a cross-connection reply must not land")
        } catch KernelError.disconnected {
            // expected — the sheet shows 结果未知
        } catch {
            // timedOut is equally honest; only a success is a defect.
        }
    }
}
