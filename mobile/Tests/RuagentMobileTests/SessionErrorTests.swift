import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// iphone session error identity (M2 D5): the error text and its kind
/// are ONE fact — written together and removed together. A session
/// error that exists when the pairing is torn down must not leave a
/// residual kind behind (the pre-fix split maps forgot it).
@Suite("session error identity")
@MainActor
struct SessionErrorTests {

    /// Drive a session into the ownedByOtherProcess terminal through
    /// the REAL view/attach path against the scripted connection.
    private func driveIntoOwnedTerminal(
        _ harness: (model: AppModel, store: MemorySecretStore,
                    factory: ConnectionFactory, log: EventLog)
    ) async {
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.refreshCatalog()
        await harness.model.setProjectVisible(PK, true)
        let summary = try! #require(harness.model.sessions[PK]?.first)
        harness.factory.connection(0).errorRoute = { method, _ in
            method == "session/attach"
                ? rpcError(message: "owned elsewhere", dataCode: "SESSION_OWNED") : nil
        }
        await harness.model.view(session: summary, projectKey: PK)
        let terminal = await awaitSignal("owned elsewhere terminal", harness.model.$sessionErrors) {
            $0[SID]?.kind == .ownedByOtherProcess
        }
        #expect(terminal, "owned-elsewhere terminal signal succeeded")
    }

    @Test func unpairLeavesNoResidualKind() async throws {
        let harness = makeHarness()
        await driveIntoOwnedTerminal(harness)
        await harness.model.unpair()
        // Text and kind are ONE entry: when unpair clears the server
        // state, nothing of the error survives — before D5 the split
        // sessionErrorKinds map kept the kind as a residue.
        #expect(harness.model.sessionErrors[SID] == nil,
                "unpair must clear the whole session error — no residual kind")
    }

}
