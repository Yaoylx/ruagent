import SwiftUI

/// Swift port of `desktop/src/styles/tokens.css` (iphone-chat-mac-parity-1126).
/// Every value is copied from the desktop file, in both light and dark.
/// Nothing is invented: where the desktop uses `color-mix(in oklab, X n%,
/// transparent)` the Swift side is `Color(X).opacity(n/100)` — visually
/// equivalent on a solid surface.
public enum DSTheme {

    // MARK: surfaces & ink

    public static func bg(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? rgb(0x181818) : .white
    }
    public static func panel(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? rgb(0x1C1C1C) : rgb(0xFAFAFA)
    }
    public static func raised(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? rgb(0x282828) : .white
    }
    public static func ink(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? .white : rgb(0x1A1C1F)
    }
    /// ink 74% / white 70%
    public static func ink2(_ scheme: ColorScheme) -> Color {
        ink(scheme).opacity(scheme == .dark ? 0.70 : 0.74)
    }
    /// #5d5d5d light, white 52% dark
    public static func ink3(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? Color.white.opacity(0.52) : rgb(0x5D5D5D)
    }
    /// #9a9a9a light, white 38% dark
    public static func ink4(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? Color.white.opacity(0.38) : rgb(0x9A9A9A)
    }

    // MARK: lines & tiles

    public static func line(_ scheme: ColorScheme) -> Color {
        ink(scheme).opacity(0.08)
    }
    public static func lineStrong(_ scheme: ColorScheme) -> Color {
        ink(scheme).opacity(0.14)
    }
    public static func tile(_ scheme: ColorScheme) -> Color {
        ink(scheme).opacity(0.035)
    }
    /// The user bubble's background on desktop.
    public static func tileHover(_ scheme: ColorScheme) -> Color {
        ink(scheme).opacity(0.06)
    }
    public static func tileActive(_ scheme: ColorScheme) -> Color {
        ink(scheme).opacity(scheme == .dark ? 0.10 : 0.09)
    }

    // MARK: composer

    public static func composer(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? rgb(0x212121) : .white
    }

    // MARK: semantic

    public static func accent(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? .white : rgb(0x1A1C1F)
    }
    public static func accentInk(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? rgb(0x181818) : .white
    }
    public static func success(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? rgb(0x40C977) : rgb(0x00A240)
    }
    public static func warning(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? rgb(0xFF8549) : rgb(0xE25507)
    }
    public static func error(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? rgb(0xFF6764) : rgb(0xE02E2A)
    }
    public static func codeBg(_ scheme: ColorScheme) -> Color {
        scheme == .dark ? Color.white.opacity(0.045) : rgb(0xF6F6F6)
    }

    // MARK: context map classes (tokens.css --ds-map-*)

    public enum MapClass {
        public static func color(_ key: String, _ scheme: ColorScheme) -> Color {
            let dark = scheme == .dark
            switch key {
            case "policy": return rgb(dark ? 0xC4B5FD : 0x8B5CF6)
            case "tools": return rgb(dark ? 0x7DD3FC : 0x0EA5E9)
            case "memory": return rgb(dark ? 0xFCD34D : 0xF59E0B)
            case "history": return rgb(dark ? 0x94A3B8 : 0x64748B)
            case "conversation": return rgb(dark ? 0xA5B4FC : 0x4F46E5)
            case "results": return rgb(dark ? 0xFDBA74 : 0xEA580C)
            case "runtime": return rgb(dark ? 0x6EE7B7 : 0x10B981)
            default: return tileHover(scheme)
            }
        }
        public static let order = ["policy", "tools", "memory", "history", "conversation", "results", "runtime"]
    }

    // MARK: radius ladder (tokens.css --radius-*)

    public enum Radius {
        public static let xs: CGFloat = 8
        public static let sm: CGFloat = 10
        public static let md: CGFloat = 12
        /// User bubbles.
        public static let lg: CGFloat = 16
        /// Composer.
        public static let xl: CGFloat = 20
    }

    // MARK: type ramp (tokens.css --text-*)

    public enum Font {
        public static let xs: CGFloat = 12
        public static let sm: CGFloat = 13
        public static let base: CGFloat = 14
        /// leading-chat 1.6 ≈ line spacing at base size.
        public static let chatSpacing: CGFloat = base * 0.6
        /// leading-body for secondary copy.
        public static let bodySpacing: CGFloat = sm * 0.45
    }

    public static func rgb(_ hex: UInt32) -> Color {
        Color(
            red: Double((hex >> 16) & 0xFF) / 255,
            green: Double((hex >> 8) & 0xFF) / 255,
            blue: Double(hex & 0xFF) / 255)
    }
}

/// The composer shadow of tokens.css: light is two layered drops, dark a
/// hairline ring. Implemented as a view modifier so both forms stay in one
/// place.
public struct ComposerShadow: ViewModifier {
    @Environment(\.colorScheme) private var scheme
    public func body(content: Content) -> some View {
        if scheme == .dark {
            content.overlay(
                RoundedRectangle(cornerRadius: DSTheme.Radius.xl)
                    .strokeBorder(Color.white.opacity(0.10), lineWidth: 0.5))
        } else {
            content
                .shadow(color: .black.opacity(0.04), radius: 2.5, x: 0, y: 1.5)
                .shadow(color: .black.opacity(0.05), radius: 10, x: 0, y: 0)
        }
    }
}

extension View {
    public func composerShadow() -> some View { modifier(ComposerShadow()) }
}
