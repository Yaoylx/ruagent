import SwiftUI
import RuagentCore

/// Chat rows aligned with desktop/src/ui/transcript/Rows.tsx. Assistant
/// text is not boxed; only user text uses the tile-hover bubble.
public struct DisplayRowView: View {
    public let row: RowsReducer.DisplayRow
    /// Live worker activity + question counts for delegation cards; the
    /// chat passes the engine's data, previews pass fixtures.
    public var workerState: String? = nil
    public var workerLatest: String? = nil
    public var workerQuestions: Int = 0
    /// Task-record fields from `worker/list` for delegation cards.
    public var workerProfile: String? = nil
    public var workerCreatedAtMs: Int64? = nil
    /// The cached worker/list status for THIS task — reaches the
    /// card even when the call preview is truncated and nothing is
    /// live, because the cache never depended on the preview.
    public var workerListStatus: String? = nil
    /// Tap-to-open: the chat wires this to the Workers panel + selection.
    public var openWorker: ((String, String?) -> Void)? = nil
    /// Cross-page tool-group expansion memory (§8.3): a prepend that
    /// rebuilds a group around an earlier member changes its key —
    /// expansion state keyed by member overlap survives the re-key.
    public var expansionMemory: GroupExpansionMemory? = nil
    @Environment(\.colorScheme) private var scheme

    public init(row: RowsReducer.DisplayRow,
                workerState: String? = nil,
                workerLatest: String? = nil,
                workerQuestions: Int = 0,
                workerProfile: String? = nil,
                workerCreatedAtMs: Int64? = nil,
                workerListStatus: String? = nil,
                openWorker: ((String, String?) -> Void)? = nil,
                expansionMemory: GroupExpansionMemory? = nil) {
        self.row = row
        self.workerState = workerState
        self.workerLatest = workerLatest
        self.workerQuestions = workerQuestions
        self.workerProfile = workerProfile
        self.workerCreatedAtMs = workerCreatedAtMs
        self.workerListStatus = workerListStatus
        self.openWorker = openWorker
        self.expansionMemory = expansionMemory
    }

    public var body: some View {
        switch row {
        case let .user(key, text): UserRow(key: key, text: text)
        case let .assistant(_, text, streaming): AssistantRow(text: text, streaming: streaming)
        case let .unconfirmed(_, text, thinking):
            // Static unconfirmed fragment: the text stays visible (never
            // silently dropped) under an explicit 未确认 marker — it is
            // NOT a completed answer, and it converges only when
            // authoritative history covers its turn range.
            VStack(alignment: .leading, spacing: 4) {
                Text("未确认片段——模型回答未完整送达")
                    .font(.system(size: ThemeFont.xs))
                    .foregroundStyle(DSTheme.warning(scheme))
                if thinking {
                    ThinkingRow(text: text, streaming: false)
                } else {
                    AssistantRow(text: text, streaming: false)
                }
            }
        case let .thinking(_, text, streaming): ThinkingRow(text: text, streaming: streaming)
        case .hiddenReasoning:
            Text("（隐藏的推理内容）")
                .font(.system(size: ThemeFont.sm))
                .foregroundStyle(DSTheme.ink4(scheme))
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.vertical, 4)
        case let .refusal(_, text):
            SystemRow(tone: "warning", text: "模型拒绝回答", detail: text)
        case let .tool(_, tool): ToolLine(tool: tool)
        case let .toolGroup(_, tools, rows): ToolGroupView(tools: tools, rows: rows, expansionMemory: expansionMemory)
        case let .delegation(_, taskId, tool):
            DelegationCard(taskId: taskId, tool: tool,
                           state: workerState, latest: workerLatest,
                           questions: workerQuestions,
                           profile: workerProfile, createdAtMs: workerCreatedAtMs,
                           listStatus: workerListStatus,
                           open: openWorker)
        case let .system(_, tone, text, detail): SystemRow(tone: tone, text: text, detail: detail)
        case let .streamSystem(_, text): SystemRow(tone: "info", text: text, detail: nil)
        }
    }
}

private enum ThemeFont {
    static let xs = DSTheme.Font.xs
    static let sm = DSTheme.Font.sm
    static let base = DSTheme.Font.base
}

/// Desktop UserRow: right aligned, max 80%, rounded-lg, bg-tile-hover,
/// px-3.5/py-2, base chat leading, pre-wrap.
struct UserRow: View {
    /// Stable row key for test targeting; empty in ad-hoc previews.
    var key: String = ""
    let text: String
    @Environment(\.colorScheme) private var scheme
    /// Width of the row measured WITHOUT owning its height: the probe
    /// sits in a horizontal overlay and reports through a preference.
    @State private var rowWidth: CGFloat = 0
    /// The text's OWN unwrapped width, measured by a hidden horizontal
    /// replica — the honest "hug the content" input. `.frame(maxWidth:)`
    /// alone expands the bubble to the cap; an exact width frame does
    /// not, so the cap is min(ideal+padding, 80%).
    @State private var textIdealWidth: CGFloat = 0

    /// Horizontal padding inside the bubble (px-3.5 → 14 each side).
    private var horizontalPadding: CGFloat { 28 }

    private var bubbleWidth: CGFloat? {
        guard rowWidth > 0, textIdealWidth > 0 else { return nil }
        return min(textIdealWidth + horizontalPadding, rowWidth * 0.8)
    }

    var body: some View {
        // Desktop UserRow: the row is the full width, the bubble is
        // justify-end with max-w-[80%]. The width is an EXACT frame on
        // the background/rounded bubble container itself (padding
        // inside the cap, like the desktop px-3.5 inside max-w), and
        // every measurement is horizontal-only — never a root
        // GeometryReader in the vertical axis, which inside the chat's
        // LazyVStack collapsed to zero height and overlapped rows. The
        // Text decides the height; there is no fixed height anywhere.
        HStack(alignment: .top, spacing: 0) {
            Spacer(minLength: 0)
            Text(text)
                .font(.system(size: ThemeFont.base))
                .lineSpacing(DSTheme.Font.chatSpacing)
                .foregroundStyle(DSTheme.ink(scheme))
                .multilineTextAlignment(.leading)
                .padding(.horizontal, 14)
                .padding(.vertical, 8)
                .frame(width: bubbleWidth, alignment: .trailing)
                .background(DSTheme.tileHover(scheme))
                .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.lg))
                .textSelection(.enabled)
                // The BUBBLE is the accessibility element (not the row):
                // VoiceOver reads the full message, UI tests measure the
                // bubble's own frame — its edges, not the row's.
                .accessibilityElement(children: .ignore)
                .accessibilityLabel("我：\(text)")
                .accessibilityIdentifier(key.isEmpty
                    ? "user-bubble" : "user-bubble-\(key)")
        }
        .overlay(alignment: .leading) {
            // Width-only probes: the GeometryReader reads the row's real
            // width horizontally; the invisible Text replica lays itself
            // out in the same unconstrained horizontal space and reports
            // its own unwrapped width. Both are height 0 / hidden so
            // they participate in nothing vertical.
            GeometryReader { geo in
                Color.clear.preference(key: UserRowWidthKey.self, value: geo.size.width)
                Text(text)
                    .font(.system(size: ThemeFont.base))
                    .fixedSize(horizontal: true, vertical: false)
                    .opacity(0)
                    .allowsHitTesting(false)
                    .accessibilityHidden(true)
                    .background(
                        GeometryReader { inner in
                            Color.clear.preference(
                                key: UserRowTextWidthKey.self,
                                value: inner.size.width)
                        }
                    )
            }
            .frame(height: 0)
            .hidden()
            .accessibilityHidden(true)
        }
        .onPreferenceChange(UserRowWidthKey.self) { value in
            if value > 0, value != rowWidth { rowWidth = value }
        }
        .onPreferenceChange(UserRowTextWidthKey.self) { value in
            if value > 0, value != textIdealWidth { textIdealWidth = value }
        }
        .frame(maxWidth: .infinity, alignment: .trailing)
        .padding(.vertical, 8)
    }
}

private struct UserRowWidthKey: PreferenceKey {
    static let defaultValue: CGFloat = 0
    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) {
        value = max(value, nextValue())
    }
}

private struct UserRowTextWidthKey: PreferenceKey {
    static let defaultValue: CGFloat = 0
    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) {
        value = max(value, nextValue())
    }
}

struct AssistantRow: View {
    let text: String
    let streaming: Bool
    var body: some View {
        MarkdownText(text, streaming: streaming)
            .padding(.vertical, 8)
            .frame(maxWidth: .infinity, alignment: .leading)
            .accessibilityLabel("助手：\(text)")
    }
}

/// Desktop ThinkingRow: collapsed disclosure with brain icon; streaming
/// title changes to 思考中….
struct ThinkingRow: View {
    let text: String
    let streaming: Bool
    @State private var open = false
    @Environment(\.colorScheme) private var scheme
    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Button { open.toggle() } label: {
                HStack(spacing: 6) {
                    Image(systemName: "brain")
                        .font(.system(size: 13))
                    Text(streaming ? "思考中…" : "思考")
                        .font(.system(size: ThemeFont.sm))
                    Image(systemName: "chevron.right")
                        .font(.system(size: 11))
                        .rotationEffect(.degrees(open ? 90 : 0))
                }
                .foregroundStyle(DSTheme.ink3(scheme))
                .frame(minHeight: 44, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityHint(open ? "收起思考内容" : "展开思考内容")
            if open {
                HStack(spacing: 0) {
                    Rectangle()
                        .fill(DSTheme.lineStrong(scheme))
                        .frame(width: 2)
                    MarkdownText(text, streaming: streaming)
                        .font(.system(size: ThemeFont.sm))
                        .foregroundStyle(DSTheme.ink3(scheme))
                        .padding(.leading, 12)
                }
            }
        }
        .padding(.vertical, 4)
    }
}

struct SystemRow: View {
    let tone: String
    let text: String
    let detail: String?
    @State private var open = false
    @Environment(\.colorScheme) private var scheme

    private var color: Color {
        tone == "error" ? DSTheme.error(scheme) : tone == "warning" ? DSTheme.warning(scheme) : DSTheme.ink3(scheme)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            if detail?.isEmpty == false {
                Button { open.toggle() } label: {
                    HStack(spacing: 6) {
                        Text(text)
                        Image(systemName: "chevron.right")
                            .font(.system(size: 11))
                            .rotationEffect(.degrees(open ? 90 : 0))
                    }
                    .font(.system(size: ThemeFont.sm))
                    .foregroundStyle(color)
                    .frame(minHeight: 44, alignment: .leading)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                if open { DetailPre(text: detail ?? "", error: tone == "error") }
            } else {
                Text(text)
                    .font(.system(size: ThemeFont.sm))
                    .foregroundStyle(color)
                    .textSelection(.enabled)
            }
        }
        .padding(.vertical, 6)
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

struct DetailPre: View {
    let text: String
    var error = false
    @Environment(\.colorScheme) private var scheme
    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            Text(text)
                .font(.system(size: ThemeFont.xs, design: .monospaced))
                .lineSpacing(DSTheme.Font.xs * 0.55)
                .foregroundStyle(error ? DSTheme.error(scheme) : DSTheme.ink2(scheme))
                .textSelection(.enabled)
                .padding(10)
        }
        .background(DSTheme.codeBg(scheme))
        .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.sm))
    }
}

private let toolOutcome: [String: String] = [
    "invalidArguments": "参数无效",
    "executionFailed": "执行失败",
    "unknownTool": "未知工具",
    "denied:": "被拒绝",
    "denied": "被拒绝",
    "stopped": "已停止，没有执行",
    "abandoned": "已在后台放弃，结果未保存",
    "unfinished": "未结束",
]

private func durationText(_ ms: UInt64) -> String {
    if ms < 1000 { return "\(ms)ms" }
    if ms < 60_000 { return String(format: "%.1fs", Double(ms) / 1000) }
    return "\(ms / 60_000)m \((ms % 60_000) / 1000)s"
}

/// Desktop ToolLine: height 28, radius-xs, ink-3, wrench/chevron,
/// arguments preview, spinner or outcome/duration. Expanded detail and
/// result are full-height pre blocks with copy enabled.
struct ToolLine: View {
    let tool: RowsReducer.ToolView
    @State private var open = false
    @Environment(\.colorScheme) private var scheme

    private var state: (text: String, color: Color)? {
        if tool.running { return nil }
        if let outcome = tool.outcome, outcome != "succeeded" {
            return (toolOutcome[outcome] ?? outcome, DSTheme.error(scheme))
        }
        if tool.resultIsError { return ("出错", DSTheme.error(scheme)) }
        if let elapsed = tool.elapsedMs { return (durationText(elapsed), DSTheme.ink4(scheme)) }
        return nil
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Button { open.toggle() } label: {
                HStack(spacing: 8) {
                    Image(systemName: "chevron.right")
                        .font(.system(size: 12))
                        .rotationEffect(.degrees(open ? 90 : 0))
                    Text(tool.name)
                        .font(.system(size: ThemeFont.sm, weight: .medium))
                        .foregroundStyle(DSTheme.ink2(scheme))
                        .lineLimit(1)
                    if !tool.argumentsPreview.isEmpty {
                        Text(tool.argumentsPreview)
                            .font(.system(size: ThemeFont.xs, design: .monospaced))
                            .foregroundStyle(DSTheme.ink4(scheme))
                            .lineLimit(1)
                            .truncationMode(.tail)
                            .layoutPriority(-1)
                    }
                    Spacer(minLength: 4)
                    if tool.running {
                        ProgressView()
                            .controlSize(.small)
                    } else if let state {
                        Text(state.text)
                            .font(.system(size: ThemeFont.xs))
                            .foregroundStyle(state.color)
                    }
                }
                .padding(.horizontal, 6)
                .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
                .background(open ? DSTheme.tile(scheme) : .clear)
                .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.xs))
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel("工具 \(tool.name)")
            .accessibilityHint(open ? "收起工具详情" : "展开工具详情")
            .accessibilityIdentifier("tool-row-\(tool.callId)")

            if open {
                VStack(alignment: .leading, spacing: 6) {
                    DetailPre(text: tool.detail ?? tool.argumentsPreview)
                        .accessibilityIdentifier("tool-detail-\(tool.callId)")
                    if let result = tool.resultPreview {
                        if result.isEmpty {
                            // A present result with empty text is a
                            // genuinely empty output — distinguishable
                            // from an absent preview.
                            Text("（无输出）")
                                .font(.system(size: ThemeFont.xs))
                                .foregroundStyle(DSTheme.ink4(scheme))
                        } else {
                            DetailPre(
                                text: result + (tool.resultTruncated ? "\n…（结果已截断）" : ""),
                                error: tool.resultIsError)
                                .accessibilityIdentifier("tool-result-\(tool.callId)")
                        }
                    } else if !tool.running && tool.live {
                        Text("结果在回合结束后从历史读取")
                            .font(.system(size: ThemeFont.xs))
                            .foregroundStyle(DSTheme.ink4(scheme))
                    }
                }
                .padding(.leading, 24)
                .padding(.bottom, 8)
            }
        }
    }
}

/// Desktop ToolGroup: consecutive read-only tools, groups up to four open
/// by default; the thinking rows inside stay inside the expanded group.
struct ToolGroupView: View {
    let tools: [RowsReducer.ToolView]
    let rows: [RowsReducer.DisplayRow]
    let expansionMemory: GroupExpansionMemory?
    /// Local open state — the truth while the group keeps its identity.
    /// When a memory exists the state is also written there keyed by
    /// the MEMBER set, so a cross-page re-key rebuilds the group with
    /// the expansion the user actually had (§8.3: 改键时成员和展开状
    /// 态都保留).
    @State private var open: Bool
    @Environment(\.colorScheme) private var scheme

    init(tools: [RowsReducer.ToolView], rows: [RowsReducer.DisplayRow],
         expansionMemory: GroupExpansionMemory? = nil) {
        self.tools = tools
        self.rows = rows
        self.expansionMemory = expansionMemory
        let memberKeys = rows.map(\.key)
        let resolved = expansionMemory?
            .isOpen(members: memberKeys, defaultOpen: tools.count <= 4)
            ?? (tools.count <= 4)
        _open = State(initialValue: resolved)
        // The EFFECTIVE state is remembered even without a user toggle:
        // a 4-member group the user is reading expanded must still be
        // expanded after a prepend rebuilds it into a 5-member group —
        // its member-count default would otherwise collapse it. This is
        // bookkeeping (`rememberOpen`), never a user toggle — it must
        // not arm the layout-noise window (§8.3 r5).
        expansionMemory?.rememberOpen(resolved, members: memberKeys)
    }

    private func toggleOpen() {
        open.toggle()
        expansionMemory?.setOpen(open, members: rows.map(\.key))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Button { toggleOpen() } label: {
                HStack(spacing: 8) {
                    Image(systemName: "chevron.right")
                        .font(.system(size: 12))
                        .rotationEffect(.degrees(open ? 90 : 0))
                    Image(systemName: "wrench")
                        .font(.system(size: 13))
                    Text("只读工具 × \(tools.count)")
                        .font(.system(size: ThemeFont.sm, weight: .medium))
                    Spacer()
                    if tools.contains(where: \.running) {
                        ProgressView().controlSize(.small)
                    }
                }
                .foregroundStyle(DSTheme.ink3(scheme))
                .padding(.horizontal, 6)
                .frame(minHeight: 44)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityHint(open ? "收起工具组" : "展开工具组")
            .accessibilityIdentifier("tool-group-toggle")
            if open {
                VStack(alignment: .leading, spacing: 2) {
                    ForEach(rows) { row in
                        if let probe = expansionMemory?.measureMembers?(row.key) {
                            DisplayRowView(row: row, expansionMemory: expansionMemory)
                                // Expanded members measure their own
                                // frames keyed by MEMBER key — capture
                                // refines a group binding into the exact
                                // member being read, and the correction
                                // uses that member's live position (§8.3).
                                .background(probe)
                        } else {
                            DisplayRowView(row: row, expansionMemory: expansionMemory)
                        }
                    }
                }
                .padding(.leading, 16)
            }
        }
        .padding(.vertical, 4)
    }
}

/// Pure per-call evidence rules of the delegation card, unit-testable
/// without a render tree; DelegationCard reads exactly these — never a
/// copy.
enum DelegationEvidence {
    /// The state label from per-call facts only: terminal rows say what
    /// the call itself proves; an open row is 运行中 only while the call
    /// is actually active, and an orphan open row (idle session, no live
    /// row, no running worker) is 未记录结果 — never spinning.
    static func stateLabel(terminal: Bool, resultStatus: String?,
                           callActive: Bool, workerState: String?) -> String {
        if terminal {
            switch resultStatus {
            case "completed": return "worker 已完成"
            case "needs_review": return "需要审查"
            case "failed": return "worker 失败"
            default: return "调用已返回"
            }
        }
        if !callActive { return "未记录结果" }
        switch workerState {
        case "running", "working": return "运行中"
        case "queued": return "排队中"
        case "waiting for your input": return "等你回答"
        default: return "运行中"
        }
    }

    /// The profile from the call's OWN complete arguments; a truncated
    /// preview never parses, so nothing is fabricated. The history row's
    /// full detail parses first (desktop rows.ts reads `detail` for
    /// persisted calls); the live preview is the fallback — often
    /// truncated mid-JSON, in which case it simply yields nothing.
    static func argumentsProfile(of tool: RowsReducer.ToolView) -> String? {
        for raw in [tool.detail, tool.argumentsPreview].compactMap({ $0 }) {
            if let data = raw.data(using: .utf8),
               let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
               let profile = body["worker_profile"] as? String {
                return profile
            }
        }
        return nil
    }
}

/// Desktop DelegationCard content: the profile, the task, its state, the
/// elapsed clock, the latest live activity line and the pending question
/// count. One tap jumps into the Workers panel with this task selected
/// (errata §2) — the card itself is not a raw-arguments disclosure
/// anymore.
struct DelegationCard: View {
    let taskId: String
    let tool: RowsReducer.ToolView
    var state: String? = nil
    var latest: String? = nil
    var questions: Int = 0
    /// The task record's profile/creation time from `worker/list` — the
    /// fallback for the truncated live arguments preview and for resume
    /// calls, which carry no worker_profile argument at all.
    var profile: String? = nil
    var createdAtMs: Int64? = nil
    /// The cached worker/list status — terminal evidence surviving
    /// truncated previews and dead engines alike.
    var listStatus: String? = nil
    var open: ((String, String?) -> Void)? = nil
    @Environment(\.colorScheme) private var scheme

    /// The worker status out of THIS call's own complete result body
    /// (worker.status serialized in src/worker.rs). A truncated or
    /// non-JSON preview proves nothing — the status is unknown, never
    /// guessed.
    private var resultStatus: String? {
        guard let preview = tool.resultPreview, !tool.resultTruncated,
              let data = preview.data(using: .utf8),
              let body = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let worker = body["worker"] as? [String: Any],
              let status = worker["status"] as? String
        else { return nil }
        return status
    }

    /// The profile from the call's OWN complete arguments; a truncated
    /// preview never parses, so nothing is fabricated. The history row's
    /// full detail parses first (desktop rows.ts reads `detail` for
    /// persisted calls); the live preview is the fallback — often
    /// truncated mid-JSON, in which case it simply yields nothing.
    private var argumentsProfile: String? {
        DelegationEvidence.argumentsProfile(of: tool)
    }

    private var profileTitle: String {
        argumentsProfile ?? profile ?? "worker"
    }

    private var terminal: Bool { tool.resultPreview != nil || tool.outcome != nil }

    /// True while the worker itself is live — the phone's running-state
    /// vocabulary matches the kernel projection's exactly.
    private var workerRunning: Bool {
        guard let state else { return false }
        return ["queued", "running", "working", "waiting for your input"].contains(state)
    }

    /// Per-call evidence first: a terminal row says what the call itself
    /// proves — the worker's own completed/needs-review/failed status
    /// when the full result body is available, otherwise the honest
    /// 调用已返回 (the call returned, which is NOT the worker task being
    /// completed). Live worker states only while the worker runs; a
    /// terminal worker entry never repaints an open call as finished.
    /// An open row is 运行中 only while the call is actually active
    /// (live row, mid-turn session, or a running worker); an open row in
    /// an idle session is an orphan — 未记录结果, never spinning.
    // Per-row truth only: `tool.running` is computed in the reducer
    // from current-turn evidence (live rows or the turn boundary) —
    // never from the session being busy with ANOTHER turn.
    private var callActive: Bool {
        tool.running || workerRunning
    }

    private var stateLabel: String {
        DelegationEvidence.stateLabel(
            terminal: terminal, resultStatus: resultStatus,
            callActive: callActive, workerState: state)
    }
    private var stateColor: Color {
        if resultStatus == "failed" { return DSTheme.error(scheme) }
        if resultStatus != nil, terminal { return DSTheme.success(scheme) }
        if state == "waiting for your input" { return DSTheme.warning(scheme) }
        return DSTheme.ink4(scheme)
    }

    var body: some View {
        Button {
            // 可信 parsed status 优先, then live, then the cached
            // list — the production selection the fullscreen itself
            // documents, so every source opens with the same evidence.
            open?(taskId, WorkerFullscreenOverlay.cardStatusHint(
                parsedResultStatus: resultStatus, liveState: state,
                cachedListStatus: listStatus))
        } label: {
            VStack(alignment: .leading, spacing: 4) {
                HStack(spacing: 8) {
                    Image(systemName: "person.2")
                        .foregroundStyle(DSTheme.ink3(scheme))
                    Text("\(tool.name == "resume_work_agent" ? "继续" : "委派给") \(profileTitle)")
                        .font(.system(size: ThemeFont.sm, weight: .semibold))
                        .foregroundStyle(DSTheme.ink2(scheme))
                        .lineLimit(1)
                    Text(stateLabel)
                        .font(.system(size: ThemeFont.xs))
                        .foregroundStyle(stateColor)
                    if questions > 0 {
                        Text("提问数：\(questions)")
                            .font(.system(size: ThemeFont.xs))
                            .foregroundStyle(DSTheme.warning(scheme))
                    }
                    Spacer()
                    if !terminal, callActive, workerRunning, let createdAtMs {
                        // The ticking clock drives itself: elapsed grows
                        // every second instead of freezing at whatever
                        // instant the last worker event arrived.
                        TimelineView(.periodic(from: .now, by: 1)) { context in
                            let elapsed = max(0, context.date.timeIntervalSince1970 * 1000 - Double(createdAtMs))
                            Text(durationText(UInt64(elapsed)))
                                .font(.system(size: ThemeFont.xs))
                                .foregroundStyle(DSTheme.ink4(scheme))
                        }
                    } else if let elapsed = tool.elapsedMs {
                        Text(durationText(elapsed))
                            .font(.system(size: ThemeFont.xs))
                            .foregroundStyle(DSTheme.ink4(scheme))
                    }
                    if open != nil {
                        Image(systemName: "chevron.right")
                            .font(.system(size: 12))
                            .foregroundStyle(DSTheme.ink4(scheme))
                    }
                }
                Text(taskId)
                    .font(.system(size: ThemeFont.xs, design: .monospaced))
                    .foregroundStyle(DSTheme.ink4(scheme))
                    .lineLimit(1)
                if let latest, !latest.isEmpty {
                    Text(latest)
                        .font(.system(size: ThemeFont.xs, design: .monospaced))
                        .foregroundStyle(DSTheme.ink3(scheme))
                        .lineLimit(2)
                        .multilineTextAlignment(.leading)
                }
            }
            .padding(10)
            .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
            .background(DSTheme.tile(scheme))
            .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.md))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(open == nil)
        .padding(.vertical, 4)
        .accessibilityLabel("worker 委派 \(taskId)，\(stateLabel)")
        .accessibilityHint(open != nil ? "全屏打开这个任务" : "")
    }
}
