import SwiftUI
import RuagentCore

/// Composer aligned with desktop Composer.tsx: raised rounded-xl white /
/// dark tile, token shadow, growing text field, circular send button and
/// a separate ordinary stop control. No steering/follow-up control channel
/// is exposed on the phone.
public struct ChatComposer: View {
    @Binding var draft: String
    let canSend: Bool
    let running: Bool
    let stopRequested: Bool
    /// Current-session model label on the board's second row — a
    /// discoverable 44pt button when `onModelTap` is given (iphone-
    /// brand-and-model-1127), plain text otherwise.
    var modelLabel: String? = nil
    /// Tap target for the model switch sheet; nil while switching is
    /// not allowed (turn running / grant unverified) — the label then
    /// renders inert, exactly like the desktop's disabled picker.
    var onModelTap: (() -> Void)? = nil
    /// State-dependent placeholder like the desktop (`内核没有运行` /
    /// `给内核发消息`).
    var placeholder: String = "发消息给内核…"
    let onSend: () -> Void
    let onStop: () -> Void
    @Environment(\.colorScheme) private var scheme
    @FocusState private var focused: Bool
    @State private var measuredHeight: CGFloat = 40

    public init(draft: Binding<String>, canSend: Bool, running: Bool,
                stopRequested: Bool, modelLabel: String? = nil,
                onModelTap: (() -> Void)? = nil,
                placeholder: String = "发消息给内核…",
                onSend: @escaping () -> Void,
                onStop: @escaping () -> Void) {
        _draft = draft
        self.canSend = canSend
        self.running = running
        self.stopRequested = stopRequested
        self.modelLabel = modelLabel
        self.onModelTap = onModelTap
        self.placeholder = placeholder
        self.onSend = onSend
        self.onStop = onStop
    }

private struct EditorHeightKey: PreferenceKey {
    static let defaultValue: CGFloat = 40
    static func reduce(value: inout CGFloat, nextValue: () -> CGFloat) {
        value = nextValue()
    }
}

    public var body: some View {
        // Desktop Composer.tsx:177-240 — ONE raised rounded-xl board
        // holding the textarea AND a second row with (left) model label
        // and (right) a low-contrast neutral stop capsule + the round
        // black/white send arrow. No loud standalone stop row outside
        // the board (errata §3).
        VStack(spacing: 8) {
            ZStack(alignment: .topLeading) {
                if draft.isEmpty {
                    Text(placeholder)
                        .font(.system(size: DSTheme.Font.base))
                        .foregroundStyle(DSTheme.ink4(scheme))
                        .padding(.horizontal, 11)
                        .padding(.vertical, 12)
                        .allowsHitTesting(false)
                }
                // Both TextEditor and TextField(axis:) expand to any
                // proposed height (verified on device twice). The only
                // reliable growing-editor pattern: an invisible Text
                // replica measures the content height, the editor is
                // framed exactly by it.
                ZStack(alignment: .topLeading) {
                    Text(draft.isEmpty ? " " : draft + "\n ")
                        .font(.system(size: DSTheme.Font.base))
                        .lineSpacing(3)
                        .padding(.horizontal, 11)
                        .padding(.vertical, 9)
                        .hidden()
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .accessibilityHidden(true)
                        .background(
                            GeometryReader { geo in
                                Color.clear.preference(
                                    key: EditorHeightKey.self,
                                    value: geo.size.height)
                            }
                        )
                    TextEditor(text: $draft)
                        .focused($focused)
                        .font(.system(size: DSTheme.Font.base))
                        .lineSpacing(3)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 4)
                        .scrollContentBackground(.hidden)
                        .background(.clear)
                        .accessibilityLabel("消息输入")
                        .accessibilityIdentifier("composer-editor")
                }
                .frame(height: min(132, max(40, measuredHeight)))
                .onPreferenceChange(EditorHeightKey.self) { value in
                    measuredHeight = value
                }
            }
            // Second row INSIDE the board: model label (read-only),
            // spacer, neutral stop capsule, round send button.
            HStack(spacing: 8) {
                if let modelLabel, !modelLabel.isEmpty {
                    if let onModelTap {
                        Button(action: onModelTap) {
                            HStack(spacing: 4) {
                                Text(modelLabel)
                                    .font(.system(size: DSTheme.Font.sm))
                                    .lineLimit(1)
                                Image(systemName: "chevron.down")
                                    .font(.system(size: 9))
                            }
                            .foregroundStyle(DSTheme.ink3(scheme))
                            .padding(.horizontal, 8)
                            .padding(.vertical, 4)
                            // 44pt hit area, visually quiet like the
                            // desktop's hover-only picker row.
                            .contentShape(Rectangle())
                        }
                        .buttonStyle(.plain)
                        .frame(minHeight: 44)
                        .accessibilityLabel("切换模型")
                    } else {
                        Text(modelLabel)
                            .font(.system(size: DSTheme.Font.sm))
                            .foregroundStyle(DSTheme.ink3(scheme))
                            .lineLimit(1)
                    }
                }
                Spacer(minLength: 0)
                if running {
                    Button(action: onStop) {
                        HStack(spacing: 5) {
                            Image(systemName: "stop.fill")
                                .font(.system(size: 9))
                            Text(stopRequested ? "正在停止" : "停止")
                                .font(.system(size: DSTheme.Font.sm))
                        }
                        .foregroundStyle(DSTheme.ink(scheme))
                        .padding(.horizontal, 12)
                        .padding(.vertical, 4)
                        // Low-contrast tile-hover capsule exactly like the
                        // desktop's bg-tile-hover pill — visually quiet,
                        // but the hit area stays 44pt (errata §3).
                        .background(DSTheme.tileHover(scheme))
                        .clipShape(Capsule())
                        .frame(minHeight: 44)
                        .contentShape(Capsule())
                    }
                    .buttonStyle(.plain)
                    .disabled(stopRequested)
                    .opacity(stopRequested ? 0.5 : 1)
                    .accessibilityHint("普通停止当前回合，会话继续在后台")
                }
                Button(action: onSend) {
                    Image(systemName: "arrow.up")
                        .font(.system(size: 13, weight: .semibold))
                        .foregroundStyle(canSend ? DSTheme.accentInk(scheme) : DSTheme.ink4(scheme))
                        .frame(width: 28, height: 28)
                        .background(canSend ? DSTheme.accent(scheme) : Color.clear)
                        .clipShape(Circle())
                        // size-7 visual like the desktop, 44pt hit area
                        .frame(width: 44, height: 44)
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .disabled(!canSend)
                .accessibilityLabel("发送")
                .accessibilityHint("发送消息")
            }
        }
        .padding(.horizontal, 12)
        .padding(.top, 10)
        .padding(.bottom, 8)
        .background(DSTheme.composer(scheme))
        .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.xl))
        .composerShadow()
        .padding(.horizontal, 10)
        .padding(.bottom, 8)
        .background(DSTheme.bg(scheme))
    }
}
