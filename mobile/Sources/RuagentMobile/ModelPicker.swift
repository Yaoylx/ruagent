import RuagentCore
import SwiftUI

/// Stable identity of a model option: two providers may legitimately
/// expose the SAME modelId — `modelId` alone is not a key.
struct ModelOptionKey: Hashable {
    var providerId: String
    var modelId: String
}

extension Wire.ModelOption {
    var optionKey: ModelOptionKey {
        ModelOptionKey(providerId: providerId, modelId: modelId)
    }
}

/// Current-session model switch sheet (iphone-brand-and-model-1127),
/// mirroring desktop ModelPicker.tsx: the list is fetched live on open,
/// the current checkmark follows the VERIFIED engine identity (the Mac
/// may switch the model while this sheet is open — a stale list's
/// `current` must not govern), busy/admin refuses at entry AND at
/// submit time, and a CONFIRMATION_REQUIRED challenge carries exact
/// counts with 取消/切换 — never an automatic confirmed retry, never an
/// optimistic local label change.
///
/// Generation discipline: the sheet pins the admission tuple
/// (connection epoch, verified grant, live identity) at OPEN time.
/// Anything that invalidates it — reconnect, revocation/re-grant,
/// engine loss — voids the picker contents AND any in-flight or parked
/// confirmation: nothing of a previous generation may be answered,
/// displayed or confirmed. A switch that already left cannot be
/// cancelled server-side; the UI never claims otherwise.
struct ModelPickerSheet: View {
    @ObservedObject var model: AppModel
    let sessionId: String
    @Environment(\.dismiss) private var dismiss
    @Environment(\.colorScheme) private var scheme

    /// The pick whose reply never arrived: 结果未知 — displayed, never
    /// resent, never applied.
    private struct UnknownPick: Equatable {
        var name: String
    }

    /// The CONFIRMATION_REQUIRED challenge awaiting the user's decision.
    /// `generation` pins it to the exact admission tuple that produced
    /// it — a challenge of an invalidated generation can never be
    /// answered with confirmed=true.
    private struct PendingConfirm: Equatable {
        var generation: Generation
        var providerId: String
        var modelId: String
        var name: String
        var hiddenThinking: UInt32?
        var hiddenReasoning: UInt32?
    }

    /// The admission tuple pinned at open/submit: connection identity
    /// (object identity is not value-comparable, so the epoch int is
    /// the pin), the verified project key and the engine's model at
    /// the time. The sheet is invalid the moment ANY component drifts.
    private struct Generation: Equatable {
        var epoch: Int
        var projectKey: String
        var providerId: String
        var modelId: String
    }

    @State private var loading = true
    @State private var switching = false
    @State private var options: [Wire.ModelOption] = []
    @State private var errorText: String?
    @State private var unknownPick: UnknownPick?
    @State private var pending: PendingConfirm?
    /// The admission tuple pinned when the sheet opened; nil = this
    /// generation is already void.
    @State private var generation: Generation?
    /// Re-fetch token: one live list reload per successful switch so the
    /// list matches the fresh server truth, not optimism.
    @State private var reloadTick = 0

    /// The verified live identity — the checkmark's ONLY source. A nil
    /// engine means no verified truth exists and nothing is checkmarked.
    private var verifiedIdentity: (providerId: String, modelId: String)? {
        guard let engine = model.engines[sessionId],
              let identity = engine.model
        else { return nil }
        return (identity.providerId, identity.modelId)
    }

    /// The CURRENT admission tuple as observed right now.
    private func currentGeneration() -> Generation? {
        guard model.rowsVisible(sessionId: sessionId),
              let projectKey = model.projectOf[sessionId],
              let identity = verifiedIdentity
        else { return nil }
        return Generation(epoch: model.connEpoch, projectKey: projectKey,
                          providerId: identity.providerId, modelId: identity.modelId)
    }

    /// Whether the pinned generation still holds: connection epoch,
    /// grant, project routing AND the live identity all unchanged.
    private func generationValid() -> Bool {
        guard let generation, let current = currentGeneration() else { return false }
        return generation == current
    }

    /// Grant + engine + idle admission check, evaluated at tap time and
    /// again inside the submit task right before the request leaves.
    private func admissionError() -> String? {
        guard model.rowsVisible(sessionId: sessionId) else {
            return "授权未核验，不能切换模型"
        }
        guard let engine = model.engines[sessionId] else {
            return "会话未接入，不能切换模型"
        }
        if engine.activeTurnId != nil { return "回合进行中不能切换模型" }
        if engine.adminRunning != nil { return "管理操作进行中不能切换模型" }
        return nil
    }

    /// Classify a reply error for display. NOT_AUTHORIZED on this
    /// surface means the daemon never opened it (old Mac build) or the
    /// grant is gone — the message must not pretend either way.
    private static func describe(_ error: Error) -> String {
        if case let KernelError.rpc(_, message, data) = error {
            switch data?.code.rawValue {
            case "NOT_AUTHORIZED":
                return "当前后台不允许手机切换，请检查项目授权或更新 Mac 版"
            case "TURN_RUNNING":
                return "回合或管理操作进行中，不能切换模型"
            default:
                return message
            }
        }
        if error is KernelError { return "连接已断开，请重试" }
        return "操作失败：\(error.localizedDescription)"
    }

    var body: some View {
        NavigationStack {
            List {
                if !generationValid() {
                    Section {
                        Label("连接或授权已变化，此选择器已失效——请关闭后重新打开。",
                              systemImage: "exclamationmark.triangle")
                            .font(.system(size: DSTheme.Font.xs))
                            .foregroundStyle(DSTheme.error(scheme))
                    }
                } else {
                    contentSections
                }
            }
            .navigationTitle("切换模型")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("关闭") { dismiss() }
                }
            }
        }
        .task(id: reloadTick) {
            await load()
        }
        // Generation drift has two shapes. A successful switch changes
        // the identity component legitimately — the picker re-pins to
        // the new truth instead of dying (the challenge it came from
        // is already consumed). A connection/grant/project change is
        // death: the parked confirmation and stale options die with
        // the old generation and must never be answered or shown.
        // Busy starting invalidates any parked challenge: the answer
        // must never be issued against a running turn/admin op — not
        // even "the turn has ended since": the challenge was composed
        // for the idle state it was raised in.
        .onChange(of: model.engines[sessionId]?.activeTurnId) { _, turnId in
            if turnId != nil { pending = nil }
        }
        .onChange(of: model.engines[sessionId]?.adminRunning) { _, admin in
            if admin != nil { pending = nil }
        }
        .onDisappear {
            // The sheet is gone: a parked challenge has no user left
            // to answer it — it dies here, never popping back later.
            pending = nil
        }
        .onChange(of: currentGeneration()) { _, current in
            guard let pinned = generation else { return }
            guard let current else {
                // No verified truth at all (reconnect/revoke/engine
                // loss): void the generation — nothing of the old one
                // may be answered or displayed.
                generation = nil
                pending = nil
                options = []
                errorText = nil
                unknownPick = nil
                return
            }
            if pinned.epoch != current.epoch || pinned.projectKey != current.projectKey {
                generation = nil
                pending = nil
                options = []
                errorText = nil
                unknownPick = nil
            } else if pinned.providerId != current.providerId
                        || pinned.modelId != current.modelId {
                // Identity changed while the connection/grant stayed:
                // a switch landed (ours or the Mac's). Re-pin — and
                // drop any parked challenge: it belongs to the OLD
                // identity and must not be answered now.
                generation = current
                pending = nil
            }
        }
        .interactiveDismissDisabled(switching)
        .alert("确认切换？", isPresented: Binding(
            get: { pending != nil && generationValid() },
            set: { if !$0 { pending = nil } }
        )) {
            Button("切换") {
                // The answer replays NOTHING: it re-verifies admission
                // and generation at this exact moment, then issues ONE
                // confirmed write for the pinned target.
                if let pending, generationValid() {
                    attempt(providerId: pending.providerId,
                            modelId: pending.modelId,
                            name: pending.name, confirmed: true,
                            generation: pending.generation)
                }
                self.pending = nil
            }
            Button("取消", role: .cancel) { pending = nil }
        } message: {
            if let pending {
                Text(confirmationText(pending))
            }
        }
    }

    @ViewBuilder
    private var loadingSection: some View {
        Section {
            HStack(spacing: 8) {
                ProgressView()
                Text("读取模型列表…")
                    .font(.system(size: DSTheme.Font.sm))
                    .foregroundStyle(DSTheme.ink3(scheme))
            }
        }
    }

    @ViewBuilder
    private var contentSections: some View {
        if let unknownPick {
            Section {
                Label("「\(unknownPick.name)」的切换请求未收到响应，结果未知——不会自动重试；重新连接后以会话实际模型为准。",
                      systemImage: "exclamationmark.triangle")
                    .font(.system(size: DSTheme.Font.xs))
                    .foregroundStyle(DSTheme.error(scheme))
            }
        }
        if let errorText {
            Section {
                Text(errorText)
                    .font(.system(size: DSTheme.Font.xs))
                    .foregroundStyle(DSTheme.error(scheme))
            }
        }
        if loading && options.isEmpty && errorText == nil {
            loadingSection
        }
        Section {
            ForEach(options, id: \.optionKey) { option in
                modelRow(option)
            }
        } footer: {
            Text("其他管理设置仅在 Mac 端可用。")
                .font(.system(size: DSTheme.Font.xs))
        }
        effortSection
    }

    /// The effort rows of the CURRENT verified model only — sourced
    /// from the list entry matching the engine's verified identity
    /// (never a stale `list.current` of a model the session no longer
    /// runs, so a model switch can never hand the previous model's
    /// efforts to the new one). Hidden entirely when the model offers
    /// no adjustable efforts (nil-only or single entry).
    @ViewBuilder
    private var effortSection: some View {
        if let verified = verifiedIdentity,
           let current = options.first(where: {
               $0.providerId == verified.providerId && $0.modelId == verified.modelId
           }),
           let efforts = current.efforts, efforts.count > 1 {
            let engineEffort = model.engines[sessionId]?.model?.effort
            Section("强度") {
                ForEach(Array(efforts.enumerated()), id: \.offset) { _, effort in
                    effortRow(effort, currentEffort: engineEffort,
                              defaultEffort: current.defaultEffort)
                }
            }
        }
    }

    @ViewBuilder
    private func effortRow(_ effort: String?, currentEffort: String?,
                           defaultEffort: String?) -> some View {
        // The checkmark is the VERIFIED engine effort — nil and the
        // string "none" are different facts and check different rows.
        let isCurrent = effort == currentEffort
        Button {
            attemptEffort(effort)
        } label: {
            HStack(spacing: 8) {
                Image(systemName: "checkmark")
                    .font(.system(size: 12))
                    .opacity(isCurrent ? 1 : 0)
                    .foregroundStyle(DSTheme.accent(scheme))
                if let effort {
                    Text(effort)
                        .font(.system(size: DSTheme.Font.base))
                        .foregroundStyle(DSTheme.ink(scheme))
                } else {
                    // Hosted nil = no explicit effort is sent — the
                    // PROVIDER decides. The configured defaultEffort is
                    // NEVER presented as what nil sends.
                    Text("不指定（由服务商决定）")
                        .font(.system(size: DSTheme.Font.base))
                        .foregroundStyle(DSTheme.ink(scheme))
                }
                Spacer()
                if effort == nil, let defaultEffort {
                    Text("配置默认 \(defaultEffort)")
                        .font(.system(size: DSTheme.Font.xs))
                        .foregroundStyle(DSTheme.ink4(scheme))
                }
            }
            .frame(minHeight: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(isCurrent || switching || !generationValid())
        .accessibilityLabel(isCurrent
            ? "\(effort ?? "不指定")，当前强度"
            : "强度设为 \(effort ?? "不指定")")
    }

    /// One effort write: the exact same generation/admission/in-flight
    /// discipline as a model switch — one write at a time shared with
    /// `switching`, verified again inside the task right before it
    /// leaves. No confirmation flow exists for efforts (only
    /// model/switch carries the hidden-record impact); errors render
    /// honestly, unknowns never resend.
    private func attemptEffort(_ effort: String?) {
        if let reason = admissionError() {
            errorText = reason
            return
        }
        guard let generation, generationValid() else {
            errorText = "连接或授权已变化，请重新打开选择器"
            return
        }
        guard !switching else { return }
        switching = true
        errorText = nil
        Task {
            defer { switching = false }
            guard self.generation == generation, generationValid() else { return }
            guard admissionError() == nil else { return }
            do {
                _ = try await model.modelSetEffort(
                    sessionId: sessionId, effort: effort)
                guard generationValid() else { return }
                // The identity did not change hands — the effort lives
                // inside the same (provider, model) generation. The
                // checkmark itself follows the durable model/changed.
                reloadTick += 1
            } catch KernelError.disconnected {
                guard generationValid(), self.generation == generation else { return }
                unknownPick = UnknownPick(
                    name: effort ?? "不指定")
            } catch {
                guard generationValid(), self.generation == generation else { return }
                errorText = Self.describe(error)
            }
        }
    }

    @ViewBuilder
    private func modelRow(_ option: Wire.ModelOption) -> some View {
        // The checkmark follows the VERIFIED engine identity — the
        // list's own `current` is only a fallback hint for daemons
        // whose engine truth has not attached yet.
        let verified = verifiedIdentity
        let isCurrent = verified.map {
            $0.providerId == option.providerId && $0.modelId == option.modelId
        } ?? (option.current == true)
        Button {
            attempt(providerId: option.providerId, modelId: option.modelId,
                    name: option.name, confirmed: false, generation: generation)
        } label: {
            HStack(spacing: 8) {
                Image(systemName: "checkmark")
                    .font(.system(size: 12))
                    .opacity(isCurrent ? 1 : 0)
                    .foregroundStyle(DSTheme.accent(scheme))
                VStack(alignment: .leading, spacing: 2) {
                    Text(option.name)
                        .font(.system(size: DSTheme.Font.base))
                        .foregroundStyle(DSTheme.ink(scheme))
                    Text("\(option.providerId)/\(option.modelId)")
                        .font(.system(size: DSTheme.Font.xs))
                        .foregroundStyle(DSTheme.ink4(scheme))
                }
                Spacer()
                if switching, !isCurrent {
                    ProgressView()
                        .scaleEffect(0.7)
                }
            }
            .frame(minHeight: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        // current rows are inert; `switching` blocks double-taps for
        // the whole in-flight duration — one write at a time.
        .disabled(isCurrent || switching || !generationValid())
        .accessibilityLabel(isCurrent
            ? "\(option.name)，当前模型"
            : "切换到 \(option.name)")
    }

    /// Desktop ModelPicker.tsx dialog wording: exact counts, records
    /// stay in the session. Absent counts are omitted entirely — never
    /// shown as an invented zero.
    private func confirmationText(_ pending: PendingConfirm) -> String {
        var parts: [String] = []
        if let thinking = pending.hiddenThinking {
            parts.append("thinking 数：\(thinking)")
        }
        if let reasoning = pending.hiddenReasoning {
            parts.append("reasoning 数：\(reasoning)")
        }
        let impact = parts.isEmpty ? "部分记录" : parts.joined(separator: "、")
        return "切换到 \(pending.name)：将有 \(impact) 不发给目标模型（记录仍保存在会话里）。"
    }

    private func load() async {
        // First load pins the generation; a load of the voided
        // generation never repopulates the sheet.
        if generation == nil { generation = currentGeneration() }
        guard generationValid() else { return }
        do {
            let fetched = try await model.modelList(sessionId: sessionId)
            guard generationValid() else { return }
            options = fetched
            errorText = nil
        } catch {
            if generationValid() {
                errorText = Self.describe(error)
            }
        }
        loading = false
    }

    /// One switch attempt. `generation` is the admission tuple of the
    /// moment the user acted (row tap or confirmation answer): it is
    /// re-verified right before the write leaves AND before any reply
    /// mutates sheet state. Nothing replays automatically.
    private func attempt(providerId: String, modelId: String, name: String,
                         confirmed: Bool, generation: Generation?) {
        if let reason = admissionError() {
            errorText = reason
            return
        }
        guard let generation, generationValid() else {
            errorText = "连接或授权已变化，请重新打开选择器"
            return
        }
        // Double-tap guard: one write in flight at a time.
        guard !switching else { return }
        switching = true
        errorText = nil
        Task {
            defer { switching = false }
            // The instant between the tap and the write: final check of
            // BOTH the generation pin and live admission (a turn or
            // admin operation may have started after the tap).
            guard self.generation == generation, generationValid() else { return }
            guard admissionError() == nil else { return }
            do {
                _ = try await model.modelSwitch(
                    sessionId: sessionId, providerId: providerId,
                    modelId: modelId, confirmed: confirmed)
                guard generationValid() else { return }
                // Confirmed by the server: the visible label converges
                // via model/changed — the list reloads against the
                // fresh server truth.
                reloadTick += 1
            } catch let KernelError.rpc(_, _, data)
            where data?.code.rawValue == "CONFIRMATION_REQUIRED" && !confirmed {
                // A challenge belongs ONLY to its generation: if the
                // tuple drifted while the write was in flight, this
                // alert must never appear — it could otherwise be
                // answered against a new connection or a running turn.
                guard generationValid(), self.generation == generation else { return }
                pending = PendingConfirm(
                    generation: generation,
                    providerId: providerId, modelId: modelId, name: name,
                    hiddenThinking: data?.hiddenThinking,
                    hiddenReasoning: data?.hiddenReasoning)
            } catch KernelError.disconnected {
                // Executed-or-not is unknown: surface it, never resend.
                guard generationValid(), self.generation == generation else { return }
                unknownPick = UnknownPick(name: name)
            } catch {
                // A late business error of a dead generation never
                // surfaces: no stale error may pop after the sheet's
                // world already moved on.
                guard generationValid(), self.generation == generation else { return }
                errorText = Self.describe(error)
            }
        }
    }

}
