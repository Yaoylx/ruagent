import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// Effort surface tests (iphone-effort-1127): payload construction of
/// the new-session form, wire shape of setEffort, AppModel write
/// discipline — deterministic inputs, bounded observations only.

@Suite("effort payloads (pure)")
struct EffortPayloadTests {

    private func config() -> Wire.RemoteProjectConfig {
        try! JSONDecoder().decode(Wire.RemoteProjectConfig.self, from: Data(#"""
        {"projectKey":"k","displayName":"d","models":[
          {"providerId":"local","modelId":"first","name":"First",
           "current":true,"defaultEffort":"high","efforts":[null,"high","max"]},
          {"providerId":"local","modelId":"second","name":"Second",
           "current":false,"defaultEffort":"medium","efforts":[null,"low","medium"]}
        ]}
        """#.utf8))
    }

    /// Nothing picked: no `model` key at all — the project config's
    /// default applies untouched.
    @Test func untouchedDefaultSendsNoModelKey() {
        #expect(CreateEffortPayload.resolve(
            config: config(), selectedModelKey: nil,
            effortPick: .projectDefault) == nil)
    }

    /// Effort-only change on the default model: the config's CURRENT
    /// (provider, model) is used — never a guess, never a stale entry.
    @Test func effortOnlyPickUsesConfigCurrent() {
        let selection = CreateEffortPayload.resolve(
            config: config(), selectedModelKey: nil,
            effortPick: .specific("max"))
        #expect(selection?.providerId == "local")
        #expect(selection?.modelId == "first")
        #expect(selection?.effort == "max")
    }

    /// 不指定 on the default model: effort is nil — provider decides.
    @Test func unspecifiedEffortIsNil() {
        let selection = CreateEffortPayload.resolve(
            config: config(), selectedModelKey: nil,
            effortPick: .unspecified)
        #expect(selection?.modelId == "first")
        #expect(selection?.effort == nil)
    }

    /// Manual model + 项目默认: the TARGET model's OWN defaultEffort is
    /// transmitted explicitly — never the previous model's tier, never
    /// an omission that would read as nil.
    @Test func manualModelCarriesTargetDefaultNotPreviousTier() {
        let selection = CreateEffortPayload.resolve(
            config: config(), selectedModelKey: "local/second",
            effortPick: .projectDefault)
        #expect(selection?.modelId == "second")
        #expect(selection?.effort == "medium",
                "the target's own defaultEffort — not first's 'high'")
    }

    /// Manual model + explicit tier passes verbatim.
    @Test func manualModelExplicitTier() {
        let selection = CreateEffortPayload.resolve(
            config: config(), selectedModelKey: "local/second",
            effortPick: .specific("low"))
        #expect(selection?.effort == "low")
    }

    /// A config without any current marker identifies no effective
    /// model — the payload is nil rather than a guess.
    @Test func missingCurrentNeverGuessed() {
        let bare = try! JSONDecoder().decode(Wire.RemoteProjectConfig.self, from: Data(#"""
        {"projectKey":"k","displayName":"d","models":[
          {"providerId":"local","modelId":"first","name":"First",
           "defaultEffort":"high","efforts":[null,"high"]}
        ]}
        """#.utf8))
        #expect(CreateEffortPayload.resolve(
            config: bare, selectedModelKey: nil,
            effortPick: .specific("high")) == nil)
    }

    /// setEffort wire shape: the effort key is emitted even when nil
    /// (the reset intention is explicit on the wire).
    @Test func setEffortParamsEmitsExplicitNull() throws {
        let reset = try JSONValue(encoding: Wire.ModelSetEffortParams(
            sessionId: "s", effort: nil))
        #expect(reset["effort"] == .null)
        #expect(reset["sessionId"] == .string("s"))
        let tier = try JSONValue(encoding: Wire.ModelSetEffortParams(
            sessionId: "s", effort: "high"))
        #expect(tier["effort"] == .string("high"))
    }
}

@Suite("effort write path")
@MainActor
struct EffortWriteTests {

    /// Happy path: set + reset both reach the server with the exact
    /// effort values; the reply never moves engine.model — only the
    /// durable model/changed may (proven by emitting the event and
    /// observing the engine adopt the new effort — the real Mac-side
    /// change path).
    @Test func setResetAndEngineTruth() async throws {
        let harness = makeHarness()
        harness.factory.route = { method, params in
            if method == "model/setEffort" {
                return .object(["identity": .object([
                    "providerId": .string("local"), "modelId": .string("first"),
                    "effort": params?["effort"] ?? .null,
                ])])
            }
            return fixtureRoutes()(method, params)
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("engine", harness.model.$engines) {
            $0[SID] != nil
        }

        let setIdentity = try await harness.model.modelSetEffort(
            sessionId: SID, effort: "high")
        #expect(setIdentity.effort == "high")
        // The REPLY does not mutate the label — the engine only adopts
        // the durable event.
        #expect(harness.model.engines[SID]?.model?.effort != "high")
        let resetIdentity = try await harness.model.modelSetEffort(
            sessionId: SID, effort: nil)
        #expect(resetIdentity.effort == nil)

        // A Mac-side change arrives as the durable model/changed: the
        // engine adopts it — this is the SAME path the phone's own
        // writes converge through, and what keeps the checkmark live
        // while the sheet is open.
        let nextSeq = harness.model.engines[SID]!.seq + 1
        harness.factory.connection(0).emit(.sessionEvent(
            sessionEvent("model/changed", seq: nextSeq,
                         payload: "\"identity\":{\"providerId\":\"local\",\"modelId\":\"first\",\"effort\":\"max\"}")))
        await expectPublished("engine adopts the durable effort",
                              harness.model.$engines) {
            $0[SID]?.model?.effort == "max"
        }
    }

    /// Busy/idle is enforced server-side; the client-side write entry
    /// still never writes without a verified grant — one write in
    /// flight shared with modelSwitch is a UI concern, but the model
    /// layer never double-sends on its own: proven by the exact count
    /// of setEffort requests after a drop mid-flight (no resend).
    @Test func dropMidSetEffortNeverResends() async throws {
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
        first.gate("model/setEffort")
        async let writeTask = harness.model.modelSetEffort(
            sessionId: SID, effort: "high") as Wire.ModelIdentity
        let sentEvent = await harness.log.nextBounded(after: 0) {
            $0.method == "model/setEffort" && $0.stage == "sent"
        }
        if sentEvent == nil {
            first.ungate()
            first.drop()
            Issue.record("model/setEffort was never sent — the write entry refused it")
            return
        }
        first.drop()
        await expectPublished("recovered", harness.model.$phase) {
            if case .connected = $0 { return true }
            return false
        }
        await expectPublished("replacement catalog",
                              harness.model.$grantedProjects) { !$0.isEmpty }
        _ = try? await writeTask
        let writes = harness.log.snapshot().filter {
            $0.method == "model/setEffort" && $0.stage == "sent"
        }
        #expect(writes.count == 1,
                "exactly one setEffort ever — never resent, got \(writes.count)")
    }

    /// An unknown-create op preserves the exact create payload — the
    /// effort pick of the original attempt survives the disconnect
    /// verbatim (the resend replays the RECORDED payload, never a
    /// re-derived one).
    @Test func unknownCreatePreservesEffortPayload() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        let first = harness.factory.connection(0)
        first.gate("session/create")
        let selection = Wire.DraftModelSelection(
            providerId: "local", modelId: "first", effort: "high")
        async let createTask = harness.model.createSession(
            projectKey: PK, prompt: "effort probe", model: selection) as AppModel.CreateConfirmation?
        let sentEvent = await harness.log.nextBounded(after: 0) {
            $0.method == "session/create" && $0.stage == "sent"
        }
        if sentEvent == nil {
            first.ungate()
            first.drop()
            Issue.record("session/create was never sent")
            return
        }
        first.drop()
        await expectPublished("recovered", harness.model.$phase) {
            if case .connected = $0 { return true }
            return false
        }
        _ = await createTask
        // The recorded op still carries the verbatim payload with the
        // effort — resend semantics depend on this exact preservation.
        await expectPublished("unknown create recorded",
                              harness.model.$unknownCreates) {
            !($0[PK] ?? []).isEmpty
        }
        let op = harness.model.unknownCreates[PK]?.first
        #expect(op?.payload?["model"]?["effort"] == .string("high"),
                "the recorded create preserves the effort verbatim")
        #expect(op?.payload?["model"]?["providerId"] == .string("local"))
    }
}


// MARK: linked selection acceptance (iphone-effort-1127 fix)

/// Drives the SAME production EffortSelection the sheet binds to, in
/// the REAL selection order the reviewer described — never the
/// shortcut of resetting state between steps. Every assertion reads
/// the payload `resolve()` would actually submit.
struct EffortSelectionAcceptanceTests {
    private func fixtureConfig() -> Wire.RemoteProjectConfig {
        decodeConfig("""
        {"projectKey":"k","displayName":"d","models":[
          {"providerId":"local","modelId":"first","name":"First",
           "contextWindow":1000,"maxOutputTokens":100,"current":true,
           "defaultEffort":"high","efforts":[null,"high","max"]},
          {"providerId":"local","modelId":"second","name":"Second",
           "contextWindow":1000,"maxOutputTokens":100,"current":false,
           "defaultEffort":"low","efforts":[null,"low","medium"]},
          {"providerId":"other","modelId":"second","name":"Second/Other",
           "contextWindow":1000,"maxOutputTokens":100,"current":false,
           "defaultEffort":"high","efforts":[null,"high","max"]}
        ],}
        """)
    }

    private func decodeConfig(_ json: String) -> Wire.RemoteProjectConfig {
        try! JSONDecoder().decode(
            Wire.RemoteProjectConfig.self, from: Data(json.utf8))
    }

    /// The exact reviewed sequence: default model → pick max → switch
    /// to B (low/medium only) → create. The max tier must NOT leak:
    /// switching to B resets to B's own configured default.
    @Test func realOrderDefaultMaxThenBCarriesBsOwnDefault() {
        let config = fixtureConfig()
        var sel = EffortSelection()
        // 1. pick max while on the project default (first)
        sel.pickEffort(.specific("max"))
        // 2. switch to local/second — the linked reset happens here
        sel.selectModel("local/second")
        let payload = sel.resolve(config: config)
        #expect(payload?.effort == "low",
                "must be second's OWN default low, never the leaked max: \(String(describing: payload))")
        #expect(payload?.modelId == "second")
    }

    /// Switch back to 项目默认 after manual work: nothing submits at
    /// all (nil = 未改动) — the default target never inherits tiers.
    @Test func switchBackToDefaultSendsNothing() {
        let config = fixtureConfig()
        var sel = EffortSelection()
        sel.pickEffort(.specific("max"))
        sel.selectModel("local/second")
        sel.selectModel(nil)
        #expect(sel.resolve(config: config) == nil)
    }

    /// Same-named models under different providers: the composite key
    /// means switching between them is a REAL change with its own
    /// default, not a same-key no-op.
    @Test func sameNamedModelsAcrossProvidersResetIndependently() {
        let config = fixtureConfig()
        var sel = EffortSelection()
        sel.selectModel("local/second")
        sel.pickEffort(.specific("medium"))
        sel.selectModel("other/second")
        let payload = sel.resolve(config: config)
        #expect(payload?.providerId == "other")
        #expect(payload?.effort == "high",
                "other/second resets to its own high, not local/second's medium")
    }

    /// A model with no adjustable efforts must not receive a parked
    /// tier — even the picker hides, validation catches the state.
    @Test func hiddenPickerNeverSubmitsParkedTier() {
        var config = fixtureConfig()
        // other/second's efforts degrade to nil-only after a refresh
        config = decodeConfig("""
        {"projectKey":"k","displayName":"d","models":[
          {"providerId":"local","modelId":"first","name":"First",
           "contextWindow":1000,"maxOutputTokens":100,"current":true,
           "defaultEffort":"high","efforts":[null,"high","max"]},
          {"providerId":"other","modelId":"second","name":"Second/Other",
           "contextWindow":1000,"maxOutputTokens":100,"current":false,
           "efforts":[null]}
        ],}
        """)
        var sel = EffortSelection()
        sel.selectModel("other/second")
        sel.pickEffort(.specific("high"))
        #expect(sel.validate(config: config) == .effortHiddenButParked,
                "the submit must refuse, not secretly send high")
    }

    /// Config refresh removed the manually picked model: validation
    /// flags it — the submit refuses instead of silently sending the
    /// project default.
    @Test func refreshRemovingManualModelBlocksSubmit() {
        var sel = EffortSelection()
        sel.selectModel("local/second")
        sel.pickEffort(.specific("medium"))
        let refreshed = decodeConfig("""
        {"projectKey":"k","displayName":"d","models":[
          {"providerId":"local","modelId":"first","name":"First",
           "contextWindow":1000,"maxOutputTokens":100,"current":true,
           "efforts":[null]}
        ],}
        """)
        #expect(sel.validate(config: refreshed) == .modelNoLongerOffered)
    }

    /// Config refresh dropped the picked tier from the supported set.
    @Test func refreshDroppingTierBlocksSubmit() {
        var sel = EffortSelection()
        sel.selectModel("local/second")
        sel.pickEffort(.specific("medium"))
        let refreshed = decodeConfig("""
        {"projectKey":"k","displayName":"d","models":[
          {"providerId":"local","modelId":"first","name":"First",
           "contextWindow":1000,"maxOutputTokens":100,"current":true,
           "efforts":[null]},
          {"providerId":"local","modelId":"second","name":"Second",
           "contextWindow":1000,"maxOutputTokens":100,"current":false,
           "efforts":[null,"low"]}
        ],}
        """)
        #expect(sel.validate(config: refreshed) == .effortNotSupported)
    }

    /// Valid unchanged states stay submittable after a refresh (the
    /// validation is not a tripwire for legitimate picks).
    @Test func validPicksSurviveValidation() {
        let config = fixtureConfig()
        var sel = EffortSelection()
        sel.selectModel("local/second")
        sel.pickEffort(.specific("low"))
        #expect(sel.validate(config: config) == nil)
        #expect(sel.resolve(config: config)?.effort == "low")
        // 仅改项目默认模型的强度 can create
        var onlyEffort = EffortSelection()
        onlyEffort.pickEffort(.specific("max"))
        #expect(onlyEffort.validate(config: config) == nil)
        let payload = onlyEffort.resolve(config: config)
        #expect(payload?.providerId == "local" && payload?.modelId == "first")
        #expect(payload?.effort == "max")
        // 不指定 → effort nil
        var unspecified = EffortSelection()
        unspecified.pickEffort(.unspecified)
        let up = unspecified.resolve(config: config)
        #expect(up?.modelId == "first" && up?.effort == nil)
    }

    /// Branch ①: the user picked a specific tier on the project
    /// default, then the config refresh lost the current marker —
    /// there is NO honest target for the tier. Must refuse, never
    /// silently create with an unstated project default.
    @Test func lostCurrentWithParkedTierRefuses() {
        var sel = EffortSelection()
        sel.pickEffort(.specific("max"))
        let noCurrent = decodeConfig("""
        {"projectKey":"k","displayName":"d","models":[
          {"providerId":"local","modelId":"first","name":"First",
           "contextWindow":1000,"maxOutputTokens":100,"current":false,
           "efforts":[null,"high","max"]}
        ]}
        """)
        #expect(sel.validate(config: noCurrent) == .currentModelUnknown)
        if case let .blocked(problem) = sel.submission(config: noCurrent) {
            #expect(problem == .currentModelUnknown)
        } else {
            Issue.record("must block, never silently submit")
        }
        // 不指定 with no current marker is equally unsubmittable.
        var unspecified = EffortSelection()
        unspecified.pickEffort(.unspecified)
        #expect(unspecified.validate(config: noCurrent) == .currentModelUnknown)
    }

    /// The same lost-current config does NOT break the truly
    /// untouched default: no model key, exactly as before.
    @Test func lostCurrentUntouchedStillSubmitsNothing() {
        let noCurrent = decodeConfig("""
        {"projectKey":"k","displayName":"d","models":[
          {"providerId":"local","modelId":"first","name":"First",
           "contextWindow":1000,"maxOutputTokens":100,"current":false,
           "efforts":[null]}
        ]}
        """)
        let sel = EffortSelection()
        #expect(sel.validate(config: noCurrent) == nil)
        if case .untouched = sel.submission(config: noCurrent) {} else {
            Issue.record("untouched must stay untouched")
        }
    }

    /// Branch ②: the config is entirely unavailable (cold start or
    /// refreshed away). A parked explicit tier must refuse — only a
    /// genuinely untouched selection may create without config.
    @Test func missingConfigBlocksPickedButNotUntouched() {
        var picked = EffortSelection()
        picked.pickEffort(.specific("max"))
        if case let .blocked(problem) = picked.submission(config: nil) {
            #expect(problem == .configUnavailable)
        } else {
            Issue.record("explicit tier with no config must block")
        }
        var manualModel = EffortSelection()
        manualModel.selectModel("local/first")
        if case .blocked = manualModel.submission(config: nil) {} else {
            Issue.record("manual model with no config must block")
        }
        // Cold start, user never touched anything: create proceeds
        // with no model key — the normal no-config default path.
        let untouched = EffortSelection()
        if case .untouched = untouched.submission(config: nil) {} else {
            Issue.record("untouched with no config must create plainly")
        }
    }

    /// resetToDefault clears a blocked state back to submittable —
    /// the recovery path the error surface offers.
    @Test func resetToDefaultClearsBlockedState() {
        var sel = EffortSelection()
        sel.selectModel("local/second")
        sel.pickEffort(.specific("medium"))
        if case .blocked = sel.submission(config: nil) {} else {
            Issue.record("precondition: blocked")
        }
        sel.resetToDefault()
        #expect(sel.modelKey == nil && sel.effortPick == .projectDefault)
        if case .untouched = sel.submission(config: nil) {} else {
            Issue.record("reset must restore the submittable untouched state")
        }
    }
}

