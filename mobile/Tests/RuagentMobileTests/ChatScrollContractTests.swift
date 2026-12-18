import Foundation
import SwiftUI
import Testing
@testable import RuagentMobile

/// §8.3b 端到端正反回归 — 每个用例是一条实际用户路径,断言连接
/// 发送、模型游标与成员屏内位置。几何/原生返回值/刷新时机由帧 IO
/// 脚本控制,生产判定链(控制器、状态机、模型、连接)原样运行。

@Suite(.serialized) @MainActor struct ChatScrollContracts {

    // MARK: cold open: both binding orders pin and page

    @Test(arguments: [true, false])
    func coldOpenBothOrders(visibleFirst: Bool) async throws {
        let surface = try await ChatSurface()
        let io = surface.io, ctl = surface.controller
        let key = try #require(surface.rows.last?.key)
        io.height(860)
        io.row(key, 290, 550)
        surface.attach(visibleFirst: visibleFirst)
        io.tick(12)
        try #require(io.geometry.offset == 460 && !io.sampling,
                     "pinned once at the bottom and asleep")
        io.begin()
        ctl.inputChanged(translation: 25); io.move(435); io.tick()
        ctl.inputChanged(translation: 85); io.move(375); io.tick()
        let sent = await surface.log.awaitCount(of: "session/history", reaching: 2, timeout: 0.25)
        if sent { await surface.wait(301) }
        print("COLD visibleFirst=\(visibleFirst) pinned=460 sent=\(sent) cursor=\(surface.cursor)")
        #expect(sent)
    }

    @Test func coldOpenShortDocumentSleeps() async throws {
        let surface = try await ChatSurface()
        let io = surface.io
        let key = try #require(surface.rows.last?.key)
        io.height(160)
        io.row(key, 70, 76)
        surface.attach()
        io.tick(180)
        #expect(!io.sampling, "a fitting document never keeps a resident refresh")
        io.row(key, 70, 890)
        io.height(1000)
        io.tick(20)
        #expect(io.geometry.offset == 600)
        #expect(!io.sampling)
        #expect(surface.cursor == 401)
    }

    // MARK: movement in a shrinking range — one geometric comparison

    @Test(arguments: ["finger-layout", "finger-progress", "settled-voice-layout",
                      "settled-voice-next", "sync-layout", "sync-progress", "sync-rejected"])
    func movementInNewRange(_ mode: String) async throws {
        let surface = try await ChatSurface()
        let io = surface.io, ctl = surface.controller
        let key = try #require(surface.rows.last?.key)
        io.height(1000)
        io.row(key, 240, 740)
        surface.attach()
        io.tick(8)
        surface.reading(at: 445)
        try #require(!io.sampling && surface.count == 1)
        let progress = mode.hasSuffix("progress")
        let finalOffset = progress ? 360.0 : 380.0
        func shiftAndClamp() {
            // The same layout in every mode: row top −45, the document
            // shrinks so max drops to 380 — the resting 445+(-45)=400
            // projects exactly onto the clamp 380.
            io.row(key, 195, 565)
            io.height(780)
            io.move(finalOffset)
        }
        if mode.hasPrefix("sync") {
            io.native = { shiftAndClamp(); return mode != "sync-rejected" }
            #expect(ctl.voiceOverScrollAction(.top) == (mode != "sync-rejected"))
        } else {
            if mode.hasPrefix("finger") {
                io.begin()
                ctl.inputChanged(translation: progress ? 20 : 0)
            } else {
                #expect(ctl.voiceOverScrollAction(.top))
                io.tick(10)
            }
            shiftAndClamp()
        }
        io.tick(8)
        if mode == "settled-voice-next" {
            try #require(surface.count == 1)
            io.move(360)
            io.tick(8)
        }
        let wanted = progress || mode == "settled-voice-next"
        let sent = await surface.log.awaitCount(of: "session/history", reaching: 2, timeout: 0.2)
        if sent { await surface.wait(301) }
        print("RANGE \(mode) projected=380 now=\(io.geometry.offset) sent=\(sent) want=\(wanted) cursor=\(surface.cursor)")
        #expect(sent == wanted, "\(mode)")
    }

    // MARK: retained member — re-measure signals, handover, standby

    @Test(arguments: ["notified-layout", "ancestor-no-signal", "focus", "finger-stopped",
                      "follow", "covered", "clamp-idle", "unchanged-idle"])
    func retainedMember(_ mode: String) async throws {
        let surface = try await ChatSurface()
        let io = surface.io, ctl = surface.controller
        let tuple = try #require(surface.rows.compactMap { row -> (String, String)? in
            guard case let .toolGroup(group, _, members) = row, members.count == 3 else { return nil }
            return (group, members[1].key)
        }.first)
        let (group, member) = tuple
        let clamped = mode == "clamp-idle"
        io.height(clamped ? 1100 : 2400)
        func placeParent(_ parentTop: Double) {
            io.row(group, parentTop, 440)
            io.row(member, parentTop + 115, 115)
        }
        placeParent(515)
        surface.attach()
        io.tick(8)
        surface.reading(at: 650)
        ctl.policy.userDraggedTowardOlder()
        surface.position = group
        let focusKey = try #require(surface.rows.last?.key)
        surface.button()
        await surface.wait(301)
        surface.prependLanded()
        try #require(ctl.prependCapture?.key == member)
        if mode != "unchanged-idle" {
            placeParent(595)
            if mode != "ancestor-no-signal" { io.notifyAnchorMoved() }
        }
        if mode == "notified-layout" { io.height(2480) }
        io.tick(120)
        let running = io.sampling
        if clamped || mode == "unchanged-idle" {
            print("STANDBY \(mode) after120ticks sampling=\(running) offset=\(io.geometry.offset)")
            #expect(!running, "\(mode): static and clamped anchors sleep")
            if clamped {
                io.geometry.viewportHeight = 300
                io.geometry.maxOffset = 800
                ctl.layoutGeometryChanged()
                io.tick(12)
                #expect(io.geometry.offset == 730 && !io.sampling,
                        "effective-range growth re-prices the clamped write")
            }
            return
        }
        try #require(!running && io.geometry.offset == 730,
                     "\(mode): correction converged and the loop sleeps")
        switch mode {
        case "focus":
            io.row(focusKey, 120, 470)
            surface.focus(group)
            surface.focus(focusKey)
            io.move(500)
            try #require(io.geometry.offset < 590)
        case "finger-stopped":
            io.begin()
            ctl.inputChanged(translation: 80)
            io.move(650)
            io.tick()
            io.lift(false)
            io.tick(8)
        case "follow":
            ctl.policy.sentinelAppeared()
            try #require(ctl.policy.contentChanged(active: true) == .followBottom)
            ctl.cancelAnchorForFollow()
            io.move(io.geometry.maxOffset)
        case "covered":
            surface.visibility(false)
        default: break
        }
        let before = io.geometry.offset
        placeParent(665)
        // The reporter signal is delivered in every mode except the
        // negative control — released anchors make it inert, which is
        // exactly what the handover paths assert.
        if mode != "ancestor-no-signal" { io.notifyAnchorMoved() }
        io.tick(16)
        let target = mode == "notified-layout" ? 800.0 : before
        print("ANCHOR \(mode) before=\(before) after=\(io.geometry.offset) want=\(target) writes=\(io.writes)")
        #expect(io.geometry.offset == target, "\(mode)")
    }

    // MARK: same cursor single flight, ownership, three-page budget

    @Test(arguments: ["held", "lift", "covered"])
    func foldedBudget(_ mode: String) async throws {
        let surface = try await ChatSurface(folded: true)
        let io = surface.io, ctl = surface.controller
        let key = try #require(surface.rows[6].key)
        io.height(2600)
        io.row(key, 385, 240)
        surface.attach()
        io.tick(8)
        surface.reading(at: 445)
        surface.factory.connection(0).gate("session/history")
        io.begin()
        ctl.inputChanged(translation: 70)
        io.move(375)
        io.tick()
        try #require(await surface.log.nextBounded(after: 0, timeout: 2, matching: {
            $0.method == "session/history" && $0.stage == "parked"
        }) != nil)
        if mode == "lift" { io.lift(false) }
        if mode == "covered" { surface.visibility(false) }
        surface.ungate()
        await surface.wait(301)
        surface.prependLanded()
        if mode == "held" {
            await surface.wait(201)
            surface.prependLanded()
            await surface.wait(101)
            surface.prependLanded()
            ctl.inputChanged(translation: 80)
            io.move(365)
            io.tick()
        }
        let total = mode == "held" ? 4 : 2
        #expect(!(await surface.log.awaitCount(of: "session/history", reaching: total + 1, timeout: 0.15)))
        print("FOLDED \(mode) automatic=\(surface.count - 1) cursor=\(surface.cursor)")
        #expect(surface.count == total, "\(mode)")
        if mode == "held" {
            surface.button()
            await surface.wait(1)
            #expect(surface.model.historyHasMore[SID] == false)
        }
    }

    @Test(arguments: ["keep", "lift", "manual-retakes", "ticketless"])
    func sourceOwnership(_ mode: String) async throws {
        let surface = try await ChatSurface()
        let io = surface.io, ctl = surface.controller
        let key = try #require(surface.rows[6].key)
        io.height(2600)
        io.row(key, 385, 240)
        surface.attach()
        io.tick(8)
        surface.reading(at: 445)
        try await surface.gate()
        let before = surface.count
        if mode == "ticketless" {
            ctl.uninstallInputValidator()
            surface.model.registerOlderDemand(sessionId: SID, epoch: nil, automatic: true)
        } else {
            io.begin()
            ctl.inputChanged(translation: 75)
            io.move(370)
            io.tick()
            #expect(surface.count == before)
            #expect(surface.model.olderReadOutstanding(sessionId: SID, cursor: 401))
            if mode == "manual-retakes" { surface.button() }
            if mode != "keep" { io.lift(false) }
        }
        surface.ungate()
        let sent = await surface.log.awaitCount(of: "session/history", reaching: before + 1, timeout: 0.22)
        if sent { await surface.wait(301) }
        let expected = ["keep", "manual-retakes"].contains(mode)
        print("SOURCE \(mode) sent=\(sent) expected=\(expected) cursor=\(surface.cursor)")
        #expect(sent == expected, "\(mode)")
    }

    // MARK: VoiceOver gate — acceptance, rejection, reversal, retry

    @Test(arguments: ["sync-inside", "sync-reject", "stopped", "arrives-later", "reversed"])
    func voiceGate(_ mode: String) async throws {
        let surface = try await ChatSurface()
        let io = surface.io, ctl = surface.controller
        let key = try #require(surface.rows[6].key)
        io.height(2600)
        io.row(key, 420, 240)
        surface.attach()
        io.tick(8)
        surface.reading(at: 480)
        let sync = mode.hasPrefix("sync")
        if sync {
            io.native = {
                io.move(mode == "sync-inside" ? 360 : 470)
                return mode != "sync-reject"
            }
        } else {
            try await surface.gate()
        }
        let before = surface.count
        let accepted = ctl.voiceOverScrollAction(.top)
        #expect(accepted == (mode != "sync-reject"))
        #expect(io.nativeCalls == 1, "forwarded to the platform exactly once")
        if !sync {
            io.move(385)
            io.tick(6)
            if mode == "reversed" { io.move(420); io.tick(5) }
            surface.ungate()
            #expect(!(await surface.log.awaitCount(of: "session/history", reaching: before + 1, timeout: 0.15)))
            if mode != "stopped" { io.move(362); io.tick() }
        }
        let sent = await surface.log.awaitCount(of: "session/history", reaching: before + 1, timeout: 0.22)
        if sent { await surface.wait(301) }
        print("VO \(mode) forwarded=\(io.nativeCalls) sent=\(sent) cursor=\(surface.cursor)")
        #expect(sent == ["sync-inside", "arrives-later"].contains(mode), "\(mode)")
    }
    // MARK: retained member culled — exactly one coarse keyed re-acquire

    /// After the prepend, the retained member falls out of the lazy
    /// viewport before ever being re-measured. Whether or not a stale
    /// frame was sampled first (storing an estimated correction
    /// target), the controller must still issue exactly one keyed
    /// coarse scroll toward the member's new group; once the member
    /// remounts, exact refinement restores its screen position.
    @Test(arguments: ["no-intermediate-frame", "one-stale-frame"])
    func culledMemberCoarseReacquire(_ mode: String) async throws {
        let surface = try await ChatSurface()
        let io = surface.io, ctl = surface.controller
        let tuple = try #require(surface.rows.compactMap { row -> (String, String)? in
            guard case let .toolGroup(group, _, members) = row, members.count == 3 else { return nil }
            return (group, members[1].key)
        }.first)
        let (group, member) = tuple
        io.height(2400)
        io.row(group, 515, 440)
        io.row(member, 630, 115)
        surface.attach()
        io.tick(8)
        surface.reading(at: 650)
        ctl.policy.userDraggedTowardOlder()
        surface.position = group
        surface.button()
        await surface.wait(301)
        surface.prependLanded()
        try #require(ctl.prependCapture?.key == member)
        var scrolls: [String] = []
        ctl.scrollToRow = { key in scrolls.append(key) }
        if mode == "one-stale-frame" {
            // One frame reads the member at its pre-culling position
            // before the lazy viewport recycles it — the exact
            // condition that used to lose the re-acquire.
            io.tick(2)
        }
        // The old probe points are gone; the post-prepend visible rows
        // register; the document height change arrives.
        io.frames.removeValue(forKey: member)
        io.frames.removeValue(forKey: group)
        io.height(6480)
        io.tick(20)
        print("CULLED \(mode) scrolls=\(scrolls) correctionTarget=\(String(describing: ctl.correctionTarget))")
        #expect(scrolls.count == 1, "\(mode): exactly one coarse keyed re-acquire")
        let projected = try #require(ChatAnchorResolve.topLevelKey(for: member, in: surface.rows))
        #expect(scrolls.first == projected,
                "\(mode): keyed at the member's currently projected group")
        // The keyed scroll did its job: the member remounts at its new
        // document position (production reporter/registration wake) and
        // exact refinement restores the captured screen position −20.
        io.row(group, 3950, 440)
        io.row(member, 4065, 115)
        io.notifyAnchorMoved()
        io.tick(20)
        print("CULLED \(mode) offset=\(io.geometry.offset) screen=\(4065 - io.geometry.offset) sampling=\(io.sampling)")
        #expect(io.geometry.offset == 4085 && !io.sampling,
                "\(mode): remounted member refines back to screen −20")
    }

    // MARK: retained identity publishes through Observation

    /// Capture, replacement and handback mutate the published identity
    /// exactly once each — directly observable through the Observation
    /// framework, with zero notifications from anything else (no
    /// per-frame geometry publication).
    @Test func retainedIdentityPublishesThroughObservation() async throws {
        let surface = try await ChatSurface()
        let io = surface.io, ctl = surface.controller
        let tuple = try #require(surface.rows.compactMap { row -> (String, String)? in
            guard case let .toolGroup(group, _, members) = row, members.count == 3 else { return nil }
            return (group, members[1].key)
        }.first)
        let (group, member) = tuple
        io.height(2400)
        io.row(group, 515, 440)
        io.row(member, 630, 115)
        surface.attach()
        io.tick(8)
        surface.reading(at: 650)
        #expect(ctl.retainedAnchor.key == nil)
        // The dedicated negative control: the capture state itself is
        // NOT observable — only the one identity box publishes.
        var captureFires = 0
        withObservationTracking { _ = ctl.prependCapture?.key } onChange: {
            captureFires += 1
        }
        var fires = 0
        var tracking = true
        func track() {
            guard tracking else { return }
            withObservationTracking { _ = ctl.retainedAnchor.key } onChange: {
                fires += 1
                Task { @MainActor in track() }
            }
        }
        track()
        // Noise first: drags, writes and sampling passes mutate plenty
        // of controller state — none of it may reach the observer.
        ctl.policy.userDraggedTowardOlder()
        surface.position = group
        io.begin()
        ctl.inputChanged(translation: 12)
        io.move(638)
        io.tick(4)
        io.lift(false)
        await Task.yield()
        #expect(fires == 0, "no per-frame geometry publication")
        // Capture: exactly one identity publication.
        surface.button()
        await surface.wait(301)
        surface.prependLanded()
        try #require(ctl.prependCapture?.key == member)
        await Task.yield()
        await Task.yield()
        #expect(fires == 1, "capture publishes once")
        #expect(ctl.retainedAnchor.key == member)
        // Correction writes, settling, sampling sleep — no further
        // identity publications.
        io.notifyAnchorMoved()
        io.tick(30)
        await Task.yield()
        #expect(fires == 1)
        // Handback (occlusion): one more publication, back to nil.
        surface.visibility(false)
        await Task.yield()
        await Task.yield()
        print("IDENTITY fires=\(fires) captureFires=\(captureFires) key=\(String(describing: ctl.retainedAnchor.key))")
        #expect(fires == 2, "handback publishes once")
        #expect(captureFires == 0, "nothing else about the controller is observable")
        #expect(ctl.retainedAnchor.key == nil)
        tracking = false
    }
}
