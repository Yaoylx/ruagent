import Foundation
import RuagentCore

/// Port of desktop/src/store/timeline/rows.ts for the phone's actual wire
/// shapes (iphone-chat-mac-parity-1126). This is a pure reducer: identical
/// texts stay distinct because every row keeps the merge/stream/event key;
/// no content is used as identity.
public enum RowsReducer {

    public static let readOnlyTools: Set<String> = [
        "file_read",
        "list_files",
        "search_files",
        "context_status",
        "read_context",
        "read_delivery",
        "search_context",
    ]
    public static let delegations: Set<String> = ["work_agent", "resume_work_agent"]

    public struct ToolView: Sendable, Equatable, Identifiable {
        public var id: String { key }
        public var key: String
        public var callId: String
        public var name: String
        public var argumentsPreview: String
        public var detail: String?
        public var resultPreview: String?
        public var resultIsError: Bool
        public var resultTruncated: Bool
        public var running: Bool
        public var outcome: String?
        public var elapsedMs: UInt64?
        public var outputChars: UInt64?
        public var live: Bool
        public var readOnly: Bool
        public var taskId: String?
        /// This row is the only still-open delegation of its task, so the
        /// worker entry of that task provably belongs to THIS call. Live
        /// worker fields are shown only then; ambiguity stays uncertain
        /// and never borrows another call's state (night1127-toolcards).
        public var workerAttributed: Bool = false
    }

    /// Terminal failure of one call, from ITS OWN data only: a persisted
    /// result flagged as error, or a live outcome in the KNOWN failure
    /// vocabulary. An outcome outside the production vocabulary (legacy
    /// or foreign) is ambiguous, not a failure — it never becomes an
    /// error tool row (night1127-toolcards: ambiguity never borrows).
    public static let knownFailureOutcomes: Set<String> = [
        "invalidArguments",
        "executionFailed",
        "unknownTool",
        "denied",
        "stopped",
        "abandoned",
        "unfinished",
    ]

    public static func delegationFailed(_ tool: ToolView) -> Bool {
        if tool.resultIsError { return true }
        if let outcome = tool.outcome { return knownFailureOutcomes.contains(outcome) }
        return false
    }

    /// A delegation row with no terminal result of its own.
    public static func delegationOpen(_ tool: ToolView) -> Bool {
        tool.resultPreview == nil && tool.outcome == nil && !tool.resultIsError
    }

    public enum DisplayRow: Identifiable, Sendable, Equatable {
        case user(key: String, text: String)
        case assistant(key: String, text: String, streaming: Bool)
        /// A fragment the producer never completed (failed/incomplete
        /// stream): static, visibly marked 未确认, NEVER rendered as a
        /// successful answer (T2.4). It keeps its merge identity so
        /// authoritative history still converges it.
        case unconfirmed(key: String, text: String, thinking: Bool)
        case thinking(key: String, text: String, streaming: Bool)
        case hiddenReasoning(key: String)
        case refusal(key: String, text: String)
        case tool(key: String, tool: ToolView)
        indirect case toolGroup(key: String, tools: [ToolView], rows: [DisplayRow])
        case delegation(key: String, taskId: String, tool: ToolView)
        case system(key: String, tone: String, text: String, detail: String?)
        case streamSystem(key: String, text: String)

        public var id: String { key }
        /// Total visible text length — transcript follow uses it to
        /// notice same-row content growth (live deltas mutate the row
        /// without changing the row count).
        public var length: Int {
            switch self {
            case let .user(_, text): return text.count
            case let .assistant(_, text, _): return text.count
            case let .unconfirmed(_, text, _): return text.count
            case let .thinking(_, text, _): return text.count
            case .hiddenReasoning: return 0
            case let .refusal(_, text): return text.count
            case let .tool(_, tool): return tool.argumentsPreview.count + (tool.resultPreview ?? "").count
            case let .toolGroup(_, tools, rows):
                return tools.reduce(0) { $0 + $1.argumentsPreview.count + ($1.resultPreview ?? "").count }
                    + rows.reduce(0) { $0 + $1.length }
            case let .delegation(_, _, tool): return tool.argumentsPreview.count
            case let .system(_, _, text, detail): return text.count + (detail ?? "").count
            case let .streamSystem(_, text): return text.count
            }
        }

        public var key: String {
            switch self {
            case let .user(key, _), let .assistant(key, _, _),
                 let .unconfirmed(key, _, _),
                 let .thinking(key, _, _), let .hiddenReasoning(key),
                 let .refusal(key, _), let .tool(key, _),
                 let .toolGroup(key, _, _), let .delegation(key, _, _),
                 let .system(key, _, _, _), let .streamSystem(key, _):
                return key
            }
        }
    }

    private static func preview(_ value: JSONValue?, limit: Int = 240) -> String {
        guard let value else { return "" }
        let text: String
        if let string = value.string { text = string }
        else { text = (try? value.serialized()) ?? "" }
        return text.count > limit ? String(text.prefix(limit)) + "…" : text
    }

    private static func detail(_ value: JSONValue?) -> String? {
        guard let value else { return nil }
        // JSONEncoder, never JSONSerialization: an arbitrary JSONValue
        // can be a top-level scalar, whose NSJSONSerialization write
        // raises an Objective-C exception (invalid top-level type) that
        // Swift `try?` can never catch — the device crash. Encoding
        // failures (non-finite numbers) surface as real Swift errors
        // here, and such a row simply carries no detail.
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        guard let data = try? encoder.encode(value) else { return nil }
        return String(data: data, encoding: .utf8)
    }

    private static func resultView(_ value: JSONValue?) -> (preview: String?, isError: Bool, truncated: Bool) {
        guard let value else { return (nil, false, false) }
        let preview = value["preview"]?.string ?? value["text"]?.string ?? preview(value)
        return (
            preview: preview,
            isError: value["isError"]?.boolValue ?? false,
            truncated: value["truncated"]?.boolValue ?? false)
    }

    public static func historyRow(_ key: String, _ row: Wire.HistoryRow, elapsedByCall: [String: UInt64]? = nil,
                                  resultlessRuns: Bool = false) -> DisplayRow {
        switch row {
        case let .user(_, text):
            return .user(key: key, text: text)
        case let .assistantText(_, text):
            return .assistant(key: key, text: text, streaming: false)
        case let .thinking(_, text):
            return .thinking(key: key, text: text, streaming: false)
        case .hiddenReasoning:
            return .hiddenReasoning(key: key)
        case let .toolCall(_, callId, name, input, taskId, result):
            let rv = resultView(result)
            // A resultless row runs only with current-turn evidence: a
            // row of an earlier finished turn is an orphan — 未记录结果,
            // never revived by a later unrelated turn.
            let resultlessRunning = result == nil && resultlessRuns
            // History rows carry no elapsed time of their own; the cache
            // of the tool/finished events this client saw fills only what
            // is provably known of THIS call (desktop rows.ts parity).
            let knownElapsed = elapsedByCall?[callId]
            let tool = ToolView(
                key: key,
                callId: callId,
                name: name,
                argumentsPreview: preview(input),
                detail: detail(input),
                resultPreview: rv.preview,
                resultIsError: rv.isError,
                resultTruncated: rv.truncated,
                running: resultlessRunning,
                outcome: nil,
                elapsedMs: knownElapsed,
                outputChars: nil,
                live: false,
                readOnly: readOnlyTools.contains(name),
                taskId: taskId)
            if let taskId, delegations.contains(name), !delegationFailed(tool) {
                return .delegation(key: key, taskId: taskId, tool: tool)
            }
            return .tool(key: key, tool: tool)
        case let .runtimeContinuation(_, text):
            return .system(key: key, tone: "info", text: "运行时续写", detail: text)
        case let .summary(_, topic, summary):
            return .system(key: key, tone: "info", text: "摘要：\(topic)", detail: summary)
        case let .compressionPoint(_, topic, summary, covered):
            return .system(
                key: key,
                tone: "info",
                text: "上下文压缩：\(topic)（覆盖消息数：\(covered)，模型看到的是摘要）",
                detail: summary)
        case let .other(_, label, content):
            return .system(key: key, tone: "info", text: label, detail: detail(content))
        }
    }

    public static func liveRow(_ item: SyncEngine.TimelineItem) -> DisplayRow? {
        switch item {
        case let .text(id, _, kind, text, streaming, unconfirmed, _):
            if unconfirmed, kind != "user" {
                return .unconfirmed(key: "live:" + id, text: text,
                                    thinking: kind == "reasoning")
            }
            if kind == "user" { return .user(key: "live:" + id, text: text) }
            if kind == "reasoning" { return .thinking(key: "live:" + id, text: text, streaming: streaming) }
            if kind == "refusal" { return .refusal(key: "live:" + id, text: text) }
            return .assistant(key: "live:" + id, text: text, streaming: streaming)
        case let .tool(id, _, callId, name, args, truncated, running, outcome, elapsedMs, outputChars, taskId, outputPreview):
            // The finish event's own output preview: the error itself
            // for a failed call, the output text for a success. Absent
            // on old kernels/replays — an absent preview is NOT an
            // empty output.
            let tool = ToolView(
                key: "live:" + id,
                callId: callId,
                name: name,
                argumentsPreview: args + (truncated ? "…" : ""),
                detail: nil,
                resultPreview: outputPreview?.text,
                resultIsError: outputPreview != nil && outcome.map { knownFailureOutcomes.contains($0) } ?? false,
                resultTruncated: outputPreview?.truncated ?? false,
                running: running,
                outcome: outcome,
                elapsedMs: elapsedMs,
                outputChars: outputChars,
                live: true,
                readOnly: readOnlyTools.contains(name),
                taskId: taskId)
            if let taskId, delegations.contains(name), !delegationFailed(tool) {
                return .delegation(key: "live:" + id, taskId: taskId, tool: tool)
            }
            return .tool(key: "live:" + id, tool: tool)
        case let .event(id, _, kind, payload):
            // User-facing facts only; protocol noise stays out of the chat.
            switch kind {
            case "turn/stopRequested":
                return .system(key: "live:" + id, tone: "info", text: "已请求停止", detail: nil)
            case "worker/failed":
                let taskId = payload?["taskId"]?.string ?? ""
                return .system(key: "live:" + id, tone: "error",
                               text: "worker \(taskId) 失败", detail: payload?["error"]?.string)
            case "worker/finished":
                let taskId = payload?["taskId"]?.string ?? ""
                return .system(key: "live:" + id, tone: "info",
                               text: "worker \(taskId) 已完成", detail: nil)
            case "turn/finished":
                let outcome = payload?["outcome"]?.string ?? ""
                // outcomeLabel along desktop store/timeline: the real
                // wire outcomes, never just "回合结束" (errata §2).
                let label: String
                let tone: String
                switch outcome {
                case "completed": label = "回合完成"; tone = "info"
                case "stoppedByUser": label = "已停止（用户停止）"; tone = "warning"
                case "refused": label = "模型拒绝回答"; tone = "warning"
                case "modelFailed": label = "模型调用失败"; tone = "error"
                case "contextFailed": label = "上下文构建失败"; tone = "error"
                case "stepLimitExceeded": label = "达到步数上限"; tone = "error"
                case "failed": label = "回合失败"; tone = "error"
                case "fatal": label = "回合宿主失败，会话不能继续"; tone = "error"
                default: label = outcome.isEmpty ? "回合结束" : "回合结束（\(outcome)）"; tone = "info"
                }
                var facts: [String] = []
                if let steps = payload?["stepsUsed"]?.number { facts.append("步数：\(Int(steps))") }
                if let ms = payload?["elapsedMs"]?.number {
                    facts.append(ms < 1000 ? "\(Int(ms))ms" : String(format: "%.1fs", ms / 1000))
                }
                if let stopCause = payload?["stopCause"]?.string {
                    facts.append(stopCause == "gracefulExit" ? "优雅退出" : "手动停止")
                }
                if let unconfirmed = payload?["unconfirmedWorkers"]?.number, unconfirmed > 0 {
                    facts.append("未确认结束的 worker 数：\(Int(unconfirmed))")
                }
                let text = facts.isEmpty ? label : "\(label) · \(facts.joined(separator: " · "))"
                let error = payload?["error"]?.string ?? payload?["traceError"]?.string
                return .system(key: "live:" + id, tone: tone, text: text, detail: error)
            default:
                return nil
            }
        }
    }

    public static func streamRow(id: String, kind: String, text: String) -> DisplayRow {
        if kind == "reasoning" || kind == "thinking" {
            return .thinking(key: "stream:" + id, text: text, streaming: true)
        }
        if kind == "refusal" { return .refusal(key: "stream:" + id, text: text) }
        return .assistant(key: "stream:" + id, text: text, streaming: true)
    }

    /// Consecutive read-only tool rows become one group. Thinking between
    /// two read-only calls joins the group instead of splitting it — the
    /// exact desktop rule.
    public static func groupTools(_ rows: [DisplayRow]) -> [DisplayRow] {
        var out: [DisplayRow] = []
        var run: [DisplayRow] = []
        var thinking: [DisplayRow] = []

        func flush() {
            let tools = run.compactMap { row -> ToolView? in
                if case let .tool(_, tool) = row { return tool }
                return nil
            }
            if tools.count >= 2, let first = run.first {
                out.append(.toolGroup(key: "g:" + first.key, tools: tools, rows: run))
            } else {
                out.append(contentsOf: run)
            }
            out.append(contentsOf: thinking)
            run = []
            thinking = []
        }

        for row in rows {
            if case let .tool(_, tool) = row, tool.readOnly {
                run.append(contentsOf: thinking)
                thinking = []
                run.append(row)
                continue
            }
            switch row {
            case .thinking, .hiddenReasoning:
                if !run.isEmpty {
                    thinking.append(row)
                    continue
                }
            default:
                break
            }
            flush()
            out.append(row)
        }
        flush()
        return out
    }

    /// Rows of the running turn whose content already persisted must not
    /// render twice (iphone-active-history-overlap-1127). Identity, never
    /// text: a live text row carries the SOURCE message id of the record
    /// its producer committed (`message/completed.sourceMessageId`,
    /// snapshot partials, the turn's input as `beforeMessageId + 1`).
    /// A row drops only when a history row of a COMPATIBLE kind carries
    /// the same id — a `.user` row never proves an assistant answer and
    /// vice versa (same-id reuse after an undo must not erase content).
    /// Streaming and unconfirmed rows are NEVER dropped regardless of
    /// provenance. Only rows proven STRICTLY OLDER than the oldest row of
    /// the loaded window are re-inserted ahead of the history rows (the
    /// newest page provably cut them off); every other kept row —
    /// including completed rows newer than the window and any row when
    /// the window is empty — stays in its exact live position. The live
    /// sequence never reorders.
    ///
    /// Live tool rows that history already shows move INTO the history
    /// row's position: a persisted result is terminal and always wins
    /// over late live state; only when history has no result yet does
    /// live running/outcome/elapsed/chars fill in — a finished worker
    /// never regresses to 启动中 and never duplicates either.
    public static func displayRows(_ chatRows: [AppModel.ChatRow], historyTruncated: Bool = false,
                                   elapsedByCall: [String: UInt64]? = nil,
                                   activeTurnRunning: Bool = false,
                                   activeTurnBeforeMessageId: UInt64? = nil) -> [DisplayRow] {
        // Message ids per compatible role and tool call ids the loaded
        // history already shows.
        var userIds: Set<UInt64> = []
        var assistantIds: Set<UInt64> = []
        var thinkingIds: Set<UInt64> = []
        var historyCallIds: Set<String> = []
        // The window's oldest persisted id per the continuous-paging
        // contract: any live row whose proven source is strictly OLDER is
        // a row the newest page cut off and belongs ahead of the window.
        // Tracked from the real Wire row ids — never display keys.
        var windowFirst: UInt64?
        for row in chatRows {
            if case let .history(history, _) = row {
                switch history {
                case let .user(id, _): userIds.insert(id)
                case let .assistantText(id, _): assistantIds.insert(id)
                case let .thinking(id, _): thinkingIds.insert(id)
                case let .hiddenReasoning(id): thinkingIds.insert(id)
                default: break
                }
                if let id = history.messageId,
                   windowFirst.map({ id < $0 }) ?? true {
                    windowFirst = id
                }
                if case let .toolCall(_, callId, _, _, _, _) = history {
                    historyCallIds.insert(callId)
                }
            }
        }
        // Newest live state per tool call id (durable updates are ordered;
        // the TimelineItem carries the callId itself — never parse the id).
        var liveTools: [String: SyncEngine.TimelineItem] = [:]
        for row in chatRows {
            if case let .live(item) = row,
               case let .tool(_, _, callId, _, _, _, _, _, _, _, _, _) = item {
                liveTools[callId] = item
            }
        }

        /// The persisted result is terminal: when the history row already
        /// carries one, nothing live may paint over it (a late `started`
        /// must not regress a finished call to 启动中). Only a resultless
        /// history row takes the live state — outcome/elapsed/chars fill
        /// in, and once live proves completion the row stops spinning.
        func overlay(_ base: ToolView, _ item: SyncEngine.TimelineItem) -> ToolView {
            guard case let .tool(_, _, _, _, _, _, running, outcome, elapsedMs, outputChars, taskId, outputPreview) = item
            else { return base }
            var merged = base
            if taskId != nil { merged.taskId = taskId }
            merged.live = false
            if base.resultPreview != nil {
                // Terminal persisted truth: keep running=false as stored —
                // but the elapsed time the live finish carried is a fact
                // history never holds, so it fills the row regardless.
                if merged.elapsedMs == nil, let elapsedMs { merged.elapsedMs = elapsedMs }
                return merged
            }
            if outcome != nil { merged.outcome = outcome }
            if elapsedMs != nil { merged.elapsedMs = elapsedMs }
            if outputChars != nil { merged.outputChars = outputChars }
            // A resultless history row whose finish event arrives while
            // the row is visible gains the live preview; the persisted
            // result stays terminal and is never painted over.
            if let outputPreview {
                merged.resultPreview = outputPreview.text
                merged.resultTruncated = outputPreview.truncated
                merged.resultIsError = outcome.map { knownFailureOutcomes.contains($0) } ?? false
            }
            merged.running = outcome == nil && running
            return merged
        }

        /// Overlaying live state never resurrects a failure as a card:
        /// the merged row follows the SAME terminal classification as a
        /// freshly built row — a failed delegation is the error tool row.
        func mergedToolRow(_ key: String, _ tool: ToolView, _ live: SyncEngine.TimelineItem, taskId: String?) -> DisplayRow {
            let merged = overlay(tool, live)
            if merged.taskId != nil || taskId != nil,
               delegations.contains(merged.name),
               !delegationFailed(merged) {
                return .delegation(key: key, taskId: merged.taskId ?? taskId ?? "", tool: merged)
            }
            return .tool(key: key, tool: merged)
        }

        func mergedHistoryRow(_ key: String, _ row: Wire.HistoryRow) -> DisplayRow {
            // Running evidence for a resultless history row: its message
            // id is beyond the boundary the current turn was claimed at —
            // it belongs to THIS turn, not to an earlier finished one.
            // An UNKNOWN boundary (kernels before the field) proves
            // nothing — never an excuse to spin rows of earlier turns.
            // Only an explicit boundary can place a row inside the turn.
            let inTurn: Bool = {
                guard activeTurnRunning, let id = row.messageId,
                      let boundary = activeTurnBeforeMessageId else { return false }
                return id > boundary
            }()
            guard case let .toolCall(_, callId, _, _, _, _) = row,
                  let live = liveTools[callId]
            else { return historyRow(key, row, elapsedByCall: elapsedByCall, resultlessRuns: inTurn) }
            switch historyRow(key, row, elapsedByCall: elapsedByCall, resultlessRuns: inTurn) {
            case let .tool(dkey, tool):
                // A failed delegation already built as the tool row stays
                // the tool row; the overlay can never turn it into a card.
                if tool.taskId != nil, delegations.contains(tool.name) {
                    return mergedToolRow(dkey, tool, live, taskId: tool.taskId)
                }
                return .tool(key: dkey, tool: overlay(tool, live))
            case let .delegation(dkey, taskId, tool):
                return mergedToolRow(dkey, tool, live, taskId: taskId)
            default:
                return historyRow(key, row, elapsedByCall: elapsedByCall, resultlessRuns: inTurn)
            }
        }

        /// The proving history id set for one live kind: a row may only
        /// be consumed by a record whose visible rows include a
        /// compatible one. Refusals project as assistant text in
        /// history; reasoning as thinking or hiddenReasoning.
        func provingIds(for kind: String) -> Set<UInt64> {
            switch kind {
            case "user": return userIds
            case "reasoning": return thinkingIds
            default: return assistantIds
            }
        }

        /// Live text rows stay in their live position unless they are
        /// PROVEN persisted older than the whole loaded window — only
        /// then are they missing page content and lead the transcript.
        /// A row matching a compatible history row drops; everything
        /// else — completed-but-newer-than-the-window rows, rows of an
        /// empty or absent window, streaming and unconfirmed rows — keeps
        /// its exact live position. Nothing reorders the live sequence.
        var leading: [DisplayRow] = []
        var tail: [DisplayRow] = []
        var rows: [DisplayRow] = []
        for row in chatRows {
            switch row {
            case let .history(history, key):
                rows.append(mergedHistoryRow("hist:" + key, history))
            case let .live(item):
                if case let .text(_, _, kind, _, streaming, unconfirmed, source) = item {
                    if streaming || unconfirmed {
                        if let rendered = liveRow(item) { tail.append(rendered) }
                        continue
                    }
                    if let source, provingIds(for: kind).contains(source) {
                        continue
                    }
                    guard let rendered = liveRow(item) else { continue }
                    if let source,
                       let first = windowFirst,
                       source < first {
                        // Strictly older than the oldest row of the
                        // window: the newest page provably cut it off.
                        leading.append(rendered)
                        continue
                    }
                    tail.append(rendered)
                    continue
                }
                // Tool rows: drop when the same call is already a history
                // row — the history row above carries the overlaid state.
                if case let .tool(_, _, callId, _, _, _, _, _, _, _, _, _) = item,
                   historyCallIds.contains(callId) {
                    continue
                }
                if let rendered = liveRow(item) { tail.append(rendered) }
            case let .stream(id, kind, text):
                tail.append(streamRow(id: id, kind: kind, text: text))
            }
        }
        return groupTools(attributeDelegations(leading + rows + tail))
    }

    /// Live worker state of a task is shown on one row only when
    /// attribution is proven — never borrowed on suspicion. The proof
    /// rests on the server-side invariant (src/tool/work_agent.rs):
    /// Queued goes out only after create_pending succeeded and ids are
    /// never reused for real entries, so at most ONE worker entry can
    /// exist per id — the phone's workers store is a taskId-keyed
    /// dictionary, so duplicate live entries are impossible by
    /// construction. Attribution therefore needs exactly two checks:
    /// the row is still open (no per-call terminal result of its own),
    /// and it is the ONLY open delegation row of its task — concurrent
    /// open calls of one id are ambiguous, whichever races is invisible.
    /// Failed plain tool rows of the same id no longer block
    /// attribution: they are per-call evidence of a dead call, and the
    /// single worker entry provably belongs to the still-open row.
    public static func attributeDelegations(_ rows: [DisplayRow]) -> [DisplayRow] {
        var openCounts: [String: Int] = [:]
        for row in rows {
            guard case let .delegation(_, taskId, tool) = row,
                  delegationOpen(tool)
            else { continue }
            openCounts[taskId, default: 0] += 1
        }
        return rows.map { row in
            guard case let .delegation(key, taskId, tool) = row,
                  delegationOpen(tool),
                  openCounts[taskId] == 1
            else { return row }
            var attributed = tool
            attributed.workerAttributed = true
            return .delegation(key: key, taskId: taskId, tool: attributed)
        }
    }
}
