import Foundation

/// Port of `desktop/src/kernel/sync.ts` + `store/timeline/index.ts`
/// merge rules (plan §7.2):
///
/// - attach → snapshot → held events released → durable events apply in
///   `seq` order;
/// - `event.epoch != epoch` → needsResync (durable AND ephemeral);
/// - durable `seq <= seq` → drop (released-hold duplicates);
/// - durable `seq != seq + 1` → needsResync (gap);
/// - ephemeral `afterSeq < seq` → drop (predates the snapshot);
/// - `session/lagged` → needsResync.
///
/// Once `stale` is set the engine swallows nothing — every subsequent
/// event returns `.needsResync` until the caller replaces this engine
/// with a fresh attach.
///
/// Timeline items carry stable ids (`ev:<seq>` / `msg:<messageId>`) so
/// two identical texts stay two items and lists never hash content.
public struct SyncEngine: Sendable {

    /// The display preview of a tool call's output, carried by
    /// `tool/finished`. Absent on old kernels and trace replays — an
    /// absent preview is NOT an empty output: a present preview with
    /// empty text is.
    public struct ToolOutputPreview: Sendable, Equatable {
        public let text: String
        public let truncated: Bool
        public init(text: String, truncated: Bool) {
            self.text = text
            self.truncated = truncated
        }
    }

    public enum TimelineItem: Sendable, Equatable, Identifiable {
        /// A user/assistant/thinking line. `streaming` marks in-flight
        /// message text: it sits at its FIRST-APPEARANCE position among
        /// the durable rows and updates in place — completion never
        /// moves it (desktop store/timeline/events.ts updateItem).
        /// `unconfirmed` marks a fragment the producer never completed
        /// (incomplete/failed/stopped stream): the row KEEPS its turnId
        /// so identity-based cleanup (`dropLiveTurn`) still converges it
        /// when authoritative history covers the turn range — it is
        /// visibly marked 未确认 and never pretends to be a finished
        /// answer (T2.4/T6).
        case text(id: String, turnId: String?, kind: String, text: String, streaming: Bool, unconfirmed: Bool = false, sourceMessageId: UInt64? = nil)
        /// A durable tool call line. `tool/proposed` seeds it with the
        /// arguments preview; `tool/started`/`tool/finished` carry the
        /// same callId and UPDATE the seeded line in place (desktop rows.ts
        /// ToolView: one row per call, never one per event).
        case tool(id: String, turnId: String?, callId: String, name: String,
                  argumentsPreview: String, argumentsTruncated: Bool,
                  running: Bool, outcome: String?, elapsedMs: UInt64?,
                  outputChars: UInt64?, taskId: String?,
                  outputPreview: ToolOutputPreview?)
        /// Any other durable fact (worker lifecycle, stops, admin ops).
        case event(id: String, turnId: String?, kind: String, payload: JSONValue?)

        public var id: String {
            switch self {
            case let .text(id, _, _, _, _, _, _), let .tool(id, _, _, _, _, _, _, _, _, _, _, _),
                 let .event(id, _, _, _):
                return id
            }
        }

        /// The persisted message this row is the display of (nil = not
        /// provably persisted — never dedups against history).
        public var sourceMessageId: UInt64? {
            if case let .text(_, _, _, _, _, _, source) = self { return source }
            return nil
        }

        /// The turn this item belongs to (nil = session level).
        public var turnId: String? {
            switch self {
            case let .text(_, turnId, _, _, _, _, _), let .tool(_, turnId, _, _, _, _, _, _, _, _, _, _),
                 let .event(_, turnId, _, _):
                return turnId
            }
        }
    }

    public enum Ingest: Sendable, Equatable {
        /// The event applied as new information.
        case accepted
        /// The event carried nothing new (a duplicate durable event or
        /// an ephemeral event the snapshot already folded in): correctly
        /// dropped, and NO side effect may follow it (M2 D3).
        case ignored
        /// seq gap, epoch change or stale engine: re-attach, then reload
        /// history.
        case needsResync
    }

    /// One worker's live activity (snapshot + ephemeral deltas).
    public struct WorkerActivity: Sendable, Equatable {
        public var taskId: String
        public var phase: Wire.WorkerPhase
        /// The worker's current address — questions and control traffic
        /// match exactly this generation, a foreign generation never
        /// moves the row (the shared transition table).
        public var address: Wire.WorkerAddress?
        /// Merged entries: text/thinking extend the last entry of their
        /// kind, tool calls replace in place by id (the kernel's own
        /// ordering, worker_activity.rs), notices append.
        public var entries: [Wire.WorkerActivityEntry]
        /// `worker/finished.result` — the real WorkResult (summary is a
        /// string; details for the result sheet).
        public var result: Wire.WorkResult?
        /// `worker/failed.error`.
        public var error: String?
        /// Snapshot-carried fact: the host cut this worker's snapshot
        /// activity to its in-memory bound. nil on daemons that never
        /// send the flag — the truncation state is then UNKNOWN, not
        /// assumed false.
        public var activityTruncated: Bool?
        public init(taskId: String, phase: Wire.WorkerPhase,
                    entries: [Wire.WorkerActivityEntry],
                    result: Wire.WorkResult?, error: String?,
                    activityTruncated: Bool? = nil,
                    address: Wire.WorkerAddress? = nil) {
            self.taskId = taskId
            self.phase = phase
            self.address = address
            self.entries = entries
            self.result = result
            self.error = error
            self.activityTruncated = activityTruncated
        }

        public static func == (lhs: WorkerActivity, rhs: WorkerActivity) -> Bool {
            lhs.taskId == rhs.taskId
                && lhs.phase == rhs.phase
                && lhs.entries == rhs.entries
                && lhs.result == rhs.result
                && lhs.error == rhs.error
                && lhs.activityTruncated == rhs.activityTruncated
        }
    }

    public private(set) var epoch: String
    public private(set) var seq: UInt64
    /// Set on the first resync trigger; the engine answers needsResync
    /// for every later event until it is replaced.
    public private(set) var stale = false
    /// Durable facts in apply order. Items of a finished turn are removed
    /// when its `messageIds` land in history (`dropLiveTurn`).
    public private(set) var durable: [TimelineItem] = []
    /// In-flight messages, insertion-ordered by messageId.
    public private(set) var streamOrder: [String] = []
    public private(set) var stream: [String: (kind: String, text: String)] = [:]
    public private(set) var running = false
    /// The live turn id — for the targeted `turn/stop{turnId}`.
    public private(set) var activeTurnId: String?
    /// The live turn's prompt text (from snapshot / turn/started).
    public private(set) var activeTurnText: String?
    /// `turn/started`/snapshot `beforeMessageId`: the turn's input is
    /// `before + 1` once persisted (the prepare commits it before the
    /// first request — long before step 1 can succeed or fail). nil on
    /// kernels before the field: no dedup, rows degrade to duplicates.
    public private(set) var activeTurnBeforeMessageId: UInt64?
    /// Snapshot/ephemeral model state of the live turn — the StatusLine
    /// facts (desktop model/status: reasoning/toolCall/waiting…).
    public private(set) var modelStatus: JSONValue?
    /// The session's CURRENT model: snapshot `model`, updated by
    /// `model/changed` (durable) — never the project config's default.
    public private(set) var model: Wire.ModelIdentity?
    /// Steps of the live turn from the snapshot.
    public private(set) var activeTurnStep: UInt32?
    /// startedAtMs of the live turn for the elapsed clock.
    public private(set) var activeTurnStartedAtMs: UInt64?
    public private(set) var stopRequested = false
    public private(set) var adminRunning: String?
    /// Pending worker questions keyed by (taskId, generation, requestId).
    public private(set) var pendingQuestions: [Wire.QuestionKey: Wire.WorkerQuestion] = [:]
    /// Order of questions for display (key insertion order).
    public private(set) var questionOrder: [Wire.QuestionKey] = []
    /// The WorkerAddress each question belongs to (for `worker/answer`).
    public private(set) var questionAddresses: [Wire.QuestionKey: Wire.WorkerAddress] = [:]
    public private(set) var workers: [String: WorkerActivity] = [:]
    public private(set) var workingState: Wire.WorkingState
    /// Turn ids whose live tail already landed in history.
    public private(set) var finishedTurns: Set<String> = []
    /// `turn/finished.messageIds` {from,to} per turn — the durable rows
    /// a history page must reach before the live tail may be dropped
    /// (desktop merges a tail only when the page covers its range).
    public private(set) var finishedRanges: [String: (from: UInt64, to: UInt64)] = [:]

    public init(snapshot: Wire.Snapshot) {
        epoch = snapshot.epoch
        seq = snapshot.seq
        workingState = snapshot.workingState
        running = snapshot.activeTurn != nil
        activeTurnId = snapshot.activeTurn?.turnId
        activeTurnText = snapshot.activeTurn?.text
        activeTurnBeforeMessageId = snapshot.activeTurn?.beforeMessageId
        activeTurnStep = snapshot.activeTurn?.step
        activeTurnStartedAtMs = snapshot.activeTurn?.startedAtMs
        stopRequested = snapshot.activeTurn?.stopRequested ?? false
        model = snapshot.model
        adminRunning = snapshot.adminRunning
        for worker in snapshot.workers {
            // v8: snapshot rows replace wholesale — the phase and the
            // questions are the wire facts, waiting is derived from
            // them, never stored nor repaired.
            workers[worker.taskId] = WorkerActivity(
                taskId: worker.taskId,
                phase: worker.phase,
                entries: worker.activity,
                result: nil,
                error: nil,
                activityTruncated: worker.activityTruncated,
                address: worker.address)
            for question in worker.pendingQuestions {
                // A question is answerable only through the row's REAL
                // control address. A snapshot row without an address has
                // no live generation — its leftover questions belong to
                // a dead one and are never bound to a fabricated empty
                // generation (they would become unanswerable rows the
                // strict InputResolved gate could never clear).
                guard let address = worker.address else { continue }
                let key = Wire.QuestionKey(
                    address: address, requestId: question.requestId)
                pendingQuestions[key] = question
                questionAddresses[key] = address
                questionOrder.append(key)
            }
        }
        // The snapshot's active turn prompt is a durable fact too —
        // without it a reconnect would hide the in-flight question.
        if let turn = snapshot.activeTurn {
            durable.append(.text(
                id: "snap:\(turn.turnId)",
                turnId: turn.turnId,
                kind: "user",
                text: turn.text,
                streaming: false,
                sourceMessageId: turn.beforeMessageId.flatMap {
                    let (sum, overflow) = $0.addingReportingOverflow(1)
                    return overflow ? nil : sum
                }))
            for message in turn.partialMessages {
                let streaming = !(message.completed ?? false)
                durable.append(.text(
                    id: "msg:\(message.messageId)",
                    turnId: turn.turnId,
                    kind: message.kind.rawValue,
                    text: message.text,
                    streaming: streaming,
                    sourceMessageId: message.sourceMessageId))
                stream[message.messageId] = (message.kind.rawValue, message.text)
                streamOrder.append(message.messageId)
            }
            // A retry wait in effect when the snapshot was taken resumes
            // as the initial model status: the countdown continues from
            // its deadline, and the next status event ends it — it never
            // sticks. The failed attempt's rows are already absent from
            // partialMessages, so nothing is removed here.
            if let retry = turn.retry {
                modelStatus = .object([
                    "state": .string("retrying"),
                    "attempt": .number(Double(retry.attempt)),
                    "maxAttempts": .number(Double(retry.maxAttempts)),
                    "delayMs": .number(Double(retry.delayMs)),
                    "deadlineMs": .number(Double(retry.deadlineMs)),
                    "reason": .string(retry.reason),
                ])
            }
        }
    }

    /// Merge one event. Events that arrive while an attach is in flight
    /// are the caller's hold list, replayed after the snapshot installed.
    @discardableResult
    public mutating func ingest(_ event: Wire.SessionEventNotification) -> Ingest {
        if stale { return .needsResync }
        // Any event from another epoch means the epoch rolled or we
        // missed the rollover event: resync (desktop `applyNotification`).
        guard event.epoch == epoch else {
            stale = true
            return .needsResync
        }
        if let durableSeq = event.seq {
            if durableSeq <= seq { return .ignored } // duplicate
            if durableSeq != seq + 1 {
                stale = true
                return .needsResync
            }
            seq = durableSeq
            applyDurable(event)
            return .accepted
        }
        // Ephemeral: an afterSeq older than the snapshot's seq was already
        // folded into it; drop. Anything else renders.
        if let anchor = event.afterSeq, anchor < seq {
            return .ignored
        }
        applyEphemeral(event)
        return .accepted
    }

    /// The live stream in message order (not by content).
    public var liveStream: String {
        streamOrder.compactMap { stream[$0]?.text }.joined()
    }

    /// The live stream as per-message items (each keeps its kind).
    public var liveMessages: [(id: String, kind: String, text: String)] {
        streamOrder.compactMap { id in
            stream[id].map { (id, $0.kind, $0.text) }
        }
    }

    /// After a history refresh confirms a turn's messages persisted, its
    /// live items are removed (they're now history rows, in order). This
    /// is identity-based — never content matching. "The turn finished"
    /// (`finishedTurns`) and "its persisted rows are covered by loaded
    /// history" (`droppedTurns`) are SEPARATE states: the turn id was
    /// already in `finishedTurns` from `turn/finished` long before the
    /// history page covering it arrived, so the insert result must not
    /// gate the drop (iphone-chat-mac-parity-1126 errata §1).
    public private(set) var droppedTurns: Set<String> = []
    /// Elapsed milliseconds of finished tool calls by call id, captured
    /// from `tool/finished` durable events. History rows carry no elapsed
    /// fact, so when a turn's live rows are dropped here the cache keeps
    /// what is provably known of THIS call — the RowsReducer fills a
    /// history row's elapsedMs from it, never from anywhere else.
    public private(set) var elapsedByCall: [String: UInt64] = [:]
    public mutating func dropLiveTurn(_ turnId: String) {
        // Read BEFORE the drop: every finished tool row of this turn
        // caches its elapsed time under its own call id.
        for item in durable where item.turnId == turnId {
            if case let .tool(_, _, callId, _, _, _, _, _, elapsedMs, _, _, _) = item,
               let elapsedMs {
                elapsedByCall[callId] = elapsedMs
            }
        }
        guard droppedTurns.insert(turnId).inserted else { return }
        durable.removeAll { $0.turnId == turnId }
    }

    /// Any unanswered question of this task: a worker asking stays in
    /// `waiting for your input` no matter how much activity streams in.
    private func hasUnresolvedQuestions(_ taskId: String) -> Bool {
        questionOrder.contains { $0.taskId == taskId }
    }

    /// The shared waiting derivation the four ends agree on: ANY
    /// nonterminal phase with at least one open question displays as
    /// waiting — running as well as working, because a worker asking a
    /// question is waiting on the user no matter which running word
    /// its phase happens to carry. Terminal rows are never waiting:
    /// their questions are cleared with the terminal event.
    public func waitingForInput(_ taskId: String) -> Bool {
        guard let worker = workers[taskId], !worker.phase.isTerminal else { return false }
        return hasUnresolvedQuestions(taskId)
    }

    private func eventTurnId(_ payload: JSONValue?, fallback: String? = nil) -> String? {
        payload?["turnId"]?.string ?? fallback ?? activeTurnId
    }

    /// A terminated worker's questions die with it — host and desktop
    /// clear them on the terminal event, so the phone's question entry
    /// never stays occupied by a dead worker. Other tasks' questions
    /// are untouched.
    private mutating func clearPendingQuestions(of taskId: String) {
        for key in questionOrder where key.taskId == taskId {
            pendingQuestions.removeValue(forKey: key)
            questionAddresses.removeValue(forKey: key)
        }
        questionOrder.removeAll { $0.taskId == taskId }
    }

    private mutating func applyDurable(_ event: Wire.SessionEventNotification) {
        let payload = event.payload
        let id = "ev:\(event.seq ?? seq)"
        switch event.kind {
        case "userMessage":
            durable.append(.text(
                id: id, turnId: eventTurnId(payload),
                kind: "user", text: payload?["text"]?.string ?? "",
                streaming: false))
        case "message/completed":
            let text = payload?["text"]?.string ?? ""
            let kind = payload?["kind"]?.string ?? "answer"
            let source = payload?["sourceMessageId"]?.number.flatMap { UInt64(exactly: $0) }
            if let messageId = payload?["messageId"]?.string {
                stream.removeValue(forKey: messageId)
                streamOrder.removeAll { $0 == messageId }
                let key = "msg:\(messageId)"
                if let index = durable.firstIndex(where: { $0.id == key }) {
                    // In place: the row stays where its first delta
                    // appeared; the completion replaces its text only.
                    durable[index] = .text(
                        id: key, turnId: eventTurnId(payload),
                        kind: kind, text: text, streaming: false,
                        sourceMessageId: source)
                } else {
                    durable.append(.text(
                        id: key, turnId: eventTurnId(payload),
                        kind: kind, text: text, streaming: false,
                        sourceMessageId: source))
                }
            } else {
                durable.append(.text(
                    id: id, turnId: eventTurnId(payload),
                    kind: kind, text: text, streaming: false,
                    sourceMessageId: source))
            }
        case "turn/started":
            running = true
            stopRequested = false
            activeTurnId = payload?["turnId"]?.string
            activeTurnText = payload?["text"]?.string
            activeTurnBeforeMessageId = payload?["beforeMessageId"]?.number.flatMap { UInt64(exactly: $0) }
            activeTurnStep = nil
            modelStatus = nil
            if let text = payload?["text"]?.string {
                durable.append(.text(
                    id: id, turnId: activeTurnId, kind: "user", text: text,
                    streaming: false,
                    sourceMessageId: activeTurnBeforeMessageId.flatMap {
                        let (sum, overflow) = $0.addingReportingOverflow(1)
                        return overflow ? nil : sum
                    }))
            }
        case "turn/step":
            // Durable progress of the SAME live turn: the StatusLine's
            // 第 N 步 — not a rendered row of its own (desktop
            // timeline/events.ts updates `activeTurn.step` only).
            if payload?["turnId"]?.string == nil || payload?["turnId"]?.string == activeTurnId {
                activeTurnStep = payload?["step"]?.number.map(UInt32.init)
            }
        case "model/changed":
            // Durable identity fact: the session switched models. The
            // composer label reads this — never the config default.
            if let identity = try? payload?["identity"]?.decode(Wire.ModelIdentity.self) {
                model = identity
            }
            durable.append(.event(id: id, turnId: nil, kind: event.kind, payload: payload))
        case "turn/finished":
            running = false
            stopRequested = false
            // Unconfirmed fragments of the finished turn become STATIC
            // rows visibly marked 未确认 — never pretending to be a
            // successful answer. They KEEP their turnId: identity-based
            // cleanup still converges them when authoritative history
            // covers the turn's range, and a range-less failure keeps
            // them for the connection lifetime (T2.4/T6).
            let endedTurn = payload?["turnId"]?.string
            for index in durable.indices {
                if case let .text(rowId, rowTurn, rowKind, rowText, rowStreaming, _, rowSource) = durable[index],
                   rowStreaming, rowTurn == endedTurn {
                    durable[index] = .text(
                        id: rowId, turnId: rowTurn, kind: rowKind,
                        text: rowText, streaming: false, unconfirmed: true,
                        sourceMessageId: rowSource)
                }
                // A tool call of the ENDED turn whose finish event never
                // arrived is an orphan of a finished turn: it freezes to
                // not-running, exactly like the streaming text above.
                if case let .tool(rowId, rowTurn, callId, name, args, truncated, running, outcome, elapsed, chars, taskId, preview) = durable[index],
                   running, rowTurn == endedTurn {
                    durable[index] = .tool(
                        id: rowId, turnId: rowTurn, callId: callId, name: name,
                        argumentsPreview: args, argumentsTruncated: truncated,
                        running: false, outcome: outcome, elapsedMs: elapsed,
                        outputChars: chars, taskId: taskId,
                        // The freeze keeps whatever preview the row had
                        // (always nil here — a finished call is never
                        // running — but the binding is the honest shape).
                        outputPreview: preview)
                }
            }
            stream.removeAll()
            streamOrder.removeAll()
            if let turnId = payload?["turnId"]?.string {
                finishedTurns.insert(turnId)
                if let ids = payload?["messageIds"],
                   let from = ids["from"]?.number.map(UInt64.init),
                   let to = ids["to"]?.number.map(UInt64.init) {
                    finishedRanges[turnId] = (from, to)
                }
            }
            durable.append(.event(
                id: id, turnId: eventTurnId(payload),
                kind: "turn/finished", payload: payload))
            activeTurnId = nil
            activeTurnText = nil
            activeTurnBeforeMessageId = nil
            activeTurnStep = nil
            activeTurnStartedAtMs = nil
            modelStatus = nil
        case "turn/stopRequested":
            stopRequested = true
            durable.append(.event(
                id: id, turnId: activeTurnId,
                kind: "turn/stopRequested", payload: payload))
        case "tool/proposed", "tool/started":
            let callId = payload?["callId"]?.string ?? ""
            let name = payload?["toolName"]?.string ?? "tool"
            let turnId = eventTurnId(payload)
            // proposed seeds the row with arguments; started carries none
            // and must PRESERVE the seeded preview/taskId instead of
            // blanking it (errata §2). Copy the small durable list before
            // the inout mutation like the finished branch does.
            let durableCopy = durable
            upsertTool(callId: callId, turnId: turnId) { existing in
                let old = existing.flatMap { toolId in
                    durableCopy.first { $0.id == toolId }.flatMap {
                        if case let .tool(_, _, _, _, args, truncated, _, _, _, _, oldTask, _) = $0 {
                            return (args, truncated, oldTask)
                        }
                        return nil
                    }
                }
                let argsPreview = payload?["argumentsPreview"]?.string
                let seeded = argsPreview != nil && !(argsPreview?.isEmpty ?? true)
                return .tool(
                    id: existing ?? "tool:\(callId)", turnId: turnId,
                    callId: callId, name: name,
                    argumentsPreview: seeded ? (argsPreview ?? "") : (old?.0 ?? ""),
                    argumentsTruncated: seeded
                        ? (payload?["argumentsTruncated"]?.boolValue ?? false)
                        : (old?.1 ?? false),
                    running: true, outcome: nil, elapsedMs: nil,
                    outputChars: nil,
                    taskId: payload?["taskId"]?.string ?? old?.2,
                    outputPreview: nil)
            }
        case "tool/finished":
            let callId = payload?["callId"]?.string ?? ""
            let name = payload?["toolName"]?.string ?? "tool"
            let turnId = eventTurnId(payload)
            // Copy the small durable list before the inout mutation begins;
            // the closure must not read self while upsertTool mutates it.
            let durableCopy = durable
            upsertTool(callId: callId, turnId: turnId) { existing in
                // Keep the proposed arguments preview: the finish event
                // carries none.
                let oldArgs = existing.flatMap { toolId in
                    durableCopy.first { $0.id == toolId }.flatMap {
                        if case let .tool(_, _, _, _, args, truncated, _, _, _, _, _, _) = $0 {
                            return (args, truncated)
                        }
                        return nil
                    }
                } ?? ("", false)
                // The finish event's own output preview: absent on old
                // kernels and replays — an absent preview is NOT an
                // empty output (empty text with the key present is).
                let preview = payload?["outputPreview"].flatMap { value -> ToolOutputPreview? in
                    guard let text = value["text"]?.string else { return nil }
                    return ToolOutputPreview(
                        text: text,
                        truncated: value["truncated"]?.boolValue ?? false)
                }
                return .tool(
                    id: existing ?? "tool:\(callId)", turnId: turnId,
                    callId: callId, name: name,
                    argumentsPreview: oldArgs.0, argumentsTruncated: oldArgs.1,
                    running: false,
                    outcome: payload?["outcome"]?.string,
                    elapsedMs: payload?["elapsedMs"]?.number.map(UInt64.init),
                    outputChars: payload?["outputChars"]?.number.map(UInt64.init),
                    taskId: payload?["taskId"]?.string,
                    outputPreview: preview)
            }
        case "admin/started":
            adminRunning = payload?["label"]?.string
            durable.append(.event(
                id: id, turnId: nil, kind: "admin/started", payload: payload))
        case "admin/finished":
            adminRunning = nil
            durable.append(.event(
                id: id, turnId: nil, kind: "admin/finished", payload: payload))
        case "worker/queued":
            if let taskId = payload?["taskId"]?.string {
                // A new round resets the live entries; the ARCHIVE in
                // AppModel closes the previous round's entries before
                // this ingest (§6 分段，不清除) — nothing is lost there.
                workers[taskId] = WorkerActivity(
                    taskId: taskId, phase: .queued,
                    entries: [], result: nil, error: nil)
            }
            durable.append(.event(id: id, turnId: nil, kind: event.kind, payload: payload))
        case "worker/started":
            if let taskId = payload?["taskId"]?.string {
                if let existing = workers[taskId], !existing.phase.isTerminal {
                    workers[taskId]?.phase = .running
                }
            }
            durable.append(.event(id: id, turnId: nil, kind: event.kind, payload: payload))
        case "worker/finished":
            if let taskId = payload?["taskId"]?.string {
                let result = try? payload?["result"]?.decode(Wire.WorkResult.self)
                var activity = workers[taskId] ?? WorkerActivity(
                    taskId: taskId, phase: .working, entries: [], result: nil, error: nil)
                // Finished carries its terminal outcome; a result that
                // failed to decode is corrupt traffic, never a guessed
                // completion.
                if let result {
                    activity.phase = .finished(status: result.status)
                    activity.result = result
                } else {
                    activity.phase = .error
                    activity.error = "worker/finished result missing or malformed"
                }
                workers[taskId] = activity
                clearPendingQuestions(of: taskId)
            }
            durable.append(.event(id: id, turnId: nil, kind: event.kind, payload: payload))
        case "worker/failed":
            if let taskId = payload?["taskId"]?.string {
                var activity = workers[taskId] ?? WorkerActivity(
                    taskId: taskId, phase: .working, entries: [], result: nil, error: nil)
                activity.phase = .error
                activity.error = payload?["error"]?.string
                workers[taskId] = activity
                clearPendingQuestions(of: taskId)
            }
            durable.append(.event(id: id, turnId: nil, kind: event.kind, payload: payload))
        case "worker/controlReady":
            if let address = try? payload?["address"]?.decode(Wire.WorkerAddress.self),
               var activity = workers[address.taskId] {
                // Shared rule: control traffic replaces the row's
                // address when it changed — the old generation's
                // questions can never resolve at the new address and
                // leave the open table here, exactly like the kernel's
                // WorkerTrack and the desktop reducer.
                if activity.address != nil, activity.address != address {
                    let doomed = questionOrder.filter {
                        $0.taskId == address.taskId && $0.generation != address.generation
                    }
                    for key in doomed {
                        pendingQuestions.removeValue(forKey: key)
                        questionAddresses.removeValue(forKey: key)
                        questionOrder.removeAll { $0 == key }
                    }
                }
                activity.address = address
                workers[address.taskId] = activity
            }
        case "worker/inputRequested":
            if let question = try? payload?["question"]?.decode(Wire.WorkerQuestion.self),
               let address = try? payload?["address"]?.decode(Wire.WorkerAddress.self) {
                // Shared transition table: InputRequested requires the
                // exact address — task AND generation — and a
                // nonterminal row. A row that never saw a controlReady
                // has NO generation at all, so it cannot match; a
                // foreign generation is ignored entirely: no question,
                // no phase change.
                guard let row = workers[address.taskId],
                      row.address == address,
                      !row.phase.isTerminal else {
                    durable.append(.event(id: id, turnId: nil, kind: event.kind, payload: payload))
                    return
                }
                let key = Wire.QuestionKey(address: address, requestId: question.requestId)
                if pendingQuestions[key] == nil { questionOrder.append(key) }
                pendingQuestions[key] = question
                questionAddresses[key] = address
                var activity = row
                activity.phase = .working
                workers[address.taskId] = activity
            }
            durable.append(.event(id: id, turnId: nil, kind: event.kind, payload: payload))
        case "worker/inputResolved":
            if let requestId = payload?["requestId"]?.string,
               let address = try? payload?["address"]?.decode(Wire.WorkerAddress.self) {
                // Strict key identity — task AND generation AND
                // request: an answer of another generation must not
                // delete the live question, exactly like the shared
                // table's address gate. Snapshot-seeded questions ride
                // the row's real address, so no taskId-only fallback
                // exists here.
                let doomed = questionOrder.filter {
                    $0 == Wire.QuestionKey(address: address, requestId: requestId)
                }
                for key in doomed {
                    pendingQuestions.removeValue(forKey: key)
                    questionAddresses.removeValue(forKey: key)
                    questionOrder.removeAll { $0 == key }
                }
                // v8 transition rule: resolving a question never moves
                // the phase — the row's working state was set when the
                // question arrived, and waiting is derived from what is
                // still open.
            }
            durable.append(.event(id: id, turnId: nil, kind: event.kind, payload: payload))
        case "workingState/changed":
            if let state = try? payload?["state"]?.decode(Wire.WorkingState.self) {
                workingState = state
            }
            durable.append(.event(id: id, turnId: nil, kind: event.kind, payload: payload))
        default:
            durable.append(.event(id: id, turnId: nil, kind: event.kind, payload: payload))
        }
    }

    /// One durable line per tool call: proposed seeds it, started/
    /// finished update it in place. `make` receives the existing line's
    /// id (nil = first event of this call) and returns the new line.
    private mutating func upsertTool(
        callId: String, turnId: String?,
        make: (String?) -> TimelineItem
    ) {
        let key = "tool:\(callId)"
        if let index = durable.firstIndex(where: { $0.id == key }) {
            let item = make(key)
            durable[index] = item
        } else {
            durable.append(make(nil))
        }
    }

    private mutating func applyEphemeral(_ event: Wire.SessionEventNotification) {
        let payload = event.payload
        switch event.kind {
        case "message/delta":
            guard let messageId = payload?["messageId"]?.string else { return }
            let kind = payload?["kind"]?.string ?? "answer"
            let delta = payload?["delta"]?.string ?? ""
            var entry = stream[messageId] ?? (kind, "")
            let key = "msg:\(messageId)"
            if stream[messageId] == nil {
                streamOrder.append(messageId)
                durable.append(.text(
                    id: key, turnId: activeTurnId, kind: kind,
                    text: delta, streaming: true))
            } else if let index = durable.firstIndex(where: { $0.id == key }),
                      case let .text(_, turnId, existingKind, text, streaming, _, existingSource) = durable[index] {
                durable[index] = .text(
                    id: key, turnId: turnId, kind: existingKind,
                    text: text + delta, streaming: streaming,
                    sourceMessageId: existingSource)
            }
            entry.text += delta
            stream[messageId] = entry
        case "model/status":
            modelStatus = payload?["status"]
            // Atomic with entering the wait: the failed attempt's
            // uncommitted rows leave the timeline. Rows already completed
            // (streaming == false, with their persisted source) are never
            // in discardIds, but the guard stays — a row is only removed
            // while still streaming.
            if payload?["status"]?["state"]?.string == "retrying",
               let ids = payload?["status"]?["discardIds"]?.array?.compactMap({ $0.string }),
               !ids.isEmpty {
                for messageId in ids {
                    stream.removeValue(forKey: messageId)
                    streamOrder.removeAll { $0 == messageId }
                    let key = "msg:\(messageId)"
                    durable.removeAll { item in
                        if case let .text(id, _, _, _, streaming, _, _) = item {
                            return id == key && streaming
                        }
                        return false
                    }
                }
            }
        case "worker/activityDelta":
            if let taskId = payload?["taskId"]?.string,
               let text = payload?["text"]?.string,
               var activity = workers[taskId] {
                appendActivity(&activity, .text(text: text))
                // Live activity proves work in progress: `working`
                // unless an unanswered question keeps it waiting (never
                // resurrect a finished/failed entry — terminal states win).
                if !activity.phase.isTerminal {
                    activity.phase = .working
                }
                workers[taskId] = activity
            }
        case "worker/thinkingDelta":
            if let taskId = payload?["taskId"]?.string,
               let text = payload?["text"]?.string,
               var activity = workers[taskId] {
                appendActivity(&activity, .thinking(text: text))
                // Live activity proves work in progress: `working`
                // unless an unanswered question keeps it waiting (never
                // resurrect a finished/failed entry — terminal states win).
                if !activity.phase.isTerminal {
                    activity.phase = .working
                }
                workers[taskId] = activity
            }
        case "worker/tool":
            if let taskId = payload?["taskId"]?.string,
               let tool = try? payload?["tool"]?.decode(Wire.WorkerTool.self),
               var activity = workers[taskId] {
                // In-place replacement of the newest entry with this
                // toolCallId — the kernel's own merge rule
                // (worker_activity.rs ToolCalls/apply): an update never
                // moves the call to the end. Unknown ids append.
                if let index = activity.entries.indices.last(where: {
                    if case let .tool(old) = activity.entries[$0] { return old.id == tool.id }
                    return false
                }) {
                    activity.entries[index] = .tool(tool: tool)
                } else {
                    activity.entries.append(.tool(tool: tool))
                }
                // Live activity proves work in progress: `working`
                // unless an unanswered question keeps it waiting (never
                // resurrect a finished/failed entry — terminal states win).
                if !activity.phase.isTerminal {
                    activity.phase = .working
                }
                workers[taskId] = activity
            }
        case "worker/activity":
            if let taskId = payload?["taskId"]?.string,
               let text = payload?["text"]?.string,
               var activity = workers[taskId] {
                appendActivity(&activity, .notice(text: text))
                // Live activity proves work in progress: `working`
                // unless an unanswered question keeps it waiting (never
                // resurrect a finished/failed entry — terminal states win).
                if !activity.phase.isTerminal {
                    activity.phase = .working
                }
                workers[taskId] = activity
            }
        default:
            break
        }
    }

    /// text/thinking extend the last entry of their kind.
    private func appendActivity(
        _ activity: inout WorkerActivity, _ entry: Wire.WorkerActivityEntry
    ) {
        switch entry {
        case let .text(text):
            if let last = activity.entries.indices.last,
               case let .text(existing) = activity.entries[last] {
                activity.entries[last] = .text(text: existing + text)
            } else {
                activity.entries.append(entry)
            }
        case let .thinking(text):
            if let last = activity.entries.indices.last,
               case let .thinking(existing) = activity.entries[last] {
                activity.entries[last] = .thinking(text: existing + text)
            } else {
                activity.entries.append(entry)
            }
        case .tool, .notice:
            activity.entries.append(entry)
        }
    }
}
