use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
mod validation;
use self::validation::{
    TurnValidationState, validate_event_sequence, validate_model_lifecycle,
    validate_tool_lifecycle, validate_turn_lifecycle,
};
use crate::model::ModelUsage;
static NEXT_TURN_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_EVENT_SEQUENCE: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct AgentEvent {
    #[serde(default = "legacy_run_id")]
    pub(crate) run_id: String,
    #[serde(default)]
    pub(crate) sequence: u64,
    pub(crate) timestamp_ms: u64,
    pub(crate) turn_id: u64,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) step: Option<usize>,

    #[serde(flatten)]
    pub(crate) kind: AgentEventKind,
}

fn legacy_run_id() -> String {
    String::from("legacy")
}

/// Tool results longer than this are shown truncated — the live finish
/// preview and the history view share one cap so a row does not change
/// its content when history replaces it. The full text only ever lives
/// in context.json.
pub(crate) const TOOL_RESULT_PREVIEW_CHARS: usize = 4000;

/// The display preview of a tool call's output, carried in memory by
/// `ToolFinished` and over the wire by `tool/finished`. It is never part
/// of the persisted event record (`#[serde(skip)]` there): the durable
/// truth stays in context.json alone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolOutputPreview {
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

/// The exact display shape of `src/host/history.rs`: exactly 4000 chars
/// fit; a longer output is cut, marked, and the text carries the same
/// trailing ellipsis the history view has always shown — so the live
/// preview of a successful call and the history preview of the same
/// output are byte-identical, multibyte characters never split.
pub(crate) fn preview_tool_output(output: &str) -> ToolOutputPreview {
    let mut preview = output
        .chars()
        .take(TOOL_RESULT_PREVIEW_CHARS)
        .collect::<String>();
    let truncated = preview.len() < output.len();
    if truncated {
        preview.push('…');
    }
    ToolOutputPreview {
        truncated,
        text: preview,
    }
}
fn next_event_sequence() -> u64 {
    NEXT_EVENT_SEQUENCE.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum AgentEventKind {
    ContextStatusUpdated {
        report: serde_json::Value,
    },
    /// Legacy sessions contain these events; they must still deserialize.
    /// Nothing emits them anymore: compression commits in its tool step.
    CheckpointStateChanged {
        state: serde_json::Value,
    },
    BudgetBlocked {
        message: String,
    },
    TurnStarted {
        max_steps: usize,
    },

    StepStarted,
    ModelStarted {
        #[serde(default)]
        purpose: ModelCallPurpose,
    },
    ModelFinished {
        #[serde(default)]
        purpose: ModelCallPurpose,
        response_kind: ModelResponseKind,
        elapsed_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<ModelUsage>,
    },
    ModelFailed {
        #[serde(default)]
        purpose: ModelCallPurpose,
        elapsed_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response: Option<Box<crate::model::ResponseDiagnostic>>,
    },
    ToolProposed {
        call_id: String,
        tool_name: String,
        arguments_chars: usize,
        #[serde(default)]
        arguments_preview: String,
        #[serde(default)]
        arguments_truncated: bool,
    },
    ApprovalRequested {
        call_id: String,
        tool_name: String,
    },
    ApprovalResolved {
        call_id: String,
        tool_name: String,
        approved: bool,
    },
    ToolStarted {
        call_id: String,
        tool_name: String,
    },

    ToolFinished {
        call_id: String,
        tool_name: String,
        outcome: ToolOutcome,
        elapsed_ms: u64,
        output_chars: usize,
        /// In-memory only: skipped on serialize AND deserialize, so the
        /// trace files (`.agent_trace.jsonl`, the session mirror) never
        /// gain output text — they did not carry it before and must not
        /// now. It reaches clients through the hub's in-memory publish
        /// and the wire conversion alone.
        #[serde(skip)]
        output_preview: Option<ToolOutputPreview>,
    },
    TurnFinished {
        outcome: TurnOutcome,
        steps_used: usize,
        elapsed_ms: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ModelCallPurpose {
    #[default]
    AgentResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ModelResponseKind {
    FinalAnswer,
    Commentary,
    Refusal,
    ToolCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ToolOutcome {
    Succeeded,
    InvalidArguments,
    ExecutionFailed,
    UnknownTool,
    Denied,
    /// The user stopped the turn before this call ran; it was not executed.
    Stopped,
    /// The call was running when the stop arrived; it was left in the
    /// background, its output was not persisted.
    Abandoned,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TurnOutcome {
    Completed,
    Refused,
    ModelFailed,
    ContextFailed,
    StepLimitExceeded,
    StoppedByUser,
}

#[derive(Debug)]
pub(crate) enum TraceReadError {
    Read { path: PathBuf, message: String },
}

impl fmt::Display for TraceReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TraceReadError::Read { path, message } => {
                write!(
                    formatter,
                    "failed to read trace {}: {}",
                    path.display(),
                    message,
                )
            }
        }
    }
}

impl std::error::Error for TraceReadError {}

#[derive(Debug)]
pub(crate) enum TraceReadIssueKind {
    InvalidJson {
        message: String,
    },
    DuplicateSequence {
        sequence: u64,
    },
    OutOfOrderSequence {
        previous: u64,
        found: u64,
    },
    DuplicateTurnStarted,
    EventAfterTurnFinished,
    DuplicateModelStarted,
    ModelFinishedWithoutStart,
    ModelFailedWithoutStart,
    ModelStillInFlightAtTurnFinished,
    DuplicateToolProposed {
        call_id: String,
    },
    ApprovalRequestedWithoutProposal {
        call_id: String,
    },
    DuplicateApprovalRequested {
        call_id: String,
    },
    ApprovalResolvedWithoutRequest {
        call_id: String,
    },
    DuplicateApprovalResolved {
        call_id: String,
    },
    ToolStartedWithoutProposal {
        call_id: String,
    },
    DuplicateToolStarted {
        call_id: String,
    },
    ToolFinishedWithoutProposal {
        call_id: String,
    },
    DuplicateToolFinished {
        call_id: String,
    },
    ToolStillInFlightAtTurnFinished {
        call_id: String,
    },
    ToolNameMismatch {
        call_id: String,
        expected: String,
        found: String,
    },
    ToolStepMismatch {
        call_id: String,
        expected: Option<usize>,
        found: Option<usize>,
    },
}

impl fmt::Display for TraceReadIssueKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TraceReadIssueKind::InvalidJson { message } => {
                write!(formatter, "invalid JSON {}", message)
            }
            TraceReadIssueKind::DuplicateSequence { sequence } => {
                write!(formatter, "duplicate sequence {}", sequence)
            }
            TraceReadIssueKind::OutOfOrderSequence { previous, found } => {
                write!(
                    formatter,
                    "out-of-order sequence: previous {}, found {}",
                    previous, found
                )
            }
            TraceReadIssueKind::DuplicateTurnStarted => {
                write!(formatter, "duplicate turn_started event")
            }

            TraceReadIssueKind::EventAfterTurnFinished => {
                write!(formatter, "event appeared after turn_finished")
            }
            TraceReadIssueKind::DuplicateModelStarted => {
                write!(formatter, "duplicate model_started event")
            }

            TraceReadIssueKind::ModelFinishedWithoutStart => {
                write!(formatter, "model_finished appeared without model_started")
            }

            TraceReadIssueKind::ModelFailedWithoutStart => {
                write!(formatter, "model_failed appeared without model_started")
            }

            TraceReadIssueKind::ModelStillInFlightAtTurnFinished => {
                write!(
                    formatter,
                    "turn_finished appeared while model was still in flight"
                )
            }
            TraceReadIssueKind::DuplicateToolProposed { call_id } => {
                write!(formatter, "duplicate tool proposal for call_id {}", call_id)
            }

            TraceReadIssueKind::ApprovalRequestedWithoutProposal { call_id } => {
                write!(
                    formatter,
                    "approval requested without tool proposal for call_id {}",
                    call_id
                )
            }

            TraceReadIssueKind::DuplicateApprovalRequested { call_id } => {
                write!(
                    formatter,
                    "duplicate approval request for call_id {}",
                    call_id
                )
            }

            TraceReadIssueKind::ApprovalResolvedWithoutRequest { call_id } => {
                write!(
                    formatter,
                    "approval resolved without approval request for call_id {}",
                    call_id
                )
            }

            TraceReadIssueKind::DuplicateApprovalResolved { call_id } => {
                write!(
                    formatter,
                    "duplicate approval resolution for call_id {}",
                    call_id
                )
            }

            TraceReadIssueKind::ToolStartedWithoutProposal { call_id } => {
                write!(
                    formatter,
                    "tool started without proposal for call_id {}",
                    call_id
                )
            }

            TraceReadIssueKind::DuplicateToolStarted { call_id } => {
                write!(formatter, "duplicate tool start for call_id {}", call_id)
            }

            TraceReadIssueKind::ToolFinishedWithoutProposal { call_id } => {
                write!(
                    formatter,
                    "tool finished without proposal for call_id {}",
                    call_id
                )
            }

            TraceReadIssueKind::DuplicateToolFinished { call_id } => {
                write!(formatter, "duplicate tool finish for call_id {}", call_id)
            }

            TraceReadIssueKind::ToolStillInFlightAtTurnFinished { call_id } => {
                write!(
                    formatter,
                    "turn finished while tool call {} was still in flight",
                    call_id
                )
            }
            TraceReadIssueKind::ToolNameMismatch {
                call_id,
                expected,
                found,
            } => {
                write!(
                    formatter,
                    "tool name mismatch for call_id {}: expected {}, found {}",
                    call_id, expected, found
                )
            }

            TraceReadIssueKind::ToolStepMismatch {
                call_id,
                expected,
                found,
            } => {
                write!(
                    formatter,
                    "tool step mismatch for call_id {}: expected {:?}, found {:?}",
                    call_id, expected, found
                )
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct TraceReadIssue {
    pub(crate) line_number: usize,
    pub(crate) kind: TraceReadIssueKind,
}

#[derive(Debug)]
pub(crate) struct TraceReadReport {
    pub(crate) events: Vec<AgentEvent>,
    pub(crate) issues: Vec<TraceReadIssue>,
}

impl AgentEvent {
    pub(crate) fn new(
        run_id: &str,
        turn_id: u64,
        step: Option<usize>,
        kind: AgentEventKind,
    ) -> Self {
        Self {
            run_id: run_id.to_string(),
            sequence: next_event_sequence(),
            timestamp_ms: unix_timestamp_ms(),
            turn_id,
            step,
            kind,
        }
    }
}

/// One process can host several sessions, so millisecond and pid alone can
/// collide; the random suffix keeps run ids unique within a process.
pub(crate) fn create_run_id() -> String {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    format!(
        "{}-{}-{}",
        unix_timestamp_ms(),
        std::process::id(),
        &suffix[..8]
    )
}

pub(crate) fn next_turn_id() -> u64 {
    NEXT_TURN_ID.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn read_turn_events(
    path: impl AsRef<Path>,
    run_id: &str,
    turn_id: u64,
) -> Result<TraceReadReport, TraceReadError> {
    let path = path.as_ref();
    let file = File::open(path).map_err(|error| TraceReadError::Read {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;

    let reader = BufReader::new(file);
    let mut matching_events = Vec::new();
    let mut issues = Vec::new();
    let mut last_sequence: Option<u64> = None;
    let mut turn_state: HashMap<u64, TurnValidationState> = HashMap::new();
    for (index, line_result) in reader.lines().enumerate() {
        let line_number = index + 1;

        let line = line_result.map_err(|error| TraceReadError::Read {
            path: path.to_path_buf(),
            message: format!("failed at line {}: {}", line_number, error),
        })?;

        if line.trim().is_empty() {
            continue;
        }

        let event = match serde_json::from_str::<AgentEvent>(&line) {
            Ok(event) => event,
            Err(error) => {
                issues.push(TraceReadIssue {
                    line_number,
                    kind: TraceReadIssueKind::InvalidJson {
                        message: error.to_string(),
                    },
                });
                continue;
            }
        };

        if event.run_id == run_id {
            validate_event_sequence(&event, line_number, &mut last_sequence, &mut issues);
            let state = turn_state.entry(event.turn_id).or_default();
            validate_model_lifecycle(&event, line_number, state, &mut issues);
            validate_tool_lifecycle(&event, line_number, state, &mut issues);
            validate_turn_lifecycle(&event, line_number, state, &mut issues);

            if event.turn_id == turn_id {
                matching_events.push(event);
            }
        }
    }
    Ok(TraceReadReport {
        events: matching_events,
        issues,
    })
}

fn unix_timestamp_ms() -> u64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),

        Err(_) => 0,
    }
}

pub(crate) trait EventSink: Send {
    fn emit(&mut self, event: AgentEvent);
    fn progress(&mut self, _progress: crate::model::ModelProgress) {}
    fn is_ui(&self) -> bool {
        false
    }
}

pub(crate) struct ConsoleEventSink;

impl EventSink for ConsoleEventSink {
    fn emit(&mut self, event: AgentEvent) {
        match serde_json::to_string(&event) {
            Ok(json) => println!("[event] {}", json),
            Err(error) => {
                eprintln!("[event serialization error] {}", error);
            }
        }
    }
}

pub(crate) struct JsonlEventSink {
    path: PathBuf,
    file: Option<File>,
    report_errors: bool,
    last_error: Option<String>,
    mirror_path: Option<PathBuf>,
}

impl JsonlEventSink {
    pub(crate) fn with_error_output(path: impl AsRef<Path>, report_errors: bool) -> Self {
        let path = path.as_ref().to_path_buf();

        let (file, last_error) = match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => (Some(file), None),
            Err(error) => {
                let message = format!("cannot open trace {}: {error}", path.display());
                if report_errors {
                    eprintln!("[event trace open error] {message}");
                }
                (None, Some(message))
            }
        };
        Self {
            path,
            file,
            report_errors,
            last_error,
            mirror_path: None,
        }
    }

    pub(crate) fn with_session_mirror(mut self, path: impl AsRef<Path>) -> io::Result<Self> {
        // The path is proven usable now, like before; the writes
        // themselves open a fresh handle each time because the append
        // protocol locks the file per handle.
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path.as_ref())?;
        self.mirror_path = Some(path.as_ref().to_path_buf());
        Ok(self)
    }

    pub(crate) fn take_error(&mut self) -> Option<String> {
        self.last_error.take()
    }
}

impl EventSink for JsonlEventSink {
    fn emit(&mut self, event: AgentEvent) {
        let json = match serde_json::to_string(&event) {
            Ok(json) => json,
            Err(error) => {
                let message = format!("event trace serialization error: {error}");
                if self.report_errors {
                    eprintln!("{message}");
                }
                self.last_error = Some(message);
                return;
            }
        };
        if let Some(mirror_path) = self.mirror_path.clone() {
            let record = serde_json::json!({"version": 1, "kind": "agent", "timestamp_ms": event.timestamp_ms, "event": event});
            // Any failure stops the mirror for the rest of this opening,
            // matching the main trace's stop-on-failure policy: with a
            // full disk or a tail the frame check refuses, every event
            // would otherwise pay for another failed repair attempt. The
            // trace below is unaffected.
            let result = serde_json::to_vec(&record)
                .map_err(io::Error::other)
                .and_then(|json| {
                    crate::session::append_events_record(&mirror_path, &json, true, false)
                });
            if let Err(error) = result {
                let message = format!("session event log write failed: {error}");
                if self.report_errors {
                    eprintln!("{message}");
                }
                self.last_error = Some(message);
                self.mirror_path = None;
            }
        }
        let write_result = match self.file.as_mut() {
            Some(file) => writeln!(file, "{}", json).and_then(|_| file.flush()),
            None => return,
        };

        if let Err(error) = write_result {
            let message = format!(
                "event trace write failed at {}: {error}",
                self.path.display()
            );
            if self.report_errors {
                eprintln!("{message}");
            }
            self.last_error = Some(message);
            self.file = None;
        }
    }
}

pub(crate) struct FanoutEventSink<A, B> {
    first: A,
    second: B,
}

impl<A, B> FanoutEventSink<A, B> {
    pub(crate) fn new(first: A, second: B) -> Self {
        Self { first, second }
    }
}

impl<A, B> EventSink for FanoutEventSink<A, B>
where
    A: EventSink,
    B: EventSink,
{
    fn emit(&mut self, event: AgentEvent) {
        self.first.emit(event.clone());
        self.second.emit(event);
    }

    fn progress(&mut self, progress: crate::model::ModelProgress) {
        self.first.progress(progress.clone());
        self.second.progress(progress);
    }

    fn is_ui(&self) -> bool {
        self.first.is_ui()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AgentEvent, AgentEventKind, EventSink, JsonlEventSink, TraceReadIssueKind, TurnOutcome,
        read_turn_events,
    };
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn temp_trace(label: &str, body: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ruagent-tool-proposed-{label}-{}-{}.jsonl",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, body).unwrap();
        path
    }

    struct TempTrace(PathBuf);

    impl TempTrace {
        fn new(label: &str, body: &str) -> Self {
            Self(temp_trace(label, body))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempTrace {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn proposed_line(run_id: &str, sequence: u64, extra: &str) -> String {
        format!(
            r#"{{"run_id":"{run_id}","sequence":{sequence},"timestamp_ms":{sequence},"turn_id":7,"step":1,"event":"tool_proposed","call_id":"c1","tool_name":"read_file","arguments_chars":42{extra}}}"#
        )
    }

    #[test]
    fn old_tool_proposed_json_deserializes_without_new_fields() {
        let raw = r#"{"run_id":"legacy","sequence":1,"timestamp_ms":1,"turn_id":7,"step":1,"event":"tool_proposed","call_id":"c1","tool_name":"read_file","arguments_chars":42}"#;
        let event: AgentEvent = serde_json::from_str(raw).unwrap();
        match event.kind {
            AgentEventKind::ToolProposed {
                call_id,
                tool_name,
                arguments_chars,
                arguments_preview,
                arguments_truncated,
            } => {
                assert_eq!(call_id, "c1");
                assert_eq!(tool_name, "read_file");
                assert_eq!(arguments_chars, 42);
                assert_eq!(arguments_preview, "");
                assert!(!arguments_truncated);
            }
            other => panic!("unexpected event {other:?}"),
        }

        let file = TempTrace::new("old-json", &format!("{raw}\n"));
        let report = read_turn_events(file.path(), "legacy", 7).unwrap();
        assert!(
            report.issues.is_empty(),
            "old tool_proposed line produced issues: {:?}",
            report.issues
        );
        assert_eq!(report.events.len(), 1);
        match &report.events[0].kind {
            AgentEventKind::ToolProposed {
                arguments_chars,
                arguments_preview,
                arguments_truncated,
                ..
            } => {
                assert_eq!(*arguments_chars, 42);
                assert_eq!(arguments_preview, "");
                assert!(!arguments_truncated);
            }
            other => panic!("unexpected event {other:?}"),
        }

        let event = AgentEvent {
            run_id: "r".into(),
            sequence: 1,
            timestamp_ms: 1,
            turn_id: 7,
            step: Some(1),
            kind: AgentEventKind::ToolProposed {
                call_id: "c1".into(),
                tool_name: "read_file".into(),
                arguments_chars: 3,
                arguments_preview: "abc".into(),
                arguments_truncated: false,
            },
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"arguments_preview\":\"abc\""));
        assert!(json.contains("\"arguments_truncated\":false"));
        let restored: AgentEvent = serde_json::from_str(&json).unwrap();
        match restored.kind {
            AgentEventKind::ToolProposed {
                arguments_preview,
                arguments_truncated,
                arguments_chars,
                ..
            } => {
                assert_eq!(arguments_preview, "abc");
                assert!(!arguments_truncated);
                assert_eq!(arguments_chars, 3);
            }
            other => panic!("unexpected event {other:?}"),
        }
    }

    #[test]
    fn tool_lifecycle_accepts_old_and_new_proposals() {
        let old = [
            r#"{"run_id":"run-old","sequence":1,"timestamp_ms":1,"turn_id":7,"step":1,"event":"turn_started","max_steps":4}"#.to_string(),
            proposed_line("run-old", 2, ""),
            r#"{"run_id":"run-old","sequence":3,"timestamp_ms":3,"turn_id":7,"step":1,"event":"tool_started","call_id":"c1","tool_name":"read_file"}"#.to_string(),
            r#"{"run_id":"run-old","sequence":4,"timestamp_ms":4,"turn_id":7,"step":1,"event":"tool_finished","call_id":"c1","tool_name":"read_file","outcome":"succeeded","elapsed_ms":3,"output_chars":10}"#.to_string(),
            r#"{"run_id":"run-old","sequence":5,"timestamp_ms":5,"turn_id":7,"event":"turn_finished","outcome":"completed","steps_used":1,"elapsed_ms":9}"#.to_string(),
        ];
        let old_file = TempTrace::new("lifecycle-old", &format!("{}\n", old.join("\n")));
        let old_report = read_turn_events(old_file.path(), "run-old", 7).unwrap();
        assert!(
            old_report.issues.is_empty(),
            "old lifecycle issues: {:?}",
            old_report.issues
        );
        assert_eq!(old_report.events.len(), 5);

        let new_extra =
            r#","arguments_preview":"{\"path\":\"/tmp/sample.rs\"}","arguments_truncated":false"#;
        let new = [
            r#"{"run_id":"run-new","sequence":1,"timestamp_ms":1,"turn_id":7,"step":1,"event":"turn_started","max_steps":4}"#.to_string(),
            proposed_line("run-new", 2, new_extra),
            r#"{"run_id":"run-new","sequence":3,"timestamp_ms":3,"turn_id":7,"step":1,"event":"tool_started","call_id":"c1","tool_name":"read_file"}"#.to_string(),
            r#"{"run_id":"run-new","sequence":4,"timestamp_ms":4,"turn_id":7,"step":1,"event":"tool_finished","call_id":"c1","tool_name":"read_file","outcome":"succeeded","elapsed_ms":3,"output_chars":10}"#.to_string(),
            r#"{"run_id":"run-new","sequence":5,"timestamp_ms":5,"turn_id":7,"event":"turn_finished","outcome":"completed","steps_used":1,"elapsed_ms":9}"#.to_string(),
        ];
        let new_file = TempTrace::new("lifecycle-new", &format!("{}\n", new.join("\n")));
        let new_report = read_turn_events(new_file.path(), "run-new", 7).unwrap();
        assert!(
            new_report.issues.is_empty(),
            "new lifecycle issues: {:?}",
            new_report.issues
        );
        match &new_report.events[1].kind {
            AgentEventKind::ToolProposed {
                arguments_preview,
                arguments_truncated,
                ..
            } => {
                assert_eq!(arguments_preview, r#"{"path":"/tmp/sample.rs"}"#);
                assert!(!arguments_truncated);
            }
            other => panic!("unexpected event {other:?}"),
        }

        let missing = [
            r#"{"run_id":"run-miss","sequence":1,"timestamp_ms":1,"turn_id":7,"step":1,"event":"turn_started","max_steps":4}"#.to_string(),
            r#"{"run_id":"run-miss","sequence":2,"timestamp_ms":2,"turn_id":7,"step":1,"event":"tool_started","call_id":"c1","tool_name":"read_file"}"#.to_string(),
        ];
        let missing_file = TempTrace::new("lifecycle-miss", &format!("{}\n", missing.join("\n")));
        let missing_report = read_turn_events(missing_file.path(), "run-miss", 7).unwrap();
        assert!(missing_report.issues.iter().any(|issue| matches!(
            issue.kind,
            TraceReadIssueKind::ToolStartedWithoutProposal { .. }
        )));

        let duplicate = [
            proposed_line("run-dup", 1, ""),
            proposed_line("run-dup", 2, ""),
        ];
        let duplicate_file =
            TempTrace::new("lifecycle-dup", &format!("{}\n", duplicate.join("\n")));
        let duplicate_report = read_turn_events(duplicate_file.path(), "run-dup", 7).unwrap();
        assert!(
            duplicate_report.issues.iter().any(|issue| matches!(
                issue.kind,
                TraceReadIssueKind::DuplicateToolProposed { .. }
            ))
        );
    }

    #[test]
    fn interleaved_runs_do_not_report_sequence_gaps() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ruagent-multi-run-sequence-{}-{}.jsonl",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        // The sink opens in append mode; make sure no leftover file from a
        // previous run of this process can pollute the trace.
        let _ = fs::remove_file(&path);

        let mut sink = JsonlEventSink::with_error_output(&path, false);

        // a1, b1, a2, b2 — construction order within this thread is
        // allocation order, so b1 necessarily takes a number between a1
        // and a2, and a2 one between b1 and b2. Each run's filtered view
        // therefore skips at least one number, no matter what value the
        // process-global counter started at; parallel tests sharing the
        // allocator can only widen the gaps, never close them.
        let a1 = AgentEvent::new(
            "run-a",
            7001,
            None,
            AgentEventKind::TurnStarted { max_steps: 4 },
        );
        sink.emit(a1);
        let b1 = AgentEvent::new(
            "run-b",
            7002,
            None,
            AgentEventKind::TurnStarted { max_steps: 4 },
        );
        sink.emit(b1);
        let a2 = AgentEvent::new(
            "run-a",
            7003,
            None,
            AgentEventKind::TurnStarted { max_steps: 4 },
        );
        sink.emit(a2);
        let b2 = AgentEvent::new(
            "run-b",
            7004,
            None,
            AgentEventKind::TurnStarted { max_steps: 4 },
        );
        sink.emit(b2);

        // A sink write failure would leave the file empty or truncated,
        // and an empty `issues` list would then mean nothing. Check the
        // sink before reading anything back.
        assert!(
            sink.take_error().is_none(),
            "sink reported an error while writing the trace"
        );
        drop(sink);

        // Sequence validation runs over the whole run-filtered view, not
        // just the target turn, so the a1–a2 gap is checked even though
        // the two events belong to different turns.
        for (run_id, turn_id) in [("run-a", 7001u64), ("run-b", 7002u64)] {
            let report = read_turn_events(&path, run_id, turn_id).unwrap();
            assert_eq!(
                report.events.len(),
                1,
                "{run_id} must read back exactly its own turn event"
            );
            assert!(
                report.issues.is_empty(),
                "{run_id} produced issues: {:?}",
                report.issues
            );
        }

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn sequence_starting_above_one_passes_validation() {
        // Handwritten validator input: this pins the contract that a
        // run-filtered view starting above 1 is not a sequence issue. It
        // does NOT represent real allocator behavior — it fixes the
        // validator contract directly.
        let lines = [
            r#"{"run_id":"run-high","sequence":5,"timestamp_ms":5,"turn_id":7,"step":1,"event":"turn_started","max_steps":4}"#,
            r#"{"run_id":"run-high","sequence":6,"timestamp_ms":6,"turn_id":7,"event":"turn_finished","outcome":"completed","steps_used":1,"elapsed_ms":9}"#,
        ];
        let file = TempTrace::new("seq-high-start", &format!("{}\n", lines.join("\n")));
        let report = read_turn_events(file.path(), "run-high", 7).unwrap();
        assert_eq!(report.events.len(), 2);
        assert!(
            report.issues.is_empty(),
            "a complete turn starting at sequence 5 produced issues: {:?}",
            report.issues
        );
    }

    #[test]
    fn duplicate_sequence_is_still_reported() {
        let lines = [
            r#"{"run_id":"run-dupseq","sequence":3,"timestamp_ms":3,"turn_id":7,"step":1,"event":"turn_started","max_steps":4}"#,
            r#"{"run_id":"run-dupseq","sequence":4,"timestamp_ms":4,"turn_id":7,"step":1,"event":"step_started"}"#,
            r#"{"run_id":"run-dupseq","sequence":4,"timestamp_ms":5,"turn_id":7,"event":"turn_finished","outcome":"completed","steps_used":1,"elapsed_ms":9}"#,
        ];
        let file = TempTrace::new("seq-duplicate", &format!("{}\n", lines.join("\n")));
        let report = read_turn_events(file.path(), "run-dupseq", 7).unwrap();
        assert!(
            report.issues.iter().any(|issue| matches!(
                issue.kind,
                TraceReadIssueKind::DuplicateSequence { sequence: 4 }
            )),
            "duplicate sequence 4 was not reported: {:?}",
            report.issues
        );
    }

    #[test]
    fn out_of_order_sequence_is_still_reported() {
        let lines = [
            r#"{"run_id":"run-ooo","sequence":3,"timestamp_ms":3,"turn_id":7,"step":1,"event":"turn_started","max_steps":4}"#,
            r#"{"run_id":"run-ooo","sequence":5,"timestamp_ms":5,"turn_id":7,"step":1,"event":"step_started"}"#,
            r#"{"run_id":"run-ooo","sequence":4,"timestamp_ms":6,"turn_id":7,"event":"turn_finished","outcome":"completed","steps_used":1,"elapsed_ms":9}"#,
        ];
        let file = TempTrace::new("seq-out-of-order", &format!("{}\n", lines.join("\n")));
        let report = read_turn_events(file.path(), "run-ooo", 7).unwrap();
        assert!(
            report.issues.iter().any(|issue| matches!(
                issue.kind,
                TraceReadIssueKind::OutOfOrderSequence {
                    previous: 5,
                    found: 4
                }
            )),
            "out-of-order sequence was not reported: {:?}",
            report.issues
        );
    }

    #[test]
    fn sequence_zero_is_still_skipped() {
        // A zero sequence in the middle must neither consume a number nor
        // disturb the cursor: 1, 0, 2 is a strictly continuous view once
        // the zero line is skipped, so any sequence issue here means zero
        // leaked into the ordering checks.
        let lines = [
            r#"{"run_id":"run-zero","sequence":1,"timestamp_ms":1,"turn_id":7,"step":1,"event":"turn_started","max_steps":4}"#,
            r#"{"run_id":"run-zero","sequence":0,"timestamp_ms":2,"turn_id":7,"step":1,"event":"step_started"}"#,
            r#"{"run_id":"run-zero","sequence":2,"timestamp_ms":3,"turn_id":7,"event":"turn_finished","outcome":"completed","steps_used":1,"elapsed_ms":9}"#,
        ];
        let file = TempTrace::new("seq-zero", &format!("{}\n", lines.join("\n")));
        let report = read_turn_events(file.path(), "run-zero", 7).unwrap();
        assert_eq!(report.events.len(), 3);
        assert!(
            report.issues.is_empty(),
            "sequence 0 line produced issues: {:?}",
            report.issues
        );
    }

    /// A mirror write failure — here the frame check rejecting an illegal
    /// tail — stops the mirror for the rest of this opening: a later event
    /// is not retried even after the tail is repaired, while the main trace
    /// keeps writing both events.
    #[test]
    fn mirror_stops_after_write_failure_and_never_retries() {
        static NEXT_SINK: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir().join(format!(
            "ruagent-mirror-stop-{}-{}",
            std::process::id(),
            NEXT_SINK.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&base).unwrap();
        let trace_path = base.join("trace.jsonl");
        let mirror_path = base.join("events.jsonl");
        // A complete record that parses but fails envelope validation,
        // missing its terminator: appending onto it is refused, so the
        // first emit fails inside the frame check.
        fs::write(
            &mirror_path,
            r#"{"version":2,"kind":"session_created","timestamp_ms":1,"payload":{}}"#,
        )
        .unwrap();
        let mut sink = JsonlEventSink::with_error_output(&trace_path, false)
            .with_session_mirror(&mirror_path)
            .unwrap();
        sink.emit(AgentEvent::new(
            "run-m",
            8001,
            None,
            AgentEventKind::TurnStarted { max_steps: 4 },
        ));
        assert!(
            sink.take_error().is_some(),
            "the failed mirror write is reported"
        );
        let after_first = fs::read(&mirror_path).unwrap();
        assert!(
            !after_first.ends_with(b"\n"),
            "the failed write never frames the illegal tail"
        );
        // Repair the tail by hand, then emit again: a stopped mirror must
        // not resume writing for this opening.
        fs::write(&mirror_path, b"").unwrap();
        sink.emit(AgentEvent::new(
            "run-m",
            8001,
            None,
            AgentEventKind::TurnFinished {
                outcome: TurnOutcome::Completed,
                steps_used: 1,
                elapsed_ms: 3,
            },
        ));
        assert!(
            fs::read(&mirror_path).unwrap().is_empty(),
            "the mirror stays stopped after the tail is repaired"
        );
        let trace = fs::read_to_string(&trace_path).unwrap();
        assert_eq!(
            trace.lines().count(),
            2,
            "the main trace keeps both events independently"
        );
        let _ = fs::remove_dir_all(&base);
    }
}

#[cfg(test)]
mod tool_finished_preview_tests {
    use super::{
        AgentEvent, AgentEventKind, TOOL_RESULT_PREVIEW_CHARS, ToolOutcome, preview_tool_output,
        read_turn_events,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn preview_is_never_serialized_into_the_event_record() {
        let event = AgentEvent::new(
            "run-serde",
            7,
            Some(1),
            AgentEventKind::ToolFinished {
                call_id: "c1".into(),
                tool_name: "file_read".into(),
                outcome: ToolOutcome::Succeeded,
                elapsed_ms: 3,
                output_chars: 12,
                output_preview: Some(preview_tool_output("secret-output-body")),
            },
        );
        let json = serde_json::to_string(&event).unwrap();
        assert!(
            !json.contains("secret-output-body"),
            "the output text never enters the serialized event: {json}"
        );
        assert!(
            !json.contains("output_preview"),
            "the preview field itself is absent from the record: {json}"
        );
        // A round trip drops the preview: trace replays reconstruct the
        // event with NO preview, which clients distinguish from an empty
        // output.
        let restored: AgentEvent = serde_json::from_str(&json).unwrap();
        let AgentEventKind::ToolFinished { output_preview, .. } = restored.kind else {
            panic!("not a finish event");
        };
        assert_eq!(output_preview, None);
    }

    #[test]
    fn old_tool_finished_json_deserializes_without_the_preview() {
        let raw = r#"{"run_id":"legacy","sequence":4,"timestamp_ms":4,"turn_id":7,"step":1,"event":"tool_finished","call_id":"c1","tool_name":"read_file","outcome":"succeeded","elapsed_ms":3,"output_chars":10}"#;
        let event: AgentEvent = serde_json::from_str(raw).unwrap();
        let AgentEventKind::ToolFinished {
            output_preview,
            output_chars,
            ..
        } = event.kind
        else {
            panic!("not a finish event");
        };
        assert_eq!(output_chars, 10);
        assert_eq!(output_preview, None);

        // The same line inside a trace file passes lifecycle validation
        // exactly as before.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ruagent-tool-finished-preview-{}-{}.jsonl",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let trace = [
            r#"{"run_id":"legacy","sequence":1,"timestamp_ms":1,"turn_id":7,"step":1,"event":"turn_started","max_steps":4}"#,
            r#"{"run_id":"legacy","sequence":2,"timestamp_ms":2,"turn_id":7,"step":1,"event":"tool_proposed","call_id":"c1","tool_name":"read_file","arguments_chars":42}"#,
            r#"{"run_id":"legacy","sequence":3,"timestamp_ms":3,"turn_id":7,"step":1,"event":"tool_started","call_id":"c1","tool_name":"read_file"}"#,
            raw,
            r#"{"run_id":"legacy","sequence":5,"timestamp_ms":5,"turn_id":7,"event":"turn_finished","outcome":"completed","steps_used":1,"elapsed_ms":9}"#,
        ];
        std::fs::write(&path, format!("{}\n", trace.join("\n"))).unwrap();
        let report = read_turn_events(&path, "legacy", 7).unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(
            report.issues.is_empty(),
            "old tool_finished lines validate cleanly: {:?}",
            report.issues
        );
    }

    #[test]
    fn output_preview_boundaries() {
        let empty = preview_tool_output("");
        assert_eq!(empty.text, "");
        assert!(!empty.truncated);

        let exact = "a".repeat(TOOL_RESULT_PREVIEW_CHARS);
        let cut = preview_tool_output(&exact);
        assert!(!cut.truncated);
        assert_eq!(cut.text, exact);

        let mut over = exact.clone();
        over.push('b');
        let cut = preview_tool_output(&over);
        assert!(cut.truncated);
        // The history display shape: cap chars plus the trailing ellipsis.
        assert_eq!(cut.text, format!("{exact}…"));

        // Multibyte characters are never split.
        let cjk_over = format!("{}{}", "你".repeat(TOOL_RESULT_PREVIEW_CHARS), "😀");
        let cut = preview_tool_output(&cjk_over);
        assert!(cut.truncated);
        assert_eq!(cut.text.chars().count(), TOOL_RESULT_PREVIEW_CHARS + 1);
        assert!(cut.text.ends_with('…'));
        assert!(cjk_over.starts_with(&cut.text[..cut.text.len() - '…'.len_utf8()]));
    }
}
