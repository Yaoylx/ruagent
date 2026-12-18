use crate::agent::{TurnControl, create_text_message, print_history, run_agent};
use crate::config::AppConfig;
use crate::context::exchange::{Message, Role};
use crate::event::{
    AgentEvent, ConsoleEventSink, FanoutEventSink, create_run_id, next_turn_id, read_turn_events,
};
use crate::model::ModelError;
use crate::model::{Model, switch_model};
use crate::project::{ProjectIdentity, RuagentPaths};
use crate::tool::workspace::Workspace;
use crate::tool::{ResumeWorkAgentTool, WorkAgentRunner, WorkAgentTool};
use crate::worker::task::WorkTaskStore;
use std::io::{self, IsTerminal};
use std::path::Path;
use std::sync::Arc;

fn print_turn_trace(trace_file_path: &str, run_id: &str, turn_id: u64) {
    let report = match read_turn_events(trace_file_path, run_id, turn_id) {
        Ok(report) => report,
        Err(error) => {
            eprintln!("[trace read error] {}", error);

            return;
        }
    };

    for issue in &report.issues {
        eprintln!("[trace warning] line {}: {}", issue.line_number, issue.kind);
    }

    let events = report.events;

    if events.is_empty() {
        println!(
            "[trace] no events found for run_id={} turn_id={}",
            run_id, turn_id
        );

        return;
    }

    println!(
        "[trace] run_id={} turn_id={} event_count={}",
        run_id,
        turn_id,
        events.len()
    );

    for event in events {
        print_trace_event(&event);
    }
}

fn print_trace_event(event: &AgentEvent) {
    match serde_json::to_string(event) {
        Ok(json) => println!("[trace event] {}", json),
        Err(error) => {
            eprintln!("[trace serialization error] {}", error);
        }
    }
}

fn read_input(buffer: &mut String) -> io::Result<usize> {
    buffer.clear();

    let bytes_read = io::stdin().read_line(buffer)?;

    Ok(bytes_read)
}

fn clear_conversation(
    model: &mut impl Model,
    history: &mut Vec<Message>,
) -> Result<(), ModelError> {
    model.clear_context()?;
    history.clear();
    Ok(())
}

fn effort_argument(argument: &str, options: &[Option<String>]) -> Result<Option<String>, String> {
    let selected = if argument == "default" {
        None
    } else if let Ok(number) = argument.parse::<usize>() {
        return number
            .checked_sub(1)
            .and_then(|index| options.get(index))
            .cloned()
            .ok_or_else(|| "请选择列表中的有效编号".to_owned());
    } else {
        Some(argument.to_owned())
    };
    if options.contains(&selected) {
        Ok(selected)
    } else {
        Err("当前模型没有配置这个强度；使用 /effort 查看可选项目".to_owned())
    }
}

fn resolve_session_prefix(
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    prefix: &str,
) -> io::Result<crate::session::SessionMetadata> {
    // Read-only enumeration: resolving a prefix must never take locks
    // or reconcile a stale Active — `session::list` acquires every
    // Active session to repair it, which can fail a concurrent opener
    // and mutate state a pure lookup has no business touching.
    let matches = crate::session::read_sessions(paths, Some(&project.key))?
        .into_iter()
        .map(|(_, metadata)| metadata)
        .filter(|item| item.id.starts_with(prefix))
        .collect::<Vec<_>>();
    if matches.len() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "session ID prefix `{prefix}` matches {} sessions",
                matches.len()
            ),
        ));
    }
    Ok(matches.into_iter().next().unwrap())
}

/// Backfills the last-message index before a listing (sessions saved
/// before it existed), reporting every session it could not index.
fn index_before_listing(paths: &RuagentPaths, project_key: Option<&str>) -> io::Result<()> {
    let report = crate::session::index_message_times(paths, project_key)?;
    for failure in &report.failures {
        eprintln!("[sessions] last-message index unavailable for {failure}");
    }
    Ok(())
}

/// Prints sessions with the list time read once by the listing.
fn print_session_list(mut listed: Vec<(String, crate::session::SessionMetadata)>, args: &[String]) {
    if let Some(index) = args.iter().position(|arg| arg == "--tag")
        && let Some(tag) = args.get(index + 1)
    {
        listed.retain(|(_, metadata)| metadata.tags.iter().any(|value| value == tag));
    }
    if let Some(index) = args.iter().position(|arg| arg == "--status")
        && let Some(status) = args.get(index + 1)
    {
        listed
            .retain(|(_, metadata)| format!("{:?}", metadata.status).eq_ignore_ascii_case(status));
    }
    for (listed_at, session) in listed {
        let isolation = session
            .checkout
            .as_ref()
            .map(|checkout| {
                let short = checkout
                    .branch
                    .strip_prefix("refs/heads/ruagent/")
                    .unwrap_or(&checkout.branch);
                format!("  [worktree ruagent/{}]", &short[..8.min(short.len())])
            })
            .unwrap_or_default();
        println!(
            "{}  {:?}  {}  {}{}{}",
            session.id.chars().take(8).collect::<String>(),
            session.status,
            listed_at,
            session.title,
            if args.iter().any(|arg| arg == "--all") {
                format!("  [{}]", session.git_root)
            } else {
                String::new()
            },
            isolation
        );
    }
}

async fn handle_session_command(
    args: &[String],
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    _cwd: &Path,
) -> io::Result<bool> {
    let Some(command) = args.first().map(String::as_str) else {
        return Ok(false);
    };
    match command {
        "sessions" => {
            let listed = if args.iter().any(|arg| arg == "--all") {
                index_before_listing(paths, None)?;
                crate::session::list_all_timed(paths, args.iter().any(|arg| arg == "--archived"))?
            } else {
                index_before_listing(paths, Some(&project.key))?;
                crate::session::list_timed(
                    paths,
                    project,
                    args.iter().any(|arg| arg == "--archived"),
                )?
            };
            print_session_list(listed, args);
            Ok(true)
        }
        "search" => {
            let query = args.get(1..).unwrap_or_default().join(" ");
            if query.trim().is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "usage: ruagent search <text>",
                ));
            }
            for session in crate::session::search(paths, project, &query)? {
                println!("{}  {}", session.id, session.title);
            }
            Ok(true)
        }
        "tag" => {
            let id = args.get(1).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "usage: ruagent tag <id> add|remove <tag>",
                )
            })?;
            let metadata = resolve_session_prefix(paths, project, id)?;
            let add = match args.get(2).map(String::as_str) {
                Some("add") => true,
                Some("remove") => false,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "tag action must be add or remove",
                    ));
                }
            };
            let tag = args.get(3).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "tag name is required")
            })?;
            crate::session::set_tag(paths, project, &metadata.id, tag, add)?;
            Ok(true)
        }
        "branch" | "fork" => {
            let rest = &args[1..];
            let worktree = rest.iter().any(|arg| arg == "--worktree");
            let positional: Vec<&String> = rest
                .iter()
                .filter(|arg| arg.as_str() != "--worktree")
                .collect();
            let source = resolve_session_prefix(
                paths,
                project,
                positional.first().copied().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "usage: ruagent fork <id> [--worktree] [title]   (branch is an alias for a plain fork)",
                    )
                })?,
            )?;
            // Only unmanaged sources: a daemon-hosted session must be
            // forked through the desktop, or closed first.
            let title = positional.get(1).map(|value| value.as_str());
            let target = if worktree && command == "fork" {
                crate::session::ForkTarget::Worktree
            } else {
                crate::session::ForkTarget::MainDirectory
            };
            let forked = crate::session::cli_fork::fork_unmanaged(
                paths, project, &source.id, title, target,
            )?;
            // The legacy `branch` alias keeps its original output — it
            // is the same operation as `fork`, the wording stays stable.
            let verb = if command == "branch" {
                "branch"
            } else {
                "fork"
            };
            println!(
                "Created stopped {} {} from {}",
                verb, forked.metadata.id, source.id
            );
            if let Some(checkout) = &forked.checkout {
                println!(
                    "  isolated checkout: branch {} at {}",
                    checkout.branch, checkout.base
                );
            }
            Ok(true)
        }
        "export" => {
            let source = resolve_session_prefix(
                paths,
                project,
                args.get(1).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "usage: ruagent export <id> <file>",
                    )
                })?,
            )?;
            let destination = args.get(2).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "export file is required")
            })?;
            crate::session::export(paths, project, &source.id, Path::new(destination))?;
            Ok(true)
        }
        "import" => {
            let source = args.get(1).ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "usage: ruagent import <file>")
            })?;
            let imported = crate::session::import(paths, project, _cwd, Path::new(source))?;
            println!("Imported session {}", imported.id);
            Ok(true)
        }
        "audit" | "replay" => {
            let session = resolve_session_prefix(
                paths,
                project,
                args.get(1).ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("usage: ruagent {command} <id>"),
                    )
                })?,
            )?;
            let records = crate::session::event_records(paths, project, &session.id)?;
            if command == "replay" {
                println!(
                    "Read-only replay of {} records; model calls and tools will not run again.",
                    records.len()
                );
            }
            for (index, record) in records.iter().enumerate() {
                println!(
                    "{:04} {}",
                    index + 1,
                    serde_json::to_string(record).map_err(io::Error::other)?
                );
            }
            Ok(true)
        }
        "delete" | "rename" | "archive" => {
            let id = args.get(1).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("usage: ruagent {command} <session-id>"),
                )
            })?;
            let metadata = resolve_session_prefix(paths, project, id)?;
            match command {
                "rename" => {
                    let (guard, _recovery) = crate::session::acquire(paths, project, &metadata.id)?;
                    let new_title = args.get(2).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "usage: ruagent rename <id> <title>",
                        )
                    })?;
                    crate::session::rename_locked(paths, project, &metadata.id, &guard, new_title)?;
                }
                "archive" => {
                    let (guard, _recovery) = crate::session::acquire(paths, project, &metadata.id)?;
                    crate::session::archive_locked(paths, project, &metadata.id, &guard)?;
                }
                "delete" => {
                    cli_delete_session(paths, project, &metadata.id)?;
                }
                _ => unreachable!(),
            }
            Ok(true)
        }
        "migrate" => migrate_command(args, paths, project).await.map(|()| true),
        _ => Ok(false),
    }
}

async fn migrate_command(
    args: &[String],
    paths: &RuagentPaths,
    current: &ProjectIdentity,
) -> io::Result<()> {
    let automatic = args.get(1).map(String::as_str) == Some("--auto");
    let old_path = if args.get(1).map(String::as_str) == Some("--from") {
        args.get(2)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "usage: ruagent migrate --from <old-path>",
                )
            })?
            .clone()
    } else if args.get(1).map(String::as_str) == Some("--auto") {
        if !io::stdin().is_terminal() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "migrate --auto requires an interactive terminal for candidate selection",
            ));
        }
        let mut candidates = crate::session::list_all(paths, true)?
            .into_iter()
            .map(|metadata| metadata.git_root)
            .filter(|root| root.as_str() != current.root.to_string_lossy().as_ref())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no previous project paths with sessions were found",
            ));
        }
        for (index, path) in candidates.iter().enumerate() {
            println!("{}. {}", index + 1, path);
        }
        println!("Choose the exact previous project number:");
        let mut choice = String::new();
        io::stdin().read_line(&mut choice)?;
        let index = choice
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|value| value.checked_sub(1))
            .filter(|value| *value < candidates.len())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "candidate number is invalid")
            })?;
        let selected = candidates.swap_remove(index);
        println!(
            "Migrate sessions from {selected} to {}? Type `migrate` to confirm:",
            current.root.display()
        );
        let mut confirmation = String::new();
        io::stdin().read_line(&mut confirmation)?;
        if confirmation.trim() != "migrate" {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "migration was not confirmed",
            ));
        }
        selected
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: ruagent migrate --from <old-path> | --auto",
        ));
    };
    let old_root = Path::new(&old_path);
    crate::session::checkout::refuse_managed(paths, old_root)?;
    let old = if automatic {
        ProjectIdentity::from_historical_root(old_root)?
    } else if old_root.exists() {
        ProjectIdentity::discover(old_root).await?
    } else {
        ProjectIdentity::from_historical_root(old_root)?
    };
    let count = crate::session::migrate_from(paths, &old, current)?;
    println!(
        "Migrated {count} sessions. Worker task records remain in the source project's tasks directory."
    );
    Ok(())
}

fn session_prompt(args: &[String]) -> Option<String> {
    match args.first().map(String::as_str) {
        Some("new") => args
            .get(1..)
            .filter(|rest| !rest.is_empty())
            .map(|rest| rest.join(" ")),
        Some("resume") => None,
        Some("--session") => args
            .get(2..)
            .filter(|rest| !rest.is_empty())
            .map(|rest| rest.join(" ")),
        Some("sessions" | "delete" | "rename" | "archive" | "migrate" | "config") => None,
        Some(_) => Some(args.join(" ")),
        None => None,
    }
}

fn choose_session(sessions: &[crate::session::SessionMetadata]) -> io::Result<Option<usize>> {
    if sessions.is_empty() {
        return Ok(None);
    }
    if !io::stdin().is_terminal() {
        return Ok(Some(0));
    }
    if sessions.len() == 1 {
        println!("Continue '{}' ? [Y/n]", sessions[0].title);
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        return Ok(
            (!matches!(answer.trim().to_ascii_lowercase().as_str(), "n" | "no")).then_some(0),
        );
    }
    use crossterm::event::{self, Event, KeyCode, KeyEventKind};
    crossterm::terminal::enable_raw_mode()?;
    let result = (|| -> io::Result<Option<usize>> {
        let mut selected = 0usize;
        loop {
            print!("\r\x1b[2KSelect session (Up/Down, Enter): ");
            for (index, item) in sessions.iter().enumerate() {
                if index > 0 {
                    print!(" | ");
                }
                if index == selected {
                    print!("▶ ");
                }
                print!(
                    "{} [{}]",
                    item.title,
                    item.id.chars().take(8).collect::<String>()
                );
            }
            use std::io::Write;
            io::stdout().flush()?;
            if let Event::Key(key) = event::read()? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                match key.code {
                    KeyCode::Up => selected = selected.saturating_sub(1),
                    KeyCode::Down => selected = (selected + 1).min(sessions.len() - 1),
                    KeyCode::Enter => return Ok(Some(selected)),
                    KeyCode::Esc => return Ok(None),
                    _ => {}
                }
            }
        }
    })();
    crossterm::terminal::disable_raw_mode()?;
    println!();
    result
}

/// A locked session, its loaded context when resumed, the recovery the
/// resume performed, and the prompt to send.
type SelectedSession = (
    crate::session::SessionMetadata,
    crate::session::SessionGuard,
    Option<crate::context::ContextState>,
    Option<crate::context::journal::WriterState>,
    Option<crate::session::SessionRecovery>,
    Option<String>,
);

fn select_or_create_session(
    args: &[String],
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    cwd: &Path,
    model: &str,
) -> io::Result<Option<SelectedSession>> {
    let requested = if args.first().map(String::as_str) == Some("--session") {
        args.get(1).cloned()
    } else {
        None
    };
    let prompt = session_prompt(args);
    let sessions = crate::session::list(paths, project, false)?;
    let stopped = sessions
        .iter()
        .filter(|item| item.status == crate::session::SessionStatus::Stopped)
        .cloned()
        .collect::<Vec<_>>();
    let selected = if let Some(prefix) = requested {
        let found = sessions
            .into_iter()
            .filter(|item| item.id.starts_with(&prefix))
            .collect::<Vec<_>>();
        if found.len() != 1 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "session id prefix `{prefix}` matches {} sessions",
                    found.len()
                ),
            ));
        }
        Some(found.into_iter().next().unwrap())
    } else if args.first().map(String::as_str) == Some("resume") {
        Some(stopped.first().cloned().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "there is no stopped session to resume",
            )
        })?)
    } else if args.is_empty() {
        choose_session(&stopped)?.map(|index| stopped[index].clone())
    } else {
        None
    };
    let (metadata, guard, context, context_writer, recovery) = if let Some(metadata) = selected {
        let (guard, acquire) = crate::session::acquire(paths, project, &metadata.id)?;
        // Re-read under the lock. The open cwd is one fact per schema:
        // a v1 session resumes in the CURRENT invocation directory (the
        // cwd tools and the runtime run in — metadata is updated to it
        // by `mark_resumed`), an isolated session only at its verified
        // checkout, never at the invoking directory.
        let metadata = crate::session::load(paths, project, &metadata.id)?;
        let open_cwd = if metadata.checkout.is_some() {
            crate::session::checkout_cwd(paths, project, &metadata)?
        } else {
            cwd.to_path_buf()
        };
        let resumed =
            crate::session::mark_resumed(paths, project, metadata, &guard, &acquire, &open_cwd)?;
        (
            resumed.metadata,
            guard,
            Some(resumed.context),
            resumed.context_writer,
            Some(resumed.recovery),
        )
    } else {
        let title = prompt
            .as_deref()
            .unwrap_or("")
            .split_whitespace()
            .take(8)
            .collect::<Vec<_>>()
            .join(" ");
        let (metadata, guard) = crate::session::create(
            paths,
            project,
            cwd,
            model,
            &title,
            &uuid::Uuid::new_v4().to_string(),
            None,
        )?;
        (metadata, guard, None, None, None)
    };
    Ok(Some((
        metadata,
        guard,
        context,
        context_writer,
        recovery,
        prompt,
    )))
}

fn application_args(args: &[String]) -> Vec<String> {
    let mut result = Vec::new();
    let mut index = 0;
    while index < args.len() {
        if [
            "--model",
            "--max-steps",
            "--request-timeout",
            "--worker-timeout",
            "--trace-file",
        ]
        .contains(&args[index].as_str())
        {
            index += 2;
        } else if args[index] == "--standalone" {
            // `--standalone` is a mode flag, never prompt text: it is
            // stripped HERE at the CLI boundary so neither the client
            // nor the standalone path can turn it into a user message
            // (review blocker 5: a bare `ruagent --standalone` sent the
            // flag itself as the first turn).
            index += 1;
        } else {
            result.push(args[index].clone());
            index += 1;
        }
    }
    result
}

/// The TUI launch decision, separated from both runners (M4 §5.2):
/// `Client` — connect succeeded, run the client TUI with this host and
/// prompt; `Standalone` — fall through to the local bootstrap (either
/// the client mode never applied or the connect-phase failure met a
/// genuinely dead daemon); `Exit` — the decision itself already
/// reported and ends the process with Ok (bad prefix, nothing to
/// resume, non-connect-phase failure).
pub(crate) enum LaunchMode<H> {
    Client { host: H, prompt: Option<String> },
    Standalone,
    Exit,
}

/// The read-only inputs of one launch decision (M4 final review
/// round-2 blocker 6): the CLI facts, the discovered project context
/// and the terminal probe, borrowed for the decision's duration. One
/// struct replaces the `too_many_arguments` exemption with an honest
/// parameter list — the probes and the connect closure stay separate
/// parameters because they are behavior, not facts.
pub(crate) struct TuiLaunchInput<'a> {
    pub(crate) command_args: &'a [String],
    pub(crate) raw_args: &'a [String],
    pub(crate) paths: &'a RuagentPaths,
    pub(crate) project: &'a ProjectIdentity,
    pub(crate) current_directory: &'a Path,
    pub(crate) registry: &'a crate::config::ModelRegistry,
    pub(crate) current_identity: &'a crate::config::ModelIdentity,
    pub(crate) tui_available: bool,
}

/// One client-mode launch decision (M4 §5.2). Every input the decision
/// reads is a parameter — the terminal/daemon probes and the connect
/// itself included — so the three outcomes are unit-testable without a
/// daemon, while production passes the real probes verbatim. The
/// connect closure reports `(is_connect_phase, error)` because only
/// the connect phase may ever fall back (§10.3: client-mode selection
/// is sticky once made; a session-phase failure may have been admitted
/// server-side and is surfaced instead of shadowed by a second local
/// session).
pub(crate) fn tui_launch_mode<H, E: std::fmt::Display>(
    input: &TuiLaunchInput<'_>,
    daemon_reachable: impl Fn() -> bool,
    connect: impl FnOnce(
        crate::tui::RemoteSession,
        &Path,
        Option<String>,
        crate::config::ModelRegistry,
        crate::config::ModelIdentity,
        Option<crate::protocol::SessionOverrides>,
        Option<crate::protocol::DraftModelSelection>,
    ) -> Result<H, (bool, E)>,
) -> io::Result<LaunchMode<H>> {
    if !input.tui_available
        || input.raw_args.iter().any(|arg| arg == "--standalone")
        || !daemon_reachable()
    {
        return Ok(LaunchMode::Standalone);
    }
    let prompt = session_prompt(input.command_args);
    let resume = input.command_args.first().map(String::as_str) == Some("resume");
    let wanted = if input.command_args.first().map(String::as_str) == Some("--session") {
        input.command_args.get(1).cloned()
    } else {
        None
    };
    let mut session_id = None;
    if resume || wanted.is_some() {
        let sessions = crate::session::list(input.paths, input.project, false)?;
        let stopped: Vec<_> = sessions
            .iter()
            .filter(|item| item.status == crate::session::SessionStatus::Stopped)
            .collect();
        let found = if let Some(prefix) = &wanted {
            let found: Vec<_> = sessions
                .iter()
                .filter(|item| item.id.starts_with(prefix.as_str()))
                .collect();
            if found.len() != 1 {
                eprintln!(
                    "session id prefix `{prefix}` matches {} sessions",
                    found.len()
                );
                return Ok(LaunchMode::Exit);
            }
            Some(found[0].id.clone())
        } else {
            stopped.first().map(|item| item.id.clone())
        };
        if resume && found.is_none() {
            eprintln!("there is no stopped session to resume");
            return Ok(LaunchMode::Exit);
        }
        session_id = found;
    }
    let overrides = crate::protocol::SessionOverrides {
        max_steps: input
            .raw_args
            .windows(2)
            .find(|pair| pair[0] == "--max-steps")
            .and_then(|pair| pair[1].parse().ok()),
        request_timeout_secs: input
            .raw_args
            .windows(2)
            .find(|pair| pair[0] == "--request-timeout")
            .and_then(|pair| pair[1].parse().ok()),
        worker_timeout_secs: input
            .raw_args
            .windows(2)
            .find(|pair| pair[0] == "--worker-timeout")
            .and_then(|pair| pair[1].parse().ok()),
        trace_file_path: input
            .raw_args
            .windows(2)
            .find(|pair| pair[0] == "--trace-file")
            .map(|pair| pair[1].clone()),
    };
    let has_overrides = overrides.max_steps.is_some()
        || overrides.request_timeout_secs.is_some()
        || overrides.worker_timeout_secs.is_some()
        || overrides.trace_file_path.is_some();
    let session = match session_id {
        Some(session_id) => crate::tui::RemoteSession::Open {
            project_key: input.project.key.clone(),
            session_id,
        },
        None => crate::tui::RemoteSession::Create,
    };
    // The CLI `--model` selection rides `session/create.model` — the
    // daemon resolves it against the project's own registry; nothing
    // is silently dropped (T2).
    let model = crate::protocol::DraftModelSelection {
        provider_id: input.current_identity.provider_id.clone(),
        model_id: input.current_identity.model_id.clone(),
        effort: input.current_identity.effort.clone(),
    };
    match connect(
        session,
        input.current_directory,
        Some(input.project.key.clone()),
        input.registry.clone(),
        input.current_identity.clone(),
        has_overrides.then_some(overrides),
        Some(model),
    ) {
        Ok(host) => Ok(LaunchMode::Client { host, prompt }),
        Err((is_connect_phase, error)) => {
            // Client-mode selection is sticky once made (§10.3: no
            // implicit switch): fallback only when the failure is
            // connect-phase AND the daemon is genuinely unreachable
            // now — a session/open or later failure may have been
            // admitted; surfacing it beats spawning a second local
            // session over an unknown outcome.
            if is_connect_phase && !daemon_reachable() {
                eprintln!("[daemon] {error} · 后台不可达，退回本地模式");
                Ok(LaunchMode::Standalone)
            } else {
                eprintln!("[daemon] {error}");
                Ok(LaunchMode::Exit)
            }
        }
    }
}

pub async fn run() -> io::Result<()> {
    let raw_args = std::env::args().skip(1).collect::<Vec<_>>();
    // The app-server hosts sessions of any project; it is recognized before
    // the working directory is read or a project is discovered.
    if raw_args.first().map(String::as_str) == Some("app-server") {
        return crate::app_server::run(&raw_args[1..]).await;
    }
    // The daemon likewise runs before project discovery.
    if raw_args.first().map(String::as_str) == Some("daemon") {
        return crate::daemon::run(&raw_args[1..]).await;
    }
    let command_args = application_args(&raw_args);
    let current_directory = std::env::current_dir()?;
    let paths = RuagentPaths::discover()?;
    if command_args.first().map(String::as_str) == Some("sessions")
        && command_args.iter().any(|arg| arg == "--all")
    {
        index_before_listing(&paths, None)?;
        let listed = crate::session::list_all_timed(
            &paths,
            command_args.iter().any(|arg| arg == "--archived"),
        )?;
        print_session_list(listed, &command_args);
        return Ok(());
    }
    if let Err(error) = crate::session::checkout::refuse_managed(&paths, &current_directory) {
        eprintln!("[managed checkout] {error}");
        return Ok(());
    }
    let project = match ProjectIdentity::discover(&current_directory).await {
        Ok(project) => project,
        Err(error) => {
            eprintln!("[project discovery] {}", error);
            return Ok(());
        }
    };
    if crate::memory::commands::handle(&command_args, &paths, &project)? {
        return Ok(());
    }
    if command_args.first().map(String::as_str) == Some("memory")
        && command_args.get(1).map(String::as_str) == Some("dream")
    {
        // `ruagent memory dream` (§3.5): a pure daemon operation — it
        // neither reads nor needs the client model configuration, so a
        // broken config.toml must not stop it, and it is validated
        // strictly: extra words are an error, never an ignored tail.
        // Every failure returns non-zero; nothing enqueues silently.
        if command_args.len() != 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "用法：ruagent memory dream —— 不接受额外参数",
            ));
        }
        let socket = crate::tui::daemon_socket();
        let (client, _inbox) =
            crate::daemon::client::DaemonClient::connect_at(&socket).map_err(io::Error::other)?;
        client
            .initialize(
                serde_json::json!({"name": "ruagent-cli", "version": env!("CARGO_PKG_VERSION")}),
            )
            .map_err(io::Error::other)?;
        let result = client
            .request("dream/run", serde_json::json!({"projectKey": project.key}))
            .map_err(|error| io::Error::other(error.to_string()))?;
        client.shutdown();
        let word = match result["result"].as_str() {
            Some("started") => "已开始",
            Some("queued") => "已排队",
            other => {
                return Err(io::Error::other(format!(
                    "做梦请求返回了无法识别的结果：{other:?}"
                )));
            }
        };
        println!("做梦请求{word}。后台运行，进度见桌面做梦页或 /memory dream 后的状态。");
        return Ok(());
    }
    if handle_session_command(&command_args, &paths, &project, &current_directory).await? {
        return Ok(());
    }

    let config = match AppConfig::load(
        &paths.root().join("config.toml"),
        &project.root.join(".ruagent/config.toml"),
        &raw_args,
    ) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("[application configuration] {}", error);

            return Ok(());
        }
    };
    if handle_worker_command_line(&command_args, &paths, &project, &current_directory, &config)
        .await?
    {
        return Ok(());
    }
    let registry = &config.registry;
    if command_args.first().map(String::as_str) == Some("config") {
        println!("Effective configuration sources:");
        for source in &config.sources {
            println!("  {source}");
        }
        let selected_model = raw_args
            .windows(2)
            .rfind(|pair| pair[0] == "--model")
            .map(|pair| pair[1].clone())
            .unwrap_or_else(|| config.model_selection.clone());
        println!("Selected model: {selected_model}");
        println!(
            "Default worker: {}",
            config
                .workers
                .default_profile
                .as_deref()
                .unwrap_or("none configured")
        );
        println!(
            "Model request timeout: {} seconds",
            config.model_request_timeout.as_secs()
        );
        println!(
            "Worker run timeout: {} seconds",
            config.worker_run_timeout.as_secs()
        );
        println!("Maximum agent steps: {}", config.max_agent_steps);
        println!(
            "Trace file: {}",
            config
                .trace_file_path
                .as_deref()
                .unwrap_or("未配置：按会话写入 sessions/<session-id>/trace.jsonl")
        );
        return Ok(());
    }
    let selected_model = raw_args
        .windows(2)
        .rfind(|pair| pair[0] == "--model")
        .map(|pair| pair[1].as_str())
        .unwrap_or(config.model_selection.as_str());
    let (provider_id, model_id) = selected_model.split_once('/').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "model must use provider/model syntax",
        )
    })?;
    let (model_config, current_identity) = registry
        .resolve_model(provider_id, model_id)
        .map_err(io::Error::other)?;
    // Client mode (plan §10.3): the daemon owns the session when its
    // socket answers. `--standalone` keeps the old self-hosted path.
    // The launch DECISION — whether the client mode applies at all,
    // what the connect outcome means — is separated from both runners
    // (M4 §5.2): `tui_launch_mode` returns Client/Standalone/Exit and
    // this shell only executes it.
    let launch_input = TuiLaunchInput {
        command_args: &command_args,
        raw_args: &raw_args,
        paths: &paths,
        project: &project,
        current_directory: &current_directory,
        registry,
        current_identity: &current_identity,
        tui_available: crate::tui::available(),
    };
    let launch = tui_launch_mode(
        &launch_input,
        crate::tui::daemon_reachable,
        |session, cwd, key, registry, identity, overrides, model| {
            crate::tui::RemoteHost::connect(session, cwd, key, registry, identity, overrides, model)
                .map_err(|error| (error.is_connect_phase(), error.to_string()))
        },
    );
    match launch? {
        LaunchMode::Client { host, prompt } => {
            return crate::tui::run(host, prompt, crate::tui::TuiOptions::from(&config.tui)).await;
        }
        LaunchMode::Exit => return Ok(()),
        LaunchMode::Standalone => {}
    }
    let (
        session_metadata,
        session_guard,
        session_context,
        session_context_writer,
        recovery,
        initial_prompt,
    ) = match select_or_create_session(
        &command_args,
        &paths,
        &project,
        &current_directory,
        &current_identity.display_with_effort(),
    )? {
        Some(session) => session,
        None => return Ok(()),
    };
    // v2 sessions run in their verified checkout: last_cwd IS the
    // checkout path (an invariant checked by validate_metadata), and
    // `mark_resumed` already required canonical equality. Passing the
    // invoking directory would silently run tools and workers in the
    // main directory while the lease claims the checkout — a lease/cwd
    // mismatch. v1 sessions are unaffected: their last_cwd is the
    // invoking directory unless they were created in a subdirectory.
    let runtime_cwd = if session_metadata.checkout.is_some() {
        std::path::PathBuf::from(&session_metadata.last_cwd)
    } else {
        current_directory.clone()
    };
    // The terminal-local [tui] options must be captured before `config`
    // moves into the session — client, standalone and the daemon-fallback
    // path all converge on the standalone runner below.
    let tui_options = crate::tui::TuiOptions::from(&config.tui);
    let session = crate::host::OpenSession {
        paths: paths.clone(),
        project: project.clone(),
        config,
        model_config,
        identity: current_identity.clone(),
        metadata: session_metadata,
        guard: session_guard,
        context: session_context,
        context_writer: session_context_writer,
        recovery,
    };
    let runtime =
        match crate::host::open_session_runtime(session, &runtime_cwd, !crate::tui::available()) {
            Ok(runtime) => runtime,
            Err(crate::host::BootstrapError::Reported { label, message }) => {
                eprintln!("[{label}] {message}");
                return Ok(());
            }
            Err(crate::host::BootstrapError::Io(error)) => return Err(error),
        };

    if crate::tui::available() {
        let host = crate::host::SessionHost::start(runtime);
        let local = host.clone();
        let host: std::sync::Arc<dyn crate::tui::TuiHost> = std::sync::Arc::new(host);
        let result = crate::tui::run(host, initial_prompt, tui_options).await;
        local.close().await?;
        return result;
    }
    run_text_repl(runtime, initial_prompt, current_identity).await
}

/// The non-TTY text console (M4 §5.2): one optional one-shot prompt,
/// then the interactive line loop with its slash commands — `/clear`,
/// `/effort`, `/model`, `/trace` — each exactly as the inline version
/// behaved, error presentation included. Ends with the transcript
/// print and the session guard stop.
async fn run_text_repl(
    runtime: crate::host::SessionRuntime,
    initial_prompt: Option<String>,
    mut current_identity: crate::config::ModelIdentity,
) -> io::Result<()> {
    let crate::host::SessionRuntime {
        guard: session_guard,
        registry,
        mut model,
        tools,
        mut history,
        trace: jsonl_event_sink,
        trace_file_path,
        context,
        worker_events,
        run_id,
        max_steps: max_agent_steps,
        model_timeout: model_request_timeout,
        ..
    } = runtime;
    let registry = &registry;
    let mut input_buffer = String::new();
    // The console reads stdin itself and has no stop control.
    let never_stop = crate::stop_gate::StopGate::new();
    let abandon =
        crate::stop_gate::AbandonRegistry::global().slot(&runtime.project.key, &runtime.session_id);
    drop(worker_events);
    let mut event_sink = FanoutEventSink::new(ConsoleEventSink, jsonl_event_sink);
    if let Some(prompt) = initial_prompt {
        let result = run_agent(
            &mut model,
            &tools,
            &mut event_sink,
            &run_id,
            create_text_message(Role::User, &prompt),
            &mut history,
            TurnControl {
                turn_id: next_turn_id(),
                max_steps: max_agent_steps,
                stop: &never_stop,
                abandon: &abandon,
                input_origin: crate::context::Origin::UserInput,
            },
        )
        .await;
        if let Err(error) = result {
            session_guard.stop()?;
            return Err(io::Error::other(error.to_string()));
        }
        println!("stored message:{}", history.len());
    }

    loop {
        println!(
            "please enter the message, /clear, /model, /effort (list), /effort <value|number>, \
         /trace <turn_id>, \
         /trace <run_id> <turn_id>, or exit"
        );
        match read_input(&mut input_buffer) {
            Ok(0) => {
                println!("input closed.");
                break;
            }
            Ok(_) => {}
            Err(error) => {
                eprintln!("failed to read line: {}", error);

                break;
            }
        }

        let input = input_buffer.trim();

        if input == "exit" {
            println!("goodbye");
            break;
        }

        if input == "/clear" {
            match clear_conversation(&mut model, &mut history) {
                Ok(()) => println!("conversation cleared"),
                Err(error) => eprintln!("[context clear error] {}", error),
            }

            continue;
        }

        if input == "/effort" || input.starts_with("/effort ") {
            let options = match registry
                .effort_options(&current_identity.provider_id, &current_identity.model_id)
            {
                Ok(options) => options,
                Err(error) => {
                    eprintln!("[思考强度错误] {error}");
                    continue;
                }
            };
            if input == "/effort" {
                println!("当前模型及强度: {}", current_identity.display_with_effort());
                let configured_default = &registry.providers[&current_identity.provider_id]
                    .models
                    .iter()
                    .find(|spec| spec.id == current_identity.model_id)
                    .expect("effort options resolved the model")
                    .default_effort;
                for (index, effort) in options.iter().enumerate() {
                    println!(
                        "  {}. {}{}{}",
                        index + 1,
                        effort.as_deref().unwrap_or("未指定（供应商默认）"),
                        if effort == &current_identity.effort {
                            " [当前]"
                        } else {
                            ""
                        },
                        if effort == configured_default {
                            " [模型配置默认]"
                        } else {
                            ""
                        }
                    );
                }
                println!(
                    "使用 /effort <value> 或 /effort <编号>；使用 /effort default 恢复未指定。任务完成后可以选择强度。"
                );
                continue;
            }
            let argument = input
                .strip_prefix("/effort ")
                .expect("effort command prefix")
                .trim();
            let selected = match effort_argument(argument, &options) {
                Ok(effort) => effort,
                Err(error) => {
                    eprintln!("[思考强度错误] {error}");
                    continue;
                }
            };
            match crate::model::switch_effort(
                &mut model,
                registry,
                &current_identity,
                selected,
                context.clone(),
                model_request_timeout,
            ) {
                Ok(identity) => {
                    current_identity = identity;
                    println!("已选择 {}", current_identity.display_with_effort());
                }
                Err(error) => eprintln!("[思考强度错误] {error}"),
            }
            continue;
        }

        if input == "/model" {
            println!("当前模型: {}", current_identity.display_with_effort());
            for option in registry.list_models() {
                let current = option.provider_id == current_identity.provider_id
                    && option.model_id == current_identity.model_id;
                println!(
                    "  {}/{}: {}{} (context {}, output {})",
                    option.provider_id,
                    option.model_id,
                    option.name,
                    if current { " [当前]" } else { "" },
                    option.context_window,
                    option.max_output_tokens
                );
            }
            println!("使用 /model <provider> <model_id> 切换");
            continue;
        }
        if let Some(arguments) = input.strip_prefix("/model ") {
            let parts: Vec<_> = arguments.split_whitespace().collect();
            if let [provider_id, model_id] = parts.as_slice() {
                let impact = match registry.resolve_model(provider_id, model_id) {
                    Ok((config, _)) => {
                        match crate::model::validate_target_projection(&context, config.api) {
                            Ok(impact) => impact,
                            Err(error) => {
                                eprintln!("[切换失败] {error}");
                                continue;
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!("[切换失败] {error}");
                        continue;
                    }
                };
                if impact.has_warnings() {
                    if impact.hidden_thinking > 0 {
                        println!(
                            "警告：{} 条 thinking 内容不会发送给目标模型。",
                            impact.hidden_thinking
                        );
                    }
                    if impact.hidden_reasoning > 0 {
                        println!(
                            "警告：{} 条 reasoning 内容不会发送给目标模型。",
                            impact.hidden_reasoning
                        );
                    }
                    println!("canonical 对话记录会保留。输入 yes 确认切换：");
                    let mut confirmation = String::new();
                    if read_input(&mut confirmation)? == 0 || confirmation.trim() != "yes" {
                        println!("已取消切换");
                        continue;
                    }
                }
                match switch_model(
                    &mut model,
                    registry,
                    provider_id,
                    model_id,
                    context.clone(),
                    model_request_timeout,
                ) {
                    Ok((identity, _)) => {
                        current_identity = identity;
                        println!("已切换到 {}", current_identity.display_with_effort());
                    }
                    Err(error) => eprintln!("[切换失败] {error}"),
                }
            } else {
                eprintln!("[切换失败] 用法: /model <provider> <model_id>");
            }
            continue;
        }

        if input == "/trace" {
            println!("usage: /trace <turn_id> or /trace <run_id> <turn_id>");
            continue;
        }

        if let Some(arguments) = input.strip_prefix("/trace ") {
            let mut parts = arguments.split_whitespace();

            let first = parts.next();
            let second = parts.next();
            let extra = parts.next();

            let (requested_run_id, turn_id_text) = match (first, second, extra) {
                (Some(turn_id_text), None, None) => (run_id.as_str(), turn_id_text),
                (Some(requested_run_id), Some(turn_id_text), None) => {
                    (requested_run_id, turn_id_text)
                }
                _ => {
                    println!("usage: /trace <turn_id> or /trace <run_id> <turn_id>");
                    continue;
                }
            };

            let turn_id = match turn_id_text.parse::<u64>() {
                Ok(turn_id) => turn_id,
                Err(error) => {
                    eprintln!(
                        "[trace command error] invalid turn_id {:?}: {}",
                        turn_id_text, error
                    );
                    continue;
                }
            };

            print_turn_trace(&trace_file_path, requested_run_id, turn_id);
            continue;
        }

        let user_message = create_text_message(Role::User, input);

        if let Err(error) = run_agent(
            &mut model,
            &tools,
            &mut event_sink,
            &run_id,
            user_message,
            &mut history,
            TurnControl {
                turn_id: next_turn_id(),
                max_steps: max_agent_steps,
                stop: &never_stop,
                abandon: &abandon,
                input_origin: crate::context::Origin::UserInput,
            },
        )
        .await
        {
            eprintln!("agent error: {}", error);
        }

        println!("stored message:{}", history.len());
    }

    print_history(&history);
    session_guard.stop()
}

async fn handle_worker_command_line(
    args: &[String],
    paths: &RuagentPaths,
    project: &ProjectIdentity,
    cwd: &Path,
    config: &AppConfig,
) -> io::Result<bool> {
    if args.first().map(String::as_str) != Some("worker") {
        return Ok(false);
    }
    let (events, _receiver) = crate::worker::worker_event_channel(512);
    let store = WorkTaskStore::open(paths, project.clone(), None)?;
    let runtime = crate::worker::runtime::WorkerRuntime::default();
    let runner = Arc::new(WorkAgentRunner::new(
        config.workers.clone(),
        runtime,
        paths.root().into(),
        config.worker_run_timeout,
        store,
        create_run_id(),
        events,
    ));
    use crate::worker::backend::pi::PiOperation;
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: ruagent worker run <profile> <task-id> <prompt> | resume <source-task> <new-task-id> <prompt> | inspect <pi-task> | config <pi-task> <config-id> <value> | command <pi-task> /command [args] | import <profile> <native-session-id> [cwd] | recover <pi-claude-codex-generic-grok-or-antigravity-task>",
        )
    };
    let result = match args.get(1).map(String::as_str) {
        Some("run") if args.len() >= 5 => {
            use crate::tool::Tool;
            let workspace = Workspace::new(cwd).map_err(io::Error::other)?;
            WorkAgentTool::new(runner.clone(), workspace)
                .execute(
                    &serde_json::json!({
                        "worker_profile": args[2], "task_id": args[3], "prompt": args[4..].join(" ")
                    })
                    .to_string(),
                )
                .await
        }
        Some("resume") if args.len() >= 5 => {
            use crate::tool::Tool;
            ResumeWorkAgentTool::new(runner.clone())
                .execute(
                    &serde_json::json!({
                        "source_task_id": args[2], "task_id": args[3], "prompt": args[4..].join(" ")
                    })
                    .to_string(),
                )
                .await
        }
        // The recovered record serialized exactly as the pre-v8
        // recover_pi printed it (plan §4.9 CLI contract).
        Some("recover") if args.len() == 3 => runner.recover(&args[2]).and_then(|record| {
            serde_json::to_string(&record)
                .map_err(|error| crate::tool::ToolError::Execution(error.to_string()))
        }),
        Some("inspect") if args.len() == 3 => {
            runner.manage_pi(&args[2], PiOperation::Inspect).await
        }
        Some("config") if args.len() == 5 => {
            runner
                .manage_pi(
                    &args[2],
                    PiOperation::Configure {
                        config_id: args[3].clone(),
                        value: args[4].clone(),
                    },
                )
                .await
        }
        Some("command") if args.len() >= 4 => {
            runner
                .manage_pi(
                    &args[2],
                    PiOperation::Command {
                        command: args[3..].join(" "),
                    },
                )
                .await
        }
        Some("import") if (4..=5).contains(&args.len()) => {
            runner
                .import_pi(
                    &args[2],
                    &args[3],
                    args.get(4).map(Path::new).unwrap_or(cwd),
                )
                .await
        }
        _ => return Err(invalid()),
    };
    let result = result.map_err(io::Error::other)?;
    println!("{result}");
    Ok(true)
}

/// The CLI delete flow (§2.5): inspect, display the report, ask once —
/// `[y/N]` for plain/ready/proven-dirty sessions, a three-way choice for
/// unproven branches — and confirm bound to the digest. The lock is never
/// held while the user reads or types: inspection and confirmation are
/// separate kernel calls.
fn cli_delete_session(paths: &RuagentPaths, project: &ProjectIdentity, id: &str) -> io::Result<()> {
    use crate::session::{DeleteBranchChoice, DeleteError, DeleteReportKind, DeleteRequest};
    let inspected = crate::session::delete(paths, project, id, DeleteRequest::Inspect)
        .map_err(delete_error_io)?;
    let Some(report) = inspected.report else {
        return Err(io::Error::other("inspection returned no report"));
    };
    print_delete_report(&report);
    let isolated = report.checkout.is_some();
    // The confirmation question depends on the report kind.
    let unproven = isolated
        && matches!(
            report.kind,
            DeleteReportKind::Unmerged | DeleteReportKind::Dirty
        )
        && report
            .checkout
            .as_ref()
            .is_some_and(|checkout| checkout.tip.is_some() && !checkout.proven);
    let branch_choice: Option<Option<DeleteBranchChoice>> = if unproven {
        println!("1) 只删目录和会话，保留分支  2) 连分支一起彻底删掉  3) 取消");
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        match answer.trim() {
            "1" => Some(Some(DeleteBranchChoice::Keep)),
            "2" => Some(Some(DeleteBranchChoice::Delete)),
            _ => {
                println!(" cancelled");
                return Ok(());
            }
        }
    } else {
        println!(
            "确认删除？丢弃覆盖该目录下所有未提交、已暂存和被忽略的文件，永久删除，没有隐藏备份。[y/N]"
        );
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        if answer.trim() == "y" {
            Some(None)
        } else {
            println!("cancelled");
            return Ok(());
        }
    };
    let Some(branch) = branch_choice else {
        return Ok(());
    };
    let digest = report.digest.clone().unwrap_or_default();
    let outcome = crate::session::delete(
        paths,
        project,
        id,
        DeleteRequest::Confirm { digest, branch },
    );
    match outcome {
        Ok(outcome) => {
            if outcome.deleted {
                println!("Deleted session {id}");
                if let Some(retained) = &outcome.retained_branch {
                    println!(
                        "分支保留：{}（tip {}）：{}",
                        retained.name,
                        retained.tip.as_deref().unwrap_or("未知"),
                        retained.reason
                    );
                    if let Some(tip) = &retained.tip {
                        println!(
                            "  彻底删除（仅当分支仍指向该提交时生效）：git -C {} update-ref --no-deref -d {} {}",
                            shell_quote_posix(&project.root.to_string_lossy()),
                            retained.name,
                            tip
                        );
                    }
                }
                if let Some(leftover) = &outcome.leftover {
                    println!("警告：会话已删除，但残留内容在 {leftover}");
                }
                for warning in &outcome.warnings {
                    println!("警告：{warning}");
                }
            }
            Ok(())
        }
        Err(DeleteError::ConfirmationRequired { report }) => {
            println!("状态在确认期间变化，未删除任何东西。最新报告：");
            print_delete_report(&report);
            Err(io::Error::other(
                "deletion was not confirmed against the latest state",
            ))
        }
        Err(error) => Err(delete_error_io(error)),
    }
}

/// POSIX single-quote escaping for one shell word: paths with spaces
/// or single quotes paste back as the literal path (the same rule the
/// Desktop delete notice uses).
pub(crate) fn shell_quote_posix(word: &str) -> String {
    format!("'{}'", word.replace('\'', "'\\''"))
}

fn delete_error_io(error: crate::session::DeleteError) -> io::Error {
    match error {
        crate::session::DeleteError::Io(error) => error,
        crate::session::DeleteError::ConfirmationRequired { .. } => {
            io::Error::other("deletion requires confirmation")
        }
        crate::session::DeleteError::InvalidParams(message) => {
            io::Error::new(io::ErrorKind::InvalidInput, message)
        }
    }
}

fn print_delete_report(report: &crate::session::DeleteReport) {
    println!(
        "会话《{}》：{}",
        report.title,
        match report.kind {
            crate::session::DeleteReportKind::Plain => "普通会话",
            crate::session::DeleteReportKind::Ready => "可以安全删除",
            crate::session::DeleteReportKind::Unmerged => "分支未证明已合入",
            crate::session::DeleteReportKind::Dirty => "检出有未提交内容",
        }
    );
    if let Some(checkout) = &report.checkout {
        println!(
            "  检出：{}（{}）分支 {}",
            if matches!(checkout.state, crate::session::DeleteCheckoutState::Present) {
                "存在"
            } else {
                "已不存在"
            },
            checkout.path,
            checkout.branch
        );
        match (&checkout.tip, &checkout.target) {
            (Some(tip), Some(target)) => println!(
                "  分支 tip {tip}，主目录 {} 在 {}{}",
                target.name,
                target.oid,
                checkout
                    .ahead
                    .map(|ahead| format!("，领先 {ahead} 个提交"))
                    .unwrap_or_default()
            ),
            (Some(tip), None) => println!("  分支 tip {tip}；主目录 detached，无合入目标"),
            (None, _) => println!("  分支已不存在"),
        }
        if checkout.proven {
            println!("  分支已证明合入主目录");
        } else if let Some(reason) = &checkout.unproven_reason {
            println!("  未证明合入：{reason}");
        }
        if checkout.dirty_total > 0 {
            println!("  未提交/未跟踪（共 {} 项）：", checkout.dirty_total);
            for entry in &checkout.dirty {
                println!("    {entry}");
            }
        }
        if checkout.ignored_total > 0 {
            println!(
                "  被忽略的内容（共 {} 项，删除时一并丢失）：",
                checkout.ignored_total
            );
            for entry in &checkout.ignored {
                println!("    {entry}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal launch-decision fixture: real project identity over a
    /// temp root, a one-model registry, no sessions — the three
    /// outcomes never touch the session list (no resume/--session).
    struct LaunchFixture {
        root: std::path::PathBuf,
        paths: RuagentPaths,
        project: ProjectIdentity,
        registry: crate::config::ModelRegistry,
        identity: crate::config::ModelIdentity,
    }

    impl LaunchFixture {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "ruagent-launch-{}-{}",
                tag,
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let paths = RuagentPaths::from_root_for_test(root.join("home"));
            let project = ProjectIdentity {
                root: root.clone(),
                key: "k-launch".into(),
                display_name: "launch".into(),
                is_git: false,
            };
            let registry = crate::config::ModelRegistry {
                default_provider: "p".into(),
                default_model: "m".into(),
                providers: Default::default(),
            };
            let identity = crate::config::ModelIdentity {
                provider_id: "p".into(),
                model_id: "m".into(),
                api: crate::config::ApiProtocol::Responses,
                effort: None,
            };
            Self {
                root,
                paths,
                project,
                registry,
                identity,
            }
        }

        fn decide<H, E: std::fmt::Display>(
            &self,
            reachable: impl Fn() -> bool,
            connect: impl FnOnce(
                crate::tui::RemoteSession,
                &Path,
                Option<String>,
                crate::config::ModelRegistry,
                crate::config::ModelIdentity,
                Option<crate::protocol::SessionOverrides>,
                Option<crate::protocol::DraftModelSelection>,
            ) -> Result<H, (bool, E)>,
        ) -> LaunchMode<H> {
            let input = TuiLaunchInput {
                command_args: &[],
                raw_args: &[],
                paths: &self.paths,
                project: &self.project,
                current_directory: &self.root,
                registry: &self.registry,
                current_identity: &self.identity,
                tui_available: true,
            };
            tui_launch_mode(&input, reachable, connect).expect("no io failure without sessions")
        }
    }

    impl Drop for LaunchFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    /// Case 1: the daemon answers and connect succeeds — the decision
    /// is Client with the host and the prompt, never a fallback.
    #[test]
    fn launch_mode_client_when_connect_succeeds() {
        let fixture = LaunchFixture::new("client");
        let mode = fixture.decide(
            || true,
            |_s, _c, _k, _r, _i, _o, _m| Ok::<_, (bool, String)>(42u32),
        );
        match mode {
            LaunchMode::Client { host, prompt } => {
                assert_eq!(host, 42);
                assert_eq!(prompt, None);
            }
            _ => panic!("a successful connect is Client"),
        }
    }

    /// Case 2: connect-phase failure AND the daemon is genuinely
    /// unreachable NOW — the honest fallback is Standalone. The probe
    /// sequence is a fact: reachable at the gate, unreachable at the
    /// failure check.
    #[test]
    fn launch_mode_standalone_only_for_connect_phase_with_dead_daemon() {
        let fixture = LaunchFixture::new("standalone");
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let reachable = {
            let calls = std::sync::Arc::clone(&calls);
            move || {
                // First probe (the gate): reachable; second probe (the
                // failure check): dead.
                calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 0
            }
        };
        let mode = fixture.decide(reachable, |_s, _c, _k, _r, _i, _o, _m| {
            Err::<u32, _>((true, "connect refused".to_owned()))
        });
        assert!(
            matches!(mode, LaunchMode::Standalone),
            "connect-phase failure with a dead daemon falls back"
        );
    }

    /// Case 3a/3b: any other failure — session phase, or connect phase
    /// with the daemon STILL reachable — is surfaced, never shadowed
    /// by a second local session: Exit.
    #[test]
    fn launch_mode_exit_for_session_phase_or_live_daemon() {
        let fixture = LaunchFixture::new("exit");
        // Session-phase failure: even with a dead daemon there is no
        // fallback — the outcome may have been admitted server-side.
        // Probe sequence: reachable at the gate, dead at the check.
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let reachable = {
            let calls = std::sync::Arc::clone(&calls);
            move || calls.fetch_add(1, std::sync::atomic::Ordering::AcqRel) == 0
        };
        let mode = fixture.decide(reachable, |_s, _c, _k, _r, _i, _o, _m| {
            Err::<u32, _>((false, "session/open refused".to_owned()))
        });
        assert!(
            matches!(mode, LaunchMode::Exit),
            "a session-phase failure never falls back"
        );
        // Connect-phase failure but the daemon is still reachable: the
        // failure is a fact about THIS connect, not about the daemon —
        // surfaced, not shadowed.
        let mode = fixture.decide(
            || true,
            |_s, _c, _k, _r, _i, _o, _m| Err::<u32, _>((true, "handshake refused".to_owned())),
        );
        assert!(
            matches!(mode, LaunchMode::Exit),
            "a connect failure with a live daemon is surfaced"
        );
    }

    /// The gate itself: no TUI, `--standalone`, or an unreachable
    /// daemon never even attempts a connect.
    #[test]
    fn launch_mode_gate_never_connects() {
        let fixture = LaunchFixture::new("gate");
        let mode = fixture.decide(
            || false,
            |_s, _c, _k, _r, _i, _o, _m| -> Result<u32, (bool, String)> {
                panic!("an unreachable daemon never reaches connect")
            },
        );
        assert!(matches!(mode, LaunchMode::Standalone));
    }
}
