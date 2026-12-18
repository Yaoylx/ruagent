use super::{ConcurrencyGroup, ParameterType, StopClass, Tool, ToolFuture, ToolParameter};
use crate::stop_gate::AbandonClaim;
use crate::tool::ToolError;
use crate::tool::workspace::Workspace;
use serde::Deserialize;
use std::{
    fs::File,
    io::{BufRead, BufReader},
    sync::atomic::Ordering,
};
const MAX_LINES: usize = 2000;
const LINE_BYTES: usize = 16 * 1024;
const MAX_OUTPUT: usize = 128 * 1024;
pub(crate) struct ReadFileTool {
    workspace: Workspace,
    context: Option<crate::context::SharedContext>,
}
impl ReadFileTool {
    pub(crate) fn new(workspace: Workspace) -> Self {
        Self {
            workspace,
            context: None,
        }
    }
    pub(crate) fn with_context(mut self, context: crate::context::SharedContext) -> Self {
        self.context = Some(context);
        self
    }
}
#[derive(Deserialize)]
struct Args {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "file_read"
    }
    fn description(&self) -> &str {
        "Read numbered pages of UTF-8 text from an absolute or workspace-relative path (including .. and directly specified symlinks). Continue using next_offset; truncated lines are marked."
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "path".into(),
                description: "File path (absolute or workspace-relative).".into(),
                parameter_type: ParameterType::String,
                required: true,
            },
            ToolParameter {
                name: "offset".into(),
                description: "1-based starting line, default 1.".into(),
                parameter_type: ParameterType::Integer,
                required: false,
            },
            ToolParameter {
                name: "limit".into(),
                description: "Positive maximum line count.".into(),
                parameter_type: ParameterType::Integer,
                required: false,
            },
        ]
    }
    fn stop_class(&self, _tool_call: &crate::context::exchange::ToolCall) -> StopClass {
        StopClass::Abandonable
    }

    fn concurrency_group(&self) -> Option<ConcurrencyGroup> {
        Some(ConcurrencyGroup::ReadOnly)
    }

    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            let a: Args = serde_json::from_str(arguments).map_err(|e| {
                ToolError::InvalidArguments(format!("invalid file_read arguments: {e}"))
            })?;
            let cap = super::result_output_cap(self.context.as_ref(), MAX_OUTPUT)?;
            self.read(&a, None, cap)
        })
    }

    fn execute_cancellable<'a>(
        &'a self,
        tool_call: &'a crate::context::exchange::ToolCall,
        claim: AbandonClaim,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            // A parse failure ends the future before any thread exists:
            // the claim dies with this frame and the slot is free — the
            // read never ran, so nothing may hold it.
            let a: Args = serde_json::from_str(&tool_call.arguments).map_err(|e| {
                ToolError::InvalidArguments(format!("invalid file_read arguments: {e}"))
            })?;
            let workspace = self.workspace.clone();
            // The output cap is evaluated here, in the async entry: the
            // blocking thread receives only the byte count and never holds
            // the context lock — an abandoned thread must not pin it.
            let cap = super::result_output_cap(self.context.as_ref(), MAX_OUTPUT)?;
            // The read runs on a blocking thread; the cancel flag is its
            // cooperative checkpoint. The claim moves into the closure
            // wholesale: while the thread runs — however it ends — the
            // slot stays occupied, and its exit is what releases it.
            let cancel = claim.cancel.clone();
            tokio::task::spawn_blocking(move || {
                let _claim = claim;
                let path = workspace.resolve_existing_path(&a.path)?;
                if !path.is_file() {
                    return Err(ToolError::InvalidArguments("path is not a file".into()));
                }
                if cancel.load(Ordering::Acquire) {
                    return Err(ToolError::Execution("abandoned".into()));
                }
                let file = File::open(&path).map_err(|e| ToolError::Execution(e.to_string()))?;
                let mut r = BufReader::new(file);
                Self::read_from(&mut r, &path, &a, &cancel, cap)
            })
            .await
            .map_err(|e| ToolError::Execution(format!("file_read task failed: {e}")))?
        })
    }
}

impl ReadFileTool {
    fn read(
        &self,
        a: &Args,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        cap: usize,
    ) -> Result<String, ToolError> {
        let offset = a.offset.unwrap_or(1);
        let limit = a.limit.unwrap_or(500);
        if offset == 0 || limit == 0 {
            return Err(ToolError::InvalidArguments(
                "offset and limit must be positive".into(),
            ));
        }
        let path = self.workspace.resolve_existing_path(&a.path)?;
        if !path.is_file() {
            return Err(ToolError::InvalidArguments("path is not a file".into()));
        }
        let mut r =
            BufReader::new(File::open(&path).map_err(|e| ToolError::Execution(e.to_string()))?);
        let never = std::sync::atomic::AtomicBool::new(false);
        Self::read_from(&mut r, &path, a, cancel.unwrap_or(&never), cap)
    }

    fn read_from<R: BufRead>(
        r: &mut R,
        path: &std::path::Path,
        a: &Args,
        cancel: &std::sync::atomic::AtomicBool,
        cap: usize,
    ) -> Result<String, ToolError> {
        let offset = a.offset.unwrap_or(1);
        let limit = a.limit.unwrap_or(500);
        if offset == 0 || limit == 0 {
            return Err(ToolError::InvalidArguments(
                "offset and limit must be positive".into(),
            ));
        }
        {
            let mut line_no = 0usize;
            let mut out = format!("File: {}\n", path.display());
            let start = offset;
            let limit = limit.min(MAX_LINES);
            let mut returned = 0;
            let mut output_truncated = false;
            let mut has_more = false;
            let mut reached_eof = false;
            let mut saw_line = false;
            loop {
                // The read's cooperative checkpoint: between pages it
                // exits before more of the file is read.
                if line_no.is_multiple_of(64) && cancel.load(Ordering::Acquire) {
                    return Err(ToolError::Execution("abandoned".into()));
                }
                let Some((mut bytes, long)) = bounded_line(r, cancel)? else {
                    reached_eof = true;
                    break;
                };
                saw_line = true;
                if bytes.last() == Some(&b'\r') {
                    bytes.pop();
                }
                line_no += 1;
                if line_no < start {
                    continue;
                }
                if returned >= limit {
                    has_more = true;
                    break;
                }
                let text = match std::str::from_utf8(&bytes) {
                    Ok(text) => text,
                    Err(error) if long && error.error_len().is_none() => {
                        std::str::from_utf8(&bytes[..error.valid_up_to()]).map_err(|_| {
                            ToolError::Execution("file is not valid UTF-8 text".into())
                        })?
                    }
                    Err(_) => {
                        return Err(ToolError::Execution("file is not valid UTF-8 text".into()));
                    }
                };
                // A line already truncated to LINE_BYTES by the read keeps
                // its marker — the output never hides the fact. A row that
                // does not fit the REST of this page stays whole for the
                // next one; a row that cannot fit even an empty page is a
                // budget failure, never a page pointing at itself.
                let row = format!(
                    "{line_no}: {text}{}\n",
                    if long { "… [line truncated]" } else { "" }
                );
                if out.len() + row.len() + 80 > cap {
                    if returned == 0 {
                        return Err(ToolError::Execution(format!(
                            "BudgetExceeded: line {line_no} needs {} bytes but this result may take {cap}; compress context first",
                            out.len() + row.len() + 80
                        )));
                    }
                    output_truncated = true;
                    break;
                }
                out.push_str(&row);
                returned += 1;
            }
            if output_truncated {
                out.push_str(&format!("[output truncated; next_offset={line_no}]\n"));
            } else if has_more {
                out.push_str(&format!("[more lines available; next_offset={line_no}]\n"));
            } else if reached_eof {
                if !saw_line && offset == 1 {
                    out.push_str("[empty file; EOF]\n");
                } else if returned == 0 && line_no < start {
                    out.push_str(&format!(
                        "[offset {offset} is past EOF; file has {line_no} lines]\n"
                    ));
                } else {
                    out.push_str("[EOF]\n");
                }
            }
            Ok(out)
        }
    }
}
/// One line, output-capped at `LINE_BYTES` — but the READ is not: a line
/// with no newline (a minified file, a single-line log) fills buffers
/// until the newline or EOF, so the cancel flag is checked on every
/// buffer iteration of that unbounded loop.
fn bounded_line<R: BufRead>(
    r: &mut R,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Option<(Vec<u8>, bool)>, ToolError> {
    let mut out = Vec::with_capacity(LINE_BYTES);
    let mut long = false;
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(ToolError::Execution("abandoned".into()));
        }
        let buf = r
            .fill_buf()
            .map_err(|e| ToolError::Execution(format!("file read failed: {e}")))?;
        if buf.is_empty() {
            return Ok(if out.is_empty() && !long {
                None
            } else {
                Some((out, long))
            });
        }
        let n = buf
            .iter()
            .position(|&b| b == b'\n')
            .map(|i| i + 1)
            .unwrap_or(buf.len());
        let payload = &buf[..n];
        for &b in payload {
            if b == 0 {
                return Err(ToolError::Execution(
                    "binary files are not supported".into(),
                ));
            }
            if b == b'\n' {
                break;
            }
            if out.len() < LINE_BYTES {
                out.push(b)
            } else {
                long = true;
            }
        }
        let ended = payload.last() == Some(&b'\n');
        r.consume(n);
        if ended {
            return Ok(Some((out, long)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::atomic::AtomicBool;

    /// A small synchronous BufRead fixture: newline-free bytes served one
    /// 4-byte chunk per `fill_buf`, with the cancel flag armed exactly
    /// after the FIRST consume — deterministic, no wall clock anywhere.
    struct ArmingReader<'a> {
        data: &'a [u8],
        pos: usize,
        chunk: usize,
        consumed_once: bool,
        arm: bool,
        cancel: &'a AtomicBool,
    }

    impl std::io::Read for ArmingReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.data.len() - self.pos;
            let n = n.min(buf.len()).min(self.chunk);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    impl BufRead for ArmingReader<'_> {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            let end = self.data.len().min(self.pos + self.chunk);
            Ok(&self.data[self.pos..end])
        }
        fn consume(&mut self, amount: usize) {
            self.pos += amount;
            if self.arm && !self.consumed_once {
                self.consumed_once = true;
                self.cancel.store(true, Ordering::Release);
            }
        }
    }

    /// The unbounded loop of a newline-free line: the reader reports no
    /// newline in any chunk and never ends within the test's patience, so
    /// ONLY the per-iteration cancel check can exit it. The flag is armed
    /// inside the first `consume`; the next loop iteration must observe it
    /// and error — synchronous, exact, no timing assumptions.
    #[test]
    fn cancelled_long_line_exits_at_next_buffer_iteration() {
        let cancel = AtomicBool::new(false);
        // 64 bytes, no newline anywhere: 16 chunks of 4 bytes each.
        let data = vec![b'x'; 64];
        let mut reader = ArmingReader {
            data: &data,
            pos: 0,
            chunk: 4,
            consumed_once: false,
            arm: true,
            cancel: &cancel,
        };
        let result = bounded_line(&mut reader, &cancel);
        let error = result.expect_err("the cancelled line read must error");
        assert!(error.to_string().contains("abandoned"), "{error}");
        // Exactly one chunk was consumed before the exit: the check fires
        // at the top of the very next iteration, not later, not earlier.
        assert_eq!(
            reader.pos, 4,
            "the exit happens one iteration after the consume"
        );
    }

    /// Control: without the flag ever set, the same reader serves the
    /// whole newline-free line to EOF, marked long once output cap passes.
    #[test]
    fn uncancelled_long_line_reads_to_eof() {
        let cancel = AtomicBool::new(false);
        let data = vec![b'x'; 64];
        let mut reader = ArmingReader {
            data: &data,
            pos: 0,
            chunk: 4,
            consumed_once: false,
            arm: false,
            cancel: &cancel,
        };
        let line = bounded_line(&mut reader, &cancel)
            .expect("read succeeds")
            .expect("the line exists at EOF without a newline");
        assert_eq!(line.0.len(), 64, "all bytes fit under LINE_BYTES here");
        assert!(!line.1, "no truncation at 64 bytes");
    }
    fn args(offset: usize) -> Args {
        Args {
            path: "f".into(),
            offset: Some(offset),
            limit: Some(500),
        }
    }

    /// B1 regression: a single line exceeding a small page must still
    /// produce a page — truncated at a character boundary, marked, valid
    /// B2 regression (red-first): a line longer than LINE_BYTES keeps its
    /// real truncation marker — the output must show the 16 KiB of
    /// readable content followed by `… [line truncated]`, never silently
    /// dropping the fact. UTF-8 safety: multi-byte content is cut at a
    /// character boundary, never emitting a replacement character.
    #[test]
    fn overlong_line_keeps_truncation_marker() {
        let never = AtomicBool::new(false);
        let cap = 128 * 1024;
        let path = std::path::Path::new("long.txt");
        // ASCII case: 20000 bytes in one line, then a tail.
        let content = format!("{}\n tail\n", "a".repeat(20000));
        let out = ReadFileTool::read_from(
            &mut Cursor::new(content.into_bytes()),
            path,
            &args(1),
            &never,
            cap,
        )
        .expect("the read succeeds");
        let row = out.lines().nth(1).expect("the first line row");
        assert!(
            row.starts_with(&format!("1: {}", "a".repeat(100))),
            "the row starts with content: {}",
            &row[..80]
        );
        assert!(
            row.ends_with("… [line truncated]"),
            "the truncation marker is present: {}",
            &row[row.len().saturating_sub(60)..]
        );
        // exactly LINE_BYTES of content between the prefix and the marker
        let prefix_len = "1: ".len();
        let marker = "… [line truncated]";
        let content_len = row.len() - prefix_len - marker.len();
        assert_eq!(content_len, LINE_BYTES, "exactly one LINE_BYTES of content");
        assert!(out.contains("2:  tail"), "the next line follows: {out}");
        assert!(out.contains("[EOF]"), "{out}");
        // UTF-8 case: 7000 hanzi = 21000 bytes.
        let content = format!("{}\n", "汉".repeat(7000));
        let out = ReadFileTool::read_from(
            &mut Cursor::new(content.into_bytes()),
            path,
            &args(1),
            &never,
            cap,
        )
        .expect("the utf8 read succeeds");
        assert!(!out.contains('\u{fffd}'), "no replacement characters");
        assert!(out.contains("… [line truncated]"), "{out}");
        let row = out.lines().nth(1).expect("the row");
        let body_len = row.len() - "1: ".len() - marker.len();
        assert!(
            body_len <= LINE_BYTES,
            "never beyond the line budget: {body_len}"
        );
    }

    /// 4KiB paging rule: a line that fits a FRESH page whole must never be
    /// chopped at the tail of the current page — the current page ends,
    /// next_offset points at the line, and the next page carries it whole.
    /// Only the returned==0 pathology (line alone exceeds a fresh page)
    /// truncates in place. UTF-8 content throughout.
    #[test]
    fn line_fitting_fresh_page_is_never_chopped_at_page_tail() {
        let never = AtomicBool::new(false);
        let cap = super::super::MIN_RESULT_OUTPUT_BYTES;
        // filler: enough short lines to nearly fill the first page, then
        // one long line that fits a fresh 17 KiB page but not the tail.
        let filler_count = 500; // rows of 8 hanzi ≈ 24 B content + prefix
        let filler_row = "汉".repeat(8); // 24 bytes content
        let long_line = "字".repeat(1500); // 4500 bytes — fits a fresh page
        let mut content = String::new();
        for _ in 0..filler_count {
            content.push_str(&filler_row);
            content.push('\n');
        }
        content.push_str(&long_line);
        content.push('\n');
        content.push_str("尾\n");
        let path = std::path::Path::new("paged.txt");
        let first = ReadFileTool::read_from(
            &mut Cursor::new(content.clone().into_bytes()),
            path,
            &args(1),
            &never,
            cap,
        )
        .expect("first page");
        // The long line must NOT appear truncated in the first page.
        assert!(
            !first.contains("[line truncated]"),
            "no in-place chopping when the line fits a fresh page: {}",
            &first[first.len().saturating_sub(160)..]
        );
        let next = first
            .lines()
            .find_map(|line| {
                line.strip_prefix("[output truncated; next_offset=")
                    .or_else(|| line.strip_prefix("[more lines available; next_offset="))
            })
            .and_then(|rest| rest.trim_end_matches(']').trim().parse::<usize>().ok())
            .expect("next_offset");
        assert_eq!(
            next,
            filler_count + 1,
            "the page ends exactly at the long line: {first}"
        );
        // The next page carries the line WHOLE — all 500 characters.
        let second = ReadFileTool::read_from(
            &mut Cursor::new(content.clone().into_bytes()),
            path,
            &args(next),
            &never,
            cap,
        )
        .expect("second page");
        let row = second
            .lines()
            .find(|line| line.starts_with(&format!("{}: ", next)))
            .expect("the line row exists");
        assert!(
            row.contains(&"字".repeat(1500)),
            "the line arrives whole on the fresh page"
        );
        assert!(!row.contains("[line truncated]"), "{row}");
    }

    /// A row that cannot fit even an empty page is a budget failure —
    /// the tool errors instead of looping next_offset at itself or
    /// emitting a truncated fragment. The page before it still ends
    /// cleanly with next_offset pointing at the oversized row.
    #[test]
    fn row_exceeding_empty_page_errors_instead_of_looping() {
        let never = AtomicBool::new(false);
        let cap = 4096;
        let huge = "漢".repeat(3000); // 9000 bytes, more than the page
        let content = format!("short\n{huge}\nafter\n");
        let path = std::path::Path::new("huge.txt");
        // Page 1: 'short' fits, the huge row stays for the next page.
        let first = ReadFileTool::read_from(
            &mut Cursor::new(content.clone().into_bytes()),
            path,
            &args(1),
            &never,
            cap,
        )
        .unwrap();
        assert!(first.contains("1: short"), "{first}");
        let next = first
            .lines()
            .find_map(|line| line.strip_prefix("[output truncated; next_offset="))
            .and_then(|rest| rest.trim_end_matches(']').trim().parse::<usize>().ok())
            .expect("the page ends with a next_offset");
        assert_eq!(next, 2, "{first}");
        // Offset 2 starts an empty page at the huge row: a hard error,
        // no partial output, no self-pointing offset.
        let err = ReadFileTool::read_from(
            &mut Cursor::new(content.into_bytes()),
            path,
            &args(next),
            &never,
            cap,
        )
        .expect_err("the empty page cannot carry the row");
        assert!(
            err.to_string().contains("BudgetExceeded"),
            "the failure names the budget: {err}"
        );
    }

    /// A normal short file inside one small page reads completely.
    #[test]
    fn short_file_reads_complete_in_small_page() {
        let never = AtomicBool::new(false);
        let out = ReadFileTool::read_from(
            &mut Cursor::new(b"a\nb\n".to_vec()),
            std::path::Path::new("s.txt"),
            &args(1),
            &never,
            super::super::MIN_RESULT_OUTPUT_BYTES,
        )
        .unwrap();
        assert!(out.contains("[EOF]"), "{out}");
        assert!(!out.contains("output truncated"), "{out}");
    }
}
