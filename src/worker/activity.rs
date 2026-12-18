//! What a worker is doing, as display entries. Adapters turn ACP tool calls
//! into one line each (`ToolCalls::observe`); the host snapshot, the
//! terminal and (by the same rules in TypeScript) the desktop accumulate
//! worker activity events into `WorkerActivity`. Tool output, file contents
//! and diffs stay in the task's event log.

use crate::worker::WorkerEvent;
use serde_json::Value;
use std::collections::HashMap;

pub(crate) const TOOL_ARGUMENT_PREVIEW_CHARS: usize = 512;

pub(crate) fn preview_tool_arguments(arguments: &str) -> (String, bool) {
    let mut preview = String::new();
    for (index, ch) in arguments.chars().enumerate() {
        if index == TOOL_ARGUMENT_PREVIEW_CHARS {
            return (preview, true);
        }
        preview.push(ch);
    }
    (preview, false)
}

/// The one state machine every frontend implements: what a worker's
/// display row means. `Finished` carries the work outcome; terminal
/// rows never move again, whatever traffic arrives late.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkerPhase {
    Queued,
    Running,
    Working,
    Finished(crate::worker::WorkStatus),
    Error,
}

impl WorkerPhase {
    pub(crate) fn is_terminal(self) -> bool {
        matches!(self, Self::Finished(_) | Self::Error)
    }

    /// The reverse mapping of the legacy display strings — needed where
    /// tests and fixtures still phrase rows in the old vocabulary.
    #[cfg(test)]
    pub(crate) fn parse_display(text: &str) -> Option<Self> {
        match text {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            t if t.starts_with("running ") => Some(Self::Running),
            "working" | "waiting for your input" => Some(Self::Working),
            "worker Completed" => Some(Self::Finished(crate::worker::WorkStatus::Completed)),
            "worker Failed" => Some(Self::Finished(crate::worker::WorkStatus::Failed)),
            "worker NeedsReview" => Some(Self::Finished(crate::worker::WorkStatus::NeedsReview)),
            "error" | "finished (detached)" => Some(Self::Error),
            _ => None,
        }
    }
}

/// The transition table of one worker row, shared verbatim by the host
/// projection and the terminal; the TypeScript and Swift clients
/// implement the same table against the same fixture. `apply` answers
/// whether the row changed. Snapshot rows replace the table wholesale
/// outside this function — they never merge.
#[derive(Clone, Debug)]
pub(crate) struct WorkerTrack {
    pub task_id: String,
    pub address: Option<crate::worker::runtime::WorkerAddress>,
    pub phase: WorkerPhase,
    pub pending_questions: Vec<crate::worker::runtime::WorkerQuestion>,
}

impl WorkerTrack {
    pub(crate) fn new(task_id: String) -> Self {
        Self {
            task_id,
            address: None,
            phase: WorkerPhase::Queued,
            pending_questions: Vec::new(),
        }
    }

    /// The display fact: a non-terminal worker with open questions is
    /// waiting — whatever its last activity was.
    pub(crate) fn waiting(&self) -> bool {
        !self.phase.is_terminal() && !self.pending_questions.is_empty()
    }

    /// One worker event against this row. Events of other rows answer
    /// false without effect. Terminal rows accept nothing more: a late
    /// Started or InputRequested after Finished is noise, never a state.
    pub(crate) fn apply(&mut self, event: &WorkerEvent) -> bool {
        match event {
            WorkerEvent::ControlReady { address } if address.task_id == self.task_id => {
                if self.address.as_ref() == Some(address) {
                    return false;
                }
                // A generation change invalidates every question of the
                // old generation: they can never be resolved at the new
                // address, so the open-question table drops them here
                // rather than pinning the row waiting forever (the four
                // ends share this cleanup).
                if self.address.as_ref().map(|a| &a.generation) != Some(&address.generation) {
                    self.pending_questions.clear();
                }
                self.address = Some(address.clone());
                true
            }
            WorkerEvent::Started { task_id, .. } if task_id == &self.task_id => {
                if self.phase.is_terminal() || self.phase == WorkerPhase::Running {
                    return false;
                }
                self.phase = WorkerPhase::Running;
                true
            }
            WorkerEvent::ActivityDelta { task_id, .. }
            | WorkerEvent::ThinkingDelta { task_id, .. }
            | WorkerEvent::Tool { task_id, .. }
            | WorkerEvent::Activity { task_id, .. }
                if task_id == &self.task_id =>
            {
                if self.phase.is_terminal() || self.phase == WorkerPhase::Working {
                    return false;
                }
                self.phase = WorkerPhase::Working;
                true
            }
            WorkerEvent::InputRequested { address, question }
                if address.task_id == self.task_id =>
            {
                // Generation equality is the acceptance gate; terminal
                // rows accept nothing.
                if self.phase.is_terminal() || self.address.as_ref() != Some(address) {
                    return false;
                }
                self.pending_questions.push(question.clone());
                self.phase = WorkerPhase::Working;
                true
            }
            WorkerEvent::InputResolved {
                address,
                request_id,
            } if address.task_id == self.task_id => {
                if self.address.as_ref() != Some(address) {
                    return false;
                }
                let before = self.pending_questions.len();
                self.pending_questions
                    .retain(|question| &question.request_id != request_id);
                // The phase never changes here: the last question gone
                // still shows Working — which the acceptance already set.
                before != self.pending_questions.len()
            }
            WorkerEvent::Finished {
                task_id, result, ..
            } if task_id == &self.task_id => {
                self.phase = WorkerPhase::Finished(result.status);
                self.pending_questions.clear();
                true
            }
            WorkerEvent::Failed { task_id, .. } if task_id == &self.task_id => {
                self.phase = WorkerPhase::Error;
                self.pending_questions.clear();
                true
            }
            _ => false,
        }
    }
}

/// Activity kept per worker, in UTF-8 bytes of entry text.
pub(crate) const ACTIVITY_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ToolActivity {
    pub(crate) id: String,
    /// What the call does, in one line: the backend's title, followed by
    /// the path or script it acts on when the title does not name it.
    pub(crate) title: String,
    /// The ACP status: one of the five closed-vocabulary values.
    pub(crate) status: crate::protocol::ToolStatus,
    /// ACP kind `read` or `search`; the desktop groups runs of these like
    /// the main agent's read-only tools.
    pub(crate) read_only: bool,
}

/// One display conversion result of an ACP `session/update` payload,
/// shared verbatim by the live adapters and the replay projection of
/// their persisted records (`crate::worker_projection`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DisplayDelta {
    Text(String),
    Thinking(String),
    Tool(ToolActivity),
}

/// The frame stamp the backend's persistence already records, borrowed
/// from it: whether the frame belongs to an open prompt (the `prompt`
/// flag of codex, claude, antigravity and grok), which pi phase it ran
/// in, or nothing at all (generic, whose dispatch is by method alone).
/// The same stamp drives the live conversion and the lookback replay,
/// so a frame the live adapter never converted converts nothing in
/// replay either — one rule, one place per backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stamp<'a> {
    Prompt(bool),
    Phase(&'a str),
    Raw,
}

/// One wire message with the attribution its conversion needs: the
/// message itself, its stamp, and the session id the task is bound to
/// when the backend's foreign-traffic gate needs it (antigravity and
/// grok). Everything is borrowed: the live adapter hands in the message
/// it just decoded, the lookback replay the message it parsed once out
/// of the persisted line — neither path re-encodes anything.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Frame<'a> {
    pub message: &'a serde_json::Value,
    pub stamp: Stamp<'a>,
    pub binding: Option<&'a str>,
}

impl WorkerEvent {
    /// The worker event a display delta becomes, in the live adapters
    /// and in the replay-driven re-emission alike.
    pub(crate) fn display(task_id: &str, delta: DisplayDelta) -> WorkerEvent {
        match delta {
            DisplayDelta::Text(text) => WorkerEvent::ActivityDelta {
                task_id: task_id.to_owned(),
                text,
            },
            DisplayDelta::Thinking(text) => WorkerEvent::ThinkingDelta {
                task_id: task_id.to_owned(),
                text,
            },
            DisplayDelta::Tool(tool) => WorkerEvent::Tool {
                task_id: task_id.to_owned(),
                tool,
            },
        }
    }
}

/// A frame the conversion must not display: a server request carrying
/// `id` is answered, never shown. Shared by the per-backend `project`
/// functions of every backend whose live dispatch returns inside the
/// request branch before conversion (all but generic, whose dispatch
/// is by method alone).
pub(crate) fn is_server_request(message: &serde_json::Value) -> bool {
    message.get("id").is_some()
}

/// The pure display conversion every ACP-backed worker applies to
/// `/params/update` of a session notification: streamed text and
/// thinking chunks become deltas of their kind, and `tool_call` /
/// `tool_call_update` frames are merged per `toolCallId` by
/// `ToolCalls::observe`. Everything else converts to nothing. Callers
/// decide whether the update is shown at all (their in-prompt or phase
/// gate) before calling; skipping the call also skips the tool state
/// merge, exactly like the live paths that never reach `observe`.
pub(crate) fn display_delta(tools: &mut ToolCalls, update: &Value) -> Option<DisplayDelta> {
    match update.get("sessionUpdate").and_then(Value::as_str) {
        Some("agent_message_chunk") => update
            .pointer("/content/text")
            .and_then(Value::as_str)
            .map(|text| DisplayDelta::Text(text.to_owned())),
        Some("agent_thought_chunk") => update
            .pointer("/content/text")
            .and_then(Value::as_str)
            .map(|text| DisplayDelta::Thinking(text.to_owned())),
        Some("tool_call" | "tool_call_update") => tools.observe(update).map(DisplayDelta::Tool),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ActivityEntry {
    /// Message text; streamed deltas extend the open entry.
    Text(String),
    /// One thinking run; streamed chunks extend the open entry.
    Thinking(String),
    /// One tool call, replaced in place by later updates of the same id.
    Tool(ToolActivity),
    Notice(String),
}

impl ActivityEntry {
    fn bytes(&self) -> usize {
        match self {
            Self::Text(text) | Self::Thinking(text) | Self::Notice(text) => text.len(),
            Self::Tool(tool) => tool.title.len(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WorkerActivity {
    pub(crate) entries: Vec<ActivityEntry>,
    /// Older entries were dropped to stay within `ACTIVITY_BYTES`.
    pub(crate) truncated: bool,
}

impl WorkerActivity {
    /// Applies a worker activity event; any other event changes nothing
    /// and returns false. Streamed text and thinking chunks borrow the
    /// event: an open entry of the same kind is extended in place, and
    /// only the first chunk of an entry is copied.
    pub(crate) fn apply(&mut self, event: &WorkerEvent) -> bool {
        match event {
            WorkerEvent::ActivityDelta { text, .. } => match self.entries.last_mut() {
                Some(ActivityEntry::Text(open)) => open.push_str(text),
                _ => self.entries.push(ActivityEntry::Text(text.clone())),
            },
            WorkerEvent::ThinkingDelta { text, .. } => match self.entries.last_mut() {
                Some(ActivityEntry::Thinking(open)) => open.push_str(text),
                _ => self.entries.push(ActivityEntry::Thinking(text.clone())),
            },
            WorkerEvent::Activity { text, .. } => {
                self.entries.push(ActivityEntry::Notice(text.clone()));
            }
            WorkerEvent::Tool { tool, .. } => self.merge_delta(DisplayDelta::Tool(tool.clone())),
            _ => return false,
        }
        self.bound();
        true
    }

    /// The merge rules of `apply` for the three display kinds, without
    /// the byte bound: streamed text and thinking extend the open entry
    /// of their kind, a tool entry replaces the newest open entry of the
    /// same id in place. `apply` itself inlines the text and thinking
    /// arms so the event's chunk can be borrowed instead of cloned
    /// first; this owned form is what the replay projection of persisted
    /// records (`crate::worker_projection`) merges through.
    pub(crate) fn merge_delta(&mut self, delta: DisplayDelta) {
        match delta {
            DisplayDelta::Text(text) => match self.entries.last_mut() {
                Some(ActivityEntry::Text(open)) => open.push_str(&text),
                _ => self.entries.push(ActivityEntry::Text(text)),
            },
            DisplayDelta::Thinking(text) => match self.entries.last_mut() {
                Some(ActivityEntry::Thinking(open)) => open.push_str(&text),
                _ => self.entries.push(ActivityEntry::Thinking(text)),
            },
            DisplayDelta::Tool(tool) => {
                let open =
                    self.entries.iter_mut().rev().find(
                        |entry| matches!(entry, ActivityEntry::Tool(open) if open.id == tool.id),
                    );
                match open {
                    Some(entry) => *entry = ActivityEntry::Tool(tool),
                    None => self.entries.push(ActivityEntry::Tool(tool)),
                }
            }
        }
    }

    /// Drops the oldest entries while the total exceeds `ACTIVITY_BYTES`;
    /// a single entry still over the limit loses the front of its text.
    fn bound(&mut self) {
        let mut total: usize = self.entries.iter().map(ActivityEntry::bytes).sum();
        let mut dropped = 0;
        while total > ACTIVITY_BYTES && dropped + 1 < self.entries.len() {
            total -= self.entries[dropped].bytes();
            dropped += 1;
        }
        if dropped > 0 {
            self.entries.drain(..dropped);
            self.truncated = true;
        }
        if total > ACTIVITY_BYTES
            && let Some(
                ActivityEntry::Text(text)
                | ActivityEntry::Thinking(text)
                | ActivityEntry::Notice(text),
            ) = self.entries.first_mut()
        {
            let mut boundary = text.len() - ACTIVITY_BYTES;
            while !text.is_char_boundary(boundary) {
                boundary += 1;
            }
            text.drain(..boundary);
            self.truncated = true;
        }
    }
}

/// What a tool call acts on, and the text that shows a title names it.
#[derive(Clone)]
enum Subject {
    /// A file path; a title naming its file name already says it.
    Path(String),
    /// The first line of a script.
    Script(String),
}

impl Subject {
    fn text(&self) -> &str {
        match self {
            Self::Path(text) | Self::Script(text) => text,
        }
    }

    fn named_by(&self, title: &str) -> bool {
        match self {
            Self::Path(path) => {
                let name = std::path::Path::new(path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(path);
                title.contains(name)
            }
            Self::Script(line) => title.contains(line.as_str()),
        }
    }

    /// In order: `rawInput.path`, the first location, the path of a diff,
    /// the first non-blank line of `rawInput.script`.
    fn of(update: &Value) -> Option<Self> {
        let raw = update.get("rawInput");
        let path = raw
            .and_then(|raw| raw.get("path"))
            .and_then(Value::as_str)
            .or_else(|| update.pointer("/locations/0/path").and_then(Value::as_str))
            .or_else(|| {
                update
                    .get("content")
                    .and_then(Value::as_array)
                    .and_then(|content| {
                        content
                            .iter()
                            .find(|block| block.get("type").and_then(Value::as_str) == Some("diff"))
                    })
                    .and_then(|block| block.get("path"))
                    .and_then(Value::as_str)
            });
        if let Some(path) = path.filter(|path| !path.is_empty()) {
            return Some(Self::Path(path.to_owned()));
        }
        raw.and_then(|raw| raw.get("script"))
            .and_then(Value::as_str)
            .and_then(|script| script.trim_start().lines().next())
            .filter(|line| !line.is_empty())
            .map(|line| Self::Script(line.to_owned()))
    }
}

#[derive(Default)]
struct ToolCall {
    title: String,
    kind: Option<String>,
    status: crate::protocol::ToolStatus,
    subject: Option<Subject>,
    sent: Option<ToolActivity>,
}

impl ToolCall {
    fn activity(&self, id: &str) -> ToolActivity {
        let mut lines = self.title.lines();
        let mut line = lines.next().unwrap_or_default().to_owned();
        if lines.next().is_some() {
            line.push('\u{2026}');
        }
        if let Some(subject) = self.subject.as_ref().filter(|s| !s.named_by(&line)) {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(subject.text());
        }
        let (mut title, truncated) = preview_tool_arguments(&line);
        if truncated {
            title.push('\u{2026}');
        }
        ToolActivity {
            id: id.to_owned(),
            title,
            status: self.status,
            read_only: matches!(self.kind.as_deref(), Some("read" | "search")),
        }
    }
}

/// ACP tool calls of one worker run, merged per `toolCallId`: an update
/// carries only the fields that changed.
#[derive(Default)]
pub(crate) struct ToolCalls {
    calls: HashMap<String, ToolCall>,
}

impl ToolCalls {
    /// Merges a `tool_call` or `tool_call_update` and returns the call's
    /// line when its title, status or kind changed. A finished call is
    /// forgotten; updates of calls not seen opening are ignored.
    pub(crate) fn observe(&mut self, update: &Value) -> Option<ToolActivity> {
        let id = update.get("toolCallId").and_then(Value::as_str)?;
        // The status vocabulary is closed: an unknown value makes the
        // frame invalid — nothing converts and nothing mutates, the same
        // answer a missing toolCallId gets.
        let status = match update.get("status").and_then(Value::as_str) {
            Some(text) => Some(crate::protocol::ToolStatus::parse(text)?),
            None => None,
        };
        let call = if update.get("sessionUpdate").and_then(Value::as_str) == Some("tool_call") {
            // ACP: a tool call without a status is pending.
            self.calls.entry(id.to_owned()).or_insert_with(|| ToolCall {
                status: crate::protocol::ToolStatus::Pending,
                ..ToolCall::default()
            })
        } else {
            self.calls.get_mut(id)?
        };
        if let Some(title) = update
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.trim().is_empty())
        {
            call.title = title.to_owned();
        }
        if let Some(kind) = update.get("kind").and_then(Value::as_str) {
            call.kind = Some(kind.to_owned());
        }
        if let Some(status) = status {
            call.status = status;
        }
        if let Some(subject) = Subject::of(update) {
            call.subject = Some(subject);
        }
        let activity = call.activity(id);
        let finished = activity.status.is_terminal();
        let changed = call.sent.as_ref() != Some(&activity);
        if finished {
            self.calls.remove(id);
        } else if changed {
            call.sent = Some(activity.clone());
        }
        changed.then_some(activity)
    }
}

#[cfg(test)]
mod tests {
    use super::{TOOL_ARGUMENT_PREVIEW_CHARS, preview_tool_arguments};

    #[test]
    fn observe_terminal_statuses_close_the_call_and_unknown_is_invalid() {
        use crate::protocol::ToolStatus;
        use serde_json::json;

        for (text, variant) in [
            ("pending", ToolStatus::Pending),
            ("in_progress", ToolStatus::InProgress),
            ("completed", ToolStatus::Completed),
            ("failed", ToolStatus::Failed),
            ("cancelled", ToolStatus::Cancelled),
        ] {
            let mut tools = super::ToolCalls::default();
            let opened = tools.observe(&json!({
                "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "run"
            }));
            assert_eq!(opened.unwrap().status, ToolStatus::Pending);
            // The title change makes even a same-status update convert,
            // so every legal value — pending included — is observable.
            let activity = tools
                .observe(&json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": text,
                    "title": format!("run-{text}")
                }))
                .expect("the legal status converts");
            assert_eq!(activity.status, variant);
        }

        // A cancelled call leaves the open-calls table: the follow-up
        // update of the same id finds nothing and converts nothing.
        let mut tools = super::ToolCalls::default();
        tools.observe(&json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "run"}));
        let cancelled = tools
            .observe(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "cancelled"
            }))
            .expect("cancelled converts");
        assert_eq!(cancelled.status, ToolStatus::Cancelled);
        assert!(
            tools
                .observe(&json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"
                }))
                .is_none(),
            "the call is gone from the table after cancelled"
        );

        // An unknown status is a protocol violation: nothing converts,
        // and the accumulated state of the id is untouched.
        let mut tools = super::ToolCalls::default();
        tools.observe(&json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "run"}));
        assert!(
            tools
                .observe(&json!({
                    "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "exploded"
                }))
                .is_none(),
            "unknown status converts nothing"
        );
        let still = tools
            .observe(&json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed"
            }))
            .expect("the undamaged call still converts after the bad frame");
        assert_eq!(still.status, ToolStatus::Completed);
    }

    #[test]
    fn argument_preview_boundaries() {
        assert_eq!(preview_tool_arguments(""), (String::new(), false));

        let exact = "a".repeat(TOOL_ARGUMENT_PREVIEW_CHARS);
        assert_eq!(preview_tool_arguments(&exact), (exact.clone(), false));

        let mut over = exact.clone();
        over.push('b');
        let (preview, truncated) = preview_tool_arguments(&over);
        assert!(truncated);
        assert_eq!(preview, exact);
        assert_eq!(preview.chars().count(), TOOL_ARGUMENT_PREVIEW_CHARS);

        let cjk = "你".repeat(TOOL_ARGUMENT_PREVIEW_CHARS);
        assert_eq!(preview_tool_arguments(&cjk), (cjk.clone(), false));

        let mut cjk_over = cjk.clone();
        cjk_over.push('😀');
        let (preview, truncated) = preview_tool_arguments(&cjk_over);
        assert!(truncated);
        assert_eq!(preview.chars().count(), TOOL_ARGUMENT_PREVIEW_CHARS);
        assert!(cjk_over.is_char_boundary(preview.len()));
        assert_eq!(cjk_over[preview.len()..].chars().next(), Some('😀'));
        assert_eq!(preview, cjk);

        let arguments_chars = cjk_over.chars().count();
        assert_eq!(arguments_chars, TOOL_ARGUMENT_PREVIEW_CHARS + 1);
        assert_ne!(arguments_chars, preview.chars().count());
    }
}
