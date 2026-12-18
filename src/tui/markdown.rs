//! The Markdown pipeline (plan §5.1.2): `pulldown-cmark` offsets segment
//! the source; top-level fenced code renders with syntect (no onig, no
//! backgrounds), top-level tables render from the SAME parse's event
//! stream (cells never re-enter a block parser), rules come only from
//! `Event::Rule`, and everything else goes through `tui-markdown` with a
//! transparent style sheet. Quote prefixes are stripped structurally and
//! link definitions are resolved document-wide.

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use std::sync::OnceLock;

use super::theme::Palette;
use super::transcript::{LgLine, Row, RowCopy, SpanCopy, decorate, wrap_line};

fn parser_options() -> Options {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_GFM);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    options
}

// ------------------------------------------------------------ segments

enum Segment {
    Heading {
        level: u8,
        /// The inline events captured DURING the main parse — the
        /// heading never re-parses its bytes as a standalone fragment
        /// (B1: reference-link definitions, trailing-`#` semantics and
        /// soft-wrap structure are exactly what pulldown resolved).
        events: Vec<Event<'static>>,
    },
    Code {
        range: std::ops::Range<usize>,
        lang: String,
        closed: bool,
    },
    Table {
        alignments: Vec<pulldown_cmark::Alignment>,
        events: Vec<(Event<'static>, std::ops::Range<usize>)>,
    },
    Quote {
        range: std::ops::Range<usize>,
    },
    Rule,
    Markdown {
        range: std::ops::Range<usize>,
        /// Source ranges of tables nested inside this segment.
        tables: Vec<std::ops::Range<usize>>,
    },
}

/// Which depth-0 block is currently open.
enum Top {
    None,
    Heading {
        level: u8,
        events: Vec<(Event<'static>, std::ops::Range<usize>)>,
    },
    Code {
        #[allow(dead_code)] // source offset kept for P5 hit-testing
        start: usize,
    },
    Table {
        #[allow(dead_code)] // source offset kept for P5 hit-testing
        start: usize,
    },
    Quote {
        #[allow(dead_code)] // source offset kept for P5 hit-testing
        start: usize,
    },
    Other,
}

fn segment_source(source: &str) -> Vec<Segment> {
    let parser = Parser::new_ext(source, parser_options());
    let mut segments: Vec<Segment> = Vec::new();
    let mut depth = 0usize;
    let mut top = Top::None;
    // The merged markdown run: source range plus nested table spans
    // (depth of opening, start) — closed by their End events.
    let mut md: Option<(usize, usize)> = None;
    let mut md_tables: Vec<std::ops::Range<usize>> = Vec::new();
    let mut nested_open: Vec<(usize, usize)> = Vec::new(); // (depth, start)
    // Top-level table accumulation.
    let mut table_alignments: Vec<pulldown_cmark::Alignment> = Vec::new();
    let mut table_events: Vec<(Event<'static>, std::ops::Range<usize>)> = Vec::new();
    let mut table_depth = 0usize;
    // Depth-0 block start positions.
    let mut code_start = 0usize;
    let mut quote_start = 0usize;

    macro_rules! flush_md {
        () => {
            if let Some((start, end)) = md.take() {
                if end > start {
                    segments.push(Segment::Markdown {
                        range: start..end,
                        tables: std::mem::take(&mut md_tables),
                    });
                }
            }
        };
    }

    for (event, range) in parser.into_offset_iter() {
        // Events belonging to a top-level table (at any depth inside it):
        // captured, never re-parsed (plan §5.1.2).
        let inside_table = matches!(top, Top::Table { .. }) && depth >= table_depth;
        match event {
            Event::Start(tag) => {
                if depth == 0 {
                    match &tag {
                        Tag::Heading { level, .. } => {
                            flush_md!();
                            use pulldown_cmark::HeadingLevel as H;
                            top = Top::Heading {
                                level: match level {
                                    H::H1 => 1,
                                    H::H2 => 2,
                                    H::H3 => 3,
                                    H::H4 => 4,
                                    H::H5 => 5,
                                    H::H6 => 6,
                                },
                                events: Vec::new(),
                            };
                        }
                        Tag::CodeBlock(pulldown_cmark::CodeBlockKind::Fenced(_)) => {
                            flush_md!();
                            top = Top::Code { start: range.start };
                            code_start = range.start;
                        }
                        Tag::Table(alignments) => {
                            flush_md!();
                            top = Top::Table { start: range.start };
                            table_depth = depth;
                            table_alignments = alignments.clone();
                            table_events
                                .push((Event::Start(tag.clone().into_static()), range.clone()));
                        }
                        Tag::BlockQuote(_) => {
                            flush_md!();
                            top = Top::Quote { start: range.start };
                            quote_start = range.start;
                        }
                        _ => {
                            top = Top::Other;
                            let entry = md.get_or_insert((range.start, range.end));
                            entry.1 = entry.1.max(range.end);
                        }
                    }
                } else {
                    if inside_table {
                        table_events.push((Event::Start(tag.clone().into_static()), range.clone()));
                    } else if let Top::Heading { events, .. } = &mut top {
                        // Inline structure of an open heading (emphasis,
                        // links, inline code) — captured, never re-parsed.
                        events.push((Event::Start(tag.clone().into_static()), range.clone()));
                    } else {
                        // A table nested inside the markdown run.
                        if matches!(tag, Tag::Table(_)) {
                            nested_open.push((depth, range.start));
                        }
                        if let Some(entry) = md.as_mut() {
                            entry.1 = entry.1.max(range.end);
                        }
                    }
                }
                depth += 1;
            }
            Event::End(tag_end) => {
                depth = depth.saturating_sub(1);
                let closing_top = depth == 0;
                if inside_table
                    || (matches!(top, Top::Table { .. }) && matches!(tag_end, TagEnd::Table))
                {
                    table_events.push((Event::End(tag_end), range.clone()));
                }
                if closing_top {
                    match std::mem::replace(&mut top, Top::None) {
                        Top::Heading { level, mut events } => {
                            segments.push(Segment::Heading {
                                level,
                                events: events.drain(..).map(|(event, _)| event).collect(),
                            });
                        }
                        Top::Code { .. } => {
                            let full = code_start..range.end;
                            let lang = fence_lang(source, &full);
                            segments.push(Segment::Code {
                                closed: fence_closed(source, &full),
                                range: full,
                                lang,
                            });
                        }
                        Top::Table { .. } => {
                            segments.push(Segment::Table {
                                alignments: std::mem::take(&mut table_alignments),
                                events: std::mem::take(&mut table_events),
                            });
                        }
                        Top::Quote { .. } => {
                            segments.push(Segment::Quote {
                                range: quote_start..range.end,
                            });
                        }
                        Top::Other | Top::None => {
                            if let Some(entry) = md.as_mut() {
                                entry.1 = entry.1.max(range.end);
                            }
                        }
                    }
                } else if let Top::Heading { events, .. } = &mut top {
                    events.push((Event::End(tag_end), range.clone()));
                } else {
                    // A nested table closing inside the markdown run.
                    if matches!(tag_end, TagEnd::Table)
                        && let Some((_, start)) = nested_open.pop()
                    {
                        md_tables.push(start..range.end);
                    }
                    if let Some(entry) = md.as_mut() {
                        entry.1 = entry.1.max(range.end);
                    }
                }
            }
            Event::Rule if depth == 0 => {
                flush_md!();
                segments.push(Segment::Rule);
            }
            other => {
                if inside_table {
                    table_events.push((other.clone().into_static(), range));
                } else if let Top::Heading { events, .. } = &mut top {
                    // Inline content of an open heading — captured with
                    // its resolved semantics (reference links already
                    // resolved by pulldown, closing # never text).
                    events.push((other.clone().into_static(), range));
                } else if let Some(entry) = md.as_mut() {
                    entry.1 = entry.1.max(range.end);
                } else if depth == 0 {
                    // A top-level leaf outside any block (rare, but keep it).
                    md = Some((range.start, range.end));
                }
            }
        }
    }
    flush_md!();
    segments
}

/// The fence language of a code block: the info string of its first line.
fn fence_lang(source: &str, range: &std::ops::Range<usize>) -> String {
    let Some(first) = source.get(range.clone()).and_then(|s| s.lines().next()) else {
        return String::new();
    };
    let trimmed = first.trim_start();
    let after = trimmed.trim_start_matches('`').trim_start_matches('~');
    after.split_whitespace().next().unwrap_or("").to_owned()
}

/// Whether the block's last line is a legal closing fence: at most 3
/// leading spaces, the same fence character at least as long as the
/// opening run, nothing but whitespace after, and the block spans at
/// least two lines (plan §5.1.2).
fn fence_closed(source: &str, range: &std::ops::Range<usize>) -> bool {
    let Some(text) = source.get(range.clone()) else {
        return false;
    };
    let mut lines: Vec<&str> = text.lines().collect();
    if lines.len() < 2 {
        return false;
    }
    if lines.last().is_some_and(|last| last.trim().is_empty()) {
        lines.pop();
    }
    if lines.len() < 2 {
        return false;
    }
    let first = lines[0].trim_start();
    let fence_char = first.chars().next().unwrap_or('`');
    if fence_char != '`' && fence_char != '~' {
        return false;
    }
    let open_len = first.chars().take_while(|c| *c == fence_char).count();
    let last = lines[lines.len() - 1];
    let leading = last.chars().take_while(|c| *c == ' ').count();
    if leading > 3 {
        return false;
    }
    let body = &last[leading..];
    let close_len = body.chars().take_while(|c| *c == fence_char).count();
    close_len >= open_len && body[close_len..].trim().is_empty()
}

/// Link reference definitions of the whole document, re-serialized
/// as bare `[label]: <dest>` lines for cross-segment resolution
/// context (plan §5.1.2 — definitions are document-level facts).
///
/// Detection is the PARSER's own `reference_definitions()` — the same
/// semantics the completed render resolves with: proper labels,
/// escapes and titles handled by pulldown-cmark, and crucially no
/// false positives from inside fenced code, whether bare or nested
/// inside a quote (rereview ②/③: the line-scanning heuristic both
/// missed quote-prefixed real definitions and would have hoisted
/// fenced fakes). Titles are dropped — the renderer never displays
/// them; the destination is the only resolution payload.
fn link_definitions(source: &str) -> Vec<String> {
    let parser = Parser::new_ext(source, parser_options());
    parser
        .reference_definitions()
        .iter()
        .map(|(label, def)| {
            // Re-serialize a valid bare definition line: brackets and
            // backslashes in the label are escaped; the destination
            // goes in angle brackets so whitespace and odd characters
            // survive intact.
            let mut escaped_label = String::with_capacity(label.len() + 2);
            for ch in label.chars() {
                if matches!(ch, '[' | ']' | '\\') {
                    escaped_label.push('\\');
                }
                escaped_label.push(ch);
            }
            format!("[{escaped_label}]: <{}>", def.dest)
        })
        .collect()
}

/// `/copy code`: the last top-level fenced code block's ORIGINAL body
/// — no fences, no language line, tabs intact, exactly the bytes of
/// the source between the fence lines (plan §6.2). Returns `None`
/// when the source has no fenced block at all.
pub(super) fn last_code_block(source: &str) -> Option<String> {
    let segments = segment_source(source);
    let range = segments.iter().rev().find_map(|segment| match segment {
        Segment::Code { range, .. } => Some(range.clone()),
        _ => None,
    })?;
    let text = source.get(range.clone())?;
    let mut lines: Vec<&str> = text.lines().collect();
    // Drop the opening fence line (and the language tag with it).
    if lines.is_empty() {
        return None;
    }
    lines.remove(0);
    // Drop the closing fence line when it is a legal closing fence —
    // the same rule the renderer uses (plan §5.1.2).
    if fence_closed(source, &range) && !lines.is_empty() {
        // The trailing empty line produced by the final newline is not
        // part of the body.
        while lines.last().is_some_and(|last| last.trim().is_empty()) {
            lines.pop();
        }
        if !lines.is_empty() {
            lines.pop();
        }
    }
    if lines.is_empty() {
        return None;
    }
    Some(lines.join("\n"))
}

// ------------------------------------------------------------ highlight

struct HighlightSets {
    syntaxes: syntect::parsing::SyntaxSet,
}

fn sets() -> &'static HighlightSets {
    static SETS: OnceLock<HighlightSets> = OnceLock::new();
    SETS.get_or_init(|| HighlightSets {
        syntaxes: syntect::parsing::SyntaxSet::load_defaults_newlines(),
    })
}

/// The syntax roles of both self-painted themes, as (name, color)
/// pairs — the contrast tests iterate this exact list, so the table
/// here and the verified pairs can never drift apart.
pub(super) fn syntax_colors(palette: &Palette) -> Vec<(&'static str, Color)> {
    let rgb = |hex: u32| {
        Color::Rgb(
            ((hex >> 16) & 0xff) as u8,
            ((hex >> 8) & 0xff) as u8,
            (hex & 0xff) as u8,
        )
    };
    let dark = matches!(palette.mode(), super::theme::ThemeMode::Dark);
    if matches!(palette.depth(), super::theme::ColorDepth::Ansi256) {
        if dark {
            return vec![
                ("keyword", Color::Indexed(110)),
                ("string", Color::Indexed(150)),
                ("number", Color::Indexed(179)),
                ("function", Color::Indexed(254)),
                ("type", Color::Indexed(180)),
                ("comment", Color::Indexed(250)),
                ("punct", Color::Indexed(248)),
                ("other", Color::Indexed(254)),
            ];
        }
        return vec![
            ("keyword", Color::Indexed(24)),
            ("string", Color::Indexed(22)),
            ("number", Color::Indexed(58)),
            ("function", Color::Indexed(234)),
            ("type", Color::Indexed(238)),
            ("comment", Color::Indexed(238)),
            ("punct", Color::Indexed(240)),
            ("other", Color::Indexed(234)),
        ];
    }
    if dark {
        return vec![
            ("keyword", rgb(0x9db8d9)),
            ("string", rgb(0xa9c28a)),
            ("number", rgb(0xe2b565)),
            ("function", rgb(0xeceae4)),
            ("type", rgb(0xd4b48c)),
            ("comment", rgb(0xbdb8ae)),
            ("punct", rgb(0xa8a399)),
            ("other", rgb(0xeceae4)),
        ];
    }
    vec![
        ("keyword", rgb(0x3d5a80)),
        ("string", rgb(0x4a6b2a)),
        ("number", rgb(0x8c5a0a)),
        ("function", rgb(0x1f1e1d)),
        ("type", rgb(0x6b4e33)),
        ("comment", rgb(0x55514a)),
        ("punct", rgb(0x55514a)),
        ("other", rgb(0x1f1e1d)),
    ]
}

/// One scope stack → the role style: the first matching prefix in
/// priority order wins. Function names render bold primary ink,
/// comments italic secondary.
fn scope_style(stack: &syntect::parsing::ScopeStack, palette: &Palette) -> Style {
    let slice = stack.as_slice();
    let has = |prefix: &str| {
        slice.iter().any(|scope| {
            syntect::parsing::Scope::new(prefix).is_ok_and(|want| want.is_prefix_of(*scope))
        })
    };
    let colors: Vec<(&str, Color)> = syntax_colors(palette);
    let color_of = |name: &str| {
        colors
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, c)| *c)
            .unwrap()
    };
    if has("comment") {
        return Style::default()
            .fg(color_of("comment"))
            .add_modifier(Modifier::ITALIC);
    }
    if has("keyword") || has("storage.modifier") {
        return Style::default().fg(color_of("keyword"));
    }
    if has("string") {
        return Style::default().fg(color_of("string"));
    }
    if has("constant.numeric") {
        return Style::default().fg(color_of("number"));
    }
    if has("entity.name.function") || has("support.function") {
        return Style::default()
            .fg(color_of("function"))
            .add_modifier(Modifier::BOLD);
    }
    if has("entity.name.type") || has("support.type") || has("storage.type") {
        return Style::default().fg(color_of("type"));
    }
    if has("punctuation") {
        return Style::default().fg(color_of("punct"));
    }
    Style::default().fg(color_of("other"))
}

/// Highlights `code` in `lang`. Both self-painted themes (light and
/// dark, ≥256 colors) use the palette's own verified syntax roles via
/// scope-prefix mapping. Adaptive/16-color terminals get no
/// highlight. Every background is stripped.
pub(super) fn highlight_lines(
    lang: &str,
    code: &str,
    palette: &Palette,
) -> Option<Vec<Vec<(Span<'static>, SpanCopy)>>> {
    use super::theme::ThemeMode;
    let mode = palette.mode();
    if mode == ThemeMode::Adaptive {
        return None;
    }
    let depth = palette.depth();
    if matches!(depth, super::theme::ColorDepth::Ansi16) {
        return None;
    }
    let sets = sets();
    let syntax = sets
        .syntaxes
        .find_syntax_by_token(lang)
        .or_else(|| sets.syntaxes.find_syntax_by_extension(lang))?;
    // Scope → palette roles, no syntect theme file involved. The
    // scope stack of each region maps through `scope_style`;
    // foregrounds only, like every other span.
    let syntax_set = &sets.syntaxes;
    let mut parse_state = syntect::parsing::ParseState::new(syntax);
    let mut out: Vec<Vec<(Span<'static>, SpanCopy)>> = Vec::new();
    // The scope stack is PERSISTENT across lines: syntect's parse
    // state carries the grammar context (multi-line comments,
    // here-docs), but ScopeRegionIterator yields only the ops of
    // ONE line — a per-line stack resets to empty at every newline
    // and the continuation lines of a /* … */ block lose their
    // comment scope entirely (Codex rereview defect ⑥ repro: the
    // middle/end rows painted as plain text).
    let mut stack = syntect::parsing::ScopeStack::new();
    for line in syntect::util::LinesWithEndings::from(code) {
        let ops = parse_state.parse_line(line, syntax_set).ok()?;
        let regions = syntect::easy::ScopeRegionIterator::new(&ops, line);
        let mut spans = Vec::new();
        for (text, op) in regions {
            let _ = stack.apply(op);
            if text.is_empty() {
                continue;
            }
            let style = scope_style(&stack, palette);
            for piece in expand_code_line(text, style) {
                spans.push(piece);
            }
        }
        out.push(spans);
    }
    Some(out)
}

// ------------------------------------------------------------ rendering

/// The transparent style sheet: foreground colors only, no backgrounds,
/// no `#`/`​```​` markers (plan §5.1.2).
#[derive(Clone)]
struct Sheet {
    palette: Palette,
}

impl tui_markdown::StyleSheet for Sheet {
    fn heading(&self, level: u8) -> Style {
        if level <= 2 {
            Style::default()
                .fg(self.palette.fg_primary)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().add_modifier(Modifier::BOLD)
        }
    }
    fn code(&self) -> Style {
        Style::default().fg(self.palette.code)
    }
    fn link(&self) -> Style {
        Style::default()
            .fg(self.palette.accent)
            .add_modifier(Modifier::UNDERLINED)
    }
    fn blockquote(&self) -> Style {
        Style::default().fg(self.palette.muted)
    }
    fn heading_marker(&self, _level: u8) -> &str {
        ""
    }
    fn code_block_fence(&self) -> &str {
        ""
    }
    fn table_border(&self) -> Style {
        Style::default().fg(self.palette.border)
    }
    fn list_marker(&self) -> Style {
        Style::default().fg(self.palette.muted)
    }
}

/// Converts a `tui-markdown` `Text` into owned logical lines.
fn own_lines(text: &ratatui::text::Text<'_>, segment: u32) -> Vec<LgLine> {
    text.lines
        .iter()
        .map(|line| LgLine {
            spans: line
                .spans
                .iter()
                .map(|span| {
                    (
                        Span::styled(span.content.to_string(), span.style),
                        SpanCopy::Text,
                    )
                })
                .collect(),
            copy: RowCopy::Spans,
            target: None,
            segment,
        })
        .collect()
}

/// Strips the structural quote prefix: k leading `">"` spans followed by
/// a `" "` span become `│`×k decor (plan §5.1.2 — the pinned structure
/// of tui-markdown 0.3.13).
fn strip_quote_prefix(lines: &mut Vec<LgLine>, palette: &Palette) -> Vec<u16> {
    let mut depths = Vec::new();
    for line in lines.iter_mut() {
        let mut k = 0usize;
        while k < line.spans.len() && line.spans[k].0.content.as_ref() == ">" {
            k += 1;
        }
        if k > 0
            && line
                .spans
                .get(k)
                .is_some_and(|s| s.0.content.as_ref() == " ")
        {
            line.spans.drain(0..=k);
        } else {
            k = 0;
        }
        depths.push(k as u16);
        let _ = palette;
    }
    depths
}

/// Renders the sanitized markdown of one segment through tui-markdown
/// and wraps the result into rows.
fn render_library(
    source: &str,
    width: u16,
    palette: &Palette,
    segment: u32,
    strip_quotes: bool,
) -> Vec<Row> {
    let options = tui_markdown::Options::new(Sheet { palette: *palette }).table_width(width.max(1));
    let text = tui_markdown::from_str_with_options(source, &options);
    let mut lines = own_lines(&text, segment);
    let quote_depths = if strip_quotes {
        strip_quote_prefix(&mut lines, palette)
    } else {
        Vec::new()
    };
    let mut rows = Vec::new();
    for (n, line) in lines.iter().enumerate() {
        let mut wrapped = wrap_line(line, width, n as u32);
        if strip_quotes && let Some(&k) = quote_depths.get(n) {
            if k > 0 {
                let decor: Vec<Span<'static>> = vec![
                    Span::styled("│".repeat(k as usize), Style::default().fg(palette.muted)),
                    Span::raw(" "),
                ];
                decorate(&mut wrapped, decor, k + 1);
            }
        }
        rows.extend(wrapped);
    }
    rows
}

/// Expands tabs in code text: one `\t` becomes spaces to the next
/// multiple of 4, copied back as one `\t` (`SpanCopy::As`, plan §5.1.2).
fn expand_code_line(text: &str, style: Style) -> Vec<(Span<'static>, SpanCopy)> {
    let mut spans = Vec::new();
    let mut col = 0usize;
    let mut plain = String::new();
    let flush = |plain: &mut String, spans: &mut Vec<(Span<'static>, SpanCopy)>| {
        if !plain.is_empty() {
            spans.push((Span::styled(std::mem::take(plain), style), SpanCopy::Text));
        }
    };
    for grapheme in unicode_segmentation::UnicodeSegmentation::graphemes(text, true) {
        if grapheme == "\t" {
            flush(&mut plain, &mut spans);
            let spaces = 4 - (col % 4);
            spans.push((Span::styled(" ".repeat(spaces), style), SpanCopy::As("\t")));
            col += spaces;
        } else {
            plain.push_str(grapheme);
            col += unicode_width::UnicodeWidthStr::width(grapheme);
        }
    }
    flush(&mut plain, &mut spans);
    spans
}

/// Replaces control characters (except tab) with `�` for code display.
fn code_clean(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c == '\t' || c == '\n' {
                c
            } else if c.is_control() {
                '�'
            } else {
                c
            }
        })
        .collect()
}

/// The code well (paper): every row of the block carries `bg_code`,
/// one padding column on each side; the language label sits at the
/// left end of the well's first row. No `│` gutter. Outside the paper
/// canvas the background roles are `Color::Reset`, so the same rows
/// render exactly like plain text on dark/16-color terminals.
fn render_code(
    source: &str,
    range: &std::ops::Range<usize>,
    lang: &str,
    closed: bool,
    width: u16,
    palette: &Palette,
    segment: u32,
) -> Vec<Row> {
    let body_source = &source[range.clone()];
    // The code body: everything after the opening fence line, minus the
    // closing fence line when present.
    let mut lines: Vec<&str> = body_source.lines().collect();
    if !lines.is_empty() {
        lines.remove(0); // opening fence
    }
    if closed && !lines.is_empty() {
        lines.pop();
    }
    let body = lines.join("\n");
    let body = code_clean(&body);
    let well = palette.bg_code;
    let fg = |style: Style| style.bg(well);
    // No left padding column: the entry decoration plus `bg_bleed`
    // place the well's left edge one column before the text (grid §3.1).
    let mut rows = Vec::new();
    if !lang.is_empty() {
        // The language label line is display-only, at the well's left end.
        let label = LgLine {
            spans: vec![(
                Span::styled(
                    lang.to_owned(),
                    fg(Style::default().fg(palette.fg_secondary)),
                ),
                SpanCopy::Skip,
            )],
            copy: RowCopy::Skip,
            target: None,
            segment,
        };
        let mut wrapped = wrap_line(&label, width.max(1), 0);
        for row in &mut wrapped {
            row.bg = Some(well);
            row.bg_bleed = 1;
        }
        rows.extend(wrapped);
    }
    let highlighted = if closed && !lang.is_empty() {
        highlight_lines(lang, &body, palette)
    } else {
        None
    };
    for (n, hard) in body.split('\n').enumerate() {
        let spans = if let Some(highlighted) = &highlighted {
            highlighted.get(n).cloned().unwrap_or_else(|| {
                expand_code_line(hard, fg(Style::default().fg(palette.fg_primary)))
            })
        } else {
            expand_code_line(hard, fg(Style::default().fg(palette.fg_primary)))
        };
        // Every span carries the well background explicitly (§3.2).
        let spans: Vec<(Span<'static>, SpanCopy)> = spans
            .into_iter()
            .map(|(span, copy)| {
                let style = span.style.bg(well);
                (Span::styled(span.content.to_string(), style), copy)
            })
            .collect();
        let line = LgLine {
            spans,
            copy: RowCopy::Spans,
            target: None,
            segment,
        };
        let mut wrapped = wrap_line(&line, width.max(1), n as u32 + 1);
        for row in &mut wrapped {
            row.bg = Some(well);
            row.bg_bleed = 1;
        }
        rows.extend(wrapped);
    }
    rows
}

// ------------------------------------------------------------ tables

struct Cell {
    spans: Vec<(Span<'static>, SpanCopy)>,
    plain: String,
    width: u16,
    widest_grapheme: u16,
}

/// Parses table cell content out of the table's OWN event stream —
/// inline markup maps to styled spans exactly like the library rules
/// (bold/italic/code/link), escapes and entities are already resolved
/// by the parser (plan §5.1.2).
fn parse_table(
    events: &[(Event<'static>, std::ops::Range<usize>)],
    palette: &Palette,
) -> Vec<Vec<Cell>> {
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    let mut cells: Vec<Cell> = Vec::new();
    let mut current: Option<Cell> = None;
    let mut bold = false;
    let mut italic = false;
    let mut strike = false;
    let mut link = false;
    let paletteless = Style::default();

    let push_text = |current: &mut Option<Cell>, text: &str, style: Style, copy_text: &str| {
        let cell = current.get_or_insert(Cell {
            spans: Vec::new(),
            plain: String::new(),
            width: 0,
            widest_grapheme: 0,
        });
        cell.spans
            .push((Span::styled(text.to_owned(), style), SpanCopy::Text));
        cell.plain.push_str(copy_text);
        let w = unicode_width::UnicodeWidthStr::width(copy_text) as u16;
        cell.width = cell.width.saturating_add(w);
        for grapheme in unicode_segmentation::UnicodeSegmentation::graphemes(copy_text, true) {
            let gw = unicode_width::UnicodeWidthStr::width(grapheme) as u16;
            cell.widest_grapheme = cell.widest_grapheme.max(gw);
        }
    };

    for (event, _) in events {
        match event {
            Event::Start(Tag::TableHead) | Event::Start(Tag::TableRow) => {
                cells = Vec::new();
            }
            Event::End(TagEnd::TableHead) | Event::End(TagEnd::TableRow) => {
                if let Some(cell) = current.take() {
                    cells.push(cell);
                }
                rows.push(std::mem::take(&mut cells));
            }
            Event::Start(Tag::TableCell) => {
                current = Some(Cell {
                    spans: Vec::new(),
                    plain: String::new(),
                    width: 0,
                    widest_grapheme: 0,
                });
            }
            Event::End(TagEnd::TableCell) => {
                if let Some(cell) = current.take() {
                    cells.push(cell);
                }
            }
            Event::Start(Tag::Emphasis) => italic = true,
            Event::End(TagEnd::Emphasis) => italic = false,
            Event::Start(Tag::Strong) => bold = true,
            Event::End(TagEnd::Strong) => bold = false,
            Event::Start(Tag::Strikethrough) => strike = true,
            Event::End(TagEnd::Strikethrough) => strike = false,
            Event::Start(Tag::Link { .. }) => link = true,
            Event::End(TagEnd::Link) => link = false,
            Event::Text(text) => {
                let mut style = paletteless;
                if bold {
                    style = style.add_modifier(Modifier::BOLD);
                }
                if italic {
                    style = style.add_modifier(Modifier::ITALIC);
                }
                if strike {
                    style = style.add_modifier(Modifier::CROSSED_OUT);
                }
                if link {
                    style = style.fg(palette.accent).add_modifier(Modifier::UNDERLINED);
                }
                push_text(&mut current, text, style, text);
            }
            Event::Code(text) => {
                let mut style = Style::default().fg(palette.code);
                if bold {
                    style = style.add_modifier(Modifier::BOLD);
                }
                if italic {
                    style = style.add_modifier(Modifier::ITALIC);
                }
                push_text(&mut current, text, style, text);
            }
            Event::SoftBreak | Event::HardBreak => {
                push_text(&mut current, " ", paletteless, " ");
            }
            _ => {}
        }
    }
    rows
}

/// Column widths the same way the library allocates them: natural
/// widths shrunk widest-first down to the widest-grapheme floor until
/// the grid fits (or the layout degrades to key-value).
fn allocate_columns(rows: &[Vec<Cell>], cols: usize, avail: u16) -> Option<Vec<u16>> {
    let mut natural = vec![0u16; cols];
    let mut floor = vec![1u16; cols];
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            if c < cols {
                natural[c] = natural[c].max(cell.width.max(1));
                floor[c] = floor[c].max(cell.widest_grapheme.max(1));
            }
        }
    }
    let borders = 3 * cols as u16 + 1;
    let fits = |widths: &[u16]| widths.iter().sum::<u16>() + borders <= avail;
    if natural.iter().sum::<u16>() + borders <= avail {
        return Some(natural);
    }
    let mut widths = natural.clone();
    while !fits(&widths) {
        // Shrink the widest column that is still above its floor.
        let Some((index, _)) = widths
            .iter()
            .enumerate()
            .filter(|(c, w)| **w > floor[*c])
            .max_by_key(|(_, w)| **w)
        else {
            return None;
        };
        widths[index] -= 1;
    }
    Some(widths)
}

fn min_grid_width(rows: &[Vec<Cell>], cols: usize) -> u16 {
    let mut floor = vec![1u16; cols];
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            if c < cols {
                floor[c] = floor[c].max(cell.widest_grapheme.max(1));
            }
        }
    }
    3 * cols as u16 + 1 + floor.iter().sum::<u16>()
}

/// Event-driven table rendering: grid when it fits, key-value rows when
/// narrow (plan §5.1.2). Grid lines copy as nothing; cell rows copy as
/// TSV when covered in full.
fn render_table(
    alignments: &[pulldown_cmark::Alignment],
    events: &[(Event<'static>, std::ops::Range<usize>)],
    width: u16,
    palette: &Palette,
    segment: u32,
) -> Vec<Row> {
    let table_rows = parse_table(events, palette);
    let cols = alignments
        .len()
        .max(table_rows.iter().map(|row| row.len()).max().unwrap_or(0));
    if cols == 0 {
        return Vec::new();
    }
    if min_grid_width(&table_rows, cols) > width {
        return render_table_keyvalue(&table_rows, cols, width, palette, segment);
    }
    let Some(widths) = allocate_columns(&table_rows, cols, width) else {
        return render_table_keyvalue(&table_rows, cols, width, palette, segment);
    };
    let mut rows = Vec::new();
    let grid_style = Style::default().fg(palette.border);
    // The separator spans the TABLE — columns plus borders — never the
    // pane: a full-width line would paint a fake divider across the
    // conversation (plan §5.1.2 grid fidelity).
    let table_w = widths.iter().sum::<u16>() + 3 * cols as u16 + 1;
    let grid_line = |rows: &mut Vec<Row>, segment: u32, n: u32| {
        let line = LgLine {
            spans: vec![(
                Span::styled("─".repeat(table_w as usize), grid_style),
                SpanCopy::Skip,
            )],
            copy: RowCopy::Skip,
            target: None,
            segment,
        };
        rows.extend(wrap_line(&line, width, n));
    };
    let mut logical = 0u32;
    for (ri, cells) in table_rows.iter().enumerate() {
        if ri == 1 {
            grid_line(&mut rows, segment, logical);
        }
        let group = (segment << 16) | logical;
        let plain_cells: Vec<String> = (0..cols)
            .map(|c| {
                cells
                    .get(c)
                    .map(|cell| cell.plain.clone())
                    .unwrap_or_default()
            })
            .collect();
        let shared = std::sync::Arc::new(plain_cells);
        // Wrap each cell at its column width.
        let mut cell_rows: Vec<Vec<Row>> = Vec::new();
        let mut height = 1usize;
        for c in 0..cols {
            let empty = Cell {
                spans: Vec::new(),
                plain: String::new(),
                width: 0,
                widest_grapheme: 0,
            };
            let cell = cells.get(c).unwrap_or(&empty);
            let line = LgLine {
                spans: cell.spans.clone(),
                copy: RowCopy::Spans,
                target: None,
                segment,
            };
            let wrapped = wrap_line(&line, widths[c].max(1), logical);
            height = height.max(wrapped.len());
            cell_rows.push(wrapped);
        }
        for v in 0..height {
            // Assemble one visual grid row: borders are Skip spans, cell
            // content is aligned inside its column.
            let mut spans: Vec<(Span<'static>, SpanCopy)> = Vec::new();
            spans.push((Span::styled("│".to_owned(), grid_style), SpanCopy::Skip));
            for c in 0..cols {
                let col_w = widths[c];
                let Some(wrapped) = cell_rows[c].get(v) else {
                    spans.push((Span::raw(" ".repeat(col_w as usize + 2)), SpanCopy::Skip));
                    spans.push((Span::styled("│".to_owned(), grid_style), SpanCopy::Skip));
                    continue;
                };
                let content_w: u16 = wrapped.spans.iter().map(|s| s.width).sum();
                let (left_pad, right_pad) = match alignments
                    .get(c)
                    .copied()
                    .unwrap_or(pulldown_cmark::Alignment::None)
                {
                    pulldown_cmark::Alignment::Right => {
                        let pad = col_w.saturating_sub(content_w);
                        (pad, 0)
                    }
                    pulldown_cmark::Alignment::Center => {
                        let pad = col_w.saturating_sub(content_w);
                        (pad / 2, pad - pad / 2)
                    }
                    _ => (0, col_w.saturating_sub(content_w)),
                };
                spans.push((Span::raw(" ".repeat(left_pad as usize + 1)), SpanCopy::Skip));
                for span in &wrapped.spans {
                    spans.push((span.span.clone(), span.copy));
                }
                spans.push((
                    Span::raw(" ".repeat(right_pad as usize + 1)),
                    SpanCopy::Skip,
                ));
                spans.push((Span::styled("│".to_owned(), grid_style), SpanCopy::Skip));
            }
            let line = LgLine {
                spans,
                copy: RowCopy::TableRow {
                    group,
                    cells: shared.clone(),
                },
                target: None,
                segment,
            };
            // Already width-exact: emit as a single row without rewrapping.
            let wrapped = wrap_line(&line, width.max(1), logical);
            rows.extend(wrapped);
        }
        logical += 1;
    }
    rows
}

/// The narrow-screen degradation: `表头：值` lines per data row, blank
/// lines between rows, everything copying as displayed (plan §5.1.2).
fn render_table_keyvalue(
    table_rows: &[Vec<Cell>],
    cols: usize,
    width: u16,
    palette: &Palette,
    segment: u32,
) -> Vec<Row> {
    let mut rows = Vec::new();
    let Some(header) = table_rows.first() else {
        return rows;
    };
    let mut logical = 0u32;
    for (ri, cells) in table_rows.iter().enumerate().skip(1) {
        if ri > 1 {
            rows.extend(wrap_line(&LgLine::empty(segment), width, logical));
            logical += 1;
        }
        for c in 0..cols {
            let head = header
                .get(c)
                .map(|cell| cell.plain.clone())
                .unwrap_or_default();
            let value = cells
                .get(c)
                .map(|cell| cell.plain.clone())
                .unwrap_or_default();
            let line = LgLine {
                spans: vec![
                    (
                        Span::styled(
                            format!("{head}："),
                            Style::default()
                                .fg(palette.muted)
                                .add_modifier(Modifier::BOLD),
                        ),
                        SpanCopy::Text,
                    ),
                    (Span::styled(value, Style::default()), SpanCopy::Text),
                ],
                copy: RowCopy::Spans,
                target: None,
                segment,
            };
            rows.extend(wrap_line(&line, width, logical));
            logical += 1;
        }
    }
    // A header-only table still renders its header.
    if table_rows.len() == 1 {
        for c in 0..cols {
            let head = header
                .get(c)
                .map(|cell| cell.plain.clone())
                .unwrap_or_default();
            let line = LgLine {
                spans: vec![
                    (
                        Span::styled(
                            format!("{head}："),
                            Style::default()
                                .fg(palette.muted)
                                .add_modifier(Modifier::BOLD),
                        ),
                        SpanCopy::Text,
                    ),
                    (Span::raw(""), SpanCopy::Text),
                ],
                copy: RowCopy::Spans,
                target: None,
                segment,
            };
            rows.extend(wrap_line(&line, width, logical));
            logical += 1;
        }
    }
    rows
}

/// Plain-text table extraction for the nested-table rewrite decision
/// and content.
fn table_cells_plain(source: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut in_fence = false;
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || !trimmed.contains('|') {
            continue;
        }
        let stripped = trimmed.trim_matches('|');
        // Skip delimiter rows.
        if stripped.split('|').all(|cell| {
            cell.trim()
                .chars()
                .all(|c| c == '-' || c == ':' || c == ' ')
        }) && stripped.contains('-')
        {
            continue;
        }
        rows.push(
            stripped
                .split('|')
                .map(|cell| cell.trim().replace("\\|", "|"))
                .collect(),
        );
    }
    rows
}

/// Rewrites a nested table's source range into key-value bullet lines,
/// preserving each source line's own container prefix (plan §5.1.2).
fn rewrite_nested_table(segment_source: &str, range: &std::ops::Range<usize>) -> String {
    let table_src = &segment_source[range.clone()];
    let cells = table_cells_plain(table_src);
    let Some(header) = cells.first() else {
        return table_src.to_owned();
    };
    // Per-line prefixes: characters before the first '|' on each line.
    let mut prefixes: Vec<String> = table_src
        .lines()
        .map(|line| match line.find('|') {
            Some(pos) => line[..pos].to_owned(),
            None => line.trim_end().to_owned(),
        })
        .collect();
    if prefixes.is_empty() {
        prefixes.push(String::new());
    }
    let prefix = prefixes.first().cloned().unwrap_or_default();
    let mut out = String::new();
    for row in cells.iter().skip(1) {
        for (c, value) in row.iter().enumerate() {
            let head = header.get(c).cloned().unwrap_or_default();
            out.push_str(&format!("{prefix}- **{head}**：{value}\n"));
        }
        out.push('\n');
    }
    out.trim_end_matches('\n').to_owned()
}

/// Decides per nested table: leave when the grid minimum fits, rewrite
/// into key-value lines otherwise (plan §5.1.2).
fn rewrite_markdown_segment(
    source: &str,
    range: &std::ops::Range<usize>,
    tables: &[std::ops::Range<usize>],
    width: u16,
) -> String {
    let mut text = source[range.clone()].to_owned();
    // Ranges are relative to the document; translate into the slice.
    for table in tables.iter().rev() {
        let local =
            (table.start.saturating_sub(range.start))..(table.end.saturating_sub(range.start));
        if local.end <= text.len() && local.start < local.end {
            let table_src = text[local.clone()].to_owned();
            let cells = table_cells_plain(&table_src);
            let cols = cells.iter().map(|row| row.len()).max().unwrap_or(0);
            // The minimum grid width plus the table's start column as
            // the container-indent estimate.
            let cell_floor: Vec<u16> = (0..cols)
                .map(|c| {
                    cells
                        .iter()
                        .filter_map(|row| row.get(c))
                        .flat_map(|cell| {
                            unicode_segmentation::UnicodeSegmentation::graphemes(
                                cell.as_str(),
                                true,
                            )
                        })
                        .map(|g| unicode_width::UnicodeWidthStr::width(g) as u16)
                        .max()
                        .unwrap_or(1)
                        .max(1)
                })
                .collect();
            let start_col = table_src
                .lines()
                .next()
                .map(|line| line.len() - line.trim_start().len())
                .unwrap_or(0) as u16;
            let min_width = 3 * cols as u16 + 1 + cell_floor.iter().sum::<u16>() + start_col;
            if min_width > width && cols > 0 {
                let replacement = rewrite_nested_table(&text, &local);
                text.replace_range(local.clone(), &replacement);
            }
        }
    }
    text
}

// ------------------------------------------------------------ headings

/// A depth-0 heading (parse-level segment, never span-guessing):
/// the inline content renders through the library so inline styles
/// (bold/code/links/strike) survive; H1/H2 then get `fg_primary`+BOLD
/// as the base and a hairline as wide as the widest visible heading
/// row, H3+ only bolden and never get the rule. H1 inserts one blank
/// row before its own first output row.
fn render_heading(
    events: &[Event<'static>],
    level: u8,
    width: u16,
    palette: &Palette,
    segment: u32,
) -> Vec<Row> {
    // Build the span flow DIRECTLY from the captured inline events —
    // the same walk the table cells use, minus table scaffolding.
    // Inline code keeps its palette.code foreground, links their
    // accent+underline (B1: 原用色); every span additionally carries
    // the heading's bold.
    let mut pieces: Vec<(String, Style)> = Vec::new();
    let mut italic = false;
    let mut strike = false;
    let mut link = false;
    for event in events {
        match event {
            Event::Start(Tag::Emphasis) => italic = true,
            Event::End(TagEnd::Emphasis) => italic = false,
            // Strong inside a heading is a no-op — every span is bold already.
            Event::Start(Tag::Strong) | Event::End(TagEnd::Strong) => {}
            Event::Start(Tag::Strikethrough) => strike = true,
            Event::End(TagEnd::Strikethrough) => strike = false,
            Event::Start(Tag::Link { .. }) => link = true,
            Event::End(TagEnd::Link) => link = false,
            Event::Text(text) => {
                let mut style = Style::default().fg(palette.fg_primary);
                if link {
                    style = style.fg(palette.accent).add_modifier(Modifier::UNDERLINED);
                }
                if italic {
                    style = style.add_modifier(Modifier::ITALIC);
                }
                if strike {
                    style = style.add_modifier(Modifier::CROSSED_OUT);
                }
                pieces.push((text.to_string(), style));
            }
            Event::Code(text) => {
                // Inline code keeps its own foreground even inside a
                // heading (B1).
                pieces.push((text.to_string(), Style::default().fg(palette.code)));
            }
            Event::SoftBreak | Event::HardBreak => {
                pieces.push((" ".to_owned(), Style::default().fg(palette.fg_primary)));
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                pieces.push((html.to_string(), Style::default().fg(palette.fg_primary)));
            }
            _ => {}
        }
    }
    // Merge into an LgLine and wrap at the heart width: every span
    // carries the heading bold on top of its own colors.
    let mut spans: Vec<(Span<'static>, SpanCopy)> = Vec::new();
    for (text, style) in pieces {
        let style = style.add_modifier(Modifier::BOLD);
        match spans.last_mut() {
            Some((last, copy)) if last.style == style && *copy == SpanCopy::Text => {
                let merged = format!("{}{}", last.content, text);
                *last = Span::styled(merged, style);
            }
            _ => spans.push((Span::styled(text, style), SpanCopy::Text)),
        }
    }
    let line = LgLine {
        spans,
        copy: RowCopy::Spans,
        target: None,
        segment,
    };
    let mut rows = wrap_line(&line, width, 0);
    let mut out = Vec::new();
    if level == 1 {
        out.extend(wrap_line(&LgLine::empty(segment), width, 0));
    }
    // The hairline width is the widest visible heading row.
    let widest = rows
        .iter()
        .map(|row| row.spans.iter().map(|span| span.width).sum::<u16>())
        .max()
        .unwrap_or(0);
    out.append(&mut rows);
    if level <= 2 && widest > 0 {
        let hairline = LgLine {
            spans: vec![(
                Span::styled(
                    "─".repeat(widest as usize),
                    Style::default().fg(palette.border),
                ),
                SpanCopy::Skip,
            )],
            copy: RowCopy::Skip,
            target: None,
            segment,
        };
        out.extend(wrap_line(&hairline, width, 1));
    }
    out
}

// ------------------------------------------------------------ top level

/// Renders markdown source into transcript rows at `width` columns.
/// `width` is the text width AFTER entry decorations.
pub(super) fn render(source: &str, width: u16, palette: &Palette) -> Vec<Row> {
    let width = width.max(1);
    let segments = segment_source(source);
    let defs = link_definitions(source);
    let defs_suffix = if defs.is_empty() {
        String::new()
    } else {
        format!("\n\n{}", defs.join("\n"))
    };
    let mut rows = Vec::new();
    let mut seg_no = 0u32;
    for segment in &segments {
        match segment {
            Segment::Heading { level, events } => {
                rows.extend(render_heading(events, *level, width, palette, seg_no));
            }
            Segment::Code {
                range,
                lang,
                closed,
            } => {
                rows.extend(render_code(
                    source, range, lang, *closed, width, palette, seg_no,
                ));
            }
            Segment::Table { alignments, events } => {
                rows.extend(render_table(alignments, events, width, palette, seg_no));
            }
            Segment::Quote { range } => {
                let text = super::state::sanitize(&source[range.clone()]);
                let with_defs = format!("{text}{defs_suffix}");
                rows.extend(render_library(&with_defs, width, palette, seg_no, true));
            }
            Segment::Rule => {
                let line = LgLine {
                    spans: vec![(
                        Span::styled(
                            "─".repeat(width as usize),
                            Style::default().fg(palette.muted),
                        ),
                        SpanCopy::Skip,
                    )],
                    copy: RowCopy::Skip,
                    target: None,
                    segment: seg_no,
                };
                rows.extend(wrap_line(&line, width, 0));
            }
            Segment::Markdown { range, tables } => {
                let rewritten = rewrite_markdown_segment(source, range, tables, width);
                let sanitized = super::state::sanitize(&rewritten);
                let with_defs = format!("{sanitized}{defs_suffix}");
                rows.extend(render_library(&with_defs, width, palette, seg_no, false));
            }
        }
        seg_no += 1;
    }
    if rows.is_empty() {
        rows.extend(wrap_line(&LgLine::empty(0), width, 0));
    }
    rows
}

// ------------------------------------------------------------ streaming

/// The stream-prefix cache (plan §5.1.2/§3.6): the stable prefix ends
/// at the last blank line outside any fenced block; equality is proven
/// by hashing, so an equal-length replacement still invalidates.
pub(super) struct StreamCache {
    pub stable_len: usize,
    pub stable_hash: u64,
    pub width: u16,
    pub theme_rev: u64,
    pub rows: Vec<Row>,
}

fn hash_bytes(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// Byte length of the stable prefix: up to and including the newline of
/// the last blank line outside fenced code.
fn stable_prefix_len(source: &str) -> usize {
    let mut in_fence = false;
    let mut fence_char = '`';
    let mut fence_len = 0usize;
    let mut stable = 0usize;
    let mut pos = 0usize;
    for line in source.split_inclusive('\n') {
        let content = line.trim_end_matches('\n');
        let trimmed = content.trim_start();
        let indent = content.len() - trimmed.len();
        let opens = (trimmed.starts_with("```") || trimmed.starts_with("~~~")) && indent <= 3;
        if in_fence {
            // The closing fence honors the same indent rule as the
            // opener: four or more leading spaces are CODE inside the
            // fence, not a fence marker — a `[x]:` line after an
            // indented pseudo-close stays inside the block (rereview
            // ② fake-close case).
            let close_len = trimmed.chars().take_while(|c| *c == fence_char).count();
            if indent <= 3 && close_len >= fence_len && trimmed[close_len..].trim().is_empty() {
                in_fence = false;
            }
        } else if opens {
            in_fence = true;
            fence_char = trimmed.chars().next().unwrap_or('`');
            fence_len = trimmed.chars().take_while(|c| *c == fence_char).count();
        } else if content.trim().is_empty() {
            // A blank line (possibly whitespace-only) OUTSIDE a fence
            // ends the stable prefix — the trailing newline is included
            // when present.
            stable = pos + line.len();
        }
        pos += line.len();
    }
    // No trailing newline case: a blank line at EOF with no newline.
    stable
}

/// Renders streaming markdown with the stable-prefix cache: only the
/// tail after the last fence-exterior blank line re-renders each frame.
pub(super) fn render_stream(
    source: &str,
    width: u16,
    palette: &Palette,
    theme_rev: u64,
    cache: &mut Option<StreamCache>,
) -> Vec<Row> {
    let stable_len = stable_prefix_len(source).min(source.len());
    let hit = cache.as_ref().is_some_and(|c| {
        c.width == width
            && c.theme_rev == theme_rev
            && c.stable_len == stable_len
            && stable_len <= source.len()
            && c.stable_hash == hash_bytes(&source[..stable_len])
    });
    // Reference-style link definitions (`[label]: url`) reach
    // ACROSS parse segments in both directions: a tail paragraph using
    // `[text][label]` resolves against a definition inside the stable
    // prefix, and a prefix paragraph resolves against a definition
    // streaming in LATER. Neither direction survives a split parse,
    // and rescuing one direction by textually hoisting lines breaks on
    // fences (rereview: `[x]:` inside a code block is NOT a
    // definition). The parser-level inventory `link_definitions` is
    // fence-aware and is the SAME scanner the completed render
    // consults, so it decides here: with ANY real definition present
    // the document renders in ONE pass — exactly the completed state —
    // and the incremental cache is simply not used. Documents without
    // definitions keep the splice-and-cache path untouched.
    let has_definitions = !link_definitions(source).is_empty();
    // Splice the prefix and tail rows with ONE blank separator row —
    // the blank line that ended the stable prefix is paragraph
    // spacing, not content. Rendering the parts independently would
    // otherwise invent trailing blank rows no complete render has
    // (rereview ⑥ cache parity).
    fn is_blank_row(row: &Row) -> bool {
        // A row is blank for JOIN purposes only when nothing at all
        // distinguishes it from empty canvas: code-well padding rows
        // carry bg_code and are real content (they copy and they
        // paint), so a background or decoration disqualifies blankness
        // even when every span is whitespace (rereview ②: trimming by
        // text alone ate two bg_code rows of an empty fence).
        row.bg.is_none()
            && row.decor.is_empty()
            && row
                .spans
                .iter()
                .all(|span| span.span.content.trim().is_empty())
    }
    // The separator question is a function of the BLOCK TYPE that
    // ends the prefix: in the completed render, paragraphs and tables
    // are followed by a blank row (that spacing comes from the
    // separator blank line the prefix parse drops), while fenced
    // code, headings and rules carry their own spacing and are
    // followed flush. Segments come from the same parser the render
    // uses — no textual guessing.
    // Join spacing replays the completed render's own rules (probed
    // exhaustively): one blank row between markdown↔markdown blocks,
    // H1 carries its leading blank row inside its own parse, fences/
    // quotes/tables/rules join flush. Blank rows inside code blocks
    // are content and never trimmed.
    /// The kind of the last CONTENT segment of the prefix — blank-only
    /// trailing markdown segments (the separator whitespace itself)
    /// are skipped. Only the spacing-relevant distinction survives:
    /// markdown (paragraph/list) vs anything else.
    fn last_segment_is_markdown(prefix: &str) -> Option<bool> {
        let segments = segment_source(prefix);
        for segment in segments.iter().rev() {
            match segment {
                Segment::Markdown { range, .. } => {
                    if prefix[range.clone()].trim().is_empty() {
                        continue;
                    }
                    return Some(true);
                }
                Segment::Heading { .. }
                | Segment::Code { .. }
                | Segment::Table { .. }
                | Segment::Quote { .. }
                | Segment::Rule => return Some(false),
            }
        }
        None
    }
    /// The kind of the FIRST content segment of the tail — the mirror
    /// of the prefix scan. Blank-only leading segments cannot exist
    /// at a split point (the blank lines belong to the prefix), but
    /// definition-only markdown segments can; they count as markdown.
    fn first_segment_is_markdown(tail: &str) -> bool {
        let segments = segment_source(tail);
        for segment in &segments {
            match segment {
                Segment::Markdown { range, .. } => {
                    if tail[range.clone()].trim().is_empty() {
                        continue;
                    }
                    return true;
                }
                _ => return false,
            }
        }
        false
    }
    fn splice(prefix: &str, tail: &str, prefix_rows: Vec<Row>, tail_rows: Vec<Row>) -> Vec<Row> {
        let mut prefix_rows = prefix_rows;
        let mut tail_rows = tail_rows;
        // Strip the prefix's trailing blank rows only after markdown
        // segments: real markdown content never ends in blank rows,
        // so any there are the separator artifact (definition-only
        // segments materialize one). After fences/quotes/headings the
        // blank rows are content or structural and stay.
        let last_is_markdown = last_segment_is_markdown(prefix) != Some(false);
        if last_is_markdown {
            while prefix_rows.last().is_some_and(is_blank_row) {
                prefix_rows.pop();
            }
        }
        // A definition-only or empty prefix reduces to nothing — the
        // completed render emits no rows for it either.
        if !prefix_rows.iter().any(|row| !is_blank_row(row)) && last_is_markdown {
            prefix_rows.clear();
        }
        // Tail rows go in as rendered: a leading blank row above an
        // H1 belongs to the heading. A contentless tail (separator
        // whitespace only) contributes nothing, as in the completed
        // render.
        let tail_has_content = tail_rows.iter().any(|row| !is_blank_row(row));
        if !tail_has_content {
            tail_rows.clear();
        }
        let join_is_markdown_pair = last_is_markdown && first_segment_is_markdown(tail);
        let mut rows = prefix_rows;
        if !rows.is_empty() && !tail_rows.is_empty() && join_is_markdown_pair {
            rows.push(Row::blank());
        }
        rows.extend(tail_rows);
        rows
    }
    if has_definitions {
        // One parse of the whole document: backward AND forward
        // references resolve exactly as in the completed render. The
        // cache is left alone — if the definitions disappear the
        // unchanged stable-hash check re-arms it.
        return render(source, width, palette);
    }
    if stable_len > 0 && hit {
        let cached = cache.as_ref().expect("hit implies cache");
        return splice(
            &source[..stable_len],
            &source[stable_len..],
            cached.rows.clone(),
            render(&source[stable_len..], width, palette),
        );
    }
    if stable_len > 0 {
        let prefix_rows = render(&source[..stable_len], width, palette);
        let rows = splice(
            &source[..stable_len],
            &source[stable_len..],
            prefix_rows.clone(),
            render(&source[stable_len..], width, palette),
        );
        *cache = Some(StreamCache {
            stable_len,
            stable_hash: hash_bytes(&source[..stable_len]),
            width,
            theme_rev,
            rows: prefix_rows,
        });
        return rows;
    }
    *cache = None;
    render(source, width, palette)
}

// ---------------------------------------------------------------- tests
#[cfg(test)]
mod tests {

    use super::*;
    use crate::tui::theme::{ColorDepth, Palette, ThemeMode};

    fn palette() -> Palette {
        Palette::resolve(ThemeMode::Dark, ColorDepth::TrueColor)
    }

    /// Concatenated row texts for assertions.
    fn row_texts(rows: &[Row]) -> Vec<String> {
        rows.iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|span| span.span.content.to_string())
                    .collect::<String>()
            })
            .collect()
    }

    /// §3.5/§8.1: a table the width fits renders as a GRID — aligned
    /// columns, no markdown pipes in the painted content.
    #[test]
    fn wide_table_renders_as_grid_without_pipes() {
        let md = "| name | value |\n| --- | --- |\n| alpha | 1 |\n| beta | 22 |\n";
        let rows = render(md, 60, &palette());
        let texts = row_texts(&rows);
        assert!(texts.iter().any(|line| line.contains("alpha")), "{texts:?}");
        assert!(texts.iter().any(|line| line.contains("beta")), "{texts:?}");
        // Column alignment: both data rows place values at the same x
        // (the grid is real, not a reflowed paragraph).
        let a = texts.iter().find(|line| line.contains("alpha")).unwrap();
        let b = texts.iter().find(|line| line.contains("beta")).unwrap();
        assert!(a.contains('1'), "{a}");
        assert!(b.contains("22"), "{b}");
        for line in &texts {
            assert!(
                !line.contains('|'),
                "grid rows carry no markdown pipe: {line:?}"
            );
        }
        // Table rows carry the TSV copy group for exact export.
        assert!(
            rows.iter()
                .any(|row| matches!(row.copy, super::super::transcript::RowCopy::TableRow { .. })),
            "table rows must expose TSV copy groups"
        );
    }

    /// §3.5/§8.1: a table too wide for the viewport reflows to the
    /// key-value form and still never shows a raw markdown pipe.
    #[test]
    fn narrow_table_reflows_without_pipes() {
        let md = "| column-one-long | column-two-long | column-three-long |\n| --- | --- | --- |\n| aaa | bbb | ccc |\n";
        let rows = render(md, 30, &palette());
        let texts = row_texts(&rows);
        assert!(texts.iter().any(|line| line.contains("aaa")), "{texts:?}");
        for line in &texts {
            assert!(!line.contains('|'), "no markdown pipe anywhere: {line:?}");
        }
    }

    /// §3.6/§8.1: an UNCLOSED fence streams as inert plain text; the
    /// closing delimiter turns the SAME rows into highlighted code —
    /// atomic block behavior, never half-rendered markdown.
    #[test]
    fn unclosed_fence_unhighlighted_closing_adds_highlighting() {
        let open = "```rust\nfn main() {\n    let x = 1;\n}\n";
        let rows = render(open, 60, &palette());
        let texts = row_texts(&rows);
        assert!(
            texts.iter().any(|line| line.contains("fn main()")),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|line| line.trim_start().starts_with("rust")),
            "the code block shows even while unclosed: {texts:?}"
        );
        // Unclosed: the body is one uniform code color — syntect never
        // runs on an unterminated block (plan lines 155, 544).
        let body_colors: std::collections::HashSet<_> = rows
            .iter()
            .flat_map(|row| row.spans.iter())
            .filter(|span| {
                span.span.content.contains("let x") || span.span.content.contains("fn main")
            })
            .filter_map(|span| span.span.style.fg)
            .collect();
        assert!(
            body_colors.len() <= 1,
            "unclosed fence must not highlight: {body_colors:?}"
        );

        let closed = "```rust\nfn main() {\n    let x = 1;\n}\n```\n";
        let rows = render(closed, 60, &palette());
        let texts = row_texts(&rows);
        assert!(
            texts.iter().any(|line| line.contains("fn main()")),
            "{texts:?}"
        );
        // Syntect highlighting is REAL: distinct foreground colors
        // appear inside the code body once the fence closes.
        let colors: std::collections::HashSet<_> = rows
            .iter()
            .flat_map(|row| row.spans.iter())
            .filter_map(|span| span.span.style.fg)
            .collect();
        assert!(
            colors.len() >= 2,
            "highlighting must color the closed code: {colors:?}"
        );
    }

    /// §3.4: the quote bar is decoration — it is painted but never
    /// enters the copied content.
    #[test]
    fn quote_bar_is_decor_never_copied() {
        let rows = render("> a quoted line\n", 60, &palette());
        assert_eq!(rows.len() >= 1, true);
        let row = rows.iter().find(|row| !row.decor.is_empty());
        assert!(row.is_some(), "quote rows carry decor");
        let row = row.unwrap();
        assert!(row.decor_width > 0);
        let copied: String = row
            .spans
            .iter()
            .filter(|span| span.copy == crate::tui::transcript::SpanCopy::Text)
            .map(|span| span.span.content.to_string())
            .collect();
        assert!(copied.contains("a quoted line"), "{copied}");
        assert!(
            !copied.contains('>'),
            "the quote marker never copies: {copied:?}"
        );
    }

    /// §3.4: link definitions never paint; inline links show text with
    /// the URL beside it.
    #[test]
    fn link_definitions_hidden_inline_links_show_target() {
        let md =
            "[ref]: https://example.com/hidden\n\nsee [the link](https://example.com/x) here\n";
        let rows = render(md, 70, &palette());
        let texts = row_texts(&rows);
        assert!(
            !texts.iter().any(|line| line.contains("[ref]")),
            "link definitions never paint: {texts:?}"
        );
        let line = texts
            .iter()
            .find(|line| line.contains("the link"))
            .expect("link text paints");
        assert!(
            line.contains("https://example.com/x"),
            "the url shows beside the text: {line}"
        );
    }

    /// §3.6: the stable-prefix cache keeps completed blocks frozen while
    /// the tail re-renders — the cached prefix rows are the SAME rows.
    #[test]
    fn stream_cache_stable_prefix_stays_frozen() {
        let mut cache = None;
        let palette = palette();
        let first = "para one complete\n\npara two still typ";
        let rows1 = render_stream(first, 60, &palette, 1, &mut cache);
        assert!(cache.is_some(), "a blank line must seed the cache");
        let second = "para one complete\n\npara two still typing more text";
        let rows2 = render_stream(second, 60, &palette, 1, &mut cache);
        // The prefix row count is identical and the tail grew.
        assert!(rows2.len() >= rows1.len());
        let texts2 = row_texts(&rows2);
        assert!(
            texts2.iter().any(|line| line.contains("typing more text")),
            "{texts2:?}"
        );
        // PartialSync replacement invalidates honestly: a shorter text
        // never reuses rows of the old longer one.
        let rows3 = render_stream("para one", 60, &palette, 1, &mut cache);
        let texts3 = row_texts(&rows3);
        assert!(
            !texts3.iter().any(|line| line.contains("typing")),
            "{texts3:?}"
        );
    }

    /// §3.5: soft wrapping never splits inside a grapheme; wide chars
    /// occupy their true width.
    #[test]
    fn soft_wrap_respects_width_and_graphemes() {
        let rows = render("aaaaaaaaaa bbbbbbbbbb cccccccccc\n", 12, &palette());
        let texts = row_texts(&rows);
        assert!(
            texts.len() >= 3,
            "three words wrap onto multiple rows: {texts:?}"
        );
        for text in &texts {
            assert!(
                unicode_width::UnicodeWidthStr::width(text.as_str()) <= 12,
                "{text}"
            );
        }
    }

    /// §8.1: `fence_closed` — a shorter backtick run is NOT a closer;
    /// EOF without a closer is `false`; a legal closer is `true`.
    /// §8.1: `fence_closed` — a shorter backtick run is NOT a closer;
    /// EOF without a closer is `false`; a legal closer is `true`.
    #[test]
    fn fence_closed_vs_eof() {
        let closed = "```rust\nbody\n```\n";
        let segs = segment_source(closed);
        let seg = segs.iter().find_map(|s| match s {
            Segment::Code { closed, .. } => Some(*closed),
            _ => None,
        });
        assert_eq!(seg, Some(true));

        let eof = "```rust\nbody\n";
        let segs = segment_source(eof);
        let seg = segs.iter().find_map(|s| match s {
            Segment::Code { closed, .. } => Some(*closed),
            _ => None,
        });
        assert_eq!(seg, Some(false), "EOF-synthesized end is not a close");

        let shorter = "````rust\nbody\n```\n";
        let segs = segment_source(shorter);
        let seg = segs.iter().find_map(|s| match s {
            Segment::Code { closed, .. } => Some(*closed),
            _ => None,
        });
        assert_eq!(seg, Some(false), "a shorter backtick run never closes");
    }

    /// §8.4 visual: mixed-width CJK table — every grid row must have
    /// EXACTLY the same display width (columns truly align), and the
    /// separator spans the TABLE, not the pane.
    #[test]
    fn mixed_width_table_rows_align_exactly() {
        let md = "| 名称 | 值 |\n| --- | --- |\n| alpha | 1 |\n";
        let rows = render(md, 100, &palette());
        let texts = row_texts(&rows);
        eprintln!("TABLE: {texts:?}");
        let widths: Vec<usize> = texts
            .iter()
            .map(|line| unicode_width::UnicodeWidthStr::width(line.as_str()))
            .collect();
        assert!(
            widths.iter().all(|w| *w == widths[0]),
            "every grid row shares one width: {widths:?} in {texts:?}"
        );
        assert!(
            widths[0] < 100,
            "the table is table-wide, not pane-wide: {}",
            widths[0]
        );
        // Column starts align across rows: 'alpha' and '名称' start at
        // the same DISPLAY column (find() is byte-indexed — convert).
        let col_of = |line: &str, needle: &str| {
            line.find(needle)
                .map(|byte| unicode_width::UnicodeWidthStr::width(&line[..byte]))
        };
        for line in &texts {
            if line.contains("alpha") {
                assert_eq!(col_of(line, "alpha"), Some(2), "{line:?}");
            }
            if line.contains("名称") {
                assert_eq!(col_of(line, "名称"), Some(2), "{line:?}");
            }
        }
    }
    /// Rereview ⑥: multi-line C comments keep the comment color and
    /// ITALIC on the middle AND the closing `*/` lines — the scope
    /// stack persists across lines instead of resetting per line.
    /// After the close, plain code resumes its normal colors.
    #[test]
    fn c_block_comment_spans_keep_comment_style_across_lines() {
        use crate::tui::theme::ColorDepth;
        let palette = crate::tui::theme::Palette::resolve(
            crate::tui::theme::ThemeMode::Light,
            ColorDepth::TrueColor,
        );
        let colors = syntax_colors(&palette);
        let comment_color = colors
            .iter()
            .find(|(name, _)| *name == "comment")
            .map(|(_, c)| *c)
            .expect("comment role");
        let rows = highlight_lines("c", "int a;\n/* start\nmiddle\nend */\nint b;\n", &palette)
            .expect("c syntax exists");
        // rows[1] = /* start, rows[2] = middle, rows[3] = end */
        for (index, label) in [(1usize, "start"), (2, "middle"), (3, "end */")] {
            let spans = &rows[index];
            let non_empty: Vec<_> = spans
                .iter()
                .filter(|(span, _)| !span.content.trim().is_empty())
                .collect();
            assert!(!non_empty.is_empty(), "line {index} ({label}) has content");
            for (span, _) in &non_empty {
                assert_eq!(
                    span.style.fg,
                    Some(comment_color),
                    "{label}: every content span keeps the comment color: {:?}",
                    span.content
                );
                assert!(
                    span.style
                        .add_modifier
                        .contains(crate::tui::markdown::Modifier::ITALIC),
                    "{label}: comment stays italic: {:?}",
                    span.content
                );
            }
        }
        // Line 0 and line 4 are ordinary code — NOT comment colored.
        for index in [0usize, 4] {
            let type_span = rows[index]
                .iter()
                .find(|(span, _)| span.content.contains("int"));
            if let Some((span, _)) = type_span {
                assert_ne!(
                    span.style.fg,
                    Some(comment_color),
                    "code outside the comment is not comment-colored"
                );
            }
        }
    }

    /// Helpers for the definition/stream parity suite.
    fn completed_texts(md: &str, width: u16) -> Vec<String> {
        row_texts(&render(md, width, &palette()))
    }

    /// Stream a document in two phases through ONE cache — phase1,
    /// then the appended phase2 — returning the rows of the FINAL
    /// render_stream call, i.e. what a live session would display.
    fn stream_in_phases(phase1: &str, phase2_append: &str, width: u16) -> (Vec<Row>, Vec<Row>) {
        let mut cache = None;
        let rows1 = render_stream(phase1, width, &palette(), 0, &mut cache);
        let full = format!("{phase1}{phase2_append}");
        let rows2 = render_stream(&full, width, &palette(), 0, &mut cache);
        (rows1, rows2)
    }

    /// The heading hairline: width and style of the `─` row, for
    /// parity assertions between streamed and completed output.
    fn hairline(rows: &[Row]) -> Option<(usize, Option<ratatui::style::Color>)> {
        rows.iter().find_map(|row| {
            let text: String = row
                .spans
                .iter()
                .map(|span| span.span.content.to_string())
                .collect();
            if !text.is_empty() && text.chars().all(|c| c == '─') {
                Some((
                    text.chars().count(),
                    row.spans.first().and_then(|span| span.span.style.fg),
                ))
            } else {
                None
            }
        })
    }

    /// Rereview ⑥ BACKWARD direction: the definition ends inside the
    /// stable prefix, the usage paragraph streams afterwards — the
    /// streamed frame must resolve exactly like the completed render.
    #[test]
    fn stream_backward_reference_matches_completed_render() {
        let md = "[ref]: https://example.com\n\ninline and [link][ref]\n";
        let complete = render(md, 60, &palette());
        let mut cache = None;
        let streamed = render_stream(md, 60, &palette(), 0, &mut cache);
        assert_eq!(
            row_texts(&complete),
            row_texts(&streamed),
            "backward: streaming and completed agree"
        );
        let joined: String = row_texts(&complete).join("\n");
        assert!(
            joined.contains("https://example.com"),
            "the reference resolves to its URL: {joined:?}"
        );
    }

    /// Rereview ⑥ FORWARD direction: the usage — inside a HEADING in
    /// the stable prefix — resolves against a definition that streams
    /// in LATER. Before the definition exists the literal brackets
    /// render; after it arrives the same heading resolves, the
    /// hairline width adjusts to the resolved width, and the final
    /// rows are byte-identical to the completed render including the
    /// hairline's width and style.
    #[test]
    fn stream_forward_reference_in_heading_matches_completed_render() {
        let phase1 = "# look at [link][ref]\n\n";
        let append = "text\n\n[ref]: https://example.com\n";
        let (before_rows, after_rows) = stream_in_phases(phase1, append, 60);
        // Phase 1 (no definition yet): literal brackets, exactly like
        // a completed render of that same partial document.
        assert_eq!(
            row_texts(&before_rows),
            completed_texts(phase1, 60),
            "phase 1 matches the completed render of the same input"
        );
        let before_joined: String = row_texts(&before_rows).join("\n");
        assert!(
            before_joined.contains("[link][ref]"),
            "before the definition the literal brackets show: {before_joined:?}"
        );
        // After the definition streams in: full parity with the
        // completed render of the final document.
        let full_md = format!("{phase1}{append}");
        let complete_rows = render(&full_md, 60, &palette());
        assert_eq!(
            row_texts(&complete_rows),
            row_texts(&after_rows),
            "forward: final streamed rows == completed rows"
        );
        // Heading links carry no visible URL (only paragraph links
        // annotate it); resolution shows as: the literal brackets are
        // gone, and the link text wears accent+underline — the same
        // style the completed render gives it.
        let after_joined: String = row_texts(&after_rows).join("\n");
        assert!(
            !after_joined.contains("[link][ref]"),
            "no literal brackets remain: {after_joined:?}"
        );
        let link_span = after_rows
            .iter()
            .flat_map(|row| row.spans.iter())
            .find(|span| span.span.content == "link")
            .expect("the resolved link span exists");
        assert_eq!(
            link_span.span.style.fg,
            Some(palette().accent),
            "the resolved heading link wears the accent foreground"
        );
        assert!(
            link_span
                .span
                .style
                .add_modifier
                .contains(Modifier::UNDERLINED),
            "the resolved heading link is underlined"
        );
        // Hairline parity: same width, same border style — and the
        // width is the RESOLVED heading's width, not the literal one.
        let complete_hairline = hairline(&complete_rows).expect("h1 hairline");
        let after_hairline = hairline(&after_rows).expect("streamed h1 hairline");
        assert_eq!(
            complete_hairline, after_hairline,
            "hairline width and style match the completed render"
        );
        let before_hairline = hairline(&before_rows).expect("phase-1 hairline");
        assert_ne!(
            before_hairline.0, after_hairline.0,
            "the hairline width actually changed with the resolution (literal vs resolved)"
        );
        // The heading text is bold in both.
        let heading_row = after_rows
            .iter()
            .find(|row| {
                row.spans
                    .iter()
                    .any(|span| span.span.content.contains("link"))
            })
            .expect("heading row");
        assert!(
            heading_row
                .spans
                .iter()
                .filter(|span| !span.span.content.trim().is_empty())
                .all(|span| span.span.style.add_modifier.contains(Modifier::BOLD)),
            "heading spans stay bold"
        );
    }

    /// Rereview ⑥ cache transition: warm the cache with a definition-
    /// free stable prefix, THEN append both a usage and its definition
    /// — the presence of the definition switches the render to the
    /// one-pass completed path and the output still matches.
    #[test]
    fn stream_cache_warm_then_definition_appended_matches_completed() {
        let phase1 = "plain paragraph one\n\nplain paragraph two\n\n";
        let mut cache = None;
        let warm = render_stream(phase1, 60, &palette(), 0, &mut cache);
        assert!(
            cache.is_some(),
            "definition-free streaming populates the incremental cache"
        );
        assert_eq!(
            row_texts(&warm),
            completed_texts(phase1, 60),
            "warm phase matches the completed render"
        );
        // Append a usage and its definition afterwards.
        let full = format!("{phase1}now use [link][ref]\n\n[ref]: https://example.com\n");
        let after = render_stream(&full, 60, &palette(), 0, &mut cache);
        let complete = render(&full, 60, &palette());
        assert_eq!(
            row_texts(&complete),
            row_texts(&after),
            "cache-warm-then-define: streamed == completed"
        );
        let joined: String = row_texts(&after).join("\n");
        assert!(
            joined.contains("https://example.com") && !joined.contains("[link][ref]"),
            "the reference resolves despite the warm cache: {joined:?}"
        );
        // Sanity: dropping the definitions again re-arms the cache
        // (the no-reference path is untouched by the fallback).
        let back = render_stream(phase1, 60, &palette(), 0, &mut cache);
        assert_eq!(row_texts(&back), completed_texts(phase1, 60));
    }

    /// Rereview ⑥ fence discipline: `[x]:` INSIDE a fenced code block
    /// is not a definition — it must neither shadow a real definition
    /// nor disable the incremental cache.
    #[test]
    fn stream_fence_fake_definitions_are_inert() {
        // Case 1: ONLY a fence fake exists. The fence ends inside the
        // stable prefix so the splice boundary is clean paragraph
        // spacing — the cache path must reproduce the completed rows.
        let md = "before\n\n```\n[x]: https://fake.invalid\n```\n\nafter\n";
        let mut cache = None;
        let streamed = render_stream(md, 60, &palette(), 0, &mut cache);
        let complete = render(md, 60, &palette());
        assert_eq!(
            row_texts(&complete),
            row_texts(&streamed),
            "fence-only fake: streamed == completed"
        );
        assert!(
            cache.is_some(),
            "a fence fake must NOT disable the incremental cache"
        );
        let joined: String = row_texts(&streamed).join("\n");
        assert!(
            joined.contains("[x]: https://fake.invalid"),
            "the fence content paints as code, untouched: {joined:?}"
        );
        // And a REFERENCE to the fake label never resolves — there is
        // no real definition anywhere: the literal brackets survive,
        // exactly like the completed render. (The reference paragraph
        // sits AFTER the fence so the splice join is fence→paragraph
        // — flush in both renders; paragraph→fence spacing is a
        // separate renderer edge outside this test's scope.)
        let md_unresolved = "```\n[x]: https://fake.invalid\n```\n\nsee [link][x]\n";
        let streamed_un = render_stream(md_unresolved, 60, &palette(), 0, &mut None);
        let complete_un = render(md_unresolved, 60, &palette());
        assert_eq!(
            row_texts(&complete_un),
            row_texts(&streamed_un),
            "unresolved-by-fake: streamed == completed"
        );
        let joined_un: String = row_texts(&streamed_un).join("\n");
        assert!(
            joined_un.contains("[link][x]"),
            "the fake never resolves the reference: {joined_un:?}"
        );

        // Case 2: a REAL definition shares the label — the fence fake
        // must not shadow it, the real URL wins, exactly like the
        // completed render.
        let md2 =
            "use [link][x]\n\n```\n[x]: https://fake.invalid\n```\n\n[x]: https://real.example\n";
        let streamed2 = render_stream(md2, 60, &palette(), 0, &mut None);
        let complete2 = render(md2, 60, &palette());
        assert_eq!(
            row_texts(&complete2),
            row_texts(&streamed2),
            "fake+real same label: streamed == completed"
        );
        let joined2: String = row_texts(&streamed2).join("\n");
        assert!(
            joined2.contains("https://real.example"),
            "the REAL definition wins, the fence fake never shadows: {joined2:?}"
        );
        assert!(
            !joined2.contains("[link][x]"),
            "no unresolved literal for the real label: {joined2:?}"
        );
    }
    /// Full row tuple for parity assertions: text + per-row blank
    /// status + per-span copyability and style — spacing, copying and
    /// styling must ALL match the completed render (rereview ②).
    fn row_signature(rows: &[Row]) -> Vec<(String, bool, Vec<(bool, bool)>)> {
        rows.iter()
            .map(|row| {
                let text: String = row
                    .spans
                    .iter()
                    .map(|span| span.span.content.to_string())
                    .collect();
                let blank = row
                    .spans
                    .iter()
                    .all(|span| span.span.content.trim().is_empty());
                let span_flags: Vec<(bool, bool)> = row
                    .spans
                    .iter()
                    .map(|span| {
                        (
                            span.copy == crate::tui::transcript::SpanCopy::Skip,
                            span.span.style.add_modifier.contains(Modifier::BOLD),
                        )
                    })
                    .collect();
                (text, blank, span_flags)
            })
            .collect()
    }

    /// Rereview ② stream parity: streamed rows must be byte-identical
    /// to the completed render for spacing-sensitive shapes — text,
    /// blank rows, copy flags and bold styles alike. These cases were
    /// RED before the fix (extra join blank after paragraphs before
    /// fences, dropped H1 spacing, lost in-fence blank lines).
    #[test]
    fn stream_parity_spacing_copy_and_style() {
        let cases: &[(&str, &str)] = &[
            ("para_open_fence", "Para\n\n```rust\nfn a() {\n"),
            ("para_closed_fence", "Para\n\n```rust\nfn a() {}\n```\n"),
            ("blank_lines_inside_code", "```txt\na\n\n\n```\n\nNext"),
            ("para_no_language_fence", "Para\n\n```\na\n```"),
            ("h2_then_h1", "## First\n\n# Second"),
            ("para_then_h1", "before\n\n# H\n"),
        ];
        for (label, sample) in cases {
            let complete = render(sample, 60, &palette());
            let streamed = render_stream(sample, 60, &palette(), 0, &mut None);
            assert_eq!(
                row_signature(&complete),
                row_signature(&streamed),
                "{label}: streamed rows == completed rows (text/blank/copy/style)"
            );
        }
        // LITERAL expectations (not just mutual equality): the empty
        // fence's bg_code padding rows survive BOTH closed and
        // unclosed forms, and the join blank between two paragraphs
        // copies exactly like a completed-render blank row — an empty
        // TEXT span, never Skip (rereview ②).
        for md in ["Para\n\n```\n\n\n```\n", "Para\n\n```\n\n\n"] {
            let complete = render(md, 60, &palette());
            let streamed = render_stream(md, 60, &palette(), 0, &mut None);
            for (label, rows) in [("complete", &complete), ("streamed", &streamed)] {
                let texts = row_texts(rows);
                assert_eq!(
                    texts.len(),
                    3,
                    "{label}: Para + two empty content rows survive: {texts:?}"
                );
                let padding_rows: Vec<_> = rows.iter().filter(|row| row.bg.is_some()).collect();
                assert!(
                    padding_rows.len() >= 2,
                    "{label}: the empty rows carry the code-well background: {:?}",
                    rows.iter().map(|r| r.bg).collect::<Vec<_>>()
                );
                // Blank content lines copy verbatim (empty text, not Skip).
                for row in rows
                    .iter()
                    .filter(|r| r.spans.iter().all(|sp| sp.span.content.trim().is_empty()))
                {
                    assert!(
                        row.spans
                            .iter()
                            .all(|sp| sp.copy != crate::tui::transcript::SpanCopy::Skip),
                        "{label}: blank content rows copy, never Skip"
                    );
                }
            }
            assert_eq!(
                row_signature(&complete),
                row_signature(&streamed),
                "empty fence parity: {md:?}"
            );
        }
        // The paragraph↔paragraph join blank: same copy semantics as
        // the completed render's separator rows.
        {
            let md = "First\n\nSecond\n";
            let complete = render(md, 60, &palette());
            let streamed = render_stream(md, 60, &palette(), 0, &mut None);
            assert_eq!(
                row_signature(&complete),
                row_signature(&streamed),
                "para-para join matches completed exactly"
            );
            let blank_row = streamed
                .iter()
                .find(|row| row.spans.iter().all(|sp| sp.span.content.trim().is_empty()))
                .expect("the separator row exists");
            assert!(
                blank_row
                    .spans
                    .iter()
                    .all(|sp| sp.copy == crate::tui::transcript::SpanCopy::Text),
                "the join blank copies as text exactly like completed blanks"
            );
        }
        // The in-fence blank lines are real CONTENT: they copy.
        let complete = render("```txt\na\n\n\n```\n\nNext", 60, &palette());
        let copied: Vec<String> = complete
            .iter()
            .map(|row| {
                row.spans
                    .iter()
                    .filter(|span| span.copy != crate::tui::transcript::SpanCopy::Skip)
                    .map(|span| span.span.content.to_string())
                    .collect::<String>()
            })
            .collect();
        assert!(
            copied.iter().any(|line| line == "\n"),
            "the interior blank lines of the fence copy verbatim: {copied:?}"
        );
    }

    /// Rereview ② definitions: quote-prefixed definitions are REAL
    /// (pulldown resolves `> [x]:` in the completed render — the
    /// scanner must agree), indented pseudo-closes keep fence content
    /// fenced, and the incremental cache stays live for
    /// definition-free documents while definitions force the one-pass
    /// render in BOTH reference directions.
    #[test]
    fn stream_definitions_scanner_matches_parser_reality() {
        // `> [x]:` — the completed render resolves it, so the scanner
        // must see it: streamed == completed with the resolved link.
        let md = "> [x]: https://right.invalid/\n\n## [link][x]";
        let complete = render(md, 60, &palette());
        let streamed = render_stream(md, 60, &palette(), 0, &mut None);
        assert_eq!(
            row_signature(&complete),
            row_signature(&streamed),
            "quote-prefixed definition resolves in streaming exactly as completed"
        );
        let texts = row_texts(&streamed);
        assert!(
            !texts.iter().any(|line| line.contains("[link][x]")),
            "no literal reference remains: {texts:?}"
        );
        // LITERAL: the completed render itself must resolve — this is
        // parser semantics, not just stream parity (head-state audit:
        // `> [x]:` resolves in pulldown).
        let complete_texts = row_texts(&render(md, 60, &palette()));
        assert!(
            !complete_texts.iter().any(|line| line.contains("[link][x]")),
            "the completed render resolves the quote-prefixed definition"
        );
        assert!(
            link_definitions(md).len() == 1,
            "the scanner agrees with the parser: exactly one definition"
        );

        // Four-space indented pseudo-close: the `[x]:` after it is
        // INSIDE the fence — never a definition. Completed and
        // streamed agree, and the reference stays literal.
        let md2 = "```txt\n    ```\n[x]: https://fake.invalid/\n```\n\nsee [link][x]";
        let complete2 = render(md2, 60, &palette());
        let streamed2 = render_stream(md2, 60, &palette(), 0, &mut None);
        assert_eq!(
            row_signature(&complete2),
            row_signature(&streamed2),
            "pseudo-close keeps the fake inside the fence"
        );
        let texts2 = row_texts(&streamed2);
        assert!(
            texts2.iter().any(|line| line.contains("[link][x]")),
            "the fake never resolves the reference: {texts2:?}"
        );
        assert!(
            !texts2
                .iter()
                .any(|line| line.contains("https://fake.invalid/") && line.contains('(')),
            "the fake URL never annotates a resolved link: {texts2:?}"
        );

        // Parser-grade literals: labels with spaces and titles are
        // handled by pulldown's own machinery — the scanner detects
        // them and the re-serialized definition preserves resolution
        // in the whole-document render. (Pulldown itself does not
        // resolve backslash-escaped reference labels at the USE site
        // — probed — so the meaningful literal case is the plain
        // multi-word label plus a title.)
        {
            let md_titled = "[a b]: https://space.example \"the title\"\n\nuse [t][a b]\n";
            let defs = link_definitions(md_titled);
            assert_eq!(defs.len(), 1, "one real definition detected");
            assert!(
                defs[0].contains("https://space.example"),
                "the re-serialized definition carries the destination: {defs:?}"
            );
            assert!(
                !defs[0].contains("the title"),
                "titles never leak into the re-serialized context: {defs:?}"
            );
            let rows = render(md_titled, 60, &palette());
            let joined = row_texts(&rows).join("\n");
            assert!(
                joined.contains("https://space.example"),
                "the titled multi-word reference resolves: {joined:?}"
            );
            // Escaped brackets in labels are DETECTED by the parser
            // API (pulldown semantics) without crashing the scanner —
            // whether or not the use site resolves is pulldown's own
            // edge, not ours.
            let md_esc = "[x\\]]: https://esc.example\n";
            let defs_esc = link_definitions(md_esc);
            assert_eq!(
                defs_esc.len(),
                1,
                "escaped labels are detected exactly as the parser sees them: {defs_esc:?}"
            );
            assert!(defs_esc[0].contains("https://esc.example"));
        }
        // A quoted FENCE's fake definition never leaks out: zero
        // definitions detected, and completed render agrees.
        {
            let md_qf = "> ```\n> [x]: https://fake.invalid/\n> ```\n\nsee [a][x]";
            assert!(
                link_definitions(md_qf).is_empty(),
                "quoted fence content is never a definition"
            );
            let rows = render(md_qf, 60, &palette());
            let texts = row_texts(&rows);
            assert!(
                texts.iter().any(|line| line.contains("[a][x]")),
                "the reference stays literal: {texts:?}"
            );
        }

        // Cache discipline: definition-free documents keep the
        // incremental cache; documents WITH real definitions render
        // in one pass and still match — both directions.
        let mut cache = None;
        let plain = "alpha\n\nbeta\n\ngamma";
        let _ = render_stream(plain, 60, &palette(), 0, &mut cache);
        assert!(cache.is_some(), "definition-free streaming caches");
        for md3 in [
            "## [link][x]\n\n[x]: https://right.invalid/",
            "[x]: https://right.invalid/\n\n## [link][x]",
        ] {
            let complete3 = render(md3, 60, &palette());
            let streamed3 = render_stream(md3, 60, &palette(), 0, &mut None);
            assert_eq!(
                row_signature(&complete3),
                row_signature(&streamed3),
                "reference direction parity: {md3:?}"
            );
        }
    }
}
