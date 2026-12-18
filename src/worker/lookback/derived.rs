//! The derived file of the worker-activity lookback: an append-only
//! temporary file the per-task build writes display units into, and the
//! reverse byte pagination `worker/activity` pages are read back with
//! (design `iphone-loading-design-20261203.md` §6). Internal and purely
//! file-shaped: the writer works on anything `io::Write`, the paginator
//! on anything positionally readable (per-page independent offsets, no
//! shared seek cursor); cache identity, incremental source builds and
//! RPC are later steps.
//!
//! The file is one line per fragment, `{o, u, k, i, n, d}`: ordinal `o`
//! of the display entry, unit number `u` counting versions (tools) or
//! appended pieces (text, thinking) of that ordinal from 0, kind `k` of
//! `tool`/`text`/`thinking`, fragment index `i` of `n`, and `d` this
//! fragment of the unit's content. Tool content is the tool serialized
//! exactly like the wire `WorkerTool` (camelCase field names); text and
//! thinking content is the appended text itself.
//!
//! Fragmentation cuts the content at UTF-8 character boundaries so that
//! every encoded line — JSON escapes and the newline included — is at
//! most `FRAGMENT_LINE_BYTES` (the protocol constant F = 16 KiB). Empty
//! content is still written as one fragment. `n` is exact: its digit
//! count is part of the line budget, so the split iterates a greedy
//! character pass to a fixpoint of the width of `n` instead of guessing.
//! The pass walks the characters once per round and records only the
//! fragment boundaries, so the write is linear in the content length —
//! no line is ever re-serialized from the whole unit.
//!
//! Write order, per design §6: unit 0 of each ordinal appears in
//! strictly increasing ordinal order; within one ordinal units appear
//! in increasing `u`; one ordinal keeps one kind. Ordinals are *not*
//! globally increasing across later units: a tool reopened with the id
//! of a finished call rewrites its old ordinal in place, so its new
//! unit lands above newer entries exactly like the live display
//! replaces the entry in place — and the tail text keeps merging across
//! the replacement, as live.
//!
//! `end`, the committed length, advances only after a line was fully
//! written; pagination reads strictly below it. An I/O error — a line
//! write or the build-end flush — poisons the writer: every later call
//! fails and the caller must discard writer and file rather than serve
//! a possibly torn file as a valid page source.
//!
//! Memory stays bounded per design: the open tools' ids mapped to
//! `(ordinal, next unit)`, the tail entry's ordinal, kind and next
//! unit, and at most one line of not yet written text (tracked by its
//! encoded cost, so no rescanning). Text is buffered until it fills a
//! line and written as one unit; a single delta larger than a line is
//! written directly as a multi-fragment unit without a copy of the
//! buffer; the buffer flushes when another entry replaces the tail and
//! when the build ends, so everything up to the build's commit point is
//! on disk. `finish_build` is repeatable: the writer stays usable for
//! the next incremental build of the same file.

use crate::worker::activity::{DisplayDelta, ToolActivity};
use serde::Serialize;
use std::collections::HashMap;
use std::io::{self, Write};

/// Protocol constant F: the longest encoded fragment line, newline
/// included. A page budget below it cannot hold the longest legal line,
/// so pagination rejects it as a parameter error.
pub(crate) const FRAGMENT_LINE_BYTES: usize = 16 * 1024;

/// The hard upper bound of one page: `maxBytes` outside
/// `[FRAGMENT_LINE_BYTES, PAGE_MAX_BYTES]` is a parameter error.
pub(crate) const PAGE_MAX_BYTES: usize = 64 * 1024;

// ---------- encoded-length accounting, matching serde_json ----------

/// The length of `ch` as part of a JSON string's contents: the short
/// escapes `\b \t \n \f \r \" \\` cost 2, other control characters
/// below 0x20 cost 6 (`\u00xx`), everything else its UTF-8 length. This
/// is exactly what serde_json's string escaping emits — escapes only
/// ever replace single ASCII bytes — so the encoded length of a string
/// is the sum of its characters' costs. The tests pin the equivalence
/// byte for byte against serde_json itself.
fn escaped_char_len(ch: char) -> usize {
    match ch {
        '\u{8}' | '\t' | '\n' | '\u{c}' | '\r' | '"' | '\\' => 2,
        ch if (ch as u32) < 0x20 => 6,
        ch => ch.len_utf8(),
    }
}

fn escaped_len(text: &str) -> usize {
    text.chars().map(escaped_char_len).sum()
}

// ---------- fragmentation ----------

fn digits(mut value: u64) -> usize {
    let mut digits = 1;
    while value >= 10 {
        value /= 10;
        digits += 1;
    }
    digits
}

/// The fixed parts of a fragment line around the numbers, the kind and
/// the content: `{"o":` `,"u":` `,"k":"` `","i":` `,"n":` `,"d":` `}`
/// plus the newline — the fragment itself is written as a complete
/// JSON string, quotes included, between the last two. Budget and
/// writer share these literals, so the byte count is the encoding by
/// construction.
const LINE_O: &str = "{\"o\":";
const LINE_U: &str = ",\"u\":";
const LINE_K: &str = ",\"k\":\"";
const LINE_I: &str = "\",\"i\":";
const LINE_N: &str = ",\"n\":";
const LINE_D: &str = ",\"d\":";
const LINE_END: &str = "}";

fn line_overhead(o: u64, u: u64, kind: &str, i: u64, n: u64) -> usize {
    LINE_O.len()
        + digits(o)
        + LINE_U.len()
        + digits(u)
        + LINE_K.len()
        + kind.len()
        + LINE_I.len()
        + digits(i)
        + LINE_N.len()
        + digits(n)
        + LINE_D.len()
        // `to_writer` writes the fragment as a complete JSON string:
        // the two quotes around the escaped contents are part of the
        // line.
        + 2
        + LINE_END.len()
        // The terminating newline.
        + 1
}

/// The `(start, end)` byte ranges of `content` each fragment carries so
/// that every encoded line stays within `FRAGMENT_LINE_BYTES`. Cutting
/// happens at character boundaries while the budget counts *encoded*
/// bytes — `\n` costs 2, `\u{1}` costs 6. `n`'s digit count is part of
/// the budget while `n` is what the split decides, so the greedy pass
/// iterates on the width of `n`: starting from the loosest possible
/// width (one fragment per character) it only ever shrinks, converging
/// within a few rounds. Each round walks the characters once and only
/// records boundaries — linear in the content, never quadratic.
fn fragment_ranges(content: &str, o: u64, u: u64, kind: &str) -> Vec<(usize, usize)> {
    if content.is_empty() {
        return vec![(0, 0)];
    }
    let total: usize = escaped_len(content);
    // A unit that fits into one line is written as exactly one
    // fragment, whatever the multi-fragment iteration would say.
    if total + line_overhead(o, u, kind, 0, 1) <= FRAGMENT_LINE_BYTES {
        return vec![(0, content.len())];
    }
    let fixed = line_overhead(o, u, kind, 0, 0) - digits(0) - digits(0);
    let mut dn = digits(content.chars().count() as u64);
    loop {
        let mut ranges = Vec::new();
        let mut n = 0u64;
        let mut capacity = FRAGMENT_LINE_BYTES - (fixed + 1 + dn);
        let mut fill = 0usize;
        let mut start = 0usize;
        for (byte_start, ch) in content.char_indices() {
            let cost = escaped_char_len(ch);
            if fill + cost > capacity {
                ranges.push((start, byte_start));
                n += 1;
                capacity = FRAGMENT_LINE_BYTES - (fixed + digits(n) + dn);
                fill = 0;
                start = byte_start;
            }
            fill += cost;
        }
        ranges.push((start, content.len()));
        let d2 = digits(n + 1);
        if d2 == dn {
            return ranges;
        }
        dn = d2;
    }
}

// ---------- the writer ----------

#[derive(Debug)]
pub(crate) enum WriteError {
    /// The underlying writer failed — a line write or the build-end
    /// flush. The writer is poisoned: the file may end mid-line and
    /// must be discarded by the caller, never served as a valid page
    /// source.
    Io(io::Error),
    /// A write was attempted after an earlier I/O error.
    Poisoned,
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "derived write failed: {error}"),
            Self::Poisoned => {
                write!(f, "derived writer is poisoned after an earlier write error")
            }
        }
    }
}

impl std::error::Error for WriteError {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EntryKind {
    Tool,
    Text,
    Thinking,
}

impl EntryKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Text => "text",
            Self::Thinking => "thinking",
        }
    }
}

/// One open entry: its ordinal and the next unit number to write.
struct OpenEntry {
    ordinal: u64,
    next_unit: u64,
}

struct TailEntry {
    entry: OpenEntry,
    kind: EntryKind,
    /// Not yet written text of a text/thinking tail, with its encoded
    /// cost kept incrementally so small deltas never rescan it.
    buffer: String,
    buffer_cost: usize,
}

/// The tool JSON exactly as the unit content carries it: the same
/// fields and camelCase names as the wire `WorkerTool` of
/// `crate::protocol`, because that is the serialization the
/// receiving side already decodes for the live display. Mirrored here
/// because `ToolActivity` itself has no serde derives; the field order
/// is fixed by declaration.
#[derive(Serialize)]
struct ToolJson<'a> {
    id: &'a str,
    title: &'a str,
    status: crate::protocol::ToolStatus,
    #[serde(rename = "readOnly")]
    read_only: bool,
}

fn tool_content(tool: &ToolActivity) -> String {
    // Serialization of four primitive fields into a String cannot fail.
    // The enum's snake_case serde writes exactly the wire string the
    // &str field wrote before.
    serde_json::to_string(&ToolJson {
        id: &tool.id,
        title: &tool.title,
        status: tool.status,
        read_only: tool.read_only,
    })
    .expect("serializing a tool activity cannot fail")
}

/// Appends display units to the derived file of one task, applying the
/// merge rules of `WorkerActivity` without the 64 KiB trim: same-id
/// tool versions rewrite the ordinal of that id's newest entry (even a
/// finished-then-reopened one), text and thinking extend the open tail
/// entry of their kind.
pub(crate) struct DerivedWriter {
    /// Sticky error state: any IO failure poisons the projection, the
    /// generation must be discarded (the file may end mid-line), never
    /// served as a valid page source.
    poisoned: bool,
    /// Byte position past the last fully written line.
    end: u64,
    next_ordinal: u64,
    tools: HashMap<String, OpenEntry>,
    tail: Option<TailEntry>,
}

impl DerivedWriter {
    pub(crate) fn new() -> Self {
        Self {
            poisoned: false,
            end: 0,
            next_ordinal: 0,
            tools: HashMap::new(),
            tail: None,
        }
    }

    /// The byte position just past the last fully written line — or 0
    /// once the writer is poisoned: after any I/O error the counter no
    /// longer describes a trustworthy file, so the honest answer is
    /// "nothing publishable" rather than a length the file may not
    /// hold. This counts lines written into the underlying writer,
    /// which may still sit in its buffer: it is the publishable
    /// committed length only after a successful `finish_build` — which
    /// returns exactly this value — put everything on disk.
    pub(crate) fn end(&self) -> u64 {
        if self.poisoned { 0 } else { self.end }
    }

    /// The encoded size of the not yet written tail text — test
    /// visibility for the one-line bound of the buffer.
    #[cfg(test)]
    pub(crate) fn buffered_len(&self) -> usize {
        self.tail.as_ref().map(|tail| tail.buffer_cost).unwrap_or(0)
    }

    /// Applies one display delta exactly like the live merge and writes
    /// the resulting unit(s).
    pub(crate) fn push(
        &mut self,
        writer: &mut impl Write,
        delta: &DisplayDelta,
    ) -> Result<(), WriteError> {
        if self.poisoned {
            return Err(WriteError::Poisoned);
        }
        match delta {
            DisplayDelta::Tool(tool) => self.push_tool(writer, tool),
            DisplayDelta::Text(text) => self.push_text(writer, EntryKind::Text, text),
            DisplayDelta::Thinking(text) => self.push_text(writer, EntryKind::Thinking, text),
        }
    }

    /// Ends one build: the still buffered tail text is written as its
    /// unit and the underlying writer is flushed, so everything up to
    /// the build's commit point is on disk and visible to readers.
    /// Returns the committed length to publish — the file physically
    /// holds exactly that many bytes once this call succeeds. A failing
    /// flush — e.g. a BufWriter failing to write through — is an I/O
    /// error like any other and poisons the writer. The writer stays
    /// usable afterwards: the next incremental build of the same file
    /// continues pushing.
    pub(crate) fn finish_build(&mut self, writer: &mut impl Write) -> Result<u64, WriteError> {
        if self.poisoned {
            return Err(WriteError::Poisoned);
        }
        self.flush_tail(writer)?;
        match writer.flush() {
            Ok(()) => Ok(self.end),
            Err(error) => {
                self.poisoned = true;
                Err(WriteError::Io(error))
            }
        }
    }

    /// Flushes the buffered tail text as the entry's next unit. An
    /// entry that has never written a unit writes one even when the
    /// buffer is empty — empty content is still written as one
    /// fragment — while an entry with units already on disk and an
    /// empty buffer has nothing to add. Tool tails write eagerly and
    /// never buffer.
    fn flush_tail(&mut self, writer: &mut impl Write) -> Result<(), WriteError> {
        let Some(tail) = self.tail.as_mut() else {
            return Ok(());
        };
        if matches!(tail.kind, EntryKind::Tool)
            || (tail.buffer.is_empty() && tail.entry.next_unit > 0)
        {
            return Ok(());
        }
        let content = std::mem::take(&mut tail.buffer);
        tail.buffer_cost = 0;
        let ordinal = tail.entry.ordinal;
        let unit = tail.entry.next_unit;
        tail.entry.next_unit += 1;
        let kind = tail.kind;
        self.emit(writer, ordinal, unit, kind, &content)
    }

    fn push_text(
        &mut self,
        writer: &mut impl Write,
        kind: EntryKind,
        chunk: &str,
    ) -> Result<(), WriteError> {
        if self.tail.as_ref().is_none_or(|tail| tail.kind != kind) {
            // A different entry takes over the tail: the old tail's
            // unwritten text is written first, so everything up to here
            // is on disk in write order. The new entry opens with an
            // empty buffer and the chunk goes through the one capacity
            // path below.
            self.flush_tail(writer)?;
            let ordinal = self.next_ordinal;
            self.next_ordinal += 1;
            self.tail = Some(TailEntry {
                entry: OpenEntry {
                    ordinal,
                    next_unit: 0,
                },
                kind,
                buffer: String::new(),
                buffer_cost: 0,
            });
        }
        let chunk_cost = escaped_len(chunk);
        let tail = self.tail.as_mut().expect("tail exists");
        let ordinal = tail.entry.ordinal;
        let unit = tail.entry.next_unit;
        // The exact single-line capacity test: the encoded cost of the
        // content plus the exact overhead of the one-fragment line of
        // this ordinal, unit and kind must stay within F.
        let fits_one_line = |unit: u64, cost: usize| {
            cost + line_overhead(ordinal, unit, kind.as_str(), 0, 1) <= FRAGMENT_LINE_BYTES
        };
        if fits_one_line(unit, tail.buffer_cost + chunk_cost) {
            tail.buffer.push_str(chunk);
            tail.buffer_cost += chunk_cost;
            return Ok(());
        }
        // The chunk does not fit into the buffered line. The capacity
        // is decided *before* appending: what is already buffered is
        // written as its own complete unit first, so two pieces that
        // each fit a line are never merged into one overlong line or
        // one multi-fragment unit.
        if !tail.buffer.is_empty() {
            self.flush_tail(writer)?;
        }
        let tail = self.tail.as_mut().expect("tail exists");
        let unit = tail.entry.next_unit;
        if fits_one_line(unit, chunk_cost) {
            tail.buffer.push_str(chunk);
            tail.buffer_cost += chunk_cost;
            return Ok(());
        }
        // A single delta larger than a line is written directly as its
        // own multi-fragment unit, without copying it into the buffer.
        tail.entry.next_unit += 1;
        self.emit(writer, ordinal, unit, kind, chunk)
    }

    fn push_tool(
        &mut self,
        writer: &mut impl Write,
        tool: &ToolActivity,
    ) -> Result<(), WriteError> {
        let content = tool_content(tool);
        if let Some(open) = self.tools.get_mut(&tool.id) {
            // A later version of a known id — including a reopened one
            // whose earlier version completed — rewrites that id's
            // original ordinal with its next unit, wherever the tail
            // has moved since. The tail text keeps merging across it.
            let ordinal = open.ordinal;
            let unit = open.next_unit;
            open.next_unit += 1;
            return self.emit(writer, ordinal, unit, EntryKind::Tool, &content);
        }
        // A new id closes the text tail and opens a new entry at the
        // end, exactly like the live push.
        self.flush_tail(writer)?;
        let ordinal = self.next_ordinal;
        self.next_ordinal += 1;
        self.tools.insert(
            tool.id.clone(),
            OpenEntry {
                ordinal,
                next_unit: 1,
            },
        );
        self.emit(writer, ordinal, 0, EntryKind::Tool, &content)?;
        self.tail = Some(TailEntry {
            entry: OpenEntry {
                ordinal,
                next_unit: 1,
            },
            kind: EntryKind::Tool,
            buffer: String::new(),
            buffer_cost: 0,
        });
        Ok(())
    }

    /// Writes one unit as its fragments, each one line, consecutive in
    /// the file.
    fn emit(
        &mut self,
        writer: &mut impl Write,
        o: u64,
        u: u64,
        kind: EntryKind,
        content: &str,
    ) -> Result<(), WriteError> {
        let ranges = fragment_ranges(content, o, u, kind.as_str());
        let n = ranges.len() as u64;
        for (i, (start, end)) in ranges.iter().copied().enumerate() {
            self.write_line(writer, o, u, kind, i as u64, n, &content[start..end])?;
        }
        Ok(())
    }

    /// Writes exactly one fragment line and only then advances the
    /// committed length. The line is built in memory (bounded by F) and
    /// written with a single `write_all`, so the committed length never
    /// covers a half-written line. The escaping is serde_json's own:
    /// `to_writer` of the fragment string emits exactly the quoted,
    /// escaped contents the budget counted. An I/O error poisons the
    /// writer.
    fn write_line(
        &mut self,
        writer: &mut impl Write,
        o: u64,
        u: u64,
        kind: EntryKind,
        i: u64,
        n: u64,
        fragment: &str,
    ) -> Result<(), WriteError> {
        let mut line = Vec::with_capacity(128);
        line.extend_from_slice(LINE_O.as_bytes());
        write!(line, "{o}").expect("writing to a Vec cannot fail");
        line.extend_from_slice(LINE_U.as_bytes());
        write!(line, "{u}").expect("writing to a Vec cannot fail");
        line.extend_from_slice(LINE_K.as_bytes());
        line.extend_from_slice(kind.as_str().as_bytes());
        line.extend_from_slice(LINE_I.as_bytes());
        write!(line, "{i}").expect("writing to a Vec cannot fail");
        line.extend_from_slice(LINE_N.as_bytes());
        write!(line, "{n}").expect("writing to a Vec cannot fail");
        line.extend_from_slice(LINE_D.as_bytes());
        // `to_writer` writes the fragment as a complete JSON string —
        // opening quote, escaped contents, closing quote — so LINE_D
        // ends at the colon and LINE_END is the closing brace.
        serde_json::to_writer(&mut line, fragment).expect("writing to a Vec cannot fail");
        line.extend_from_slice(LINE_END.as_bytes());
        line.push(b'\n');
        debug_assert!(
            line.len() <= FRAGMENT_LINE_BYTES,
            "encoded line of {} bytes over F for fragment {i}/{n} of ({o}, {u})",
            line.len()
        );
        if self.poisoned {
            return Err(WriteError::Poisoned);
        }
        match writer.write_all(&line) {
            Ok(()) => {
                self.end += line.len() as u64;
                Ok(())
            }
            Err(error) => {
                self.poisoned = true;
                Err(WriteError::Io(error))
            }
        }
    }
}

// ---------- reverse pagination ----------

#[derive(Debug)]
pub(crate) enum PageError {
    Io(io::Error),
    /// `maxBytes` is outside `[FRAGMENT_LINE_BYTES, PAGE_MAX_BYTES]`:
    /// below F the longest legal line cannot fit into any page, above
    /// 64 KiB the hard upper bound is exceeded. Both bounds are part of
    /// the message because the phone-facing error carries them.
    BudgetOutOfRange {
        max_bytes: u64,
    },
    /// `before` is past the committed end, or is not the start of a
    /// line of the derived file.
    BeforeNotALineStart {
        before: u64,
    },
    /// A line of the file — the one ending at `before` or one of the
    /// page's lines — is longer than F: the file is not a valid derived
    /// file and must not be served as a page source. Defensive —
    /// writers never produce this.
    LineExceedsFragmentLimit,
}

impl std::fmt::Display for PageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "derived read failed: {error}"),
            Self::BudgetOutOfRange { max_bytes } => write!(
                f,
                "maxBytes {max_bytes} is outside [{FRAGMENT_LINE_BYTES}, {PAGE_MAX_BYTES}]"
            ),
            Self::BeforeNotALineStart { before } => {
                write!(f, "before {before} is not a line start of the derived file")
            }
            Self::LineExceedsFragmentLimit => {
                write!(
                    f,
                    "derived file contains a line longer than the fragment limit"
                )
            }
        }
    }
}

impl std::error::Error for PageError {}

impl From<io::Error> for PageError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// One complete line of a page, by its start position in the file.
#[derive(Debug)]
pub(crate) struct PageLine {
    pub(crate) offset: u64,
    /// The line's raw bytes, newline included.
    pub(crate) raw: Vec<u8>,
}

#[derive(Debug)]
pub(crate) struct Page {
    /// The lines in file order, each with its start position.
    pub(crate) lines: Vec<PageLine>,
    /// The byte interval `[b, e)` of the file this page covers: `b` is
    /// the first line's start position (0 at the start of the file),
    /// `e` the position the next older page is requested with as
    /// `before`.
    pub(crate) b: u64,
    pub(crate) e: u64,
    /// The committed length the page was read against.
    pub(crate) end: u64,
}

/// Positional reading without a shared seek cursor: every read
/// addresses its absolute offset directly, so concurrent paginations
/// of the same open file — and pagination concurrent with the next
/// incremental build appending through the same handle — never move
/// each other's position. `pread` on unix, the positional file API of
/// windows; both are std, no dependency.
pub(crate) trait PositionalRead {
    fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()>;
}

impl PositionalRead for std::fs::File {
    fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            FileExt::read_exact_at(self, buffer, offset)
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let mut filled = 0usize;
            while filled < buffer.len() {
                let read = self.seek_read(&mut buffer[filled..], offset + filled as u64)?;
                if read == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the derived file ended mid-window",
                    ));
                }
                filled += read;
            }
            Ok(())
        }
    }
}

impl PositionalRead for std::sync::Arc<std::fs::File> {
    fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        (**self).read_exact_at(buffer, offset)
    }
}

impl PositionalRead for io::Cursor<Vec<u8>> {
    fn read_exact_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<()> {
        let bytes = self.get_ref();
        let offset = offset as usize;
        if offset + buffer.len() > bytes.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the derived bytes end mid-window",
            ));
        }
        buffer.copy_from_slice(&bytes[offset..offset + buffer.len()]);
        Ok(())
    }
}

/// Reads pages of complete lines backwards out of an append-only
/// derived file. One request reads a single bounded suffix window of at
/// most `maxBytes + 1` bytes — the budget's worth of complete lines
/// plus the one delimiter byte of a line exactly filling the budget —
/// never scanning the whole prefix, never holding the file in memory
/// and keeping no line index. Every page is one positional read at its
/// own offsets: pages never share a seek cursor with each other or
/// with the builder appending through the same handle.
pub(crate) struct ReverseReader<R> {
    reader: R,
}

impl<R: PositionalRead> ReverseReader<R> {
    pub(crate) fn new(reader: R) -> Self {
        Self { reader }
    }

    /// Reads one page of complete lines ending at `before` (the
    /// committed `end` when the newest page is wanted). The raw bytes
    /// of the page, newlines included, never exceed `max_bytes`.
    /// Because every line is at most F and F is the smallest legal
    /// budget, a page below `before` is empty only at the start of the
    /// file — paging backwards always advances.
    pub(crate) fn paginate(
        &mut self,
        end: u64,
        before: Option<u64>,
        max_bytes: u64,
    ) -> Result<Page, PageError> {
        if !(FRAGMENT_LINE_BYTES as u64..=PAGE_MAX_BYTES as u64).contains(&max_bytes) {
            return Err(PageError::BudgetOutOfRange { max_bytes });
        }
        let before = before.unwrap_or(end);
        if before > end {
            return Err(PageError::BeforeNotALineStart { before });
        }
        if before == 0 {
            return Ok(Page {
                lines: Vec::new(),
                b: 0,
                e: 0,
                end,
            });
        }
        // One bounded read of a single suffix window of at most
        // `maxBytes + 1` bytes, ending at `before`: the budget's worth
        // of complete lines plus the one byte that may delimit the
        // oldest line exactly filling the budget. `read_exact`
        // propagates a short read as the I/O error it is — the file
        // not holding `before` bytes means the recorded `end` never
        // landed on disk. The window's last byte is position
        // `before - 1`: `before` is a line start exactly when it is a
        // newline.
        let window_len = max_bytes.min(before - 1) + 1;
        let start = before - window_len;
        let mut window = vec![0u8; window_len as usize];
        self.reader.read_exact_at(&mut window, start)?;
        if *window.last().expect("the window is never empty") != b'\n' {
            return Err(PageError::BeforeNotALineStart { before });
        }
        // Where the oldest line of the page may start. Everything fits
        // when `before` is within the budget, so the scan starts at 0.
        // Otherwise it starts after the first newline of the window:
        // that newline's position is the earliest line start at most
        // `maxBytes` ahead of `before` — the byte just ahead of the
        // window itself is in the window, so a line starting exactly
        // `before - maxBytes` is found — and legal data always has one,
        // because the line ending at `before` is at most F bytes long
        // and F never exceeds the budget. Raw newlines can only ever be
        // real delimiters because JSON string contents escape every
        // control character.
        let scan_from = if before <= max_bytes {
            start
        } else {
            match window.iter().position(|byte| *byte == b'\n') {
                Some(newline) => start + newline as u64 + 1,
                None => return Err(PageError::LineExceedsFragmentLimit),
            }
        };
        if scan_from == before {
            // No newline inside `[start, before)`: the line ending at
            // `before` starts ahead of the window, so it is longer than
            // the budget — the file is not a valid derived file.
            return Err(PageError::LineExceedsFragmentLimit);
        }
        // The scan start is invariantly a line start (after a newline,
        // or 0) and the window ends on a newline, so `split_inclusive`
        // yields nothing but complete lines tiling `[scan_from, before)`.
        let from = (scan_from - start) as usize;
        let mut lines: Vec<PageLine> = Vec::new();
        let mut offset = scan_from;
        for raw in window[from..].split_inclusive(|byte| *byte == b'\n') {
            if raw.len() > FRAGMENT_LINE_BYTES {
                return Err(PageError::LineExceedsFragmentLimit);
            }
            lines.push(PageLine {
                offset,
                raw: raw.to_vec(),
            });
            offset += raw.len() as u64;
        }
        debug_assert_eq!(offset, before);
        Ok(Page {
            lines,
            b: scan_from,
            e: before,
            end,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::WorkerTool;
    use crate::worker::activity::{ActivityEntry, WorkerActivity};
    use serde::Deserialize;
    use std::io::Cursor;

    fn tool(id: &str, title: &str, status: &str) -> ToolActivity {
        ToolActivity {
            id: id.into(),
            title: title.into(),
            status: crate::protocol::ToolStatus::parse(status).expect("fixture statuses are legal"),
            read_only: false,
        }
    }

    // ---------- file-level verification, independent of the writer ----------

    #[derive(Deserialize)]
    struct FragmentLine {
        o: u64,
        u: u64,
        k: String,
        i: u64,
        n: u64,
        d: String,
    }

    /// Parses every line of the file independently of the writer's own
    /// encoding: serde_json parses the object, `d` is re-encoded by
    /// serde_json itself, and the re-serialized line must be
    /// byte-identical to what the writer emitted — cross-checking the
    /// digit accounting, the shared literals and the escape cost model
    /// all at once. Returns `(offset, line)` pairs.
    fn verify_lines(bytes: &[u8]) -> Vec<(u64, FragmentLine)> {
        let mut lines = Vec::new();
        let mut position = 0u64;
        for raw in bytes.split_inclusive(|byte| *byte == b'\n') {
            assert!(
                raw.len() <= FRAGMENT_LINE_BYTES,
                "line over F at {position}"
            );
            assert_eq!(raw.last(), Some(&b'\n'));
            let parsed: FragmentLine = serde_json::from_slice(raw).unwrap();
            let reserialized = format!(
                "{{\"o\":{},\"u\":{},\"k\":\"{}\",\"i\":{},\"n\":{},\"d\":{}}}\n",
                parsed.o,
                parsed.u,
                parsed.k,
                parsed.i,
                parsed.n,
                serde_json::to_string(&parsed.d).unwrap(),
            );
            assert_eq!(
                reserialized.as_bytes(),
                raw,
                "line at {position} is not the writer-independent encoding"
            );
            lines.push((position, parsed));
            position += raw.len() as u64;
        }
        assert_eq!(position as usize, bytes.len(), "file ends mid-line");
        lines
    }

    /// The write constraints of design §6 plus the per-unit fragment
    /// consistency, checked over the parsed lines.
    fn verify_write_constraints(lines: &[(u64, FragmentLine)]) {
        let mut last_unit0: Option<u64> = None;
        let mut last_unit: HashMap<u64, u64> = HashMap::new();
        let mut kinds: HashMap<u64, &str> = HashMap::new();
        let mut fragments: HashMap<(u64, u64), Vec<u64>> = HashMap::new();
        for (offset, line) in lines {
            if line.u == 0 && line.i == 0 {
                if let Some(previous) = last_unit0 {
                    assert!(
                        line.o > previous,
                        "unit 0 ordinals not increasing at {offset}"
                    );
                }
                last_unit0 = Some(line.o);
            }
            match kinds.get(&line.o) {
                Some(kind) => assert_eq!(*kind, line.k.as_str(), "kind changed at {offset}"),
                None => {
                    kinds.insert(line.o, line.k.as_str());
                }
            }
            // Fragments of one unit share its `u`; a newer unit of the
            // same ordinal must increase.
            if let Some(previous) = last_unit.get(&line.o) {
                assert!(
                    line.u >= *previous,
                    "units of ordinal {} not increasing at {offset}",
                    line.o
                );
            }
            last_unit.insert(line.o, line.u);
            assert!(line.n >= 1 && line.i < line.n, "fragment outside its unit");
            let unit = fragments.entry((line.o, line.u)).or_default();
            assert!(!unit.contains(&line.i), "repeated fragment at {offset}");
            unit.push(line.i);
        }
        // Every unit's fragment count agrees across its fragments and
        // all of them arrived — the test images are always complete.
        for ((o, u), indices) in &fragments {
            let unit_lines: Vec<&FragmentLine> = lines
                .iter()
                .map(|(_, line)| line)
                .filter(|line| line.o == *o && line.u == *u)
                .collect();
            let n = unit_lines[0].n;
            assert!(
                unit_lines.iter().all(|line| line.n == n),
                "fragments of ({o}, {u}) disagree about n"
            );
            assert_eq!(indices.len() as u64, n, "incomplete unit ({o}, {u})");
            let mut sorted = indices.clone();
            sorted.sort_unstable();
            assert_eq!(
                sorted,
                (0..n).collect::<Vec<u64>>(),
                "fragment indices of ({o}, {u}) are not 0..n"
            );
        }
    }

    /// Groups the fragments of one contiguous image into units in first
    /// appearance order: `(o, u, k, concatenated content)`.
    fn grouped(lines: &[(u64, FragmentLine)]) -> Vec<(u64, u64, String, String)> {
        let mut out: Vec<(u64, u64, String, String)> = Vec::new();
        for (_, line) in lines {
            match out
                .iter_mut()
                .find(|entry| entry.0 == line.o && entry.1 == line.u)
            {
                Some(entry) => entry.3.push_str(&line.d),
                None => out.push((line.o, line.u, line.k.clone(), line.d.clone())),
            }
        }
        out
    }

    /// Reassembles the display entries of a complete image the way the
    /// receiving side will: ordinals in order, tools at their newest
    /// complete unit, text and thinking concatenating units from 0. The
    /// test images are complete, so nothing is dropped here.
    fn assembled(bytes: &[u8]) -> Vec<ActivityEntry> {
        let lines = verify_lines(bytes);
        let units = grouped(&lines);
        let mut entries = Vec::new();
        let mut ordinals: Vec<u64> = Vec::new();
        for unit in &units {
            if !ordinals.contains(&unit.0) {
                ordinals.push(unit.0);
            }
        }
        for ordinal in ordinals {
            let mine: Vec<&(u64, u64, String, String)> =
                units.iter().filter(|unit| unit.0 == ordinal).collect();
            match mine[0].2.as_str() {
                "tool" => {
                    let newest = mine.iter().max_by_key(|unit| unit.1).unwrap();
                    // Decode with the real wire type of the protocol,
                    // not a local mirror: the four fields must come
                    // through exactly as the live display receives them.
                    let wire: WorkerTool = serde_json::from_str(&newest.3).unwrap();
                    entries.push(ActivityEntry::Tool(ToolActivity {
                        id: wire.id,
                        title: wire.title,
                        status: wire.status,
                        read_only: wire.read_only,
                    }));
                }
                kind => {
                    let mut content = String::new();
                    let mut sorted = mine.clone();
                    sorted.sort_by_key(|unit| unit.1);
                    for unit in sorted {
                        content.push_str(&unit.3);
                    }
                    entries.push(if kind == "text" {
                        ActivityEntry::Text(content)
                    } else {
                        ActivityEntry::Thinking(content)
                    });
                }
            }
        }
        entries
    }

    fn write_fixture(deltas: &[DisplayDelta]) -> Vec<u8> {
        let mut projection = DerivedWriter::new();
        let mut sink: Vec<u8> = Vec::new();
        for delta in deltas {
            projection.push(&mut sink, delta).unwrap();
        }
        projection.finish_build(&mut sink).unwrap();
        sink
    }

    /// Walks pages backwards from `end` to 0 with the given budget and
    /// asserts the paging invariants at every step: `b < e` while lines
    /// remain, contiguous line positions tiling `[b, e)`, the budget
    /// respected, and the collected lines reassembling the whole file
    /// byte for byte. The step count is bounded by the line count plus
    /// one, so a stalled walk fails instead of hanging.
    fn verify_full_backward_walk(bytes: &[u8], max_bytes: u64) {
        let end = bytes.len() as u64;
        let mut reader = ReverseReader::new(Cursor::new(bytes.to_vec()));
        let line_count = bytes.iter().filter(|byte| **byte == b'\n').count() as u64;
        let mut before = None;
        let mut steps = 0u64;
        // Sparse image by position: every line's bytes at their start.
        let mut image: Vec<(u64, Vec<u8>)> = Vec::new();
        loop {
            steps += 1;
            assert!(steps <= line_count + 1, "paging does not advance");
            let page = reader.paginate(end, before, max_bytes).unwrap();
            assert_eq!(page.e, before.unwrap_or(end));
            assert_eq!(page.end, end);
            let mut position = page.b;
            let mut page_bytes = 0usize;
            for line in &page.lines {
                assert_eq!(line.offset, position, "lines not contiguous");
                assert!(line.raw.len() <= FRAGMENT_LINE_BYTES);
                position += line.raw.len() as u64;
                page_bytes += line.raw.len();
            }
            assert_eq!(position, page.e, "page does not tile [b, e)");
            assert!(page_bytes as u64 <= max_bytes, "page over budget");
            for line in page.lines.iter().rev() {
                image.insert(0, (line.offset, line.raw.clone()));
            }
            if page.b == 0 {
                break;
            }
            assert!(page.b < page.e, "no forward progress");
            assert!(!page.lines.is_empty(), "empty page before the start");
            before = Some(page.b);
        }
        let mut reassembled = Vec::new();
        for (_, raw) in image {
            reassembled.extend_from_slice(&raw);
        }
        assert_eq!(reassembled, bytes, "pages do not reassemble the file");
    }

    // ---------- merge semantics against the live projection ----------

    #[test]
    fn probe_sequence_matches_live_merge_positions_and_wire_shape() {
        // The design's probe sequence: a tool completes, text A, the
        // same id reopens and completes, text B. Live this is ordinal 0
        // showing the second tool and ordinal 1 the merged text `AB`.
        let sequence = [
            DisplayDelta::Tool(tool("k", "first", "completed")),
            DisplayDelta::Text("A".into()),
            DisplayDelta::Tool(tool("k", "second", "pending")),
            DisplayDelta::Tool(tool("k", "second", "completed")),
            DisplayDelta::Text("B".into()),
        ];
        let mut reference = WorkerActivity::default();
        for delta in &sequence {
            reference.merge_delta(delta.clone());
        }
        let bytes = write_fixture(&sequence);
        let lines = verify_lines(&bytes);
        verify_write_constraints(&lines);
        let units = grouped(&lines);
        // The reopen and its completion are units (0,1) and (0,2) of
        // the *original* ordinal, written after ordinal 1 exists — the
        // in-place replacement of the live display. The short texts
        // never filled a line and merged into one unit at flush.
        assert_eq!(
            units
                .iter()
                .map(|unit| (unit.0, unit.1))
                .collect::<Vec<_>>(),
            vec![(0, 0), (0, 1), (0, 2), (1, 0)]
        );
        assert_eq!(units[3].3, "AB");
        // The tool content is the wire shape: camelCase readOnly.
        let first: serde_json::Value = serde_json::from_str(&units[0].3).unwrap();
        assert_eq!(
            first,
            serde_json::json!({"id":"k","title":"first","status":"completed","readOnly":false})
        );
        assert_eq!(assembled(&bytes), reference.entries);
        // The reference merge agrees on the visible end state.
        assert_eq!(
            reference.entries,
            vec![
                ActivityEntry::Tool(tool("k", "second", "completed")),
                ActivityEntry::Text("AB".into()),
            ]
        );
    }

    // ---------- fragmentation ----------

    #[test]
    fn multi_digit_and_multibyte_fragmentation_stays_exact() {
        // ~250 KiB forces two-digit fragment counts; multibyte
        // characters and escapes straddle the cuts. Every line must fit
        // F (the verify_lines re-serialization also proves every
        // fragment is valid UTF-8, i.e. no multibyte character is
        // split) and the reassembly must be the exact input.
        let mut content = "alphabet-soup-".repeat(15_000);
        content.push_str(&"🦀投\n\u{1}".repeat(2_000));
        let bytes = write_fixture(&[DisplayDelta::Text(content.clone())]);
        let lines = verify_lines(&bytes);
        verify_write_constraints(&lines);
        let max_n = lines.iter().map(|(_, line)| line.n).max().unwrap();
        assert!(
            max_n >= 10,
            "expected two-digit fragment counts, got n={max_n}"
        );
        assert_eq!(assembled(&bytes), vec![ActivityEntry::Text(content)]);
        // Fragments before the last are filled to within one
        // character's maximum cost of the line budget — no sloppy
        // splitting that wastes pages. The raw length of a line is the
        // distance to the next line's offset: fragments of one unit
        // are consecutive, so a non-final fragment is always followed
        // by the next line of its unit.
        for (index, (offset, line)) in lines.iter().enumerate() {
            if line.i + 1 < line.n {
                let raw_len = lines[index + 1].0 - offset;
                assert!(
                    raw_len as usize > FRAGMENT_LINE_BYTES - 6,
                    "non-final fragment of ({}, {}) filled to {} of {} bytes",
                    line.o,
                    line.u,
                    raw_len,
                    FRAGMENT_LINE_BYTES
                );
            }
        }
    }

    #[test]
    fn long_tools_and_text_span_pages_losslessly() {
        // Id and title far beyond one line, several versions,
        // interleaved with long thinking and text: everything is
        // written whole and pages backward without loss.
        let long_id = format!("tool-{}-🦀", "i".repeat(40_000));
        let long_title = format!("Read {}", "t".repeat(50_000));
        let long_text = "text-".repeat(15_000);
        let long_thinking = "think".repeat(9_000);
        let mut reference = WorkerActivity::default();
        let sequence = vec![
            DisplayDelta::Tool(ToolActivity {
                id: long_id.clone(),
                title: long_title.clone(),
                status: crate::protocol::ToolStatus::Pending,
                read_only: false,
            }),
            DisplayDelta::Thinking(long_thinking.clone()),
            DisplayDelta::Tool(ToolActivity {
                id: long_id.clone(),
                title: long_title.clone(),
                status: crate::protocol::ToolStatus::InProgress,
                read_only: false,
            }),
            DisplayDelta::Text(long_text.clone()),
            DisplayDelta::Tool(ToolActivity {
                id: long_id.clone(),
                title: long_title.clone(),
                status: crate::protocol::ToolStatus::Completed,
                read_only: false,
            }),
        ];
        for delta in &sequence {
            reference.merge_delta(delta.clone());
        }
        let bytes = write_fixture(&sequence);
        let lines = verify_lines(&bytes);
        verify_write_constraints(&lines);
        assert_eq!(assembled(&bytes), reference.entries);
        // Tightest legal budget: every unit still pages losslessly.
        verify_full_backward_walk(&bytes, FRAGMENT_LINE_BYTES as u64);
    }

    // ---------- buffering ----------

    #[test]
    fn small_deltas_buffer_within_one_line_and_never_copy_large_ones() {
        let mut writer = DerivedWriter::new();
        let mut sink: Vec<u8> = Vec::new();
        let chunk = "x".repeat(1000);
        for _ in 0..200 {
            writer
                .push(&mut sink, &DisplayDelta::Text(chunk.clone()))
                .unwrap();
            assert!(
                writer.buffered_len() < FRAGMENT_LINE_BYTES,
                "buffered {} bytes beyond one line",
                writer.buffered_len()
            );
        }
        // A huge delta in one push: no line of buffer growth at all,
        // it writes straight out.
        let big = "y".repeat(300_000);
        writer
            .push(&mut sink, &DisplayDelta::Text(big.clone()))
            .unwrap();
        assert_eq!(writer.buffered_len(), 0);
        writer.finish_build(&mut sink).unwrap();
        let bytes = sink;
        let lines = verify_lines(&bytes);
        verify_write_constraints(&lines);
        assert_eq!(
            assembled(&bytes),
            vec![ActivityEntry::Text(format!("{}{}", chunk.repeat(200), big))]
        );
    }

    #[test]
    fn empty_deltas_materialize_like_live() {
        // Live pushes empty text/thinking entries for empty chunks; the
        // derived file carries them as one empty fragment each.
        let sequence = [
            DisplayDelta::Text(String::new()),
            DisplayDelta::Thinking(String::new()),
        ];
        let mut reference = WorkerActivity::default();
        for delta in &sequence {
            reference.merge_delta(delta.clone());
        }
        let bytes = write_fixture(&sequence);
        let lines = verify_lines(&bytes);
        verify_write_constraints(&lines);
        let units = grouped(&lines);
        assert_eq!(
            units,
            vec![
                (0, 0, "text".into(), String::new()),
                (1, 0, "thinking".into(), String::new()),
            ]
        );
        assert_eq!(assembled(&bytes), reference.entries);
    }

    // ---------- repeated builds and read visibility ----------

    #[test]
    fn finish_build_flushes_and_the_writer_continues() {
        let dir = std::env::temp_dir().join(format!(
            "ruagent-derived-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("derived.jsonl");
        // A BufWriter per build over the shared handle, so read
        // visibility depends on finish_build's flush — the production
        // wiring keeps only the projection across builds.
        let mut writer = DerivedWriter::new();
        let file = std::fs::File::create(&path).unwrap();
        let mut first_sink = io::BufWriter::new(&file);
        writer
            .push(&mut first_sink, &DisplayDelta::Text("first build".into()))
            .unwrap();
        // Before the build finishes, everything still sits in the
        // BufWriter: nothing is visible on disk yet — the written-line
        // count is not a publishable length.
        assert_eq!(std::fs::read(&path).unwrap().len(), 0);
        let first_end = writer.finish_build(&mut first_sink).unwrap();
        assert!(first_end > 0);
        assert_eq!(first_end, writer.end());
        drop(first_sink);
        // The first build is visible on disk already.
        let on_disk = std::fs::read(&path).unwrap();
        assert_eq!(on_disk.len() as u64, first_end);
        // The projection continues the next incremental build through
        // a fresh per-build writer — no writer-shaped state survived.
        let mut second_sink = io::BufWriter::new(&file);
        writer
            .push(
                &mut second_sink,
                &DisplayDelta::Tool(tool("t", "T", "completed")),
            )
            .unwrap();
        writer
            .push(&mut second_sink, &DisplayDelta::Text("second build".into()))
            .unwrap();
        let end = writer.finish_build(&mut second_sink).unwrap();
        assert_eq!(end, writer.end());
        drop(second_sink);
        drop(file);
        let on_disk = std::fs::read(&path).unwrap();
        assert_eq!(on_disk.len() as u64, end);
        verify_lines(&on_disk);
        assert_eq!(
            assembled(&on_disk),
            vec![
                ActivityEntry::Text("first build".into()),
                ActivityEntry::Tool(tool("t", "T", "completed")),
                ActivityEntry::Text("second build".into()),
            ]
        );
        // Pagination straight off the file.
        let mut reader = ReverseReader::new(std::fs::File::open(&path).unwrap());
        let page = reader.paginate(end, None, PAGE_MAX_BYTES as u64).unwrap();
        assert_eq!(page.b, 0);
        assert_eq!(page.e, end);
        std::fs::remove_dir_all(&dir).ok();
    }

    // ---------- reverse pagination ----------

    #[test]
    fn backward_walk_reassembles_at_several_budgets() {
        let mut deltas = Vec::new();
        for index in 0..40 {
            deltas.push(DisplayDelta::Tool(tool(
                &format!("t{index}"),
                &format!("Title number {index}"),
                "completed",
            )));
            deltas.push(DisplayDelta::Text(format!("piece {index} ")));
        }
        // One multi-fragment unit crossing page boundaries, then more.
        deltas.push(DisplayDelta::Tool(tool("last", "last", "completed")));
        deltas.push(DisplayDelta::Text("z".repeat(90_000)));
        deltas.push(DisplayDelta::Tool(tool("after", "after", "completed")));
        let bytes = write_fixture(&deltas);
        verify_lines(&bytes);
        for max_bytes in [
            FRAGMENT_LINE_BYTES as u64,
            FRAGMENT_LINE_BYTES as u64 + 1,
            33_333,
            PAGE_MAX_BYTES as u64,
        ] {
            verify_full_backward_walk(&bytes, max_bytes);
        }
    }

    /// The byte length of the empty-content line of `(o=0, u=0)` of
    /// the given kind, determined independently of the writer's own
    /// accounting: the literal header, the kind and the empty string
    /// serialized by serde_json itself, newline included.
    fn empty_unit_line_len(kind: &str) -> usize {
        format!(
            "{{\"o\":0,\"u\":0,\"k\":\"{}\",\"i\":0,\"n\":1,\"d\":{}}}\n",
            kind,
            serde_json::to_string("").unwrap()
        )
        .len()
    }

    #[test]
    fn exact_f_sized_line_and_exact_budget_pages() {
        // The longest legal line: content sized so the encoded line is
        // exactly F bytes, newline included. ASCII costs one byte per
        // character, so the content length is F minus the line's fixed
        // overhead — determined independently of the writer's budget
        // accounting. The probe arithmetic: the empty text line of
        // (0, 0) is 44 bytes, so F - 44 bytes of ASCII fill the line
        // to the byte.
        let overhead = empty_unit_line_len("text");
        assert_eq!(overhead, 44);
        let content_len = FRAGMENT_LINE_BYTES - overhead;
        let content = "a".repeat(content_len);
        let bytes = write_fixture(&[
            DisplayDelta::Text(content.clone()),
            DisplayDelta::Tool(tool("t", "tail", "completed")),
        ]);
        let lines_meta = verify_lines(&bytes);
        verify_write_constraints(&lines_meta);
        // The first line is one fragment filling the line budget to the
        // byte — proof the capacity accounting is exact, not padded.
        assert_eq!(lines_meta[0].1.n, 1);
        let first_len = bytes.iter().position(|byte| *byte == b'\n').unwrap() + 1;
        assert_eq!(first_len, FRAGMENT_LINE_BYTES);
        let end = bytes.len() as u64;
        // One byte less content must still produce a shorter line, one
        // byte more must spill into a second fragment.
        let shorter = write_fixture(&[DisplayDelta::Text("a".repeat(content_len - 1))]);
        let first_short = shorter.iter().position(|byte| *byte == b'\n').unwrap() + 1;
        assert_eq!(first_short, FRAGMENT_LINE_BYTES - 1);
        let longer = write_fixture(&[DisplayDelta::Text("a".repeat(content_len + 1))]);
        let longer_meta = verify_lines(&longer);
        assert_eq!(longer_meta[0].1.n, 2);
        // A budget of exactly F fits the F-sized line exactly: the page
        // covering it holds that one line and nothing more.
        let mut reader = ReverseReader::new(Cursor::new(bytes.clone()));
        let line2_start = first_len as u64;
        let page = reader
            .paginate(end, Some(line2_start), FRAGMENT_LINE_BYTES as u64)
            .unwrap();
        assert_eq!(page.lines.len(), 1);
        assert_eq!(page.lines[0].raw.len(), FRAGMENT_LINE_BYTES);
        assert_eq!(page.b, 0);
        assert_eq!(page.e - page.b, FRAGMENT_LINE_BYTES as u64);
        // The newest page with budget F takes only the small tool line:
        // the F-sized line does not fit behind it.
        let page = reader
            .paginate(end, None, FRAGMENT_LINE_BYTES as u64)
            .unwrap();
        assert_eq!(page.lines.len(), 1);
        assert_eq!(page.b, line2_start);
        assert_eq!(page.e, end);
        // before == 0 is the empty page at the start.
        let page = reader
            .paginate(end, Some(0), PAGE_MAX_BYTES as u64)
            .unwrap();
        assert!(page.lines.is_empty());
        assert_eq!((page.b, page.e), (0, 0));
        // A `before` exactly at the second line's start is valid.
        let page = reader
            .paginate(end, Some(line2_start), PAGE_MAX_BYTES as u64)
            .unwrap();
        assert_eq!(page.b, 0);
        assert_eq!(page.e, line2_start);
    }

    /// One hand-built legal line of exactly F bytes newline included:
    /// the exact wire shape with `tag` — ASCII, one byte per character
    /// in the encoded form — as the content of a one-fragment text
    /// unit, padded to length with filler. Written through the
    /// independent re-serialization check, so these bytes are known
    /// legal derived lines without involving the writer at all.
    fn exact_f_line(tag: &str) -> Vec<u8> {
        let content = format!(
            "{}{}",
            tag,
            "x".repeat(FRAGMENT_LINE_BYTES - empty_unit_line_len("text") - tag.len())
        );
        let line = format!(
            "{{\"o\":0,\"u\":0,\"k\":\"text\",\"i\":0,\"n\":1,\"d\":{}}}\n",
            serde_json::to_string(&content).unwrap()
        );
        assert_eq!(line.len(), FRAGMENT_LINE_BYTES);
        line.into_bytes()
    }

    #[test]
    fn full_length_lines_page_backwards_at_exact_and_tight_budgets() {
        // Legal lines of exactly F bytes each — the hardest legal input
        // for the reverse scan: a page holding one such line has no
        // room left for the delimiter scan to consume anything more,
        // yet paging backwards must always advance.
        for (count, max_bytes) in [
            (2usize, FRAGMENT_LINE_BYTES as u64),
            (3, FRAGMENT_LINE_BYTES as u64 + 1),
            (5, PAGE_MAX_BYTES as u64),
        ] {
            let mut bytes = Vec::new();
            for index in 0..count {
                bytes.extend_from_slice(&exact_f_line(&format!("l{index}-")));
            }
            verify_lines(&bytes);
            verify_full_backward_walk(&bytes, max_bytes);
        }
        // Explicit page-by-page evidence on the two-line file at the
        // exact budget: each page holds exactly one full line.
        let mut bytes = exact_f_line("first-");
        bytes.extend_from_slice(&exact_f_line("second"));
        let end = bytes.len() as u64;
        assert_eq!(end, 2 * FRAGMENT_LINE_BYTES as u64);
        let mut reader = ReverseReader::new(Cursor::new(bytes.clone()));
        let newest = reader
            .paginate(end, None, FRAGMENT_LINE_BYTES as u64)
            .unwrap();
        assert_eq!(newest.lines.len(), 1);
        assert_eq!(newest.lines[0].raw.len(), FRAGMENT_LINE_BYTES);
        assert_eq!((newest.b, newest.e), (FRAGMENT_LINE_BYTES as u64, end));
        let older = reader
            .paginate(end, Some(newest.b), FRAGMENT_LINE_BYTES as u64)
            .unwrap();
        assert_eq!(older.lines.len(), 1);
        assert_eq!((older.b, older.e), (0, FRAGMENT_LINE_BYTES as u64));
        // The lines the two pages carry are the file's exact bytes.
        assert_eq!(
            [older.lines[0].raw.clone(), newest.lines[0].raw.clone()].concat(),
            bytes
        );
    }

    #[test]
    fn mixed_full_and_short_lines_tile_exact_budget_pages() {
        // Two exact-F lines plus short lines between and around them:
        // the budget boundary can fall in the middle of the run, and
        // the walk must still tile the file exactly.
        let short = |text: &str| -> Vec<u8> {
            format!(
                "{{\"o\":1,\"u\":0,\"k\":\"text\",\"i\":0,\"n\":1,\"d\":{}}}\n",
                serde_json::to_string(text).unwrap()
            )
            .into_bytes()
        };
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&short("alpha"));
        bytes.extend_from_slice(&exact_f_line("full1-"));
        bytes.extend_from_slice(&short("beta"));
        bytes.extend_from_slice(&short("gamma"));
        bytes.extend_from_slice(&exact_f_line("full2-"));
        bytes.extend_from_slice(&short("delta"));
        verify_lines(&bytes);
        for max_bytes in [
            FRAGMENT_LINE_BYTES as u64,
            FRAGMENT_LINE_BYTES as u64 + 1,
            2 * FRAGMENT_LINE_BYTES as u64,
            PAGE_MAX_BYTES as u64,
        ] {
            verify_full_backward_walk(&bytes, max_bytes);
        }
    }

    #[test]
    fn two_line_fitting_chunks_never_merge_into_one_unit() {
        // Two chunks of 10,000 encoded bytes each: either fits a line
        // on its own, together they do not. The capacity decision must
        // happen before appending to the buffer — the first chunk is
        // written as its own complete unit and the second one starts
        // the next unit, so the file never carries the merged content
        // as a multi-fragment unit of one `u`.
        let chunk = "\u{1f980}".repeat(2_500); // 10,000 bytes encoded
        assert_eq!(escaped_len(&chunk), 10_000);
        let mut writer = DerivedWriter::new();
        let mut sink: Vec<u8> = Vec::new();
        writer
            .push(&mut sink, &DisplayDelta::Text(chunk.clone()))
            .unwrap();
        writer
            .push(&mut sink, &DisplayDelta::Text(chunk.clone()))
            .unwrap();
        // After the second push the first chunk is already written and
        // exactly the second chunk — one line's worth — is buffered.
        assert_eq!(writer.buffered_len(), 10_000);
        writer.finish_build(&mut sink).unwrap();
        let bytes = sink;
        let lines = verify_lines(&bytes);
        verify_write_constraints(&lines);
        let units = grouped(&lines);
        // Two separate single-fragment units of one ordinal.
        assert_eq!(
            units
                .iter()
                .map(|unit| (unit.0, unit.1))
                .collect::<Vec<_>>(),
            vec![(0, 0), (0, 1)]
        );
        assert!(lines.iter().all(|(_, line)| line.n == 1));
        assert_eq!(units[0].3, chunk);
        assert_eq!(units[1].3, chunk);
        assert_eq!(
            assembled(&bytes),
            vec![ActivityEntry::Text(format!("{chunk}{chunk}"))]
        );
    }

    #[test]
    fn pagination_rejects_bad_budgets_and_misaligned_before() {
        let bytes = write_fixture(&[
            DisplayDelta::Text("some text".into()),
            DisplayDelta::Tool(tool("t", "title", "completed")),
        ]);
        let end = bytes.len() as u64;
        let mut reader = ReverseReader::new(Cursor::new(bytes.clone()));
        for bad in [
            0,
            1,
            FRAGMENT_LINE_BYTES as u64 - 1,
            PAGE_MAX_BYTES as u64 + 1,
            u64::MAX,
        ] {
            let error = reader.paginate(end, None, bad).unwrap_err();
            assert!(
                matches!(error, PageError::BudgetOutOfRange { max_bytes } if max_bytes == bad),
                "{bad}: {error}"
            );
        }
        // Boundary budgets are accepted.
        reader
            .paginate(end, None, FRAGMENT_LINE_BYTES as u64)
            .unwrap();
        reader.paginate(end, None, PAGE_MAX_BYTES as u64).unwrap();
        // before beyond end.
        assert!(matches!(
            reader
                .paginate(end, Some(end + 1), PAGE_MAX_BYTES as u64)
                .unwrap_err(),
            PageError::BeforeNotALineStart { .. }
        ));
        // before mid-line: byte end-1 is inside the final line, and 3
        // is inside the first.
        for misaligned in [end - 1, 3] {
            assert!(matches!(
                reader
                    .paginate(end, Some(misaligned), PAGE_MAX_BYTES as u64)
                    .unwrap_err(),
                PageError::BeforeNotALineStart { .. }
            ));
        }
        // The file itself is unchanged by failed requests: a valid page
        // still reads fine.
        let page = reader.paginate(end, None, PAGE_MAX_BYTES as u64).unwrap();
        assert_eq!(page.b, 0);
    }

    // ---------- I/O failure ----------

    struct FailingWriter {
        fail_after: usize,
        written: usize,
        flush_fails: bool,
    }

    impl Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.written + buf.len() > self.fail_after {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "injected failure",
                ));
            }
            self.written += buf.len();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.flush_fails {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "injected flush failure",
                ));
            }
            Ok(())
        }
    }

    #[test]
    fn io_and_flush_errors_poison_the_writer() {
        // The baseline contract in one place: a poisoned writer's
        // end is 0 — after any I/O error the counter no longer
        // describes a trustworthy file — and both push and
        // finish_build keep refusing with `Poisoned`.
        let mut writer = DerivedWriter::new();
        let mut sink = FailingWriter {
            fail_after: 150,
            written: 0,
            flush_fails: false,
        };
        writer
            .push(&mut sink, &DisplayDelta::Text("aaaa".into()))
            .unwrap();
        assert!(
            writer
                .push(
                    &mut sink,
                    &DisplayDelta::Tool(tool("t", &"x".repeat(300), "completed",))
                )
                .is_err()
        );
        assert!(matches!(
            writer
                .push(&mut sink, &DisplayDelta::Text("more".into()))
                .unwrap_err(),
            WriteError::Poisoned
        ));
        assert!(matches!(
            writer.finish_build(&mut sink).unwrap_err(),
            WriteError::Poisoned
        ));
        assert_eq!(writer.end(), 0, "a poisoned writer publishes nothing");
    }

    #[test]
    fn line_write_error_poisons_at_the_failing_line() {
        // The write half alone: lines before the failure are
        // accounted, the failure itself is the `Io` class, and the
        // poisoning starts exactly there.
        let mut writer = DerivedWriter::new();
        let mut sink = FailingWriter {
            fail_after: 150,
            written: 0,
            flush_fails: false,
        };
        writer
            .push(&mut sink, &DisplayDelta::Text("aaaa".into()))
            .unwrap();
        let error = writer
            .push(
                &mut sink,
                &DisplayDelta::Tool(tool("t", &"x".repeat(300), "completed")),
            )
            .unwrap_err();
        assert!(matches!(error, WriteError::Io(_)), "{error}");
        assert_eq!(writer.end(), 0, "poisoned: the end counter is void");
        assert!(matches!(
            writer
                .push(&mut sink, &DisplayDelta::Text("more".into()))
                .unwrap_err(),
            WriteError::Poisoned
        ));
        assert!(matches!(
            writer.finish_build(&mut sink).unwrap_err(),
            WriteError::Poisoned
        ));
    }

    #[test]
    fn flush_error_poisons_after_all_lines_written() {
        // The flush half alone: every line wrote fine — so before the
        // flush the projection end is the real committed length — the
        // build-end flush failure is the `Io` class, and the
        // previously valid end collapses to the poisoned 0: nothing of
        // a possibly torn file is ever publishable.
        let mut writer = DerivedWriter::new();
        let mut sink = FailingWriter {
            fail_after: usize::MAX,
            written: 0,
            flush_fails: true,
        };
        writer
            .push(
                &mut sink,
                &DisplayDelta::Tool(tool("t", "flushable", "completed")),
            )
            .unwrap();
        let written_end = writer.end();
        assert!(
            written_end > 0,
            "tools write eagerly: the line is on its way"
        );
        let error = writer.finish_build(&mut sink).unwrap_err();
        assert!(matches!(error, WriteError::Io(_)), "{error}");
        assert_eq!(writer.end(), 0, "poisoned by the flush failure");
        assert!(matches!(
            writer
                .push(&mut sink, &DisplayDelta::Text("more".into()))
                .unwrap_err(),
            WriteError::Poisoned
        ));
    }
}
