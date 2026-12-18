import Foundation

/// Fence-aware markdown block splitting for the worker fullscreen
/// pages: paragraphs break on blank lines, fenced code blocks (``` or
/// ~~~) NEVER split — a broken fence would render garbage. Pure and
/// directly unit-testable; the pages consume exactly this output.
public enum WorkerMarkdown {

    /// Split markdown into renderable blocks at blank-line boundaries,
    /// keeping fenced code blocks whole. A document that never closes
    /// its fence is one block — malformed input degrades to the safest
    /// rendering, never to invented structure.
    public static func splitBlocks(_ markdown: String) -> [String] {
        let normalized = markdown.replacingOccurrences(of: "\r\n", with: "\n")
        var blocks: [String] = []
        var current: [String] = []
        var inFence = false
        var fenceMarker = ""

        func flush() {
            let joined = current.joined(separator: "\n")
                .trimmingCharacters(in: .whitespacesAndNewlines)
            if !joined.isEmpty { blocks.append(joined) }
            current = []
        }

        for line in normalized.components(separatedBy: "\n") {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            let fenceHit = trimmed.hasPrefix("```") || trimmed.hasPrefix("~~~")
            if fenceHit {
                if !inFence {
                    inFence = true
                    fenceMarker = String(trimmed.prefix(3))
                } else if trimmed.hasPrefix(fenceMarker) {
                    inFence = false
                }
                current.append(line)
                continue
            }
            if !inFence, trimmed.isEmpty {
                flush()
                continue
            }
            current.append(line)
        }
        flush()
        return blocks
    }
}
