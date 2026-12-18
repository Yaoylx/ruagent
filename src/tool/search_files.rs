use super::{
    ConcurrencyGroup, ParameterType, StopClass, Tool, ToolFuture, ToolParameter, file_walk,
};
use crate::tool::ToolError;
use crate::tool::workspace::Workspace;
use globset::Glob;
use regex::Regex;
use serde::Deserialize;
use std::sync::atomic::Ordering;
use std::{fs, io::Read};
const MAX_MATCHES: usize = 200;
const MAX_OUTPUT: usize = 64 * 1024;
const FOOTER_RESERVE: usize = 256;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) struct SearchFilesTool {
    workspace: Workspace,
    context: Option<crate::context::SharedContext>,
}
/// Reads at most `MAX_FILE_BYTES + 1` bytes in 64KB chunks with the
/// cancel flag checked between chunks. `take` caps the total read, so an
/// oversized file is never read past the cap+1 sentinel — the read side
/// keeps exactly the bound the old one-shot `read_to_end` had, while a
/// single multi-megabyte stretch becomes interruptible.
fn read_capped(
    source: impl Read,
    out: &mut Vec<u8>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> std::io::Result<()> {
    let mut limited = source.take(MAX_FILE_BYTES + 1);
    let mut chunk = [0u8; 64 * 1024];
    loop {
        if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
            return Err(std::io::Error::other("abandoned"));
        }
        match limited.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

/// One output row of the context-lines mode: `sep` is `:` for a match
/// row (`path:N: text`) and `-` for a context row (`path-N- text`).
/// Context rows truncate on the same character boundary and carry the
/// same marker as match rows.
fn row_text(file: &std::path::Path, lineno: usize, line: &str, sep: char) -> String {
    let shown: String = line.chars().take(2000).collect();
    let marker = if line.chars().count() > 2000 {
        "… [line truncated]"
    } else {
        ""
    };
    format!(
        "{}{sep}{}{sep} {}{}\n",
        file.display(),
        lineno,
        shown,
        marker
    )
}

impl SearchFilesTool {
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
    pattern: String,
    path: Option<String>,
    include: Option<String>,
    include_hidden: Option<bool>,
    include_ignored: Option<bool>,
    context_lines: Option<usize>,
}
impl Tool for SearchFilesTool {
    fn name(&self) -> &str {
        "search_files"
    }
    fn description(&self) -> &str {
        "Search one UTF-8 text file or the files under a directory with a regex and return absolute paths. Honors .ignore, .gitignore, repository excludes and parent ignore files by default (global ignore disabled); use include_hidden/include_ignored to opt in. Directly specified symlinks resolve; descendant symlinks are skipped. Reports incomplete results when capped."
    }
    fn parameters(&self) -> Vec<ToolParameter> {
        vec![
            ToolParameter {
                name: "pattern".into(),
                description: "Regular expression.".into(),
                parameter_type: ParameterType::String,
                required: true,
            },
            ToolParameter {
                name: "path".into(),
                description: "Directory or file path (absolute or workspace-relative, default .).".into(),
                parameter_type: ParameterType::String,
                required: false,
            },
            ToolParameter {
                name: "include".into(),
                description: "Optional glob for paths relative to the searched directory (a single file matches by its name).".into(),
                parameter_type: ParameterType::String,
                required: false,
            },
            ToolParameter {
                name: "include_hidden".into(),
                description: "Include hidden files and directories.".into(),
                parameter_type: ParameterType::Boolean,
                required: false,
            },
            ToolParameter {
                name: "include_ignored".into(),
                description: "Include .gitignore-excluded paths.".into(),
                parameter_type: ParameterType::Boolean,
                required: false,
            },
            ToolParameter {
                name: "context_lines".into(),
                description: "Lines of context before and after each match, 0-10 (default 0). Context rows use path-N-, windows are separated by --.".into(),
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

    fn execute_cancellable<'a>(
        &'a self,
        tool_call: &'a crate::context::exchange::ToolCall,
        claim: crate::stop_gate::AbandonClaim,
    ) -> ToolFuture<'a> {
        Box::pin(async move {
            let workspace = self.workspace.clone();
            let arguments = tool_call.arguments.clone();
            // Cap evaluation before the blocking thread starts; the thread
            // itself never touches the context lock.
            let cap = super::result_output_cap(self.context.as_ref(), MAX_OUTPUT)?;
            let cancel = claim.cancel.clone();
            // The whole claim moves into the blocking closure: the slot is
            // released by the thread actually exiting, never earlier.
            tokio::task::spawn_blocking(move || {
                let _claim = claim;
                Self::search(&workspace, &arguments, Some(&cancel), cap)
            })
            .await
            .map_err(|e| ToolError::Execution(format!("search_files task failed: {e}")))?
        })
    }

    fn execute<'a>(&'a self, arguments: &'a str) -> ToolFuture<'a> {
        Box::pin(async move {
            let cap = super::result_output_cap(self.context.as_ref(), MAX_OUTPUT)?;
            Self::search(&self.workspace, arguments, None, cap)
        })
    }
}

impl SearchFilesTool {
    fn search(
        workspace: &Workspace,
        arguments: &str,
        cancel: Option<&std::sync::atomic::AtomicBool>,
        cap: usize,
    ) -> Result<String, ToolError> {
        let a: Args = serde_json::from_str(arguments).map_err(|e| {
            ToolError::InvalidArguments(format!("invalid search_files arguments: {e}"))
        })?;
        let context_lines = a.context_lines.unwrap_or(0);
        if context_lines > 10 {
            return Err(ToolError::InvalidArguments(
                "context_lines must be 0..=10".into(),
            ));
        }
        let re = Regex::new(&a.pattern)
            .map_err(|e| ToolError::InvalidArguments(format!("invalid regex: {e}")))?;
        let root = workspace.resolve_existing_path(a.path.as_deref().unwrap_or("."))?;
        // The root is already canonical (resolve_existing_path), so a
        // plain file is the real target — never a trick symlink. A file
        // named directly is searched even when hidden or ignored (the
        // same rule file_read follows), and its `include` glob matches
        // against the file name, i.e. relative to its parent directory.
        let (files, base, scan_cut) = if root.is_file() {
            let base = root.parent().unwrap_or(&root).to_path_buf();
            (vec![root.clone()], base, false)
        } else if root.is_dir() {
            let (files, scan_cut) = file_walk::collect(
                &root,
                a.include_hidden.unwrap_or(false),
                a.include_ignored.unwrap_or(false),
                true,
                cancel,
            )?;
            (files, root.clone(), scan_cut)
        } else {
            return Err(ToolError::InvalidArguments(
                "search path must be a file or directory".into(),
            ));
        };
        let matcher = a
            .include
            .map(|g| {
                Glob::new(&g)
                    .map(|g| g.compile_matcher())
                    .map_err(|e| ToolError::InvalidArguments(format!("invalid glob: {e}")))
            })
            .transpose()?;
        let mut out = String::new();
        let (mut matches, mut skipped, mut match_cut, mut output_cut) = (0, 0, false, false);
        let mut window_emitted = false;
        for file in files {
            // One flag check per file before its content is read.
            if cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire)) {
                return Err(ToolError::Execution("abandoned".into()));
            }
            let ft = fs::symlink_metadata(&file)
                .map_err(|e| ToolError::Execution(format!("metadata {}: {e}", file.display())))?
                .file_type();
            if !ft.is_file() {
                continue;
            }
            let rel = file
                .strip_prefix(&base)
                .unwrap_or(&file)
                .to_string_lossy()
                .replace('\\', "/");
            if matcher.as_ref().is_some_and(|g| !g.is_match(&rel)) {
                continue;
            }
            let meta = fs::metadata(&file)
                .map_err(|e| ToolError::Execution(format!("metadata {}: {e}", file.display())))?;
            if meta.len() > MAX_FILE_BYTES {
                skipped += 1;
                continue;
            }
            let source = fs::File::open(&file)
                .map_err(|e| ToolError::Execution(format!("read {}: {e}", file.display())))?;
            let mut bytes = Vec::with_capacity(MAX_FILE_BYTES as usize + 1);
            read_capped(source, &mut bytes, cancel)
                .map_err(|e| ToolError::Execution(format!("read {}: {e}", file.display())))?;
            if bytes.len() as u64 > MAX_FILE_BYTES
                || bytes.contains(&0)
                || std::str::from_utf8(&bytes).is_err()
            {
                skipped += 1;
                continue;
            }
            let text = std::str::from_utf8(&bytes).unwrap();
            if context_lines == 0 {
                for (i, line) in text.lines().enumerate() {
                    // The per-line regex pass of a 2MB single file is long
                    // enough to matter: fixed-interval cancel checkpoints.
                    if i.is_multiple_of(256)
                        && cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire))
                    {
                        return Err(ToolError::Execution("abandoned".into()));
                    }
                    if re.is_match(line) {
                        let shown: String = line.chars().take(2000).collect();
                        let row = format!(
                            "{}:{}: {}{}\n",
                            file.display(),
                            i + 1,
                            shown,
                            if line.chars().count() > 2000 {
                                "… [line truncated]"
                            } else {
                                ""
                            }
                        );
                        if out.len() + row.len() + FOOTER_RESERVE > cap {
                            // One match row that cannot fit even an empty page
                            // is a budget failure, never a truncated fragment
                            // nor the no-matches illusion.
                            if matches == 0 {
                                return Err(ToolError::Execution(format!(
                                    "BudgetExceeded: the first match needs {} bytes but this result may take {cap}; compress context first",
                                    out.len() + row.len() + FOOTER_RESERVE
                                )));
                            }
                            output_cut = true;
                            break;
                        }
                        out.push_str(&row);
                        matches += 1;
                        if matches == MAX_MATCHES {
                            match_cut = true;
                            break;
                        }
                    }
                }
            } else {
                // Streaming context windows: a ring buffer of the last
                // `context_lines` lines supplies leading context, a
                // countdown emits trailing context, and adjacent or
                // overlapping windows merge (next.start <= prev.end + 1)
                // so no `--` is emitted between them. Windows never merge
                // across files: the per-file state resets here.
                let mut ring: std::collections::VecDeque<(usize, &str)> =
                    std::collections::VecDeque::new();
                let mut owed = 0usize;
                let mut last_output = 0usize;
                for (i, line) in text.lines().enumerate() {
                    // The per-line regex pass of a 2MB single file is long
                    // enough to matter: fixed-interval cancel checkpoints.
                    if i.is_multiple_of(256)
                        && cancel.is_some_and(|cancel| cancel.load(Ordering::Acquire))
                    {
                        return Err(ToolError::Execution("abandoned".into()));
                    }
                    let lineno = i + 1;
                    if re.is_match(line) {
                        if matches >= MAX_MATCHES {
                            // The 201st match ends the scan at once: it is
                            // never emitted, and no further file opens.
                            match_cut = true;
                            break;
                        }
                        // The window opening is one indivisible group:
                        // the `--` separator this window needs, the leading
                        // context rows and the match row either all fit or
                        // nothing is written — never a half window of bare
                        // context without its match.
                        let leading: Vec<(usize, &str)> = ring
                            .iter()
                            .copied()
                            .filter(|(ln, _)| *ln > last_output)
                            .collect();
                        let window_start = leading.first().map(|(ln, _)| *ln).unwrap_or(lineno);
                        let merged = last_output > 0 && window_start <= last_output + 1;
                        let mut group = String::new();
                        if window_emitted && !merged {
                            group.push_str("--\n");
                        }
                        for (ln, context) in &leading {
                            group.push_str(&row_text(&file, *ln, context, '-'));
                        }
                        group.push_str(&row_text(&file, lineno, line, ':'));
                        if out.len() + group.len() + FOOTER_RESERVE > cap {
                            // One window that cannot fit even an empty page
                            // is a budget failure, never a truncated fragment
                            // nor the no-matches illusion.
                            if matches == 0 {
                                return Err(ToolError::Execution(format!(
                                    "BudgetExceeded: the first match needs {} bytes but this result may take {cap}; compress context first",
                                    out.len() + group.len() + FOOTER_RESERVE
                                )));
                            }
                            output_cut = true;
                            break;
                        }
                        out.push_str(&group);
                        window_emitted = true;
                        matches += 1;
                        owed = context_lines;
                        last_output = lineno;
                    } else if owed > 0 {
                        // Trailing context rows emit one at a time; the
                        // first one that does not fit ends the output.
                        // After the 200th match only these non-matching
                        // trailing rows may still be written.
                        let row = row_text(&file, lineno, line, '-');
                        if out.len() + row.len() + FOOTER_RESERVE > cap {
                            output_cut = true;
                            break;
                        }
                        out.push_str(&row);
                        owed -= 1;
                        last_output = lineno;
                    }
                    ring.push_back((lineno, line));
                    while ring.len() > context_lines {
                        ring.pop_front();
                    }
                }
            }
            if output_cut || match_cut {
                break;
            }
        }
        if matches == 0 {
            out.push_str(if scan_cut {
                "No matches found in scanned files; scan was truncated.\n"
            } else {
                "No matches found.\n"
            });
        }
        if scan_cut || skipped > 0 || match_cut || output_cut {
            out.push_str(&format!("[incomplete: scan_truncated={scan_cut}, files_skipped={skipped}, match_limit={match_cut}, output_limit={output_cut}; narrow path or pattern]\n"));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    /// Finite reader serving exactly `available` bytes while counting
    /// every byte ever produced: the proof that `take` caps the read at
    /// exactly MAX_FILE_BYTES + 1. The source is finite (cap + small
    /// margin) so a regression that drops the `take` makes the test
    /// fail fast on short output instead of hanging on an endless read.
    struct FiniteCounting {
        served: u64,
        available: u64,
    }

    impl Read for FiniteCounting {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.available == 0 {
                return Ok(0);
            }
            let n = (buf.len() as u64).min(self.available) as usize;
            buf[..n].fill(b'y');
            self.available -= n as u64;
            self.served += n as u64;
            Ok(n)
        }
    }

    /// Without the cap this read would drain the whole finite source;
    /// with it exactly MAX_FILE_BYTES + 1 bytes come out and the reader
    /// is never asked for more — no read amplification past the sentinel.
    #[test]
    fn read_capped_stops_at_cap_plus_one() {
        let mut source = FiniteCounting {
            served: 0,
            available: MAX_FILE_BYTES + 1 + 64 * 1024,
        };
        let mut out = Vec::new();
        read_capped(&mut source, &mut out, None).expect("read succeeds");
        assert_eq!(out.len() as u64, MAX_FILE_BYTES + 1);
        assert_eq!(
            source.served,
            MAX_FILE_BYTES + 1,
            "never read past the cap+1 sentinel"
        );
    }

    /// Synchronous fixture: fixed-size reads, arming the cancel flag the
    /// moment the second read has been served — the next loop iteration's
    /// check is then deterministic.
    struct ArmingReader<'a> {
        data: &'a [u8],
        pos: usize,
        reads: usize,
        arm: bool,
        cancel: &'a AtomicBool,
    }

    impl Read for ArmingReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = (self.data.len() - self.pos).min(buf.len()).min(8);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            self.reads += 1;
            if self.arm && self.reads == 2 {
                self.cancel.store(true, Ordering::Release);
            }
            Ok(n)
        }
    }

    /// The chunked read exits at the iteration boundary after the flag
    /// was armed mid-stream: exactly two 8-byte chunks are in the output
    /// and the error is the cancellation — not EOF, not a partial result.
    #[test]
    fn read_capped_exits_at_chunk_boundary_once_cancelled() {
        let cancel = AtomicBool::new(false);
        let data = vec![b'z'; 4096];
        let mut reader = ArmingReader {
            data: &data,
            pos: 0,
            reads: 0,
            arm: true,
            cancel: &cancel,
        };
        let mut out = Vec::new();
        let error =
            read_capped(&mut reader, &mut out, Some(&cancel)).expect_err("must be cancelled");
        assert!(error.to_string().contains("abandoned"), "{error}");
        assert_eq!(
            out.len(),
            16,
            "exactly the two pre-cancel chunks are in the output"
        );
    }

    /// Control: the same reader uncancelled transfers everything.
    #[test]
    fn read_capped_uncancelled_reads_all() {
        let cancel = AtomicBool::new(false);
        let data = vec![b'z'; 100];
        let mut reader = ArmingReader {
            data: &data,
            pos: 0,
            reads: 0,
            arm: false,
            cancel: &cancel,
        };
        let mut out = Vec::new();
        read_capped(&mut reader, &mut out, Some(&cancel)).expect("read succeeds");
        assert_eq!(out.len(), 100);
    }
    /// One match row that cannot fit even an empty page is a budget
    /// failure, never a truncated fragment nor the no-matches illusion.
    #[test]
    fn first_match_exceeding_cap_errors_instead_of_no_matches() {
        let root = std::env::temp_dir().join(format!("ruagent-search-t-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let long_line = "needle".to_string() + &"x".repeat(4000);
        std::fs::write(root.join("big.txt"), format!("{long_line}\n")).unwrap();
        let workspace = crate::tool::workspace::Workspace::new(&root).unwrap();
        let err = super::SearchFilesTool::search(
            &workspace,
            r#"{"pattern":"needle","path":"."}"#,
            None,
            512,
        )
        .expect_err("the first match cannot fit the page");
        assert!(
            err.to_string().contains("BudgetExceeded"),
            "the failure names the budget: {err}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Normal searches are unaffected.
    #[test]
    fn small_match_complete() {
        let root = std::env::temp_dir().join(format!("ruagent-search-ok-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("data.txt"), "hit me\n").unwrap();
        let workspace = crate::tool::workspace::Workspace::new(&root).unwrap();
        let out =
            super::SearchFilesTool::search(&workspace, r#"{"pattern":"hit"}"#, None, 64 * 1024)
                .unwrap();
        assert!(out.contains("hit me"), "{out}");
        assert!(!out.contains("output_limit=true"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// F1: `path` may name one ordinary file, relative or absolute; only
    /// that file is searched, never its neighbours.
    #[test]
    fn single_file_path_is_searched() {
        let root = std::env::temp_dir().join(format!("ruagent-search-f1-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "needle in a\n").unwrap();
        std::fs::write(root.join("b.txt"), "needle in b\n").unwrap();
        let workspace = crate::tool::workspace::Workspace::new(&root).unwrap();
        let out = super::SearchFilesTool::search(
            &workspace,
            r#"{"pattern":"needle","path":"a.txt"}"#,
            None,
            64 * 1024,
        )
        .expect("a single file is a valid search path");
        let canonical = std::fs::canonicalize(root.join("a.txt")).unwrap();
        assert!(
            out.contains(&format!("{}:1:", canonical.display())),
            "the file's match row: {out}"
        );
        assert!(out.contains("needle in a"), "{out}");
        assert!(
            !out.contains("needle in b"),
            "the sibling is not searched: {out}"
        );
        // The absolute spelling of the same file works identically.
        let absolute = std::fs::canonicalize(root.join("a.txt"))
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let out = super::SearchFilesTool::search(
            &workspace,
            &serde_json::json!({"pattern":"needle","path":absolute}).to_string(),
            None,
            64 * 1024,
        )
        .expect("an absolute single file is a valid search path");
        assert!(out.contains("needle in a"), "{out}");
        assert!(!out.contains("needle in b"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// F2: for a single file, `include` matches by file name; and files
    /// hidden or ignored are searched when named directly, without any
    /// opt-in switches (same rule as file_read).
    #[test]
    fn single_file_include_matches_by_name_and_ignore_rules_do_not_apply() {
        let root = std::env::temp_dir().join(format!("ruagent-search-f2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "needle in a\n").unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(root.join("ignored.txt"), "needle in ignored\n").unwrap();
        std::fs::write(root.join(".hidden.txt"), "needle in hidden\n").unwrap();
        let workspace = crate::tool::workspace::Workspace::new(&root).unwrap();
        // A matching include glob finds the hit; a non-matching one finds nothing.
        let out = super::SearchFilesTool::search(
            &workspace,
            r#"{"pattern":"needle","path":"a.txt","include":"*.txt"}"#,
            None,
            64 * 1024,
        )
        .expect("include *.txt matches the file name");
        assert!(out.contains("needle in a"), "{out}");
        let out = super::SearchFilesTool::search(
            &workspace,
            r#"{"pattern":"needle","path":"a.txt","include":"*.rs"}"#,
            None,
            64 * 1024,
        )
        .expect("the search runs");
        assert_eq!(out, "No matches found.\n", "the *.rs glob excludes a.txt");
        // Directly named: no opt-in switch is needed.
        let out = super::SearchFilesTool::search(
            &workspace,
            r#"{"pattern":"needle","path":"ignored.txt"}"#,
            None,
            64 * 1024,
        )
        .expect("a directly named ignored file is searched");
        assert!(out.contains("needle in ignored"), "{out}");
        let out = super::SearchFilesTool::search(
            &workspace,
            r#"{"pattern":"needle","path":".hidden.txt"}"#,
            None,
            64 * 1024,
        )
        .expect("a directly named hidden file is searched");
        assert!(out.contains("needle in hidden"), "{out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// F3 (first half): a single oversized file is counted in
    /// files_skipped, same as in a directory scan. (Second half):
    /// `list_files` still refuses a file path.
    #[test]
    fn single_oversized_file_counts_as_skipped_and_list_files_still_refuses_files() {
        let root = std::env::temp_dir().join(format!("ruagent-search-f3-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("big.txt"), vec![b'x'; 2 * 1024 * 1024 + 1]).unwrap();
        let workspace = crate::tool::workspace::Workspace::new(&root).unwrap();
        let out = super::SearchFilesTool::search(
            &workspace,
            r#"{"pattern":"needle","path":"big.txt"}"#,
            None,
            64 * 1024,
        )
        .expect("an oversized single file is skipped, not an error");
        assert!(
            out.contains("files_skipped=1"),
            "the oversized file is counted: {out}"
        );
        assert!(
            out.contains("No matches found"),
            "nothing was searched: {out}"
        );
        let error =
            crate::tool::ListFilesTool::list(&workspace, r#"{"path":"big.txt"}"#, None, 64 * 1024)
                .expect_err("list_files keeps refusing file paths");
        assert!(
            error.to_string().contains("not a directory"),
            "list_files refusal unchanged: {error}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn fixture_root(label: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("ruagent-search-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn canonical(root: &std::path::Path, name: &str) -> String {
        std::fs::canonicalize(root.join(name))
            .unwrap()
            .display()
            .to_string()
    }

    fn search_with(
        root: &std::path::Path,
        arguments: &str,
        cap: usize,
    ) -> Result<String, ToolError> {
        let workspace = crate::tool::workspace::Workspace::new(root).unwrap();
        super::SearchFilesTool::search(&workspace, arguments, None, cap)
    }

    /// Adjacent and overlapping windows merge into one continuous span:
    /// interior lines emit once, no `--` separates the merged matches.
    #[test]
    fn p5_context_lines_merge_adjacent_windows() {
        let root = fixture_root("p5merge");
        std::fs::write(
            root.join("a.txt"),
            "x1\nx2\nneedle\nx4\nx5\nneedle\nx7\nneedle\nx9\n",
        )
        .unwrap();
        let out = search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":2}"#,
            64 * 1024,
        )
        .expect("the search runs");
        let path = canonical(&root, "a.txt");
        let expected = format!(
            "{path}-1- x1\n{path}-2- x2\n{path}:3: needle\n{path}-4- x4\n{path}-5- x5\n\
             {path}:6: needle\n{path}-7- x7\n{path}:8: needle\n{path}-9- x9\n"
        );
        assert_eq!(out, expected, "one merged window, no separator");
        assert!(!out.contains("--\n"), "merged windows carry no `--`: {out}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Distant windows stay separate: one `--` row between them, leading
    /// context clamped at the match's own reach.
    #[test]
    fn p5_context_lines_separate_distant_windows() {
        let root = fixture_root("p5sep");
        std::fs::write(
            root.join("a.txt"),
            "needle\nx2\nx3\nx4\nx5\nx6\nx7\nx8\nneedle\n",
        )
        .unwrap();
        let out = search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":1}"#,
            64 * 1024,
        )
        .expect("the search runs");
        let path = canonical(&root, "a.txt");
        let expected =
            format!("{path}:1: needle\n{path}-2- x2\n--\n{path}-8- x8\n{path}:9: needle\n");
        assert_eq!(out, expected, "two windows, exactly one separator");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Windows never merge across files: the second file's window opens
    /// with its own `--` separator, even when lines would overlap.
    #[test]
    fn p5_context_lines_across_files_separated() {
        let root = fixture_root("p5files");
        std::fs::write(root.join("a.txt"), "needle\nx2\n").unwrap();
        std::fs::write(root.join("b.txt"), "needle\ny2\n").unwrap();
        let out = search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":2}"#,
            64 * 1024,
        )
        .expect("the search runs");
        let a = canonical(&root, "a.txt");
        let b = canonical(&root, "b.txt");
        let expected = format!("{a}:1: needle\n{a}-2- x2\n--\n{b}:1: needle\n{b}-2- y2\n");
        assert_eq!(out, expected, "per-file windows separated once");
        assert_eq!(out.matches("--\n").count(), 1, "exactly one separator");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A match on every line leaves no room for context rows or
    /// separators: the output is match rows only.
    #[test]
    fn p5_context_lines_dense_matches() {
        let root = fixture_root("p5dense");
        std::fs::write(root.join("a.txt"), "needle\nneedle\nneedle\n").unwrap();
        let out = search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":3}"#,
            64 * 1024,
        )
        .expect("the search runs");
        let path = canonical(&root, "a.txt");
        let expected = format!("{path}:1: needle\n{path}:2: needle\n{path}:3: needle\n");
        assert_eq!(out, expected, "dense matches emit only match rows");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 0, null and a missing context_lines are the same default mode and
    /// byte-identical to the pre-feature output.
    #[test]
    fn p5_context_lines_zero_and_null_equal_default() {
        let root = fixture_root("p5zero");
        std::fs::write(root.join("a.txt"), "x1\nneedle\nx3\n").unwrap();
        let cap = 64 * 1024;
        let default =
            search_with(&root, r#"{"pattern":"needle","path":"."}"#, cap).expect("default search");
        let zero = search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":0}"#,
            cap,
        )
        .expect("zero context");
        let null = search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":null}"#,
            cap,
        )
        .expect("null context");
        assert_eq!(default, zero, "explicit 0 is the default");
        assert_eq!(default, null, "explicit null is the default");
        let path = canonical(&root, "a.txt");
        assert_eq!(default, format!("{path}:2: needle\n"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// context_lines is a closed range: 11 is invalid input, 10 works.
    #[test]
    fn p5_context_lines_rejects_above_ten() {
        let root = fixture_root("p5ten");
        std::fs::write(root.join("a.txt"), "needle\n").unwrap();
        let error = search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":11}"#,
            64 * 1024,
        )
        .expect_err("11 is out of range");
        assert!(
            error.to_string().contains("context_lines must be 0..=10"),
            "the error names the range: {error}"
        );
        search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":10}"#,
            64 * 1024,
        )
        .expect("10 is in range");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Leading context clamps at line 1, trailing context at the last
    /// line — never invented rows.
    #[test]
    fn p5_context_lines_clamp_at_file_edges() {
        let root = fixture_root("p5edge");
        std::fs::write(root.join("a.txt"), "needle\nmid\n").unwrap();
        let out = search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":5}"#,
            64 * 1024,
        )
        .expect("the search runs");
        let path = canonical(&root, "a.txt");
        let expected = format!("{path}:1: needle\n{path}-2- mid\n");
        assert_eq!(out, expected, "context clamps at both file edges");

        std::fs::write(root.join("b.txt"), "mid\nneedle\n").unwrap();
        let out = search_with(
            &root,
            r#"{"pattern":"needle","path":"b.txt","context_lines":5}"#,
            64 * 1024,
        )
        .expect("the search runs");
        let b = canonical(&root, "b.txt");
        let expected = format!("{b}-1- mid\n{b}:2: needle\n");
        assert_eq!(out, expected, "trailing context clamps at the end");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The 201st match ends the scan at once: exactly 200 match rows,
    /// no trailing rows after them, and the footer reports match_limit.
    #[test]
    fn p5_context_lines_never_exceed_200_matches() {
        let root = fixture_root("p5cap200");
        let content: String = (0..300).map(|_| "needle\n").collect();
        std::fs::write(root.join("a.txt"), content).unwrap();
        let out = search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":2}"#,
            64 * 1024,
        )
        .expect("the search runs");
        let path = canonical(&root, "a.txt");
        let match_rows = out
            .lines()
            .filter(|line| line.contains(": "))
            .filter(|line| line.starts_with(&format!("{path}:")))
            .count();
        assert_eq!(match_rows, 200, "exactly 200 match rows");
        assert!(
            !out.contains(&format!("{path}:201:")),
            "the 201st match never appears: {}\n",
            &out[out.len().saturating_sub(200)..]
        );
        assert!(
            out.contains("match_limit=true"),
            "the footer reports the match limit"
        );
        assert!(
            !out.lines()
                .any(|line| line.starts_with(&format!("{path}-"))),
            "dense matches produce no context rows at all"
        );
        assert!(!out.contains("--\n"), "dense matches produce no separators");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The first window's opening group exceeding the cap is a budget
    /// failure — the leading context rows are part of the charge.
    #[test]
    fn p5_context_lines_first_window_over_budget_errors() {
        let root = fixture_root("p5first");
        let filler = "x".repeat(200);
        std::fs::write(root.join("a.txt"), format!("{filler}\n{filler}\nneedle\n")).unwrap();
        let error = search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":2}"#,
            512,
        )
        .expect_err("the first window cannot fit the page");
        assert!(
            error.to_string().contains("BudgetExceeded"),
            "the failure names the budget: {error}"
        );
        // Positive control: without context the same match fits easily.
        search_with(&root, r#"{"pattern":"needle","path":"."}"#, 512)
            .expect("the plain match row fits the same cap");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An opening group that cannot fit ends the output BEFORE anything
    /// of its window is written: the first window stays whole (match and
    /// trailing rows present), no `--`, none of the second window's rows.
    #[test]
    fn p5_context_lines_respect_output_cap_without_half_windows() {
        let root = fixture_root("p5half");
        let big = "z".repeat(300);
        let lines = [
            "needle", // 1
            "s",      // 2
            "s",      // 3
            "s",      // 4
            "s",      // 5
            "s",      // 6
            "s",      // 7
            &big,     // 8
            &big,     // 9
            &big,     // 10
            "needle", // 11
            "e",      // 12
            "e",      // 13
        ];
        std::fs::write(root.join("a.txt"), lines.join("\n") + "\n").unwrap();
        let path = canonical(&root, "a.txt");
        let row =
            |lineno: usize, sep: char, text: &str| format!("{path}{sep}{lineno}{sep} {text}\n");
        let window_a = row(1, ':', "needle") + &row(2, '-', "s") + &row(3, '-', "s");
        // The second window's opening group is the separator, the three
        // big leading rows and the match row — far beyond any slack cap.
        let opening_b = "--\n".len()
            + row(8, '-', &big).len()
            + row(9, '-', &big).len()
            + row(10, '-', &big).len()
            + row(11, ':', "needle").len();
        let cap = window_a.len() + opening_b + 256 - 1;
        let out = search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":3}"#,
            cap,
        )
        .expect("the first window fits and the output ends cleanly");
        assert!(
            out.contains(&row(1, ':', "needle")),
            "the first match row is whole: {out}"
        );
        assert!(
            out.contains(&row(2, '-', "s")) && out.contains(&row(3, '-', "s")),
            "the first window's trailing rows are whole: {out}"
        );
        assert!(
            !out.contains(&row(11, ':', "needle")),
            "the second match row never starts: {out}"
        );
        for leading in [row(8, '-', &big), row(9, '-', &big), row(10, '-', &big)] {
            assert!(
                !out.contains(&leading),
                "no bare leading context row of the second window: {out}"
            );
        }
        assert!(
            !out.contains("--\n"),
            "no orphan separator without its window: {out}"
        );
        assert!(
            out.contains("output_limit=true"),
            "the footer reports the output limit"
        );
        for trailing in [row(12, '-', "e"), row(13, '-', "e")] {
            assert!(
                !out.contains(&trailing),
                "trailing rows of the cut window never appear: {out}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A long multi-byte context line truncates at exact character
    /// boundaries and carries the truncation marker, just like a match row.
    #[test]
    fn p5_context_lines_utf8_long_line_truncated_on_char_boundary() {
        let root = fixture_root("p5utf8");
        let long: String = "汉".repeat(2100);
        std::fs::write(root.join("a.txt"), format!("{long}\nneedle\n")).unwrap();
        let out = search_with(
            &root,
            r#"{"pattern":"needle","path":".","context_lines":1}"#,
            64 * 1024,
        )
        .expect("the search runs");
        let path = canonical(&root, "a.txt");
        let expected_row = format!("{path}-1- {}… [line truncated]\n", "汉".repeat(2000));
        assert!(
            out.contains(&expected_row),
            "exactly 2000 characters plus the marker: {}\n",
            &out[..out.len().min(300)]
        );
        assert!(
            !out.contains(&"汉".repeat(2001)),
            "no character past the boundary survives"
        );
        assert!(
            out.contains(&format!("{path}:2: needle\n")),
            "the match row follows its context row"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
