import Foundation
import RuagentCore

/// Shared numeric render helpers of the context panel. The rules encoded
/// here: grouping, digits and percent placement are pinned to the product
/// development language, never the system locale.
public enum ContextStatusRender {
    public static func count(_ value: Double) -> String {
        // Pinned to the product development language: grouping and digits
        // never follow the system locale. Per-call instance: NumberFormatter
        // is not thread-safe.
        let f = NumberFormatter()
        f.locale = Locale(identifier: "zh_CN")
        f.numberStyle = .decimal
        return f.string(from: NSNumber(value: value)) ?? "\(value)"
    }

    /// Percent rendering pinned to zh_CN: digits/sign placement never
    /// follow the system locale; precision is preserved by the caller
    /// passing the exact ratio.
    public static func percent(_ value: Double) -> String {
        let f = NumberFormatter()
        f.locale = Locale(identifier: "zh_CN")
        f.numberStyle = .percent
        f.minimumFractionDigits = 0
        f.maximumFractionDigits = 0
        return f.string(from: NSNumber(value: value)) ?? "\(Int((value * 100).rounded()))%"
    }
}

extension JSONValue {
    func text(_ key: String) -> String? { self[key]?.string }
    func num(_ key: String) -> Double? { self[key]?.number }
}
