//! The shared worker-phase transition table, replayed against the same
//! fixture the TypeScript and Swift clients consume:
//! `mobile/fixtures/wire/worker-phase-sequences.json`. Every case feeds
//! the wire SessionEvents into one WorkerTrack in order and asserts the
//! (phase, waiting, pending request ids) triple after EACH event, so a
//! divergence in any end fails byte-identically everywhere.
//!
//! Pure memory plus one read of the committed fixture: no host, no
//! store, no files written, nothing that waits on anything.

use crate::worker::activity::{WorkerPhase, WorkerTrack};
use crate::worker::{WorkerEvent, runtime::WorkerQuestion};

pub(crate) struct Expected {
    pub(crate) phase: PhaseExpectation,
    pub(crate) waiting: bool,
    pub(crate) pending: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum PhaseExpectation {
    Bare(&'static str),
    Finished(&'static str),
}

pub(crate) fn parse_events(case: &serde_json::Value) -> Vec<WorkerEvent> {
    case["events"]
        .as_array()
        .expect("events are an array")
        .iter()
        .map(parse_wire_event)
        .collect()
}

fn parse_wire_event(value: &serde_json::Value) -> WorkerEvent {
    // The wire SessionEvent exactly as the daemon publishes it —
    // internally tagged with kind+payload. The fixture's bytes are the
    // protocol, not an echo of the domain enum.
    let wire: crate::protocol::SessionEvent = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("the fixture event parses as a wire SessionEvent: {error}"));
    let kind = format!("{wire:?}");
    let kind = kind.split(' ').next().unwrap_or(&kind).to_owned();
    crate::tui::remote::to_host_events(&wire)
        .into_iter()
        .find_map(|event| match event {
            crate::host::HostEvent::Worker(worker) => Some(worker),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{kind} converts into a worker event"))
}

pub(crate) fn expected_of(case: &serde_json::Value) -> Vec<Expected> {
    case["expected"]
        .as_array()
        .expect("expected is an array")
        .iter()
        .map(|step| {
            let phase = match &step["phase"] {
                serde_json::Value::String(text) => match text.as_str() {
                    "queued" => PhaseExpectation::Bare("queued"),
                    "running" => PhaseExpectation::Bare("running"),
                    "working" => PhaseExpectation::Bare("working"),
                    "error" => PhaseExpectation::Bare("error"),
                    other => panic!("unknown phase expectation {other}"),
                },
                serde_json::Value::Object(object) => {
                    let status = object["finished"].as_str().expect("finished status");
                    match status {
                        "completed" => PhaseExpectation::Finished("completed"),
                        "failed" => PhaseExpectation::Finished("failed"),
                        "needs_review" => PhaseExpectation::Finished("needs_review"),
                        other => panic!("unknown finished status {other}"),
                    }
                }
                other => panic!("unexpected phase shape {other}"),
            };
            Expected {
                phase,
                waiting: step["waiting"].as_bool().expect("waiting is a bool"),
                pending: step["pendingRequestIds"]
                    .as_array()
                    .expect("pending ids are an array")
                    .iter()
                    .map(|id| id.as_str().unwrap().to_owned())
                    .collect(),
            }
        })
        .collect()
}

pub(crate) fn phase_matches(actual: WorkerPhase, expected: &PhaseExpectation) -> bool {
    match (actual, expected) {
        (WorkerPhase::Queued, PhaseExpectation::Bare("queued"))
        | (WorkerPhase::Running, PhaseExpectation::Bare("running"))
        | (WorkerPhase::Working, PhaseExpectation::Bare("working"))
        | (WorkerPhase::Error, PhaseExpectation::Bare("error")) => true,
        (WorkerPhase::Finished(status), PhaseExpectation::Finished(want)) => {
            let text = match status {
                crate::worker::WorkStatus::Completed => "completed",
                crate::worker::WorkStatus::Failed => "failed",
                crate::worker::WorkStatus::NeedsReview => "needs_review",
            };
            text == *want
        }
        _ => false,
    }
}

/// The committed shared fixture as parsed JSON cases — the one source
/// of truth for the table every end replays.
pub(crate) fn load_cases() -> Vec<serde_json::Value> {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/mobile/fixtures/wire/worker-phase-sequences.json"
    ))
    .expect("the committed shared fixture exists");
    let cases: serde_json::Value = serde_json::from_str(&text).expect("the fixture is valid JSON");
    cases
        .as_array()
        .expect("the fixture is a case array")
        .clone()
}

#[test]
fn worker_phase_sequences_match_the_shared_fixture() {
    let binding = load_cases();
    let cases = &binding;
    assert!(
        cases.len() >= 7,
        "the shared table needs at least its seven pinned cases"
    );
    for case in cases {
        let name = case["name"].as_str().expect("every case is named");
        let events = parse_events(case);
        let expected = expected_of(case);
        assert_eq!(
            events.len(),
            expected.len(),
            "{name}: one expectation per event"
        );
        let task_id = "t1".to_owned();
        let mut track = None::<WorkerTrack>;
        // The host projection replays the same events — Queued creates
        // its row inside apply_worker, exactly as live.
        let mut projection = crate::host::projection::Snapshot::default();
        for (index, (event, want)) in events.iter().zip(expected.iter()).enumerate() {
            // Queued creates the row; everything else applies onto it.
            if let WorkerEvent::Queued { .. } = event {
                track = Some(WorkerTrack::new(task_id.clone()));
            } else if let Some(track) = track.as_mut() {
                track.apply(event);
            }
            projection.apply(&crate::host::HostEvent::Worker(event.clone()));
            let track = track
                .as_ref()
                .unwrap_or_else(|| panic!("{name}: a track exists"));
            let pending: Vec<String> = track
                .pending_questions
                .iter()
                .map(|question: &WorkerQuestion| question.request_id.clone())
                .collect();
            assert!(
                phase_matches(track.phase, &want.phase),
                "{name} step {index}: phase {:?} != {:?}",
                track.phase,
                want.phase
            );
            assert_eq!(
                track.waiting(),
                want.waiting,
                "{name} step {index}: waiting"
            );
            assert_eq!(pending, want.pending, "{name} step {index}: pending ids");

            // The HOST projection must agree with the shared table
            // fact for fact — it is what snapshots serialize from.
            let host = projection
                .workers
                .iter()
                .rev()
                .find(|worker| worker.track.task_id == task_id)
                .unwrap_or_else(|| panic!("{name} step {index}: the host row exists"));
            assert!(
                phase_matches(host.track.phase, &want.phase),
                "{name} step {index}: host phase {:?} != {:?}",
                host.track.phase,
                want.phase
            );
            assert_eq!(
                host.track.waiting(),
                want.waiting,
                "{name} step {index}: host waiting"
            );
            let host_pending: Vec<String> = host
                .track
                .pending_questions
                .iter()
                .map(|question: &WorkerQuestion| question.request_id.clone())
                .collect();
            assert_eq!(
                host_pending, want.pending,
                "{name} step {index}: host pending ids"
            );
        }
    }
}

/// §4.10 cancelled shared sample: `worker-tools.json` carries the real
/// `worker/tool` close vocabulary — the cancelled terminal and the
/// completed control — replayed here through the production
/// `WorkerActivity` merge exactly as the kernel's rows replay derives
/// them. The sample is a WorkerTool status: it never touches the task
/// status vocabulary.
#[test]
fn worker_tool_samples_replay_the_shared_fixture() {
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/mobile/fixtures/wire/worker-tools.json"
    ))
    .expect("the shared worker-tools fixture exists");
    let cases: serde_json::Value = serde_json::from_str(&text).expect("the fixture is valid JSON");
    for case in cases.as_array().expect("the fixture is a case array") {
        let name = case["name"].as_str().expect("every case is named");
        let events: Vec<WorkerEvent> = case["events"]
            .as_array()
            .expect("events are an array")
            .iter()
            .map(parse_wire_event)
            .collect();
        let task_id = events
            .iter()
            .find_map(|event| match event {
                WorkerEvent::Queued { task_id, .. } => Some(task_id.clone()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{name}: a queued event carries the task id"));
        let mut track = WorkerTrack::new(task_id.clone());
        let mut activity = crate::worker::activity::WorkerActivity::default();
        for event in &events {
            track.apply(event);
            activity.apply(event);
        }
        let want = &case["expect"];
        let tool_id = want["toolId"]
            .as_str()
            .expect("the expectation names a tool");
        let tool = activity
            .entries
            .iter()
            .find_map(|entry| match entry {
                crate::worker::activity::ActivityEntry::Tool(tool) if tool.id == tool_id => {
                    Some(tool)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("{name}: the tool entry survived the replay"));
        let want_status = want["status"].as_str().expect("a wire status word");
        let actual_status = match tool.status {
            crate::protocol::ToolStatus::Pending => "pending",
            crate::protocol::ToolStatus::InProgress => "in_progress",
            crate::protocol::ToolStatus::Completed => "completed",
            crate::protocol::ToolStatus::Failed => "failed",
            crate::protocol::ToolStatus::Cancelled => "cancelled",
        };
        assert_eq!(
            actual_status, want_status,
            "{name}: the replayed close is the shared status"
        );
        assert_eq!(
            tool.status.is_terminal(),
            want["terminal"].as_bool().expect("terminal is a bool"),
            "{name}: terminality agrees"
        );
        // The tool close never moves the task's own phase out of the
        // live vocabulary: cancelled is a tool outcome, never a task
        // status — the task itself is not finished by it.
        assert!(
            !track.phase.is_terminal(),
            "{name}: the task itself is still live — only its tool closed"
        );
    }
}
