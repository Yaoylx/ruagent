import SwiftUI
import RuagentCore

/// Worker fullscreen detail (iphone-loading-design-20261203 §5, step
/// §8.2): a ChatView-level overlay covering the WHOLE session view
/// (toolbar strip, transcript, panel, composer — nothing below accepts
/// touches or VoiceOver focus while it is up, and the overlay itself
/// renders nothing before the grant verifies, ever). Exactly ONE task's
/// overlay is mounted at a time, and inside it exactly ONE page is
/// built — tab switches are zero-RPC local state changes; the
/// per-(task, page) reading memory (stable anchors + the activity
/// follow state) is what restores the reading position, not hidden
/// kept-alive view trees.

struct WorkerFullscreenOverlay: View {
    let sessionId: String
    let taskId: String
    @ObservedObject var model: AppModel
    /// 全屏是否被 sheet/alert 遮挡(问题表/模型选择/重发确认等) ——
    /// 遮挡期间活动页不曝光, 回看既不发新请求也不落地回包。
    let covered: Bool
    let close: () -> Void

    @Environment(\.colorScheme) private var scheme
    @AccessibilityFocusState private var backFocused: Bool

    private var engine: SyncEngine? { model.engines[sessionId] }
    private var live: SyncEngine.WorkerActivity? { engine?.workers[taskId] }
    private var entry: WorkerDetailEntry {
        model.workerDetails[sessionId]?[taskId] ?? WorkerDetailEntry()
    }
    private var summary: Wire.TaskSummary? { entry.data?.detail.summary }
    /// The overlay obeys the chat's one gate: before the grant verifies
    /// on the CURRENT connection (or after it dies) nothing of the task
    /// renders — no cached detail, no live activity, not even the id.
    private var contentVisible: Bool {
        model.rowsVisible(sessionId: sessionId)
    }

    /// The terminal truth of a task is the SAME in the delegation card,
    /// the workers rows and this header: the live result's own status
    /// beats the bare finished state, a live failure is failed, and the
    /// record answers only when nothing live exists. `live.result` /
    /// `live.error` remain readable even when worker/get itself failed.
    /// The display string of one phase — the exact legacy vocabulary,
    /// derived from the typed state (v8): the finished outcome names
    /// itself, error is failed, and every nonterminal phase waits for
    /// the answer whenever a question of this worker is open; without
    /// one it reads as its running word.
    static func phaseText(_ phase: Wire.WorkerPhase, waiting: Bool) -> String {
        switch phase {
        case .finished(let status): return status.rawValue
        case .error: return "failed"
        case .queued: return waiting ? "waiting for your input" : "queued"
        case .running: return waiting ? "waiting for your input" : "running"
        case .working: return waiting ? "waiting for your input" : "working"
        }
    }

    static func displayStatus(live: SyncEngine.WorkerActivity?,
                              detailStatus: String?,
                              waiting: Bool = false) -> String {
        if let live {
            // The live result's own status beats the bare finished
            // phase — same fact, two carriers, the detailed one wins.
            if case .finished(let status) = live.phase {
                return live.result?.status.rawValue ?? status.rawValue
            }
            if live.error != nil, live.phase.isTerminal { return "failed" }
            return phaseText(live.phase, waiting: waiting)
        }
        return detailStatus ?? "unknown"
    }

    private var status: String {
        Self.displayStatus(live: live, detailStatus: summary?.status,
                           waiting: engine?.waitingForInput(taskId) ?? false)
    }
    private var isTerminal: Bool {
        WorkerDetailLogic.isTerminalStatus(status)
    }
    /// The first-open fallback page while the selection is still unset
    /// — a presentational default, never committed: committing waits
    /// for the first successful detail read.
    private var shownTab: WorkerDetailTab {
        entry.tab ?? .delegation
    }
    private var taskQuestionKey: Wire.QuestionKey? {
        engine?.questionOrder.first(where: { $0.taskId == taskId })
    }
    private var taskQuestion: Wire.WorkerQuestion? {
        taskQuestionKey.flatMap { engine?.pendingQuestions[$0] }
    }

    var body: some View {
        if contentVisible {
            content
                .background(DSTheme.bg(scheme).ignoresSafeArea())
                .transition(.move(edge: .bottom).combined(with: .opacity))
                .task(id: model.engines[sessionId] != nil) {
                    // `.task` fires once per overlay appearance — every
                    // refresh beyond the open goes through the model
                    // (lifecycle events, verification, attach), never
                    // through the view.
                    await model.fetchWorkerDetail(sessionId: sessionId, taskId: taskId)
                }
        } else {
            // 未验权/撤权后: no task content whatsoever — only a
            // verification note that carries NOTHING sensitive (no
            // title, no id, no cached data) and a working close button,
            // so the reader is never trapped on a dead overlay.
            VStack(spacing: 14) {
                Spacer()
                ProgressView()
                Text("正在核验授权…")
                    .font(.system(size: 13))
                    .foregroundStyle(DSTheme.ink3(scheme))
                Button("关闭") { close() }
                    .font(.system(size: 13, weight: .medium))
                    .frame(minWidth: 44, minHeight: 44)
                    .accessibilityLabel("关闭任务详情")
                Spacer()
            }
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(DSTheme.bg(scheme).ignoresSafeArea())
        }
    }

    private var content: some View {
        VStack(spacing: 0) {
            header
            // ⑤ The read error is its own banner — visible ALONGSIDE
            // whatever content exists, never a replacement for it and
            // never only an empty-page caption.
            if let banner = Self.errorBanner(
                error: entry.error, hasData: entry.data != nil, hasLive: live != nil) {
                Text(banner)
                    .font(.system(size: 11))
                    .foregroundStyle(DSTheme.error(scheme))
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 5)
                    .background(DSTheme.tile(scheme))
            }
            // Exactly ONE page exists at a time: the switch below is a
            // plain mount/unmount — no TabView pager keeping sibling
            // pages alive offscreen.
            switch shownTab {
            case .delegation: delegationPage
            case .activity: activityPage
            case .result: resultPage
            }
            tabBar
        }
    }

    // MARK: header

    private var header: some View {
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Button(action: close) {
                    Image(systemName: "chevron.down")
                        .font(.system(size: 15, weight: .semibold))
                        .frame(width: 30, height: 30)
                }
                .accessibilityLabel("关闭任务详情")
                .accessibilityFocused($backFocused)
                VStack(alignment: .leading, spacing: 2) {
                    Text(profileLabel)
                        .font(.system(size: 14, weight: .semibold))
                        .lineLimit(1)
                    Text(shortTaskId)
                        .font(.system(size: 10, design: .monospaced))
                        .foregroundStyle(DSTheme.ink3(scheme))
                }
                Spacer(minLength: 4)
                if entry.stale {
                    Text("更新中…")
                        .font(.system(size: 10))
                        .foregroundStyle(DSTheme.ink3(scheme))
                }
                Text(WorkerFullscreenOverlay.localizedStatus(status))
                    .font(.system(size: 10, weight: .medium))
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2)
                    .background(DSTheme.tile(scheme))
                    .clipShape(Capsule())
                    .foregroundStyle(DSTheme.ink2(scheme))
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 8)
            .onAppear { backFocused = true }
            // The task's pending question lives INSIDE the header —
            // visible on every page, answerable without switching away.
            // Its identity line carries the full composite key so two
            // same-requestId questions never blur.
            if let key = taskQuestionKey, let question = taskQuestion {
                Divider()
                VStack(alignment: .leading, spacing: 4) {
                    Text("提问 \(key.taskId)/\(key.generation)/\(key.requestId)")
                        .font(.system(size: 9, design: .monospaced))
                        .foregroundStyle(DSTheme.ink4(scheme))
                        .lineLimit(1)
                    if let error = model.opErrors[sessionId] {
                        Text(error)
                            .font(.system(size: 11))
                            .foregroundStyle(DSTheme.error(scheme))
                    }
                    QuestionCard(model: model, sessionId: sessionId,
                                 key: key, question: question)
                        // The composite identity belongs on the VIEW
                        // itself: two different questions must never
                        // share draft/input state by position reuse.
                        .id(key)
                }
                .padding(.horizontal, 10)
                .padding(.vertical, 6)
                .background(DSTheme.tile(scheme))
            } else if let error = model.opErrors[sessionId] {
                Divider()
                Text(error)
                    .font(.system(size: 11))
                    .foregroundStyle(DSTheme.error(scheme))
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 12)
                    .padding(.vertical, 6)
                    .background(DSTheme.tile(scheme))
            }
            Divider()
        }
    }

    /// 后台角色标签：profile 名存在则原名展示（它是主机上角色记录的
    /// 名字，不是状态词），否则本地化占位。
    private var profileLabel: String {
        if let profile = summary?.profile, !profile.isEmpty { return profile }
        return "委派任务"
    }

    private var shortTaskId: String { String(taskId.prefix(8)) }

    /// Every task/worker status in one localized place — engine states,
    /// record statuses and the snake_case embedded vocabulary
    /// (work_agent.rs). Unknown values never render raw and never guess
    /// a state: they fall to the honest 未知.
    static func localizedStatus(_ status: String) -> String {
        switch status {
        case "queued", "pending": return "排队中"
        case "running", "working": return "运行中"
        case "waiting for your input": return "等待你的输入"
        case "finished", "completed": return "已完成"
        case "failed": return "失败"
        case "error": return "错误"
        case "needsReview", "needs_review": return "待检视"
        case "interrupted": return "已中断"
        case "abandoned": return "已放弃"
        case "cancelled": return "已取消"
        case "unknown": return "未知"
        default:
            return "未知"
        }
    }

    /// Terminal recognition IS the shared machine — the card, the
    /// rows and the fullscreen can never disagree.
    static func statusIsTerminal(_ status: String?) -> Bool {
        WorkerDetailLogic.isTerminalStatus(status)
    }

    // MARK: tab bar

    private var tabBar: some View {
        HStack(spacing: 0) {
            ForEach([WorkerDetailTab.delegation, .activity, .result], id: \.rawValue) { tab in
                Button {
                    model.selectWorkerTab(sessionId: sessionId, taskId: taskId, tab: tab)
                } label: {
                    HStack(spacing: 4) {
                        Text(tab.title)
                            .font(.system(size: 13, weight: shownTab == tab ? .semibold : .regular))
                        if tab == .result, entry.resultUnread {
                            Circle()
                                .fill(Color.accentColor)
                                .frame(width: 6, height: 6)
                        }
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 7)
                    .foregroundStyle(shownTab == tab ? Color.accentColor : DSTheme.ink3(scheme))
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(shownTab == tab ? .isSelected : [])
            }
        }
        .overlay(alignment: .top) { Divider() }
        .background(DSTheme.tile(scheme))
    }

    // MARK: delegation page

    private var delegationPage: some View {
        WorkerMarkdownPage(
            sessionId: sessionId, taskId: taskId, tab: .delegation,
            model: model,
            blocks: delegationBlocks,
            emptyText: summary == nil && !entry.loading && entry.error == nil
                ? "尚未读取任务记录" : "（空）",
            contentComplete: entry.data != nil && !entry.loading && !entry.stale)
    }

    /// The delegation page = the delegation prompt exactly as the main
    /// agent wrote it, split into markdown blocks at PARAGRAPH
    /// granularity (fence-aware — code blocks never break) so the
    /// reading anchor has real granularity inside long prompts. The
    /// protocol carries no delegating-context mirror, so nothing is
    /// fabricated: the prompt is the whole delegation fact.
    private var delegationBlocks: [String] {
        guard let summary else { return [] }
        var blocks: [String] = []
        if let prompt = summary.prompt, !prompt.isEmpty {
            blocks.append(contentsOf: WorkerMarkdown.splitBlocks(prompt))
        }
        var meta: [String] = []
        if let attempt = summary.attempt, attempt > 1 {
            meta.append("第 \(attempt) 次尝试")
        }
        if let createdAtMs = summary.createdAtMs {
            meta.append("创建于 " + Self.formatEpochMs(createdAtMs))
        }
        if !meta.isEmpty {
            blocks.append(meta.joined(separator: " · "))
        }
        return blocks
    }

    static func formatEpochMs(_ ms: Int64) -> String {
        let date = Date(timeIntervalSince1970: TimeInterval(ms) / 1000)
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "zh-Hans")
        formatter.dateFormat = "M月d日 HH:mm"
        return formatter.string(from: date)
    }

    static func formatCapturedAt(_ ms: UInt64) -> String {
        formatEpochMs(Int64(ms))
    }

    // MARK: result page

    private var resultPage: some View {
        WorkerMarkdownPage(
            sessionId: sessionId, taskId: taskId, tab: .result,
            model: model,
            blocks: resultBlocks,
            emptyText: entry.data != nil
                ? "（任务记录没有结果内容）"
                : (entry.error == nil ? "尚未读取任务记录" : "无法读取任务记录"),
            contentComplete: entry.data != nil && !entry.loading && !entry.stale)
    }

    /// The result page shows exactly what the server record carries —
    /// status, summary, usage (input/output/cache creation/cache read/
    /// reasoning/total), EVERY changed file, every test (skipped
    /// included), every remaining issue, the worker session id, the
    /// candidate projection with full identifiers and capture time.
    /// Nothing is truncated by the client: the server already bounds
    /// what it sends, and hiding the rest would be data loss.
    private var resultBlocks: [String] {
        Self.resultBodyBlocks(detail: entry.data, live: live)
    }

    /// The result page's production selection: the RECORD's result is
    /// the primary source, the LIVE engine's result/error is the same
    /// fact whenever the record lacks it — including when worker/get
    /// failed outright, because the live truth never depended on the
    /// read. get only supplements fields (usage, files, tests); it
    /// never decides whether the terminal outcome exists.
    static func resultBodyBlocks(detail: WorkerDetailData?,
                                 live: SyncEngine.WorkerActivity?) -> [String] {
        let summary = detail?.detail.summary
        var blocks: [String] = []
        // The result: record first, live fallback — same fact, two
        // carriers; never both.
        let result = mergedResult(record: summary?.result, live: live?.result)
        if let result {
            var head = "**\(WorkerFullscreenOverlay.localizedStatus(result.status.rawValue))**"
            if !result.summary.isEmpty {
                head += "\n\n" + result.summary
            }
            blocks.append(head)
            if let usage = result.usage {
                var lines: [String] = []
                lines.append("输入 tokens \(usage.inputTokens)")
                lines.append("输出 tokens \(usage.outputTokens)")
                if usage.cacheCreationTokens > 0 {
                    lines.append("缓存创建 tokens \(usage.cacheCreationTokens)")
                }
                if usage.cachedReadTokens > 0 {
                    lines.append("缓存读取 tokens \(usage.cachedReadTokens)")
                }
                if usage.reasoningTokens > 0 {
                    lines.append("推理 tokens \(usage.reasoningTokens)")
                }
                lines.append("总计 tokens \(usage.totalTokens)")
                blocks.append("**用量**\n\n" + lines.joined(separator: " · "))
            }
            if let files = result.changedFiles, !files.isEmpty {
                blocks.append("**改动文件**\n\n" + files.joined(separator: "\n"))
            }
            if let tests = result.tests, !tests.isEmpty {
                let lines = tests.map { test in
                    let mark: String
                    switch test.status {
                    case "passed": mark = "✓"
                    case "failed": mark = "✗"
                    case "skipped": mark = "⊘ 跳过"
                    default: mark = "？"
                    }
                    return "\(mark) \(test.command)"
                }
                blocks.append("**测试**\n\n" + lines.joined(separator: "\n"))
            }
            if !result.remainingIssues.isEmpty {
                blocks.append("**遗留问题**\n\n" + result.remainingIssues.joined(separator: "\n"))
            }
        }
        if let sessionId = detail?.detail.sessionId ?? result?.sessionId,
           !sessionId.isEmpty {
            blocks.append("**会话** `\(sessionId)`")
        }
        if let candidate = summary?.candidate {
            blocks.append("**候选集**\n\n" + Self.renderCandidate(candidate))
        }
        if let error = mergedError(recordError: summary?.lastError,
                                   liveError: live?.error) {
            blocks.append("**错误**\n\n" + error)
        }
        return blocks
    }

    /// ⑤ record.lastError and live.error merge: distinct messages
    /// both survive in order (the durable record first), identical
    /// ones render exactly once, empty counts as absent.
    static func mergedError(recordError: String?, liveError: String?) -> String? {
        let record = (recordError ?? "").isEmpty ? nil : recordError!
        let live = (liveError ?? "").isEmpty ? nil : liveError!
        switch (record, live) {
        case let (.some(record), .some(live)):
            return record == live ? record : record + "\n\n" + live
        case let (.some(record), .none): return record
        case let (.none, .some(live)): return live
        case (.none, .none): return nil
        }
    }

    /// The status hint a delegation card passes to the fullscreen: the
    /// call's own parsed result status is the strongest evidence; a
    /// LIVE running state outranks cache only while the worker is
    /// genuinely active; the cached worker/list status reaches the
    /// card even when nothing else exists — truncated previews
    /// included, because the cache never depended on the preview.
    static func cardStatusHint(parsedResultStatus: String?,
                               liveState: String?,
                               cachedListStatus: String?) -> String? {
        parsedResultStatus ?? liveState ?? cachedListStatus
    }

    /// The candidate projection in full: complete identifiers (a
    /// commit id is only meaningful whole), capture time, every
    /// changed path the host reported.
    static func renderCandidate(_ candidate: Wire.CandidateState) -> String {
        switch candidate {
        case .notApplicable: return "不适用"
        case .pending: return "采集中"
        case let .ready(candidateId, baseline, commit, capturedAtMs, changedPaths):
            var text = "候选 `\(candidateId)`\n\n基线 `\(baseline)`\n\n候选提交 `\(commit)`"
            if let capturedAtMs {
                text += "\n\n采集于 " + formatCapturedAt(capturedAtMs)
            }
            if !changedPaths.isEmpty {
                text += "\n\n" + changedPaths.joined(separator: "\n")
            }
            return text
        case let .noChanges(baseline): return "无改动（基线 `\(baseline)`）"
        case let .failed(error): return "采集失败：\(error)"
        }
    }

    /// ④/⑤ The read-error banner shows whenever there IS an error:
    /// alongside content when content exists, and as the failure
    /// reason itself when nothing else can render — a failed read is
    /// never invisible, never an empty page.
    static func errorBanner(error: String?, hasData: Bool, hasLive: Bool) -> String? {
        guard let error, !error.isEmpty else { return nil }
        return "任务记录读取失败：\(error)"
    }

    /// ⑤ The terminal result the result page renders: the durable
    /// record leads (it is what the backend persisted), live facts
    /// fill whatever the record lacks — including the warnings the
    /// backend appends to the live result only AFTER persisting, which
    /// a successful worker/get must never overwrite away. Lists merge
    /// in order without duplicates; scalars fall back field by field.
    static func mergedResult(record: Wire.WorkResult?,
                             live: Wire.WorkResult?) -> Wire.WorkResult? {
        guard let record else { return live }
        guard let live else { return record }
        var merged = record
        // Scalars: the record leads; empty/absent means "the record
        // does not carry it", and the live value fills the hole.
        if merged.summary.isEmpty { merged.summary = live.summary }
        if (merged.sessionId ?? "").isEmpty { merged.sessionId = live.sessionId }
        if merged.usage == nil { merged.usage = live.usage }
        if merged.changedFiles == nil { merged.changedFiles = live.changedFiles }
        if merged.tests == nil { merged.tests = live.tests }
        if (merged.worktreePath ?? "").isEmpty { merged.worktreePath = live.worktreePath }
        // Issues: ordered union — the record first (its order is the
        // persisted truth), live-only entries appended. Nothing
        // duplicates, nothing drops.
        var issues = merged.remainingIssues
        for issue in live.remainingIssues where !issues.contains(issue) {
            issues.append(issue)
        }
        merged.remainingIssues = issues
        return merged
    }

    // MARK: activity page

    private var activityPage: some View {
        let archive = model.workerArchives[sessionId]?[taskId]
        let closedSegments = archive?.segments ?? []
        let openEntries = live?.entries ?? []
        return WorkerActivityPage(
            sessionId: sessionId, taskId: taskId, model: model,
            covered: covered,
            closedSegments: closedSegments, openEntries: openEntries,
            activityTruncated: live?.activityTruncated,
            liveState: live.map { Self.phaseText($0.phase, waiting: false) }, isTerminal: isTerminal,
            result: live?.result ?? summary?.result,
            openResult: {
                model.selectWorkerTab(sessionId: sessionId, taskId: taskId, tab: .result)
            })
    }
}

// MARK: - markdown page with restorable reading position

/// A scrollable page of markdown blocks whose reading position survives
/// page switches and overlay closes through a stable anchor: the blocks
/// are keyed by index within the page (content-independent, so edits
/// never invalidate the key), the topmost on-screen block is tracked
/// continuously, captured when the page unmounts and scrolled back to
/// on return. Markdown is pre-split at paragraph granularity, so the
/// anchor lands inside long documents — code fences never split.
private struct WorkerMarkdownPage: View {
    let sessionId: String
    let taskId: String
    let tab: WorkerDetailTab
    @ObservedObject var model: AppModel
    let blocks: [String]
    let emptyText: String

    @Environment(\.colorScheme) private var scheme
    @State private var topmost: String?
    /// The hosting scroll view, found by the embedded probe; the
    /// restore machine applies through the bridge as layout arrives.
    @State private var scrollView: ScrollOffsetBridge.PlatformScrollView?
    /// The layout-driven restore machine: keeps the ORIGINAL target
    /// until the real scroll range reaches it — a clamped write-back
    /// at maxOffset 0 never counts as success.
    @State private var restoreController: ScrollRestoreController?
    /// Whether the page's content is final (no further growth
    /// expected): markdown pages complete once their record read
    /// settles; until then a short range may still grow.
    var contentComplete: Bool = false

    private var spaceName: String { "workerPage-\(tab.rawValue)" }

    private var keys: [String] {
        blocks.enumerated().map { index, _ in "\(tab.rawValue)-block-\(index)" }
    }

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 10) {
                    // The probe walks to the hosting scroll view; its
                    // layout-time reports are exactly when restore can
                    // apply — the document exists there, never at the
                    // first render pass.
                    ScrollViewProbe { found in
                        scrollView = found
                        guard restoreController != nil else { return }
                        if let effect = restoreController?.onLayout(
                            maxOffset: ScrollOffsetBridge.maxOffset(of: found)),
                           case let .write(offset) = effect {
                            ScrollOffsetBridge.write(offset: offset, to: found)
                            restoreController?.confirmOffset(
                                ScrollOffsetBridge.read(from: found))
                        }
                    }
                    if blocks.isEmpty {
                        Text(emptyText)
                            .font(.system(size: 12))
                            .foregroundStyle(DSTheme.ink3(scheme))
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .padding(.top, 24)
                    }
                    ForEach(Array(zip(keys, blocks)), id: \.0) { key, block in
                        MarkdownText(block)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .id(key)
                            .background(
                                GeometryReader { geo in
                                    Color.clear.preference(
                                        key: WorkerAnchorVisibilityKey.self,
                                        value: [key: geo.frame(in: .named(spaceName)).minY])
                                }
                            )
                    }
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 10)
            }
            .coordinateSpace(name: spaceName)
            .onPreferenceChange(WorkerAnchorVisibilityKey.self) { positions in
                // The topmost on-screen block: smallest non-negative
                // minY wins; everything above the viewport has minY < 0,
                // so the nearest-below-zero entry is the fallback when
                // the viewport starts mid-block.
                let sorted = positions.sorted { $0.value < $1.value }
                if let first = sorted.first(where: { $0.value >= -40 }) {
                    topmost = first.key
                } else if let last = sorted.last {
                    topmost = last.key
                }
            }
            .onAppear {
                // ③ exact restore: the saved pixel offset seeds the
                // machine — mid-block included. The machine applies it
                // through the probe's layout reports once the document
                // really reaches that range; it never masquerades a
                // clamped top-of-document as success.
                if let memory = model.workerPageMemory(
                    sessionId: sessionId, taskId: taskId, tab: tab),
                   let target = memory.offsetY {
                    restoreController = ScrollRestoreController(target: target)
                }
            }
            .onDisappear {
                var memory = WorkerPageMemory(anchorKey: topmost)
                if let scrollView {
                    ScrollRestore.capture(
                        into: &memory,
                        rawOffset: ScrollOffsetBridge.read(from: scrollView),
                        maxOffset: ScrollOffsetBridge.maxOffset(of: scrollView))
                }
                model.saveWorkerPageMemory(
                    sessionId: sessionId, taskId: taskId, tab: tab,
                    memory: memory)
            }
        }
    }
}

private struct WorkerAnchorVisibilityKey: PreferenceKey {
    static var defaultValue: [String: CGFloat] { [:] }
    static func reduce(value: inout [String: CGFloat], nextValue: () -> [String: CGFloat]) {
        value.merge(nextValue()) { _, new in new }
    }
}

// MARK: - activity page

/// The activity page: closed segments as collapsed disclosure groups
/// with their own stable ids and always-visible breakpoint labels,
/// then the live open segment — bottom-following while pinned, and a
/// 查看结果 button after completion. The follow state and the reading
/// anchor (segment id + row + its stable position) are per-task
/// memory, not kept-alive views.
private struct WorkerActivityPage: View {
    let sessionId: String
    let taskId: String
    @ObservedObject var model: AppModel
    /// 全屏被 sheet/alert 遮挡(复审 P2): 遮挡期间不曝光。
    let covered: Bool
    let closedSegments: [WorkerActivitySegment]
    let openEntries: [Wire.WorkerActivityEntry]
    let activityTruncated: Bool?
    let liveState: String?
    let isTerminal: Bool
    let result: Wire.WorkResult?
    let openResult: () -> Void

    @Environment(\.colorScheme) private var scheme
    @State private var policy = ScrollPolicy()
    @State private var viewportHeight: CGFloat = 600
    @State private var scrollView: ScrollOffsetBridge.PlatformScrollView?
    @State private var restoreController: ScrollRestoreController?
    /// ② The restore plan — exactly one positioning mechanism per
    /// outcome, decided once at mount: a hit anchor calibrates from
    /// the row's real frame after expansion; a miss uses the page
    /// offset. Never two writers.
    @State private var restorePlan: WorkerActivityPageResolve.Plan?
    /// The production restore scheduler — the single scheduling path
    /// for anchor-hit restores (expand → locate once → frame →
    /// calibrate once; user scroll or close cancels).
    @State private var scheduler: ActivityRestoreScheduler?
    /// The proxy captured at render time for the scheduler's one
    /// locate effect.
    @State private var scrollProxy: ScrollViewProxy?
    /// Live global-frame positions of rendered rows, continuously
    /// updated — capture and calibration both read this one source.
    @State private var rowPositions: [String: CGFloat] = [:]
    /// Document-space Y of every measured row as of the latest layout
    /// pass — the prepend-preservation baseline. Document position is
    /// scroll-independent, so a pass-over-pass change can only be a
    /// layout displacement (inserted lookback rows, in-place growth),
    /// never the user's own scrolling.
    @State private var rowDocumentY: [String: Double] = [:]
    /// Closed segments the reader (or the anchor restore) expanded —
    /// controlled so expansion survives recomposition instead of
    /// collapsing back when the model republishes.
    @State private var expandedSegments: Set<Int> = []
    /// Whether the content top is within one viewport of the visible
    /// top — the lookback gesture's zone condition (原方案 §4: 在内容
    /// 靠近顶部时才有意图判定的意义).
    @State private var nearTop = false
    /// 上翻意图归并机(纯状态机, 见 WorkerLookbackScrollTrigger):
    /// 拖动越阈值记一次本手示意图; 已在顶部立即触发, 远离顶部挂起
    /// 给惯性; 停稳或布局变化清除。首次打开/切页签/纯布局 0 次。
    @State private var lookbackTrigger = WorkerLookbackScrollTrigger()
    /// 本手势链上见过的最大内容偏移 —— 惯性进入顶部是否「确实朝
    /// 旧端移动」的判定基准 (复审 P2): 只有 offset 跌破手势链峰值
    /// 才算朝旧端移动过; 视口扩大而偏移不降的 nearTop 翻转不算。
    /// 峰值是单调信息, 不依赖两个 preference 回调的先后次序。
    /// 拖动越阈值时按当时偏移建仓, 逐帧抬升, 滚动停稳后作废。
    @State private var gesturePeakOffset: Double?
    /// 前后台事实: 退后台作废旧曝光, 回前台且页面仍挂着时重新报告。
    @Environment(\.scenePhase) private var scenePhase
    /// 挂载事实 —— 曝光 = 已挂载 && scenePhase == .active && !covered
    /// (复审 P2: 任一变为 false 立即结束曝光并作废在途, 全部恢复
    /// 才重新曝光)。onAppear/onDisappear 维护, 报告走 reportExposure。
    @State private var mounted = false

    /// Stable row identity for the OPEN stream: the model's stream id
    /// plus the row index. The stream id is allocated once when the
    /// stream opens and RETIRED only when it closes — the harvest
    /// stamps the same id onto the segment, so a row is `s<id>:<index>`
    /// from creation to close without ever changing identity.
    private var openKeys: [String] {
        let stream = model.workerStreamId(sessionId: sessionId, taskId: taskId)
        return openEntries.indices.map { "s\(stream):\($0)" }
    }
    /// Content-length fingerprint of the tail: text/thinking entries
    /// MERGE into the last entry in place, so the entry count alone
    /// misses growth — the follow decision watches the summed length
    /// of the final rows too.
    private var tailLength: Int {
        openEntries.suffix(2).reduce(0) { sum, entry in
            switch entry {
            case let .text(text), let .thinking(text), let .notice(text):
                return sum + text.count
            case let .tool(tool):
                return sum + tool.title.count
            }
        }
    }
    private var totalRows: Int {
        closedSegments.reduce(0) { $0 + $1.entries.count } + openEntries.count
    }

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(spacing: 8) {
                    // The content-top sentinel: its visibility within
                    // one viewport height is the lookback gesture's
                    // zone condition.
                    Color.clear
                        .frame(height: 1)
                        .background(
                            GeometryReader { geo in
                                Color.clear.preference(
                                    key: WorkerTopVisibilityKey.self,
                                    value: geo.frame(in: .named("worker-activity")).minY
                                        > -viewportHeight)
                            }
                        )
                    ScrollViewProbe { found in
                        scrollView = found
                        // Scroll-view readiness is itself a drive
                        // moment: the restore may now locate even with
                        // an unchanged frame set.
                        driveScheduler(rowPositions)
                        // The controller writes ONLY when the plan gave
                        // it the page-offset role — a hit anchor means
                        // the calibration owns the write exclusively.
                        guard restoreController != nil,
                              case .pageOffset? = restorePlan else { return }
                        if let effect = restoreController?.onLayout(
                            maxOffset: ScrollOffsetBridge.maxOffset(of: found)),
                           case let .write(offset) = effect {
                            ScrollOffsetBridge.write(offset: offset, to: found)
                            restoreController?.confirmOffset(
                                ScrollOffsetBridge.read(from: found))
                        }
                    }
                    // 回看段在关闭段和实时快照段之上: 按钮、诚实标注、
                    // 投影条目与断点 —— 绝不与下方实时段按文字去重。
                    lookbackSection
                    if totalRows == 0 && lookbackEntries.isEmpty {
                        // 空态措辞与回看事实一致 (复审 P2): 回看段
                        // 已触发且存在来源缺失或错误等说明时, 下方
                        // 只是「实时快照」为空 —— 不能用含糊的
                        // 「还没有活动输出」把回看说明顶掉; 没有任
                        // 何回看说明时才是全页皆空的原始空态。
                        let notes = model.workerLookbackNotes(
                            sessionId: sessionId, taskId: taskId)
                        let hasLookbackError = model.workerLookbacks[sessionId]?[taskId]?.error != nil
                        if !notes.isEmpty || hasLookbackError {
                            Text("实时快照暂无输出")
                                .font(.system(size: 12))
                                .foregroundStyle(DSTheme.ink3(scheme))
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .padding(.vertical, 24)
                        } else {
                            Text("还没有活动输出")
                                .font(.system(size: 12))
                                .foregroundStyle(DSTheme.ink3(scheme))
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .padding(.vertical, 24)
                        }
                    }
                    ForEach(closedSegments, id: \.id) { segment in
                        closedSegmentView(segment)
                        breakpointLabel(for: segment)
                    }
                    if activityTruncated == true {
                        // 真实截断事实 (原方案 §6): 快照只含最近约
                        // 64 KiB —— 不写条数, 不从长度推断。
                        Text("快照只含最近约 64 KiB")
                            .font(.system(size: 10))
                            .foregroundStyle(DSTheme.ink3(scheme))
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    ForEach(Array(zip(openKeys, openEntries)), id: \.0) { key, item in
                        WorkerEntryRow(item)
                            .id(key)
                            .background(
                                GeometryReader { geo in
                                    Color.clear.preference(
                                        key: WorkerAnchorVisibilityKey.self,
                                        value: [key: geo.frame(in: .named("worker-activity")).minY])
                                }
                            )
                    }
                    if liveState == "running" {
                        HStack(spacing: 6) {
                            ProgressView().controlSize(.mini)
                            Text("正在输出…")
                                .font(.system(size: 11))
                                .foregroundStyle(DSTheme.ink3(scheme))
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    if isTerminal {
                        // 完成后的结果入口在内容流尾部 — 读者滑到底
                        // 就能看到,不用找页签。
                        Button(action: openResult) {
                            HStack(spacing: 6) {
                                Image(systemName: "doc.text.magnifyingglass")
                                    .font(.system(size: 11))
                                Text(result?.summary.isEmpty == false
                                     ? "查看结果：\(result!.summary)"
                                     : "查看结果")
                                    .font(.system(size: 12, weight: .medium))
                                    .lineLimit(1)
                            }
                            .frame(maxWidth: .infinity)
                            .padding(.vertical, 8)
                            .background(DSTheme.tile(scheme))
                            .clipShape(RoundedRectangle(cornerRadius: 8))
                        }
                        .buttonStyle(.plain)
                        .padding(.top, 2)
                    }
                    Color.clear
                        .frame(height: 1)
                        .id("worker-bottom")
                        .background(
                            GeometryReader { geo in
                                Color.clear.preference(
                                    key: WorkerBottomVisibilityKey.self,
                                    value: geo.frame(in: .named("worker-activity")).minY
                                        < viewportHeight + 20)
                            }
                        )
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
            }
            .coordinateSpace(name: "worker-activity")
            .background(
                GeometryReader { geo in
                    Color.clear
                        .onAppear { viewportHeight = max(geo.size.height, 1) }
                        .onChange(of: geo.size.height) { _, new in
                            viewportHeight = max(new, 1)
                            // 视口高度变化即旧阈值下的惯性意图作废
                            // (终审): 「顶部一屏内」的阈值随视口改
                            // 变, 偏移不变而 nearTop 翻转是布局事件,
                            // 绝不替用户消费成回看请求。
                            lookbackTrigger.viewportResized()
                        }
                }
            )
            .onPreferenceChange(WorkerBottomVisibilityKey.self) { visible in
                if visible {
                    policy.sentinelAppeared()
                } else {
                    policy.sentinelDisappeared()
                }
            }
            .onPreferenceChange(WorkerTopVisibilityKey.self) { visible in
                let entered = visible && !nearTop
                nearTop = visible
                // 惯性/拖动进入顶部一屏内: 消费本手势挂起的意图, 恰一次。
                // 消费以真实滚动运动为条件 —— 停止状态下由纯布局变化
                // (旋转/改尺寸)造成的进入绝不替用户消费意图; 且内容
                // 偏移必须确实朝旧端(更小 offset)移动过 —— 惯性期间
                // 仅因视口高度扩大使 nearTop 变真是布局事件, 意图就
                // 此作废, 不误触发也不留存 (复审 P2)。
                let inMotion = scrollView.map { !ScrollOffsetBridge.isSettled($0) } ?? false
                let offsetNow = scrollView.map { ScrollOffsetBridge.read(from: $0) }
                // 偏移跌破本手势链的峰值 ⇒ 确实朝旧端移动过; 峰值
                // 缺失(scrollView 未就绪等病态帧)按未移动处理 ——
                // 保守不误发, 意图就此消费作废。
                let movedTowardOlder = offsetNow != nil
                    && gesturePeakOffset != nil
                    && offsetNow! < gesturePeakOffset!
                if entered, inMotion,
                   lookbackTrigger.nearTopEntered(movingTowardOlder: movedTowardOlder) == .fire {
                    model.userLookbackBackwardIntent(sessionId: sessionId, taskId: taskId)
                }
            }
            .accessibilityScrollAction { edge in
                // VoiceOver 滚动是 §4 认可的浏览意图, 但回看只在顶部
                // 附近才谈得上"继续上翻"(复审必修 6): 当前已在顶部一屏
                // 内, 或本次向上翻页落点进入顶部一屏内, 才触发一次向
                // 更早读; 远离顶部时只执行翻页, 0 次回看 RPC。
                switch edge {
                case .top:
                    // scrollView 未就绪时绝不把缺失当 0 —— 把 0 当
                    // 当前偏移会让「落点进顶部」的判断失真而误发
                    // 回看 RPC。
                    guard let scrollView else { return }
                    let current = ScrollOffsetBridge.read(from: scrollView)
                    let newOffset = max(0, current - Double(viewportHeight))
                    if nearTop || newOffset <= Double(viewportHeight) {
                        model.userLookbackBackwardIntent(sessionId: sessionId, taskId: taskId)
                    }
                    ScrollOffsetBridge.write(offset: newOffset, to: scrollView)
                case .bottom:
                    // 向下翻页只是滚动 —— 与回看无关, 0 次回看 RPC。
                    // 目标夹紧到内容底端最大偏移 (终审): 不越界写入。
                    guard let scrollView else { return }
                    let current = ScrollOffsetBridge.read(from: scrollView)
                    let target = min(ScrollOffsetBridge.maxOffset(of: scrollView),
                                     current + Double(viewportHeight))
                    ScrollOffsetBridge.write(offset: target, to: scrollView)
                default:
                    break
                }
            }
            .onPreferenceChange(WorkerAnchorVisibilityKey.self) { positions in
                // 逐帧采样停稳事实: 不拖动也不惯性时, 未消费的旧意图
                // 清除 —— 停手即失效(没有输入就没有输出)。
                if let scrollView, ScrollOffsetBridge.isSettled(scrollView) {
                    lookbackTrigger.scrollSettled()
                }
                // 逐帧抬升手势链偏移峰值 —— 单调信息, 与回调次序
                // 无关; 滚动停稳的帧同时作废峰值(手势链已死)。
                if let scrollView {
                    let current = ScrollOffsetBridge.read(from: scrollView)
                    if ScrollOffsetBridge.isSettled(scrollView) {
                        gesturePeakOffset = nil
                    } else if let peak = gesturePeakOffset {
                        gesturePeakOffset = max(peak, current)
                    }
                }
                rowPositions = positions
                // 前插保位顺序 (终审): 先用**上一帧**的锚点完成补偿
                // —— 前插的新行没有基线坐标, 若先换锚点再补偿, 新
                // 锚点查无基线本帧必然跳过, 读者被甩到顶部。补偿完
                // 成才把锚点换成本帧首个可见行。
                let calibrated = driveScheduler(positions)
                if calibrated {
                    // 恢复校准同一帧跳过保位 (复审 P2): 校准写入与
                    // 保位补偿是同一滚动位置的两个写者 —— 本帧若执行
                    // 了 locate/calibrate, 行坐标采自写入前、offset
                    // 读自写入后, 拼出的基线是混拼, 下一帧会把校准
                    // 写回原位。跳过并清空基线, 由下一帧重建。
                    rowDocumentY = [:]
                } else {
                    preserveReadingPosition(positions)
                }
                // The reading anchor tracks the topmost on-screen row
                // — segment id + row index are stable identities, so
                // the anchor names the same content after growth.
                // Frames are in the activity viewport's OWN coordinate
                // space — capture and calibration share it exactly.
                let sorted = positions.sorted { $0.value < $1.value }
                if let first = sorted.first(where: { $0.value >= -40 }) {
                    topmostAnchor = first.key
                } else if let last = sorted.last {
                    topmostAnchor = last.key
                }
            }
            // Follow inputs are the row count AND the tail length: an
            // in-place merge extends the last row without changing the
            // count, and a pinned reader must follow that growth too.
            .onChange(of: totalRows) { _, _ in
                lookbackTrigger.contentLayoutChanged()
                followIfPinned(proxy)
            }
            .onChange(of: tailLength) { _, _ in
                lookbackTrigger.contentLayoutChanged()
                followIfPinned(proxy)
            }
            .onChange(of: expandedSegments) { _, _ in
                lookbackTrigger.contentLayoutChanged()
                // The expansion binding committing is a drive moment:
                // the locate must not wait for a lucky frame pass.
                driveScheduler(rowPositions)
            }
            .onChange(of: lookbackEntries.count) { _, _ in
                // 前插的回看行本身是布局变化: 清除未消费的旧意图 ——
                // 我们自己的前插绝不替用户消费意图。
                lookbackTrigger.contentLayoutChanged()
            }
            // 吞上翻修复: dragging content DOWN (toward older entries)
            // is unambiguous user intent — it unpins immediately even
            // when growth absorptions are still pending.
            .simultaneousGesture(
                DragGesture(minimumDistance: 8)
                    .onChanged { value in
                        if value.translation.height > 24 {
                            policy.userDraggedTowardOlder()
                            // 手势链偏移峰值建仓: 以越阈值时的偏移为
                            // 初始峰值, 惯性运动的「朝旧端移动」判定
                            // 以跌破它为据。
                            if gesturePeakOffset == nil, let scrollView {
                                gesturePeakOffset = ScrollOffsetBridge.read(from: scrollView)
                            }
                            // 上翻意图归并 (复审必修 6): 真实朝旧端拖动
                            // 记一次本手示意图 —— 已在顶部立即触发;
                            // 远离顶部挂起, 靠惯性进入顶部时在
                            // nearTopEntered 消费。布局、停手、lo == 0、
                            // 在途与出错的闸门全在纯机与模型两侧。
                            if lookbackTrigger.draggedTowardOlder(nearTop: nearTop) == .fire {
                                model.userLookbackBackwardIntent(
                                    sessionId: sessionId, taskId: taskId)
                            }
                        }
                        // ANY recognized drag ends every pending
                        // restore immediately — no distance grace.
                        if value.translation.height != 0 {
                            restoreController?.userScrolled()
                            scheduler?.userScrolled()
                        }
                    }
                    .onEnded { _ in
                        // 抬手: 挂起的意图保留给惯性链 —— 它只属于这
                        // 一次手势的运动, 停稳或布局变化时才消亡。
                        lookbackTrigger.dragEnded()
                    }
            )
            .onAppear {
                // 活动页独立曝光(复审必修 5): 与聊天的可见性单一来源
                // 无关 —— 回看请求只在页面曝光期间派发, 退后台/离场
                // 推进曝光代作废在途。曝光 = 挂载 && active && !遮挡。
                mounted = true
                reportExposure()
                scrollProxy = proxy
                let memory = model.workerPageMemory(
                    sessionId: sessionId, taskId: taskId, tab: .activity)
                // 恢复非跟随状态再定位: the pin state is decided FIRST
                // — an unpinned reader is never yanked by later growth,
                // because the policy is already unpinned when content
                // lands.
                if memory?.following ?? true {
                    policy.sentinelAppeared()
                    followIfPinned(proxy)
                } else {
                    policy.userDraggedTowardOlder()
                    // ② ONE plan, one writer: a hit anchor expands only
                    // its owning segment and waits for the row's real
                    // frame (the calibration write lives in the
                    // preference consumer); a miss seeds the page-
                    // offset controller. The page offset is never used
                    // when an anchor hit exists.
                    if let memory {
                        let stream = model.workerStreamId(
                            sessionId: sessionId, taskId: taskId)
                        let plan = WorkerActivityPageResolve.restorePlan(
                            memory: memory, closedSegments: closedSegments,
                            openStreamId: stream, openRows: openEntries.count,
                            lookbackDerived: lookbackDerived,
                            lookbackOrdinals: Set(lookbackEntries.map(\.ordinal)))
                        restorePlan = plan
                        switch plan {
                        case let .rowCalibration(expandSegment: segmentId,
                                                 rowKey: rowKey,
                                                 savedViewportY: savedViewportY):
                            if let segmentId { expandedSegments.insert(segmentId) }
                            scheduler = ActivityRestoreScheduler(
                                rowKey: rowKey, expandSegment: segmentId,
                                savedViewportY: savedViewportY ?? 0)
                        case let .pageOffset(target: target):
                            restoreController = ScrollRestoreController(target: target)
                        case .none:
                            break
                        }
                    }
                }
            }
            .onChange(of: scenePhase) { _, _ in
                // 退后台时 AppModel.sceneBecameInactive 已经无条件
                // 作废在途并推进曝光代; 回前台时仍挂着的页面在此
                // 恢复曝光 —— 用户意图才谈得上继续。非 active 时
                // 视图侧同步结束曝光(模型侧已有无条件兜底, 幂等)。
                reportExposure()
            }
            .onChange(of: covered) { _, _ in
                // sheet/alert 遮挡翻转即曝光翻转 (复审 P2): 任一遮挡
                // 出现立即结束曝光、作废在途, 全部消散才重新曝光。
                reportExposure()
            }
            .onDisappear {
                // Closing/unmounting cancels any incomplete restore —
                // a fired scheduler must never write into a view that
                // no longer exists.
                scheduler?.cancel()
                // 离场作废在途回看 (不算确定错误, 释放在途位): 回包
                // 由 nonce 复核整份丢弃, 下一次用户意图照常可发。
                mounted = false
                reportExposure()
                var memory = WorkerPageMemory(anchorKey: topmostAnchor,
                                              following: policy.pinned)
                if let scrollView {
                    ScrollRestore.capture(
                        into: &memory,
                        rawOffset: ScrollOffsetBridge.read(from: scrollView),
                        maxOffset: ScrollOffsetBridge.maxOffset(of: scrollView))
                    // The anchor row's in-viewport displacement, in
                    // the SAME coordinate space calibration consumes —
                    // a direct read, nothing subtracted.
                    if let anchor = topmostAnchor,
                       let rowMinY = rowPositions[anchor] {
                        memory.rowViewportY = Double(rowMinY)
                    }
                }
                model.saveWorkerPageMemory(
                    sessionId: sessionId, taskId: taskId, tab: .activity,
                    memory: memory)
            }
        }
    }

    @State private var topmostAnchor: String?

    // MARK: lookback section (iphone-loading-remaining-20261208 §4)

    /// The published lookback entries of this task — projected from
    /// the merged continuous interval, by ordinal ascending.
    private var lookbackEntries: [WorkerLookbackEntry] {
        model.workerLookbacks[sessionId]?[taskId]?.entries ?? []
    }

    /// 当前回看代 —— 行键的代隔离部分: 换代后旧行键自然失效, 恢复
    /// 回退到页偏移, 绝不把新代内容错认为旧锚点。
    private var lookbackDerived: String? {
        model.workerLookbacks[sessionId]?[taskId]?.merger.derived
    }

    /// 回看行的稳定键: `lb:<derived>:<ordinal>`。derived 是服务器
    /// 生成的不透明标识 —— 只含在键里, 不参与解析之外的任何逻辑。
    private func lookbackRowKey(derived: String, ordinal: UInt64) -> String {
        "lb:\(derived):\(ordinal)"
    }

    /// 曝光的唯一报告入口: 曝光 ⟺ 已挂载 && 系统活跃 && 无遮挡。
    /// 三个输入任一变化都经这里重算 —— 页面绝不在遮挡/退后台/
    /// 离场期间保持曝光(模型侧幂等, 重复报告无害)。
    private func reportExposure() {
        if mounted && scenePhase == .active && !covered {
            model.workerActivityPageAppeared(sessionId: sessionId, taskId: taskId)
        } else {
            model.workerActivityPageDisappeared(sessionId: sessionId, taskId: taskId)
        }
    }

    /// 回看段: 操作行（按钮/错误）、诚实标注、投影条目、以及与实时
    /// 快照段的明确断点。回看行绝不与下方实时段按文字相同去重 ——
    /// 同一段内容在两段都出现是设计内的形状。
    private var lookbackSection: some View {
        let controls = model.workerLookbackControls(sessionId: sessionId, taskId: taskId)
        let notes = model.workerLookbackNotes(sessionId: sessionId, taskId: taskId)
        let lookbackError = model.workerLookbacks[sessionId]?[taskId]?.error
        return Group {
            // 操作行: 按钮在顶部, VoiceOver 焦点触达它本身就是认可
            // 的操作区。出错时「重试」与原错误并列 —— 已读内容保留
            // 在下方, 不自动重试。
            if controls.neverRequested || controls.canLoadEarlier
                || controls.canCheckNew || controls.canResumeGap || controls.canRetry {
                VStack(alignment: .leading, spacing: 4) {
                    if let lookbackError {
                        Text(lookbackError)
                            .font(.system(size: 11))
                            .foregroundStyle(DSTheme.error(scheme))
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    HStack(spacing: 10) {
                        if controls.neverRequested {
                            lookbackButton("查看更早的活动") {
                                model.userLookbackBackwardIntent(
                                    sessionId: sessionId, taskId: taskId)
                            }
                        } else if controls.canLoadEarlier {
                            lookbackButton("加载更早的活动") {
                                model.userLookbackBackwardIntent(
                                    sessionId: sessionId, taskId: taskId)
                            }
                        }
                        if controls.canCheckNew {
                            lookbackButton("检查新写入的活动") {
                                model.userLookbackCheckNewIntent(
                                    sessionId: sessionId, taskId: taskId)
                            }
                        }
                        if controls.canResumeGap {
                            // 终态尾补被打断后的恢复入口 (复审 P1):
                            // 发一次省略 before 的尾部读, 落包逻辑
                            // 重新展开补链, 直到 hi 抵达 end。
                            lookbackButton("补齐剩余活动") {
                                model.userLookbackCheckNewIntent(
                                    sessionId: sessionId, taskId: taskId)
                            }
                        }
                        if controls.canRetry {
                            lookbackButton("重试") {
                                model.userLookbackRetryIntent(
                                    sessionId: sessionId, taskId: taskId)
                            }
                        }
                        Spacer(minLength: 0)
                    }
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
            } else if controls.loading {
                HStack(spacing: 6) {
                    ProgressView().controlSize(.mini)
                    Text("正在读取更早的活动…")
                        .font(.system(size: 11))
                        .foregroundStyle(DSTheme.ink3(scheme))
                }
                .padding(.horizontal, 8)
                .padding(.vertical, 4)
            }
            // 诚实标注: 已读到时间 + 投影事实 + 各缺口/残行/读满
            // 分支 —— 全部由回包事实驱动, 不写停止位置。
            ForEach(notes, id: \.self) { note in
                Text(WorkerLookbackNotes.render(note))
                    .font(.system(size: 10))
                    .foregroundStyle(DSTheme.ink3(scheme))
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 8)
            }
            // 投影条目: ordinal 在代内是稳定身份, 前插续写不改变它;
            // 行键携带 derived —— 换代后键整体换新, 恢复锚点与合并
            // 都按代隔离。
            ForEach(lookbackEntries, id: \.ordinal) { entry in
                let rowKey = lookbackRowKey(
                    derived: lookbackDerived ?? "", ordinal: entry.ordinal)
                WorkerEntryRow(entry.content)
                    .id(rowKey)
                    .background(
                        GeometryReader { geo in
                            Color.clear.preference(
                                key: WorkerAnchorVisibilityKey.self,
                                value: [rowKey:
                                    geo.frame(in: .named("worker-activity")).minY])
                        }
                    )
            }
            // 与下方实时/关闭段之间的明确断点。
            if !notes.isEmpty {
                Text("—— 以下为实时快照，可能与上面重复 ——")
                    .font(.system(size: 10))
                    .foregroundStyle(DSTheme.ink3(scheme))
                    .frame(maxWidth: .infinity, alignment: .center)
                    .padding(.vertical, 6)
            }
        }
    }

    private func lookbackButton(_ title: String, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(title)
                .font(.system(size: 12, weight: .medium))
                .padding(.horizontal, 12)
                .padding(.vertical, 6)
                .background(DSTheme.tile(scheme))
                .clipShape(Capsule())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(title)
    }

    /// 前插保位: 读者没有跟随底部时, 任何布局位移（前插的回看行、
    /// 原位合并增长）都把滚动位置补偿同一个 delta —— 锚定行留在
    /// 视口原处, 不把读者拉回顶部或底部。基线用文档位置（不随
    /// 滚动变化）, 所以用户自己的滚动在数学上天然排除在外。
    private func preserveReadingPosition(_ positions: [String: CGFloat]) {
        // The restore machines own the scroll position absolutely
        // until they finish or cancel — compensating over their
        // calibration write would fight the single writer (原方案 §5
        // 的写者纪律). **The baseline is CLEARED here, not tracked**
        // (复审必修 6): positions arrive in viewport space and only
        // the main path converts them by the current offset — writing
        // unconverted values would poison the next comparison with a
        // mixed coordinate system. The first effective layout pass
        // after the restore ends re-establishes the baseline from
        // scratch; compensation for displacement during the restore
        // itself is the restore's own job.
        let restoreActive = scheduler.map {
            $0.state != .done && $0.state != .cancelled
        } ?? false
        let offsetRestoreActive = restoreController?.state == .pending
        guard !restoreActive, !offsetRestoreActive else {
            rowDocumentY = [:]
            return
        }
        // 基线采集不依赖锚点 (终审必修 1): 首个可测量帧即使尚无
        // 锚点, 行坐标也是真实的文档事实 —— 必须入库。只有「没有
        // scrollView」才真的无基线可存。
        guard let scrollView else {
            rowDocumentY = [:]
            return
        }
        let offset = ScrollOffsetBridge.read(from: scrollView)
        // 两帧逻辑全部在纯机里 (终审必修 1): 基线无条件更新,
        // 补偿只在上一帧锚点、其旧坐标、其新坐标三元组齐备时发生。
        let measured = WorkerLookbackPositionKeep.measureDocumentY(
            positions: positions.mapValues { Double($0) }, offset: offset)
        let outcome = WorkerLookbackPositionKeep.processFrame(
            previousBaseline: rowDocumentY, measured: measured,
            anchor: topmostAnchor, currentOffset: offset,
            following: policy.pinned)
        rowDocumentY = outcome.baseline
        guard let correction = outcome.correction else { return }
        ScrollOffsetBridge.write(offset: correction, to: scrollView)
    }

    /// The scheduler's single driver: expansion effectiveness is the
    /// presence of ANY frame of the expanded segment's stream; effects
    /// execute exactly as the machine orders — one expand, at most one
    /// non-animated locate, one calibration write, ever. **Returns
    /// whether this frame executed a locate or a calibration write** —
    /// the caller must skip position preservation on that frame, or
    /// the pre-write row coordinates and the post-write offset would
    /// compose into a cross-contaminated baseline that drags the
    /// calibration back on the next frame (复审 P2).
    @discardableResult
    private func driveScheduler(_ positions: [String: CGFloat]) -> Bool {
        guard scheduler != nil, let scrollView else { return false }
        let expandSegment: Int?
        if case let .rowCalibration(expandSegment: segmentId, _, _)? = restorePlan {
            expandSegment = segmentId
        } else {
            expandSegment = nil
        }
        // Readiness is the committed binding plus the ready scroll
        // view — NEVER the presence of a target-segment frame. Frames
        // here only feed the machine; the judgement above is what
        // releases the single locate.
        let expansionEffective = WorkerActivityPageResolve.restoreReadiness(
            expandedSegments: expandedSegments,
            expandSegment: expandSegment,
            scrollViewReady: true)
        let effects = scheduler?.onFrames(
            positions.mapValues { Double($0) },
            expansionEffective: expansionEffective,
            currentOffset: ScrollOffsetBridge.read(from: scrollView)) ?? []
        var positionedThisFrame = false
        for effect in effects {
            switch effect {
            case let .expandSegment(segmentId):
                expandedSegments.insert(segmentId)
            case let .locateRow(key):
                // Exactly one non-animated locate: the offscreen row is
                // pulled into layout; its real frame arrives through
                // the same preference path and the calibration fires
                // there — no delayed re-scroll, no second writer.
                if let proxy = scrollProxy {
                    withAnimation(nil) { proxy.scrollTo(key, anchor: .top) }
                    positionedThisFrame = true
                }
            case let .calibrate(write):
                ScrollOffsetBridge.write(offset: write, to: scrollView)
                positionedThisFrame = true
            }
        }
        return positionedThisFrame
    }

    private func followIfPinned(_ proxy: ScrollViewProxy) {
        if policy.contentChanged(active: true) == .followBottom {
            proxy.scrollTo("worker-bottom", anchor: .bottom)
        }
    }

    /// Closed segments render collapsed by default — the breakpoint
    /// label below them is ALWAYS visible, expanded or not. Each row
    /// keeps its stable (segment, index) identity so the anchor can
    /// point inside a segment too.
    private func closedSegmentView(_ segment: WorkerActivitySegment) -> some View {
        DisclosureGroup(
            isExpanded: Binding(
                get: { expandedSegments.contains(segment.id) },
                set: { expanded in
                    if expanded {
                        expandedSegments.insert(segment.id)
                    } else {
                        expandedSegments.remove(segment.id)
                    }
                }
            )
        ) {
            ForEach(Array(segment.entries.enumerated()), id: \.offset) { index, item in
                WorkerEntryRow(item)
                    .id("s\(segment.streamId):\(index)")
                    .background(
                        GeometryReader { geo in
                            Color.clear.preference(
                                key: WorkerAnchorVisibilityKey.self,
                                value: ["s\(segment.streamId):\(index)":
                                    geo.frame(in: .named("worker-activity")).minY])
                        }
                    )
            }
        } label: {
            Text("\(segment.title)（\(segment.entries.count) 行）")
                .font(.system(size: 11))
                .foregroundStyle(DSTheme.ink3(scheme))
        }
        .tint(DSTheme.ink3(scheme))
    }

    /// The breakpoint label sits at the END of its segment — below the
    /// boundary content, where it explains the transition the reader
    /// is about to cross. It is always visible whether the segment
    /// above is expanded or collapsed.
    private func breakpointLabel(for segment: WorkerActivitySegment) -> some View {
        let truncation: String
        switch segment.truncated {
        case .some(true): truncation = " · 该段曾被后台截断"
        case .none: truncation = " · 截断情况未知"
        case .some(false): truncation = ""
        }
        return Text("—— \(segment.title)\(truncation) · 断点两边内容可能重复或缺失 ——")
            .font(.system(size: 10))
            .foregroundStyle(DSTheme.ink3(scheme))
            .frame(maxWidth: .infinity, alignment: .center)
            .padding(.vertical, 6)
    }
}

private struct WorkerBottomVisibilityKey: PreferenceKey {
    static var defaultValue = false
    static func reduce(value: inout Bool, nextValue: () -> Bool) {
        value = value || nextValue()
    }
}

private struct WorkerTopVisibilityKey: PreferenceKey {
    static var defaultValue = false
    static func reduce(value: inout Bool, nextValue: () -> Bool) {
        value = value || nextValue()
    }
}

/// 前插保位的纯判定（§4 保位）: 一个已测量行的文档位置在两次布局
/// 之间发生了变化 —— 文档位置不随滚动变化, 所以这个变化只能是
/// 布局位移（前插的回看行、原位合并的行高变化）, 绝不是读者自己
/// 的滚动。正确的补偿是把滚动位置调整同一个 delta: 锚定行留在
/// 视口原处, 读者既不被拉回顶部也不被拉回底部。校正后的下一遍
/// 布局里视口位置与滚动位置同步反向变化, 文档位置读数不变,
/// 机器自然收敛 —— 绝不循环写。
public enum WorkerLookbackPositionKeep {
    /// The corrected scroll offset given the anchor row's document-Y
    /// displacement, or nil when nothing may be written (no baseline,
    /// no measurable change, pinned following, or a layout change
    /// unrelated to the anchor).
    public static func correctedOffset(
        previousDocumentY: Double?, currentDocumentY: Double,
        currentOffset: Double, following: Bool
    ) -> Double? {
        guard !following, let previousDocumentY else { return nil }
        let delta = currentDocumentY - previousDocumentY
        guard abs(delta) > 0.5 else { return nil }
        return max(0, currentOffset + delta)
    }

    /// 一帧测量的文档坐标基线（终审必修 1): viewport 坐标 + 当前
    /// 滚动偏移 = 文档坐标。基线采集**不依赖锚点是否存在** —— 首
    /// 个可测量帧即使尚不能定锚, 行坐标也是真实的文档事实, 必须
    /// 入库; 否则首帧之后紧接着的前插没有基线可补偿。
    public static func measureDocumentY(
        positions: [String: Double], offset: Double
    ) -> [String: Double] {
        var documentY: [String: Double] = [:]
        documentY.reserveCapacity(positions.count)
        for (key, value) in positions {
            documentY[key] = value + offset
        }
        return documentY
    }

    /// 一帧保位处理的完整纯逻辑 (终审必修 1)—— 视图只做采集与
    /// 执行: 给定上一帧基线、本帧测量、上一帧锚点与跟随状态, 输
    /// 出本帧应保存的基线与(可选的)补偿写入。
    ///
    /// 语义:
    /// - 基线无条件更新为本帧测量 —— 它从不依赖锚点;
    /// - 补偿只在三元组齐备时计算: 上一帧锚点、它在上一帧基线中
    ///   的坐标、它在本帧测量中的坐标。锚点行滚出视口或首帧尚无
    ///   锚点时补偿缺失, 但基线照存 —— 下一帧前插来了照样能补。
    public static func processFrame(
        previousBaseline: [String: Double],
        measured: [String: Double],
        anchor: String?,
        currentOffset: Double,
        following: Bool
    ) -> (baseline: [String: Double], correction: Double?) {
        guard !following, let anchor,
              let previous = previousBaseline[anchor],
              let current = measured[anchor]
        else {
            return (measured, nil)
        }
        return (measured, correctedOffset(
            previousDocumentY: previous, currentDocumentY: current,
            currentOffset: currentOffset, following: false))
    }
}

// MARK: - activity rows

/// One worker activity entry: text/thinking/notice render markdown;
/// tool rows render their title + status — never raw payloads.
private struct WorkerEntryRow: View {
    let item: Wire.WorkerActivityEntry
    init(_ item: Wire.WorkerActivityEntry) { self.item = item }
    @Environment(\.colorScheme) private var scheme
    @State private var thinkingExpanded = false

    var body: some View {
        switch item {
        case let .text(text), let .notice(text):
            MarkdownText(normalize(text))
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 8)
                .padding(.vertical, 5)
                .background(DSTheme.tile(scheme))
                .clipShape(RoundedRectangle(cornerRadius: 8))
        case let .thinking(text):
            VStack(alignment: .leading, spacing: 0) {
                Button {
                    withAnimation(.easeInOut(duration: 0.15)) { thinkingExpanded.toggle() }
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: thinkingExpanded ? "chevron.down" : "chevron.right")
                            .font(.system(size: 8))
                        Text("思考")
                            .font(.system(size: 10, weight: .medium))
                    }
                    .foregroundStyle(DSTheme.ink3(scheme))
                }
                .buttonStyle(.plain)
                if thinkingExpanded {
                    MarkdownText(normalize(text))
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 5)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(DSTheme.tile(scheme).opacity(0.5))
            .clipShape(RoundedRectangle(cornerRadius: 8))
        case let .tool(tool):
            HStack(spacing: 6) {
                Image(systemName: tool.status == .failed ? "xmark.circle" : tool.status == .cancelled ? "stop.circle" : "wrench")
                    .font(.system(size: 10))
                Text(tool.title)
                    .font(.system(size: 11))
                    .lineLimit(1)
                Spacer(minLength: 4)
                if let text = WorkerToolRender.statusText(tool.status) {
                    Text(text)
                        .font(.system(size: 10))
                        .foregroundStyle(DSTheme.ink3(scheme))
                }
            }
            .foregroundStyle(DSTheme.ink2(scheme))
            .padding(.horizontal, 8)
            .padding(.vertical, 5)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(DSTheme.tile(scheme).opacity(0.6))
            .clipShape(RoundedRectangle(cornerRadius: 8))
        }
    }

    private func normalize(_ text: String) -> String {
        text.replacingOccurrences(of: "\r\n", with: "\n")
    }
}

/// The one honest status word of a tool row: completed rows carry no
/// status text at all (the icon already says it), in-progress/pending
/// read 进行中, a cancelled call reads 已取消 — never 失败, never
/// 已停止 — and a failed one reads 失败.
enum WorkerToolRender {
    static func statusText(_ status: Wire.ToolStatus) -> String? {
        switch status {
        case .completed: return nil
        case .inProgress, .pending: return "进行中"
        case .cancelled: return "已取消"
        case .failed: return "失败"
        }
    }
}

// MARK: - activity anchor resolution

/// ④ Pure resolution of a saved activity anchor (`s<stream>:<row>`)
/// against the CURRENT archive + open stream — stream identity decides,
/// never a row index alone, never a numeric page offset. Used by the
/// activity page before positioning; directly testable.
enum WorkerActivityPageResolve {
    enum Resolution: Equatable {
        /// The row lives in a closed segment: (segment id, row index) —
        /// the page expands that segment first, then locates the row.
        case closedRow(segment: Int, row: Int)
        /// The row is in the live open stream.
        case openRow(index: Int)
        /// The row is a lookback entry of the CURRENT derived
        /// generation — never expanded, located by its stable key.
        case lookbackRow(ordinal: UInt64)
    }

    /// ② The positioning plan of one restore — exactly ONE writer
    /// per outcome. A hit anchor means the row-calibration path owns
    /// everything: the owning segment expands, the row's real frame
    /// is read after layout, and ONE write calibrates to the saved
    /// in-screen displacement. The full-page offset is only the
    /// no-hit fallback. Nothing ever scrolls twice.
    enum Plan: Equatable {
        /// Expand `expandSegment`, locate `rowKey`, calibrate so the
        /// row sits `savedViewportY` below the viewport top.
        case rowCalibration(expandSegment: Int?, rowKey: String,
                            savedViewportY: Double?)
        /// No usable anchor: the exact page pixel offset applies.
        case pageOffset(target: Double)
        /// Nothing to position (a following reader).
        case none
    }

    static func restorePlan(memory: WorkerPageMemory,
                            closedSegments: [WorkerActivitySegment],
                            openStreamId: Int,
                            openRows: Int,
                            lookbackDerived: String? = nil,
                            lookbackOrdinals: Set<UInt64> = []) -> Plan {
        guard !memory.following else { return .none }
        if let key = memory.anchorKey,
           let resolution = anchor(key, closedSegments: closedSegments,
                                   openStreamId: openStreamId, openRows: openRows,
                                   lookbackDerived: lookbackDerived,
                                   lookbackOrdinals: lookbackOrdinals) {
            let expand: Int?
            switch resolution {
            case let .closedRow(segment: segmentId, row: _): expand = segmentId
            case .openRow, .lookbackRow: expand = nil
            }
            return .rowCalibration(expandSegment: expand, rowKey: key,
                                   savedViewportY: memory.rowViewportY)
        }
        if let target = memory.offsetY { return .pageOffset(target: target) }
        return .none
    }

    /// The readiness judgement for driving a restore — deliberately
    /// FRAME-FREE: expansion counts as effective once the binding is
    /// committed AND the scroll view is ready. Requiring a frame of
    /// the target segment would be circular: offscreen rows of a
    /// LazyVStack never report frames until scrolled into layout,
    /// which is precisely what the locate exists to do — the restore
    /// would deadlock forever (the iphone-reader-offscreen-review
    /// reproduction).
    static func restoreReadiness(expandedSegments: Set<Int>,
                                 expandSegment: Int?,
                                 scrollViewReady: Bool) -> Bool {
        guard scrollViewReady else { return false }
        guard let expandSegment else { return true }
        return expandedSegments.contains(expandSegment)
    }

    /// The one calibration write: frames are measured in the scroll
    /// view's own viewport space, so the row's document position is
    /// frameMinY + currentOffset; writing (document position − the
    /// saved viewport displacement) lands the row exactly where the
    /// reader left it.
    static func calibrationWrite(currentOffset: Double,
                                 rowFrameMinY: Double,
                                 savedRowViewportY: Double) -> Double? {
        let documentMinY = rowFrameMinY + currentOffset
        return max(0, documentMinY - savedRowViewportY)
    }

    static func anchor(_ key: String,
                       closedSegments: [WorkerActivitySegment],
                       openStreamId: Int,
                       openRows: Int,
                       lookbackDerived: String? = nil,
                       lookbackOrdinals: Set<UInt64> = []) -> Resolution? {
        // 回看行键 `lb:<derived>:<ordinal>`: 只在同一 derived 下命中
        // (复审必修 6) —— 换代后旧锚点自然失效, 恢复回退到页偏移,
        // 绝不把新代内容错认为旧锚点。derived 本身是服务器生成的不
        // 透明标识, 可能含任意字符, 所以按**末段**解析序号。
        if key.hasPrefix("lb:") {
            guard let derived = lookbackDerived,
                  let separatorIndex = key.lastIndex(of: ":"),
                  separatorIndex > key.startIndex,
                  let ordinal = UInt64(key[key.index(after: separatorIndex)...]),
                  lookbackOrdinals.contains(ordinal)
            else { return nil }
            let prefixEnd = key.index(key.startIndex, offsetBy: 3)
            guard separatorIndex > prefixEnd,
                  String(key[prefixEnd..<separatorIndex]) == derived
            else { return nil }
            return .lookbackRow(ordinal: ordinal)
        }
        guard key.hasPrefix("s") else { return nil }
        let parts = key.dropFirst().split(separator: ":")
        guard parts.count == 2,
              let stream = Int(parts[0]), let row = Int(parts[1])
        else { return nil }
        if stream == openStreamId {
            return row < openRows ? .openRow(index: row) : nil
        }
        guard let segment = closedSegments.first(where: { $0.streamId == stream }),
              row < segment.entries.count else { return nil }
        return .closedRow(segment: segment.id, row: row)
    }
}
