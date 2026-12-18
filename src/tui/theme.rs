//! Theme resolution without touching the input channel: body text uses
//! `Color::Reset` (the terminal's own foreground, always readable),
//! `COLORFGBG` decides light/dark when present, and the no-clue fallback
//! uses terminal-adaptive ANSI colors plus redundant icons/modifiers
//! (plan §4.1). Active probing (OSC 10/11, DA) is never emitted.

use crate::config::ThemeChoice;
use ratatui::style::Color;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThemeMode {
    Light,
    Dark,
    /// No clue about the background: terminal-adaptive ANSI colors.
    Adaptive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThemeSource {
    Config,
    Colorfgbg,
    AdaptiveFallback,
    /// No clue but ≥256 colors: the self-painted canvas needs no
    /// background guess (an implementation choice).
    DefaultLight256,
}

impl ThemeSource {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Config => "配置",
            Self::Colorfgbg => "COLORFGBG",
            Self::AdaptiveFallback => "无线索终端自适应回退",
            Self::DefaultLight256 => "无线索，≥256 色默认浅色",
        }
    }
}

/// `COLORFGBG`: the last semicolon-separated number is the background.
/// 0–6 and 8 are dark backgrounds; 7 and 9–15 are light.
pub(crate) fn parse_colorfgbg(value: &str) -> Option<ThemeMode> {
    let tail = value.rsplit(';').next()?;
    if tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let index: u32 = tail.parse().ok()?;
    match index {
        0..=6 | 8 => Some(ThemeMode::Dark),
        7 | 9..=15 => Some(ThemeMode::Light),
        _ => None,
    }
}

/// Pure decision function; the environment is passed in for testability.
/// `Auto` with no background clue: the paper theme is a self-painted
/// canvas, so guessing the terminal's light/dark is unnecessary — at
/// 256 colors and up it defaults to the light paper (plan §3.1, an
/// implementation choice honestly reported in `/theme`); only a
/// 16-color terminal falls back to the terminal-adaptive ANSI colors.
pub(crate) fn decide(
    configured: ThemeChoice,
    colorfgbg: Option<&str>,
    depth: ColorDepth,
) -> (ThemeMode, ThemeSource) {
    match configured {
        ThemeChoice::Light => (ThemeMode::Light, ThemeSource::Config),
        ThemeChoice::Dark => (ThemeMode::Dark, ThemeSource::Config),
        // The terminal-native escape hatch: adaptive ANSI colors, no
        // canvas paint, the terminal keeps its own background and
        // transparency (D3).
        ThemeChoice::Terminal => (ThemeMode::Adaptive, ThemeSource::Config),
        ThemeChoice::Auto => match colorfgbg.and_then(parse_colorfgbg) {
            Some(mode) => (mode, ThemeSource::Colorfgbg),
            None => {
                if matches!(depth, ColorDepth::Ansi16) {
                    (ThemeMode::Adaptive, ThemeSource::AdaptiveFallback)
                } else {
                    (ThemeMode::Light, ThemeSource::DefaultLight256)
                }
            }
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColorDepth {
    TrueColor,
    Ansi256,
    Ansi16,
}

pub(crate) fn color_depth(colorterm: Option<&str>, term: Option<&str>) -> ColorDepth {
    if matches!(colorterm, Some("truecolor") | Some("24bit")) {
        ColorDepth::TrueColor
    } else if term.is_some_and(|term| term.contains("256color")) {
        ColorDepth::Ansi256
    } else {
        ColorDepth::Ansi16
    }
}

fn rgb(hex: u32) -> Color {
    Color::Rgb(
        ((hex >> 16) & 0xff) as u8,
        ((hex >> 8) & 0xff) as u8,
        (hex & 0xff) as u8,
    )
}

/// Semantic palette. Roles carry every meaning redundantly (icons and
/// modifiers), so the adaptive fallback never depends on hue alone.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Palette {
    pub mode: ThemeMode,
    pub depth: ColorDepth,
    pub muted: Color,
    pub faint: Color,
    pub accent: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
    pub tool: Color,
    pub code: Color,
    pub border: Color,
    /// Body text. `Color::Reset` outside the paper canvas — the
    /// terminal's own foreground is always readable there.
    pub fg_primary: Color,
    /// Secondary text on raised surfaces and the input placeholder.
    pub fg_secondary: Color,
    pub bg_canvas: Color,
    pub bg_surface: Color,
    pub bg_input: Color,
    pub bg_code: Color,
    pub bg_selected: Color,
}

impl Palette {
    /// Self-painted themes (light and dark, ≥256 colors) paint their
    /// own canvas; the adaptive fallback and every 16-color terminal
    /// keep the terminal's own background.
    pub(crate) fn self_painted(&self) -> bool {
        matches!(self.mode, ThemeMode::Light | ThemeMode::Dark)
            && !matches!(self.depth, ColorDepth::Ansi16)
    }
}

impl Palette {
    pub(crate) fn resolve(mode: ThemeMode, depth: ColorDepth) -> Self {
        let mut palette = match mode {
            ThemeMode::Light => Self::light(depth),
            ThemeMode::Dark => Self::dark(depth),
            ThemeMode::Adaptive => Self::adaptive(),
        };
        palette.mode = mode;
        palette.depth = depth;
        palette
    }

    pub(crate) fn mode(&self) -> ThemeMode {
        self.mode
    }
    pub(crate) fn depth(&self) -> ColorDepth {
        self.depth
    }

    /// The ivory light theme: the only light theme. TrueColor and 256-color
    /// values follow the visual-design §2.4 table exactly; semantic
    /// colors as text are allowed on the canvas only (§1.5), where
    /// they all pass 4.5 — the contrast tests verify every pair.
    fn light(depth: ColorDepth) -> Self {
        if depth == ColorDepth::Ansi16 {
            return Self {
                mode: ThemeMode::Light,
                depth,
                muted: Color::DarkGray,
                faint: Color::DarkGray,
                accent: Color::Blue,
                success: Color::Green,
                warning: Color::Yellow,
                danger: Color::Red,
                tool: Color::Reset,
                code: Color::Magenta,
                border: Color::DarkGray,
                fg_primary: Color::Reset,
                fg_secondary: Color::DarkGray,
                bg_canvas: Color::Reset,
                bg_surface: Color::Reset,
                bg_input: Color::Reset,
                bg_code: Color::Reset,
                bg_selected: Color::Reset,
            };
        }
        if depth == ColorDepth::Ansi256 {
            // Ivory 256-color indexes; every index is ≥16 so terminal-
            // defined colors never leak into the self-painted canvas.
            return Self {
                mode: ThemeMode::Light,
                depth,
                muted: Color::Indexed(240),
                faint: Color::Indexed(240),
                accent: Color::Indexed(88),
                success: Color::Indexed(22),
                warning: Color::Indexed(58),
                danger: Color::Indexed(125),
                tool: Color::Indexed(234),
                code: Color::Indexed(24),
                border: Color::Indexed(250),
                fg_primary: Color::Indexed(234),
                fg_secondary: Color::Indexed(238),
                bg_canvas: Color::Indexed(255),
                bg_surface: Color::Indexed(254),
                bg_input: Color::Indexed(231),
                bg_code: Color::Indexed(254),
                bg_selected: Color::Indexed(253),
            };
        }
        Self {
            mode: ThemeMode::Light,
            depth,
            muted: rgb(0x6a655e),
            faint: rgb(0x6a655e),
            accent: rgb(0x9e4f34),
            success: rgb(0x3b6e36),
            warning: rgb(0x8c5a0a),
            danger: rgb(0xb4233c),
            tool: rgb(0x1f1e1d),
            code: rgb(0x3d5a80),
            border: rgb(0xd6d1c4),
            fg_primary: rgb(0x1f1e1d),
            fg_secondary: rgb(0x55514a),
            bg_canvas: rgb(0xf7f6f1),
            bg_surface: rgb(0xeeece4),
            bg_input: rgb(0xffffff),
            bg_code: rgb(0xeeece4),
            bg_selected: rgb(0xe8e5dc),
        }
    }

    fn dark(depth: ColorDepth) -> Self {
        if depth == ColorDepth::Ansi16 {
            return Self {
                mode: ThemeMode::Dark,
                depth,
                muted: Color::DarkGray,
                faint: Color::DarkGray,
                accent: Color::Cyan,
                success: Color::Green,
                warning: Color::Yellow,
                danger: Color::LightRed,
                tool: Color::Yellow,
                code: Color::LightMagenta,
                border: Color::DarkGray,
                fg_primary: Color::Reset,
                fg_secondary: Color::DarkGray,
                bg_canvas: Color::Reset,
                bg_surface: Color::Reset,
                bg_input: Color::Reset,
                bg_code: Color::Reset,
                bg_selected: Color::Reset,
            };
        }
        if depth == ColorDepth::Ansi256 {
            // Charcoal 256-color indexes; every index is ≥16.
            return Self {
                mode: ThemeMode::Dark,
                depth,
                muted: Color::Indexed(248),
                faint: Color::Indexed(248),
                accent: Color::Indexed(209),
                success: Color::Indexed(108),
                warning: Color::Indexed(179),
                danger: Color::Indexed(211),
                tool: Color::Indexed(254),
                code: Color::Indexed(110),
                border: Color::Indexed(239),
                fg_primary: Color::Indexed(254),
                fg_secondary: Color::Indexed(250),
                bg_canvas: Color::Indexed(234),
                bg_surface: Color::Indexed(235),
                bg_input: Color::Indexed(236),
                bg_code: Color::Indexed(233),
                bg_selected: Color::Indexed(237),
            };
        }
        Self {
            mode: ThemeMode::Dark,
            depth,
            muted: rgb(0xa8a399),
            faint: rgb(0xa8a399),
            accent: rgb(0xe08f74),
            success: rgb(0x93c08e),
            warning: rgb(0xe2b565),
            danger: rgb(0xf28b95),
            tool: rgb(0xeceae4),
            code: rgb(0x9db8d9),
            border: rgb(0x4a4741),
            fg_primary: rgb(0xeceae4),
            fg_secondary: rgb(0xbdb8ae),
            bg_canvas: rgb(0x1f1e1c),
            bg_surface: rgb(0x2a2926),
            bg_input: rgb(0x33312e),
            bg_code: rgb(0x181715),
            bg_selected: rgb(0x3b3935),
        }
    }

    /// No-clue fallback: terminal-native ANSI colors adapt to the
    /// terminal's own palette, which is normally paired with its
    /// background theme. Meaning never rides on hue alone (icons and
    /// modifiers carry it redundantly).
    fn adaptive() -> Self {
        Self {
            mode: ThemeMode::Adaptive,
            depth: ColorDepth::Ansi16,
            muted: Color::DarkGray,
            faint: Color::DarkGray,
            accent: Color::Cyan,
            success: Color::Green,
            warning: Color::Yellow,
            danger: Color::Red,
            tool: Color::Yellow,
            code: Color::Magenta,
            border: Color::DarkGray,
            fg_primary: Color::Reset,
            fg_secondary: Color::DarkGray,
            bg_canvas: Color::Reset,
            bg_surface: Color::Reset,
            bg_input: Color::Reset,
            bg_code: Color::Reset,
            bg_selected: Color::Reset,
        }
    }
}

// Symbols (all width 1 per unicode-width 0.2, plan §4.5).
pub(crate) const FOLD_CLOSED: &str = "▸";
pub(crate) const FOLD_OPEN: &str = "▾";

// Copy constants (plan §4.6).
/// Empty-draft placeholder inside the input surface (paper plan §2.3):
/// the long key hints live here instead of the status line.
pub(crate) const INPUT_PLACEHOLDER: &str = "输入消息";
pub(crate) const IDLE_HINT: &str = "Enter 发送   Shift+Enter 换行";
pub(crate) const BUSY_HINT: &str = "Ctrl+C 停止";
pub(crate) const STOP_HINT_STANDALONE: &str = "正在停止，再按 Ctrl+C 强制退出（会结束 worker）";
pub(crate) const STOP_HINT_CLIENT: &str = "正在停止，再按 Ctrl+C 断开（会话继续在后台运行）";

pub(crate) fn stop_hint(client: bool) -> &'static str {
    if client {
        STOP_HINT_CLIENT
    } else {
        STOP_HINT_STANDALONE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn luminance(color: Color) -> f64 {
        let Color::Rgb(r, g, b) = color else {
            panic!("contrast is only measured for rgb-resolvable roles: {color:?}");
        };
        fn channel(c: u8) -> f64 {
            let c = f64::from(c) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
    }

    /// The xterm 256-color palette: 16 system colors (linux console
    /// values, the xterm default), the 6×6×6 cube and the gray ramp.
    fn xterm_rgb(index: u8) -> (u8, u8, u8) {
        const SYSTEM: [(u8, u8, u8); 16] = [
            (0, 0, 0),
            (128, 0, 0),
            (0, 128, 0),
            (128, 128, 0),
            (0, 0, 128),
            (128, 0, 128),
            (0, 128, 128),
            (192, 192, 192),
            (128, 128, 128),
            (255, 0, 0),
            (0, 255, 0),
            (255, 255, 0),
            (0, 0, 255),
            (255, 0, 255),
            (0, 255, 255),
            (255, 255, 255),
        ];
        match index {
            0..=15 => SYSTEM[index as usize],
            16..=231 => {
                let n = index - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + 40 * v };
                (level(n / 36), level((n % 36) / 6), level(n % 6))
            }
            _ => {
                let v = 8 + 10 * (index - 232);
                (v, v, v)
            }
        }
    }

    fn as_rgb(color: Color) -> Color {
        match color {
            Color::Indexed(n) => {
                let (r, g, b) = xterm_rgb(n);
                Color::Rgb(r, g, b)
            }
            other => other,
        }
    }

    fn contrast_rgb(fg: Color, bg: Color) -> f64 {
        let l1 = luminance(fg);
        let l2 = luminance(bg);
        let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn colorfgbg_parsing() {
        assert_eq!(parse_colorfgbg("15;0"), Some(ThemeMode::Dark));
        assert_eq!(parse_colorfgbg("0;15"), Some(ThemeMode::Light));
        // Only the LAST segment is the background — earlier segments may
        // be "default" (the foreground) without invalidating the parse.
        assert_eq!(parse_colorfgbg("0;default;15"), Some(ThemeMode::Light));
        assert_eq!(parse_colorfgbg("default;0"), Some(ThemeMode::Dark));
        assert_eq!(parse_colorfgbg("15;default"), None); // non-numeric tail
        assert_eq!(parse_colorfgbg(""), None);
        assert_eq!(parse_colorfgbg("abc"), None);
        assert_eq!(parse_colorfgbg("1;2"), Some(ThemeMode::Dark));
        assert_eq!(parse_colorfgbg("7"), Some(ThemeMode::Light));
    }

    #[test]
    fn theme_decision_order() {
        assert_eq!(
            decide(ThemeChoice::Light, Some("15;0"), ColorDepth::TrueColor),
            (ThemeMode::Light, ThemeSource::Config)
        );
        assert_eq!(
            decide(ThemeChoice::Dark, None, ColorDepth::TrueColor),
            (ThemeMode::Dark, ThemeSource::Config)
        );
        assert_eq!(
            decide(ThemeChoice::Auto, Some("0;15"), ColorDepth::TrueColor),
            (ThemeMode::Light, ThemeSource::Colorfgbg)
        );
        assert_eq!(
            decide(ThemeChoice::Auto, Some("15;0"), ColorDepth::TrueColor),
            (ThemeMode::Dark, ThemeSource::Colorfgbg)
        );
        /// No clue: ≥256 colors defaults to the light self-painted
        // canvas — it needs no background guess.
        assert_eq!(
            decide(ThemeChoice::Auto, None, ColorDepth::TrueColor),
            (ThemeMode::Light, ThemeSource::DefaultLight256)
        );
        assert_eq!(
            decide(ThemeChoice::Auto, Some("garbage"), ColorDepth::Ansi256),
            (ThemeMode::Light, ThemeSource::DefaultLight256)
        );
        // Only a 16-color terminal falls back to terminal-adaptive ANSI.
        assert_eq!(
            decide(ThemeChoice::Auto, None, ColorDepth::Ansi16),
            (ThemeMode::Adaptive, ThemeSource::AdaptiveFallback)
        );
        // The explicit terminal escape hatch: adaptive ANSI regardless
        // of depth or clues.
        assert_eq!(
            decide(ThemeChoice::Terminal, None, ColorDepth::TrueColor),
            (ThemeMode::Adaptive, ThemeSource::Config)
        );
        assert_eq!(
            decide(ThemeChoice::Terminal, Some("0;15"), ColorDepth::Ansi256),
            (ThemeMode::Adaptive, ThemeSource::Config)
        );
    }

    /// Every text role on every surface, both themes × both self-
    /// painted depths, WCAG ≥ 4.5 — the simplified rule "any role may
    /// sit on any background" is verified, not assumed. 256-color
    /// indexes are converted back through the xterm table.
    #[test]
    fn roles_meet_contrast_on_all_surfaces() {
        for (mode, depth) in [
            (ThemeMode::Light, ColorDepth::TrueColor),
            (ThemeMode::Light, ColorDepth::Ansi256),
            (ThemeMode::Dark, ColorDepth::TrueColor),
            (ThemeMode::Dark, ColorDepth::Ansi256),
        ] {
            let p = Palette::resolve(mode, depth);
            let convert = |c: Color| {
                if depth == ColorDepth::Ansi256 {
                    as_rgb(c)
                } else {
                    c
                }
            };
            let surfaces = [
                ("canvas", convert(p.bg_canvas)),
                ("surface", convert(p.bg_surface)),
                ("input", convert(p.bg_input)),
                ("code", convert(p.bg_code)),
                ("selected", convert(p.bg_selected)),
            ];
            let roles: &[(&str, Color)] = &[
                ("fg_primary", p.fg_primary),
                ("fg_secondary", p.fg_secondary),
                ("muted", p.muted),
                ("accent", p.accent),
                ("success", p.success),
                ("warning", p.warning),
                ("danger", p.danger),
                ("tool", p.tool),
                ("code", p.code),
            ];
            let mut worst = f64::INFINITY;
            for (role, color) in roles {
                for (bg_name, bg) in surfaces {
                    let c = contrast_rgb(convert(*color), bg);
                    worst = worst.min(c);
                    assert!(
                        c >= 4.5,
                        "{mode:?}/{depth:?} {role} on {bg_name}: {c:.2} < 4.5"
                    );
                }
            }
            assert!(p.self_painted(), "{mode:?}/{depth:?} must self-paint");
        }
    }

    /// Syntax colors of both themes on their own code well, ≥ 4.5.
    #[test]
    fn syntax_colors_meet_contrast_on_code_well() {
        for (mode, depth) in [
            (ThemeMode::Light, ColorDepth::TrueColor),
            (ThemeMode::Light, ColorDepth::Ansi256),
            (ThemeMode::Dark, ColorDepth::TrueColor),
            (ThemeMode::Dark, ColorDepth::Ansi256),
        ] {
            let p = Palette::resolve(mode, depth);
            let convert = |c: Color| {
                if depth == ColorDepth::Ansi256 {
                    as_rgb(c)
                } else {
                    c
                }
            };
            let well = convert(p.bg_code);
            let syntax = crate::tui::markdown::syntax_colors(&p);
            for (role, color) in syntax {
                let c = contrast_rgb(convert(color), well);
                assert!(c >= 4.5, "{mode:?}/{depth:?} syntax {role}: {c:.2} < 4.5");
            }
        }
    }

    /// Self-painted themes never use Reset for text or backgrounds —
    /// the explicit fg+bg pair invariant (no black-on-black ever).
    #[test]
    fn self_painted_never_resets_fg() {
        for (mode, depth) in [
            (ThemeMode::Light, ColorDepth::TrueColor),
            (ThemeMode::Light, ColorDepth::Ansi256),
            (ThemeMode::Dark, ColorDepth::TrueColor),
            (ThemeMode::Dark, ColorDepth::Ansi256),
        ] {
            let p = Palette::resolve(mode, depth);
            assert!(p.self_painted(), "{mode:?}/{depth:?}");
            for (role, color) in [
                ("fg_primary", p.fg_primary),
                ("fg_secondary", p.fg_secondary),
                ("bg_canvas", p.bg_canvas),
                ("bg_surface", p.bg_surface),
                ("bg_input", p.bg_input),
                ("bg_code", p.bg_code),
                ("bg_selected", p.bg_selected),
            ] {
                assert_ne!(
                    color,
                    Color::Reset,
                    "{mode:?}/{depth:?} {role} must not be Reset"
                );
            }
            if depth == ColorDepth::Ansi256 {
                for color in [
                    p.bg_canvas,
                    p.bg_surface,
                    p.bg_input,
                    p.bg_code,
                    p.bg_selected,
                ] {
                    if let Color::Indexed(n) = color {
                        assert!(
                            n >= 16,
                            "256-color canvas indexes must skip the terminal-defined 0-15"
                        );
                    } else {
                        panic!("256-color palette must use indexed colors: {color:?}");
                    }
                }
            }
        }
        // The self_painted matrix: adaptive never paints (any depth);
        // nothing paints at 16 colors.
        for depth in [
            ColorDepth::TrueColor,
            ColorDepth::Ansi256,
            ColorDepth::Ansi16,
        ] {
            assert!(!Palette::resolve(ThemeMode::Adaptive, depth).self_painted());
        }
        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            assert!(!Palette::resolve(mode, ColorDepth::Ansi16).self_painted());
        }
    }

    #[test]
    fn colorfgbg_absent_uses_ansi_fallback() {
        let palette = Palette::resolve(ThemeMode::Adaptive, ColorDepth::Ansi16);
        // ANSI-16 named colors, never truecolor — they follow the
        // terminal's own palette.
        for color in [
            palette.muted,
            palette.accent,
            palette.success,
            palette.warning,
            palette.danger,
            palette.tool,
            palette.code,
            palette.border,
        ] {
            assert!(
                matches!(
                    color,
                    Color::Black
                        | Color::Red
                        | Color::Green
                        | Color::Yellow
                        | Color::Blue
                        | Color::Magenta
                        | Color::Cyan
                        | Color::Gray
                        | Color::DarkGray
                        | Color::LightRed
                        | Color::LightGreen
                        | Color::LightYellow
                        | Color::LightBlue
                        | Color::LightMagenta
                        | Color::LightCyan
                        | Color::White
                        | Color::Reset
                ),
                "adaptive role must be a terminal-native color: {color:?}"
            );
        }
        assert!(!palette.self_painted());
    }
}
