import SwiftUI
import MarkdownUI
import HighlightSwift
#if canImport(JavaScriptCore)
import JavaScriptCore
import RuagentCore
#endif

/// Model-output markdown, aligned with `desktop/src/styles/markdown.css` and
/// `desktop/src/ui/common/Markdown.tsx` (iphone-chat-mac-parity-1126 errata
/// §2):
///
/// - Parsing/rendering is MarkdownUI 2.4.1 (cmark-gfm: tables, fenced code,
///   strikethrough, task lists, autolinks). No HTML is interpreted (cmark
///   renders raw HTML as text), tables and fences are never dropped.
/// - Fenced code runs through HighlightSwift (highlight.js over
///   JavaScriptCore — not a web engine) with the github light/dark themes,
///   the closest match of desktop's shiki themes. Languages unknown to
///   highlight.js fall back to plain monospaced text. The language set the
///   desktop highlights (desktop highlight.ts LANGUAGES) is the highlighter's
///   full bundle — a superset, never fewer languages.
/// - Images never hit the network — block AND inline providers are replaced
///   with an offline placeholder.
/// - Only http/https/mailto links open (desktop sanitize).
/// - A mid-stream document (`streaming: true`) renders as-is; cmark parses
///   the incomplete fence as an open code block, matching streamdown's
///   tolerant output closely enough for a streaming surface.
public struct MarkdownText: View {
    public let text: String
    public var streaming: Bool = false
    @Environment(\.colorScheme) private var scheme
    @Environment(\.openURL) private var openURL

    public init(_ text: String, streaming: Bool = false) {
        self.text = text
        self.streaming = streaming
    }

    public var body: some View {
        Markdown(text)
            .markdownTheme(MarkdownUI.Theme.ruagent(scheme))
            .markdownImageProvider(.placeholder)
            .markdownInlineImageProvider(.placeholder)
            .environment(\.openURL, OpenURLAction { url in
                guard let schemeName = url.scheme?.lowercased(),
                      ["http", "https", "mailto"].contains(schemeName)
                else { return .handled }
                openURL(url)
                return .handled
            })
            .textSelection(.enabled)
    }
}


/// Fenced code highlighted through highlight.js running in JavaScriptCore
/// (no web engine) with github light/dark token colors. The stock CodeText
/// path is bypassed deliberately: its class-CSS import loses keyword colors
/// on iOS (measured on device: red keyword pixels absent, comments only),
/// because NSAttributedString's importer applies stylesheet classes
/// inconsistently across platforms. We rewrite hljs class spans to INLINE
/// styles — the form the importer honors everywhere — with the same github
/// colors the desktop's shiki uses.
public struct HighlightedCode: View {
    public let text: String
    public let language: String?
    @Environment(\.colorScheme) private var scheme
    public init(text: String, language: String?) {
        self.text = text; self.language = language
    }

    public var body: some View {
        Text(resolved)
            .textSelection(.enabled)
    }

    /// highlight.js runs synchronously but memoized per (text, language,
    /// scheme): fence bodies are short and stable while scrolling, so the
    /// JS engine costs a few milliseconds exactly once per distinct fence.
    /// An async task lifecycle was avoided deliberately — neither .task
    /// nor .onAppear fired reliably inside MarkdownUI's block rendering on
    /// iOS 17+ (verified on device), which silently dropped all colors.
    private var resolved: AttributedString {
        InlineHighlighter.renderCached(text, language: language, dark: scheme == .dark)
    }
}

public enum Highlighter {
    public static let shared = HLJSRunner()

    /// Public for testability. Runs the JS engine off-thread.
    public final class HLJSRunner: Sendable {
        public init() {}
        public func highlight(_ text: String, language: String?, dark: Bool) async -> AttributedString {
            await Task.detached(priority: .userInitiated) {
                InlineHighlighter.render(text, language: language, dark: dark)
            }.value
        }
    }
}

enum InlineHighlighter {
    /// Recursive: render() holds the lock while the cache wrapper also
    /// locks; a plain NSLock deadlocked the first fence (verified on
    /// device: the body never resolved, falling back to plain text).
    private static let lock = NSRecursiveLock()
    private static var cachedHLJS: AnyObject?

    private static var cache: [String: AttributedString] = [:]

    static func renderCached(_ text: String, language: String?, dark: Bool) -> AttributedString {
        let key = "\(dark)#\(language ?? "")#\(text.hashValue)\(text.count)"
        lock.lock()
        if let hit = cache[key] { lock.unlock(); return hit }
        lock.unlock()
        let rendered = render(text, language: language, dark: dark)
        lock.lock()
        if cache.count > 200 { cache.removeAll() }
        cache[key] = rendered
        lock.unlock()
        return rendered
    }

    static func render(_ text: String, language: String?, dark: Bool) -> AttributedString {
        guard !text.isEmpty else { return AttributedString(text) }
        // The desktop's exact language list — unknown languages render
        // plain, no highlightAuto pass (the desktop never auto-detects
        // either; it is the most expensive path). Oversized blocks stay
        // plain so scrolling never stalls (errata §4).
        guard let resolved = resolveLanguage(language),
              text.utf8.count <= highlightByteLimit
        else { return AttributedString(text) }
        lock.lock()
        defer { lock.unlock() }
        guard let markup = highlightMarkup(text, language: resolved) else {
            return AttributedString(text)
        }
        let highlighted = attributedFromMarkup(markup, dark: dark)
        // EXACT equality only (errata §4): the span parser must recompose
        // the source character-for-character. Any mismatch falls back to
        // the complete original text — never a length heuristic.
        guard String(highlighted.characters) == text else {
            return AttributedString(text)
        }
        return highlighted
    }

    /// The desktop's exact language set (desktop/src/ui/common/highlight.ts
    /// LANGUAGES) plus its alias table.
    static let languages: Set<String> = [
        "typescript", "tsx", "javascript", "json", "bash", "shellscript",
        "rust", "python", "toml", "yaml", "markdown", "diff", "html",
        "css", "go",
    ]
    static let aliases: [String: String] = [
        "ts": "typescript", "js": "javascript", "jsx": "tsx",
        "sh": "shellscript", "shell": "shellscript", "zsh": "shellscript",
        "rs": "rust", "py": "python", "yml": "yaml", "md": "markdown",
    ]
    /// hljs language ids where they differ from the shiki names.
    static let hljsName: [String: String] = [
        "tsx": "typescript", "jsx": "javascript", "shellscript": "bash",
    ]
    static let highlightByteLimit = 200_000

    static func resolveLanguage(_ raw: String?) -> String? {
        let lower = (raw ?? "").trimmingCharacters(in: .whitespaces).lowercased()
        let resolved = aliases[lower] ?? lower
        return languages.contains(resolved) ? resolved : nil
    }

    /// Load HighlightSwift's bundled highlight.min.js into one JSContext.
    /// `text` and the language cross into JS as real JS VALUES (errata §4)
    /// — never interpolated into evaluated source; the evaluated function
    /// body is a fixed string.
    private static func highlightMarkup(_ text: String, language: String) -> String? {
        #if canImport(JavaScriptCore)
        guard let context = jsContext() else { return nil }
        context.setObject(text, forKeyedSubscript: "src" as NSString)
        context.setObject(hljsName[language] ?? language, forKeyedSubscript: "lang" as NSString)
        guard let result = context.evaluateScript(
            "(function(){try{return hljs.highlight(src,{language:lang,ignoreIllegals:true}).value}catch(e){return null}})()"),
              !result.isNull, !result.isUndefined else { return nil }
        return result.toString()
        #else
        return nil
        #endif
    }

    #if canImport(JavaScriptCore)
    private static func jsContext() -> JSContext? {
        if let cached = cachedHLJS as? JSContext { return cached }
        guard let url = highlightJSURL(),
              let source = try? String(contentsOf: url),
              let context = JSContext() else { return nil }
        context.evaluateScript(source)
        cachedHLJS = context
        return context
    }

    private static func highlightJSURL() -> URL? {
        // HighlightSwift processes its HighlightJS directory as bundle
        // resources: in an app the file lands in
        // HighlightSwift_HighlightSwift.bundle next to the executable.
        let direct = Bundle.main.bundleURL
            .appendingPathComponent("HighlightSwift_HighlightSwift.bundle/highlight.min.js")
        if FileManager.default.fileExists(atPath: direct.path) { return direct }
        for bundle in Bundle.allBundles + Bundle.allFrameworks {
            if let url = bundle.url(forResource: "highlight.min", withExtension: "js") {
                return url
            }
        }
        return nil
    }
    #endif

    /// Parse hljs's flat `<span class="hljs-x">…</span>` markup directly
    /// into an AttributedString. No HTML importer is involved anywhere:
    /// its class-CSS handling proved inconsistent on iOS (keyword colors
    /// silently dropped), so the github colors are applied straight onto
    /// the runs. Nested spans inherit the innermost mapped color.
    static func attributedFromMarkup(_ markup: String, dark: Bool) -> AttributedString {
        var result = AttributedString()
        var index = markup.startIndex
        // Stack of active span colors.
        var colors: [String?] = []
        func appendText(_ raw: Substring) {
            guard !raw.isEmpty else { return }
            var piece = AttributedString(decodeEntities(String(raw)))
            if let color = colors.last(where: { $0 != nil }) ?? nil {
                piece.foregroundColor = hexColor(color)
            }
            result.append(piece)
        }
        var textStart = index
        while index < markup.endIndex {
            if markup[index] == "<" {
                if let close = markup[index...].firstIndex(of: ">") {
                    let tag = markup[index...close]
                    appendText(markup[textStart..<index])
                    if tag.hasPrefix("<span") {
                        if let classRange = tag.range(of: "class=\""),
                           let quoteEnd = markup[classRange.upperBound...].firstIndex(of: "\"") {
                            let name = String(markup[classRange.upperBound..<quoteEnd])
                            colors.append(GithubCSS.color(for: name, dark: dark))
                        } else {
                            colors.append(nil)
                        }
                    } else if tag.hasPrefix("</span") {
                        _ = colors.popLast()
                    }
                    index = markup.index(after: close)
                    textStart = index
                    continue
                }
            }
            index = markup.index(after: index)
        }
        appendText(markup[textStart...])
        return result
    }

    /// Entities decode with `&amp;` LAST (errata §4): highlight.js escapes
    /// `&` first, so markup `&amp;lt;` means the source text was the four
    /// characters `&lt;` — decoding `&amp;` first would double-decode it
    /// into `<` and corrupt the integrity check.
    private static func decodeEntities(_ text: String) -> String {
        text.replacingOccurrences(of: "&lt;", with: "<")
            .replacingOccurrences(of: "&gt;", with: ">")
            .replacingOccurrences(of: "&quot;", with: "\"")
            .replacingOccurrences(of: "&#x27;", with: "'")
            .replacingOccurrences(of: "&#39;", with: "'")
            .replacingOccurrences(of: "&amp;", with: "&")
    }

    private static func hexColor(_ hex: String) -> Color {
        var value: UInt64 = 0
        Scanner(string: String(hex.dropFirst())).scanHexInt64(&value)
        return Color(
            red: Double((value >> 16) & 0xFF) / 255,
            green: Double((value >> 8) & 0xFF) / 255,
            blue: Double(value & 0xFF) / 255)
    }
}

/// NSAttributedString's HTML importer — the pipeline HighlightSwift is
/// built on — does not evaluate descendant selectors or multi-class
/// selectors, so a stock highlight.js theme silently drops most colors
/// (verified on device: `.hljs-comment` colored, `.hljs-keyword` not).
/// These sheets flatten the github light/dark themes into simple
/// single-class rules the importer does honor. Token colors are the
/// github values (desktop's shiki pair is github light/dark too).
enum GithubCSS {
    /// github light/dark token colors by hljs class name (the same palette
    /// shiki's github themes use).
    static func color(for className: String, dark: Bool) -> String? {
        // A span may carry several classes; the most specific wins.
        let classes = className.split(separator: " ").map(String.init)
        for name in classes {
            if let color = single(name, dark: dark) { return color }
        }
        return nil
    }

    private static func single(_ name: String, dark: Bool) -> String? {
        let light: [String: String] = [
            "hljs-comment": "#6e7781", "hljs-quote": "#6e7781",
            "hljs-keyword": "#cf222e", "hljs-doctag": "#cf222e",
            "hljs-template-tag": "#cf222e", "hljs-operator": "#cf222e",
            "hljs-string": "#0a3069", "hljs-regexp": "#0a3069",
            "hljs-number": "#0550ae", "hljs-literal": "#0550ae",
            "hljs-built_in": "#0550ae", "hljs-attr": "#0550ae",
            "hljs-attribute": "#0550ae", "hljs-type": "#0550ae",
            "hljs-variable": "#953800", "hljs-template-variable": "#953800",
            "hljs-title": "#8250df", "hljs-section": "#0550ae",
            "hljs-name": "#116329", "hljs-symbol": "#0550ae",
            "hljs-bullet": "#0550ae", "hljs-link": "#0550ae",
            "hljs-meta": "#0550ae",
            "hljs-addition": "#116329", "hljs-deletion": "#82071e",
        ]
        let darkMap: [String: String] = [
            "hljs-comment": "#8b949e", "hljs-quote": "#8b949e",
            "hljs-keyword": "#ff7b72", "hljs-doctag": "#ff7b72",
            "hljs-template-tag": "#ff7b72", "hljs-operator": "#ff7b72",
            "hljs-string": "#a5d6ff", "hljs-regexp": "#a5d6ff",
            "hljs-number": "#79c0ff", "hljs-literal": "#79c0ff",
            "hljs-built_in": "#79c0ff", "hljs-attr": "#79c0ff",
            "hljs-attribute": "#79c0ff", "hljs-type": "#79c0ff",
            "hljs-variable": "#79c0ff", "hljs-template-variable": "#79c0ff",
            "hljs-title": "#d2a8ff", "hljs-section": "#79c0ff",
            "hljs-name": "#7ee787", "hljs-symbol": "#79c0ff",
            "hljs-bullet": "#79c0ff", "hljs-link": "#79c0ff",
            "hljs-meta": "#79c0ff",
            "hljs-addition": "#aff5b4", "hljs-deletion": "#ffdcd7",
        ]
        return (dark ? darkMap : light)[name]
    }


}

/// Fenced code: monospaced, horizontally scrollable, highlighted through
/// highlight.js (github theme pair), with a copy affordance. markdown.css:
/// font-mono, text-xs (12px), leading 1.55, code background, radius sm (10),
/// padding 10×12.
private struct CodeBlock: View {
    let configuration: CodeBlockConfiguration
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        ScrollView(.horizontal, showsIndicators: false) {
            highlighted
                .padding(.vertical, 10)
                .padding(.horizontal, 12)
        }
        .background(DSTheme.codeBg(scheme))
        .clipShape(RoundedRectangle(cornerRadius: DSTheme.Radius.sm))
        .overlay(alignment: .topTrailing) { copyButton }
    }

    @ViewBuilder
    private var highlighted: some View {
        if #available(iOS 16.1, macOS 13.0, *) {
            HighlightedCode(text: configuration.content, language: configuration.language)
                .font(.system(size: DSTheme.Font.xs, design: .monospaced))
                .lineSpacing(DSTheme.Font.xs * 0.55)
        } else {
            // iOS 17 is the floor so this branch is unreachable in practice;
            // it keeps macOS 14 driver builds honest either way.
            Text(configuration.content)
                .font(.system(size: DSTheme.Font.xs, design: .monospaced))
                .lineSpacing(DSTheme.Font.xs * 0.55)
        }
    }

    private var copyButton: some View {
        Button {
            #if canImport(UIKit)
            UIPasteboard.general.string = configuration.content
            #endif
        } label: {
            Image(systemName: "doc.on.doc")
                .font(.system(size: 11))
                .foregroundStyle(DSTheme.ink4(scheme))
                .frame(width: 28, height: 28)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel("复制代码")
    }
}

/// Never a network fetch: both image entry points render a static
/// placeholder chip (desktop shows a placeholder too — it never loads
/// remote images in model output either).
private struct OfflineImageProvider: ImageProvider {
    func makeImage(url: URL?) -> some View {
        placeholder(url: url)
    }
    private func placeholder(url: URL?) -> some View {
        HStack(spacing: 4) {
            Image(systemName: "photo")
            Text(url?.lastPathComponent ?? "图片")
        }
        .font(.system(size: DSTheme.Font.xs))
        .foregroundStyle(.secondary)
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
        .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: DSTheme.Radius.xs))
    }
}

private struct OfflineInlineImageProvider: InlineImageProvider {
    func image(with url: URL, label: String) async throws -> Image {
        Image(systemName: "photo")
    }
}

extension ImageProvider where Self == OfflineImageProvider {
    static var placeholder: Self { OfflineImageProvider() }
}

extension InlineImageProvider where Self == OfflineInlineImageProvider {
    static var placeholder: Self { OfflineInlineImageProvider() }
}

extension MarkdownUI.Theme {
    /// markdown.css values on top of MarkdownUI's github-flavored base:
    /// base size 14 / leading 1.6, semibold tight headings, underlined
    /// links, inline code chips, blockquote bar, hairline table borders.
    static func ruagent(_ scheme: ColorScheme) -> MarkdownUI.Theme {
        .gitHub
        .text {
            FontSize(DSTheme.Font.base)
            ForegroundColor(DSTheme.ink(scheme))
        }
        .link {
            ForegroundColor(DSTheme.ink(scheme))
        }
        .code {
            FontFamilyVariant(.monospaced)
            FontSize(.em(0.88))
            BackgroundColor(DSTheme.codeBg(scheme))
        }
        .heading1 { configuration in
            configuration.label
                .markdownMargin(top: 16).markdownMargin(bottom: 8)
                .markdownTextStyle {
                    FontWeight(.semibold)
                    FontSize(20)
                }
        }
        .heading2 { configuration in
            configuration.label
                .markdownMargin(top: 14).markdownMargin(bottom: 6)
                .markdownTextStyle {
                    FontWeight(.semibold)
                    FontSize(16)
                }
        }
        .heading3 { configuration in
            configuration.label
                .markdownMargin(top: 12).markdownMargin(bottom: 4)
                .markdownTextStyle {
                    FontWeight(.semibold)
                    FontSize(14)
                }
        }
        .blockquote { configuration in
            HStack(spacing: 0) {
                RoundedRectangle(cornerRadius: 1)
                    .fill(DSTheme.lineStrong(scheme))
                    .frame(width: 2)
                configuration.label
                    .markdownTextStyle {
                        ForegroundColor(DSTheme.ink2(scheme))
                    }
                    .padding(.leading, 12)
            }
            .fixedSize(horizontal: false, vertical: true)
        }
        .table { configuration in
            configuration.label
                .fixedSize(horizontal: false, vertical: true)
                .markdownTableBorderStyle(
                    TableBorderStyle(color: DSTheme.line(scheme), width: 1))
        }
        .codeBlock { configuration in
            CodeBlock(configuration: configuration)
        }
    }
}
