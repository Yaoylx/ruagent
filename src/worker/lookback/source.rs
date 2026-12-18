//! The incremental build of one task's worker-activity lookback out of
//! the raw activity source the backend already persists — not a new
//! recording, and not any wire log (`iphone-loading-design-20261203.md`
//! §6, "读取范围与终态"). This module is the reader only: the derived
//! file itself (cache identity, creation, deletion with the session
//! host) and the host/RPC wiring are the next steps.
//!
//! Ordering, per build: measure the canonical source(s) of the task
//! (through the store's scope-checked path — never an arbitrary one)
//! first, and only then read the authoritative task record once, so
//! binding, status and `events_truncated` are at least as fresh as
//! the length they judge. Every measurement carries its own clock;
//! no answer is stamped at packaging time. A backend is fixed for
//! the builder's lifetime once any record proves one; the record of
//! every later build must agree or the build fails, because no
//! production path ever changes a task's backend. For a record whose
//! backend is not yet written, only the two canonical candidates are
//! measured — outcomes kept per path — and the record then decides:
//! a proven backend is adopted through its own source alone, and a
//! still-unproven answer rests on the probes, or — once the record
//! proves the writes stopped — on one final observation whose cutoff
//! is well defined.
//!
//! A terminal record (Completed, Failed, NeedsReview, Interrupted,
//! Unknown) proves per §1 that every source writer is released: the
//! length is re-taken after the record, a source missing at the first
//! open is re-opened once, and the step is `complete`. Abandoned,
//! Pending and Running never complete. Streaming reads `[C,
//! newline-before-L)` line by line; the partial tail is re-read from C
//! next time and projected once, whole; at a terminal read a remaining
//! partial line is write debris and only reported. A source that
//! existed in an earlier build and is gone or shorter now is an error,
//! never an empty page.
//!
//! Line envelopes are validated against what the writers can emit:
//! received lines carry `field`/`value` (with the event wrapper's
//! `prompt`/`message`), grok lines carry `prompt` plus one of
//! `message`/`sent`/`reply`. Anything else — `null`, `{}`, an empty
//! line — is corruption the writers cannot produce, an error at its
//! byte offset, not silent noise. ANY build error poisons the builder:
//! the partially advanced state and file are not a defined re-entry
//! point and must be discarded. Only the `end` of a successful
//! `finish_build` is publishable. Completion releases the projection
//! state; repeated builds rescan nothing.

use crate::worker::lookback::derived::{DerivedWriter, WriteError};
use crate::worker::lookback::projection::Replayer;
use crate::worker::task::{WorkTaskRecord, WorkTaskStatus, WorkTaskStore};
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};

use crate::worker::Backend;

/// The backend the record proves, or `None` when it carries no
/// backend state — exactly the pre-start lifecycle, in which no
/// source exists either. A record never carries several backends:
/// `load` rejects them before this conversion, so the legacy
/// "several backends" verdict is unexpressible.
fn backend_of(record: &WorkTaskRecord) -> Option<Backend> {
    record
        .backend()
        .map(crate::worker::task::BackendState::backend)
}

/// Only antigravity's `received` and grok's log are byte-budgeted;
/// for them `events_truncated` describes the lookback source. The
/// other backends' flag is about their wire logs, never read here.
fn events_truncated_of(backend: Backend, record: &WorkTaskRecord) -> bool {
    match (backend, record.backend()) {
        (Backend::Antigravity, Some(crate::worker::task::BackendState::Antigravity(state))) => {
            state.events_truncated
        }
        (Backend::Grok, Some(crate::worker::task::BackendState::Grok(state))) => {
            state.events_truncated
        }
        _ => false,
    }
}

/// One physical observation of a canonical source: what was found
/// (the open file and its length at that instant, or nothing) and
/// the clock of the observation itself — present or absent. No
/// answer is ever stamped later than the observation it reports.
struct Measure {
    file: Option<(fs::File, u64)>,
    at: u64,
}

/// The kind of gap the backend's own persistence proves — determined
/// by the BACKEND of the authoritative record read after L, never by
/// the profile name and never guessed. The two real shapes differ
/// (design §1): grok drops oversized lines mid-file and keeps writing
/// smaller ones after, so the gaps are at unknown positions and later
/// content exists; antigravity stops persisting altogether, so nothing
/// after the stop point exists at all. Neither supports claiming a
/// stop at the 8 MiB budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum SourceGap {
    /// Grok skipped lines that did not fit the budget but continued
    /// writing lines that did: gaps at unknown positions.
    SkippedLines,
    /// Antigravity stopped saving (over the combined budget or a write
    /// failure): everything after the stop is missing.
    StoppedSaving,
}

/// What one incremental build did and what the record proved about the
/// source at its reading time.
#[derive(Clone, Debug)]
pub(crate) struct BuildStep {
    /// Committed length of the derived file after this build; the file
    /// physically holds at least this many bytes because `finish_build`
    /// returned it.
    pub(crate) end: u64,
    /// Milliseconds when the length this build read to was taken — for
    /// a terminal record the re-taken one.
    pub(crate) read_through_ms: u64,
    /// The record proved a terminal state whose writers are all
    /// released.
    pub(crate) complete: bool,
    /// The source did not exist at this build's reading, after the
    /// terminal re-open when the record is terminal. Not an empty
    /// page: `never_started` says what the record proves.
    pub(crate) source_missing: bool,
    /// The record proves no backend ever ran: Pending without an
    /// owner, or Failed without an owner at `attempt == 0`.
    pub(crate) never_started: bool,
    /// The source's total length this build read against, or `None`
    /// when the source was missing. Zero bytes, noise-only content and
    /// contentless display are distinguishable through it.
    pub(crate) source_len: Option<u64>,
    /// A terminal read found a partial trailing line: write debris,
    /// never projected.
    pub(crate) trailing_partial: bool,
    /// `events_truncated` of antigravity or grok as of the record read
    /// after L; always false for the other backends.
    pub(crate) events_truncated: bool,
    /// The typed gap kind when `events_truncated` is set: which of the
    /// two real persistence gaps the backend's record proves. `None`
    /// whenever the flag is false.
    pub(crate) source_gap: Option<SourceGap>,
    /// Source bytes this build actually read: evidence that committed
    /// lines are never re-read.
    pub(crate) bytes_read: u64,
}

#[derive(Debug)]
pub(crate) enum SourceBuildError {
    Io(io::Error),
    /// The task record is missing or unreadable.
    Record(io::Error),
    /// The record contradicts itself or the backend fixed earlier.
    InconsistentRecord(String),
    /// A source line is nothing the writers can emit, at its byte
    /// offset in the source.
    CorruptSource {
        offset: u64,
        detail: String,
    },
    /// The file shrank below a previously observed length or the
    /// committed point, or vanished after earlier builds read it.
    SourceRewound {
        detail: String,
    },
    /// `prompt: true` event records in range while the antigravity
    /// record carries no binding contradict the write order.
    UnboundPromptFrames,
    DerivedWrite(WriteError),
    Poisoned,
}

impl std::fmt::Display for SourceBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "source read failed: {error}"),
            Self::Record(error) => write!(f, "task record read failed: {error}"),
            Self::InconsistentRecord(detail) => write!(f, "inconsistent task record: {detail}"),
            Self::CorruptSource { offset, detail } => {
                write!(f, "corrupt source line at byte {offset}: {detail}")
            }
            Self::SourceRewound { detail } => write!(f, "source rewound: {detail}"),
            Self::UnboundPromptFrames => write!(
                f,
                "antigravity prompt frames without a session binding contradict the write order"
            ),
            Self::DerivedWrite(error) => write!(f, "{error}"),
            Self::Poisoned => write!(f, "source builder is poisoned after an earlier build error"),
        }
    }
}

impl std::error::Error for SourceBuildError {}

impl From<io::Error> for SourceBuildError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<WriteError> for SourceBuildError {
    fn from(error: WriteError) -> Self {
        Self::DerivedWrite(error)
    }
}

/// The build clock (M2 K7): the crate's one fallible clock underneath,
/// with the test sequence injection on top. Errors surface as
/// SourceBuildError::Io — a measurement with a silently zeroed
/// timestamp would corrupt read-through ordering, so nothing is
/// clamped or defaulted here.
fn clock_ms() -> Result<u64, SourceBuildError> {
    #[cfg(test)]
    if let Some(sequence) = test_clock_sequence() {
        return Ok(sequence);
    }
    Ok(crate::persist::now_ms()?)
}

/// Tests cannot separate two observations by real milliseconds
/// without sleeping, and sleeping is banned: a build's observation
/// ORDER is what read-through semantics promise, so the test clock
/// is a controlled sequence instead. `install` makes every `clock_ms`
/// a strictly increasing sequence number, so two observations of the
/// same build always differ by their order regardless of wall speed.
/// Nothing but the clock values changes — the build path is
/// byte-identical. Parallel tests observe arbitrary sequence values
/// but never assert on them, so interference is impossible: ordering
/// within one build is what matters and the counter is monotone.
#[cfg(test)]
mod test_clock {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    static ENABLED: AtomicBool = AtomicBool::new(false);
    static SEQUENCE: AtomicU64 = AtomicU64::new(1);
    pub(super) fn sequence() -> Option<u64> {
        if ENABLED.load(Ordering::Acquire) {
            Some(SEQUENCE.fetch_add(1, Ordering::AcqRel))
        } else {
            None
        }
    }
    pub(super) fn install() {
        ENABLED.store(true, Ordering::Release);
    }
}

#[cfg(test)]
use test_clock::{install as install_test_clock, sequence as test_clock_sequence};

/// The statuses §1 proves to be written after every source writer was
/// released. Abandoned has no such evidence and never completes.
/// The typed gap of a backend whose record carried the truncation
/// flag: the backend is the authoritative fact of the record read
/// after L, so the kind is decided, never guessed. Only grok and
/// antigravity carry the flag at all (`events_truncated_of`).
fn gap_of(backend: Backend, events_truncated: bool) -> Option<SourceGap> {
    if !events_truncated {
        return None;
    }
    match backend {
        Backend::Grok => Some(SourceGap::SkippedLines),
        Backend::Antigravity => Some(SourceGap::StoppedSaving),
        _ => None,
    }
}

fn is_stopped(status: &WorkTaskStatus) -> bool {
    matches!(
        status,
        WorkTaskStatus::Completed
            | WorkTaskStatus::Failed
            | WorkTaskStatus::NeedsReview
            | WorkTaskStatus::Interrupted
            | WorkTaskStatus::Unknown
    )
}

/// The projection state of one task's incremental builds. Deliberately
/// writer-less: the derived file handle and everything writer-shaped
/// are per-build — created at the build's start, dropped at its end —
/// because an open writer must never sit in memory between builds
/// (the audit's retained-writer problem). What survives across builds
/// is exactly the merge-state the design §6 budgets: open tool ids,
/// the tail buffer, the commit point and the observed lengths.
pub(crate) struct SourceBuilder {
    task_id: String,
    /// The backend fixed by the first record that proves one.
    backend: Option<Backend>,
    /// The source commit point C: offset past the last projected line.
    commit: u64,
    /// The largest physically observed length of each canonical
    /// source — indexed by `grok_log` as 1/0 — across probes and
    /// reads of this builder, `None` while the file was absent or
    /// never seen. The sources are append-only, so once a length was
    /// observed, that file vanishing or measuring shorter is
    /// corruption, never an ordinary missing source. Only the
    /// observation of the SELECTED path is ever applied to a build.
    observed: [Option<u64>; 2],
    replayer: Replayer,
    projection: DerivedWriter,
    step: Option<BuildStep>,
    poisoned: bool,
}

// Test-only one-way timing effects, keyed exactly by `"{point}:{task}"`:
// `pre` fires synchronously before any record read of a build, `post`
// right after one — the points where production writers may legally
// append or finalize relative to reads. Each effect is consumed by its
// first firing, so builds cannot accumulate its writes; effects never
// block or wait.
#[cfg(test)]
type TestEffect = std::sync::Arc<dyn Fn() + Send + Sync>;
#[cfg(test)]
static TEST_EFFECTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, TestEffect>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// Installs one effect under its exact key; the returned key disarms it.
/// `pub(crate)` so the RPC-level tests (app_server/worker_activity_tests)
/// can place the same one-way timing effects through the real production
/// entry points instead of duplicating the mechanism.
#[cfg(test)]
pub(crate) fn install_test_effect(
    point: &str,
    task_id: &str,
    effect: impl Fn() + Send + Sync + 'static,
) -> String {
    let key = format!("{point}:{task_id}",);
    TEST_EFFECTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(key.clone(), std::sync::Arc::new(effect));
    key
}

#[cfg(test)]
pub(crate) fn disarm_test_effect(key: &str) {
    TEST_EFFECTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(key);
}

#[cfg(test)]
pub(crate) fn fire_test_effect(point: &str, task_id: &str) {
    let effect = TEST_EFFECTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&format!("{point}:{task_id}"));
    if let Some(effect) = effect {
        effect();
    }
}

impl SourceBuilder {
    pub(crate) fn new(task_id: &str) -> Self {
        Self {
            task_id: task_id.to_owned(),
            backend: None,
            commit: 0,
            observed: [None, None],
            replayer: Replayer::default(),
            projection: DerivedWriter::new(),
            step: None,
            poisoned: false,
        }
    }

    /// One incremental build. `writer` is this build's own positional
    /// writer at the committed end offset: created by the caller for
    /// this build alone and dropped with it. The merge state lives in
    /// the projection, never in the writer.
    pub(crate) fn build(
        &mut self,
        store: &WorkTaskStore,
        writer: &mut impl Write,
    ) -> Result<BuildStep, SourceBuildError> {
        if self.poisoned {
            return Err(SourceBuildError::Poisoned);
        }
        if let Some(step) = &self.step {
            // A completed repeat reads nothing: report that honestly
            // instead of the terminal build's count.
            let mut cached = step.clone();
            cached.bytes_read = 0;
            return Ok(cached);
        }
        match self.build_inner(store, writer) {
            Ok(step) => {
                if step.complete {
                    self.replayer = Replayer::default();
                    self.step = Some(step.clone());
                }
                Ok(step)
            }
            Err(error) => {
                self.poisoned = true;
                self.replayer = Replayer::default();
                Err(error)
            }
        }
    }

    fn load_record(&self, store: &WorkTaskStore) -> Result<WorkTaskRecord, SourceBuildError> {
        store
            .load(&self.task_id)
            .map_err(SourceBuildError::Record)?
            .ok_or_else(|| {
                SourceBuildError::InconsistentRecord(format!("no task record for {}", self.task_id))
            })
    }

    /// Opens one canonical source, returning `Ok(None)` for a
    /// genuinely absent file and propagating every other error —
    /// including a non-regular file at the path.
    fn open_source(
        &self,
        store: &WorkTaskStore,
        grok_log: bool,
    ) -> Result<Option<fs::File>, SourceBuildError> {
        match store.open_activity_source(&self.task_id, grok_log) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Opens one canonical source and captures its length at the same
    /// instant, through the same scope and regular-file checks as the
    /// reading path. The observation carries its own clock `at` — for
    /// an absent file the time of the absence — so no observation is
    /// ever stamped at packaging time. Permission problems and
    /// non-regular entries are errors, never mistaken for absence.
    /// The file is only measured, never read.
    fn measure(&self, store: &WorkTaskStore, grok_log: bool) -> Result<Measure, SourceBuildError> {
        match self.open_source(store, grok_log)? {
            Some(file) => {
                let len = file.metadata()?.len();
                Ok(Measure {
                    file: Some((file, len)),
                    at: clock_ms()?,
                })
            }
            None => Ok(Measure {
                file: None,
                at: clock_ms()?,
            }),
        }
    }

    /// One measurement of a canonical path against history: shorter
    /// than any earlier observation — of this build or of previous
    /// ones — is corruption; the running maximum is kept per path.
    fn note_presence(&mut self, index: usize, len: u64) -> Result<(), SourceBuildError> {
        if let Some(previous) = self.observed[index]
            && len < previous
        {
            return Err(SourceBuildError::SourceRewound {
                detail: format!("length {len} below the previously observed length {previous}"),
            });
        }
        self.observed[index] = Some(len.max(self.observed[index].unwrap_or(0)));
        Ok(())
    }

    /// The absence half of the observation: once this path was ever
    /// physically observed, its absence is corruption, never an
    /// ordinary missing source.
    fn note_absence(&mut self, index: usize) -> Result<(), SourceBuildError> {
        if self.observed[index].is_some() {
            return Err(SourceBuildError::SourceRewound {
                detail: "a previously observed canonical source vanished".into(),
            });
        }
        Ok(())
    }

    fn build_inner(
        &mut self,
        store: &WorkTaskStore,
        writer: &mut impl Write,
    ) -> Result<BuildStep, SourceBuildError> {
        // Fixed backend: one measurement of the selected canonical
        // source, then the single authoritative record read of the
        // build. Unproven routing observes FIRST: both canonical
        // candidates are measured once — outcomes kept per path,
        // errors included — then the one authoritative record read
        // decides. The observation strictly predates the record, so
        // every fact that judges the bytes postdates them, and the
        // snapshot's cutoff is the observation itself.
        if self.backend.is_none() {
            // Indexed exactly like `observed`: usize::from(grok_log),
            // so index 0 is `received` and index 1 the grok log. Each
            // probe carries its own observation time.
            let first = self.measure(store, false);
            #[cfg(test)]
            fire_test_effect("between_probes", &self.task_id);
            let second = self.measure(store, true);
            let probes: [Result<Measure, SourceBuildError>; 2] = [first, second];
            #[cfg(test)]
            fire_test_effect("pre", &self.task_id);
            let record = self.load_record(store)?;
            #[cfg(test)]
            fire_test_effect("post", &self.task_id);
            return match backend_of(&record) {
                Some(backend) => {
                    self.backend = Some(backend);
                    let selected = usize::from(backend == Backend::Grok);
                    // Only the selected path's outcome decides: the
                    // unrelated probe — file handle or error — is
                    // dropped untouched, and a terminal record's final
                    // observation supersedes even a probing error of
                    // the selected path.
                    let mut probes = probes;
                    let outcome =
                        std::mem::replace(&mut probes[selected], Ok(Measure { file: None, at: 0 }));
                    drop(probes);
                    let initial = match outcome {
                        Ok(measured) => measured,
                        Err(_) if is_stopped(&record.status) => Measure {
                            file: None,
                            at: clock_ms()?,
                        },
                        Err(error) => return Err(error),
                    };
                    self.build_routed(store, backend, initial, record, writer)
                }
                None => self.build_unproven(store, record, probes, writer),
            };
        }
        let backend = self.backend.expect("checked");
        let initial = self.measure(store, backend == Backend::Grok)?;
        #[cfg(test)]
        fire_test_effect("pre", &self.task_id);
        let record = self.load_record(store)?;
        #[cfg(test)]
        fire_test_effect("post", &self.task_id);
        self.build_routed(store, backend, initial, record, writer)
    }

    /// The shared body once the backend is proven: the initial
    /// measurement of the selected source strictly predates the
    /// authoritative record handed in — binding, truncation and
    /// terminal status always postdate the length they judge.
    /// `complete` for the empty-or-absent cases claims nothing more
    /// than the record proves. `store` is only used for the terminal
    /// re-open, the one observation that may postdate the record
    /// because a stopped task never writes again.
    fn build_routed(
        &mut self,
        store: &WorkTaskStore,
        backend: Backend,
        initial: Measure,
        record: WorkTaskRecord,
        writer: &mut impl Write,
    ) -> Result<BuildStep, SourceBuildError> {
        let mut read_through = initial.at;
        let (mut file, mut len) = match initial.file {
            Some((file, len)) => (Some(file), Some(len)),
            None => (None, None),
        };
        if backend_of(&record) != Some(backend) {
            return Err(SourceBuildError::InconsistentRecord(format!(
                "task record no longer carries its backend {backend:?}"
            )));
        }
        let terminal = is_stopped(&record.status);
        let never_started = record.owner_run_id.is_none()
            && (matches!(record.status, WorkTaskStatus::Pending)
                || (matches!(record.status, WorkTaskStatus::Failed) && record.attempt == 0));
        let events_truncated = events_truncated_of(backend, &record);
        // A terminal record proves the writers released: a source
        // missing at the open may have been created in the race before
        // the record existed, so re-open once; in any case the length
        // is re-taken now, and this final look — present or absent —
        // is the observation whose time the answer reports.
        if terminal {
            if file.is_none() {
                file = self.open_source(store, backend == Backend::Grok)?;
            }
            if let Some(open) = &file {
                let fresh = open.metadata()?.len();
                // A length smaller than the first measurement of this
                // same build proves shrinking.
                if let Some(previous) = len
                    && fresh < previous
                {
                    return Err(SourceBuildError::SourceRewound {
                        detail: format!("length {fresh} below the earlier measurement {previous}"),
                    });
                }
                len = Some(fresh);
            }
            read_through = clock_ms()?;
        }
        let selected = usize::from(backend == Backend::Grok);
        let Some(mut open) = file else {
            // The SELECTED source is absent — no other file of the
            // task speaks for it. Once this path was physically
            // observed, its absence is corruption, not a missing
            // source — including a file first probed before the
            // backend was even recorded.
            if self.observed[selected].is_some() {
                return Err(SourceBuildError::SourceRewound {
                    detail: "source vanished after earlier builds read it".into(),
                });
            }
            let end = self.projection.finish_build(writer)?;
            return Ok(BuildStep {
                end,
                // Running: the observation time of the measure itself.
                // Terminal: the final re-look, already stamped above.
                read_through_ms: read_through,
                complete: terminal,
                source_missing: true,
                never_started,
                source_len: None,
                trailing_partial: false,
                events_truncated,
                source_gap: gap_of(backend, events_truncated),
                bytes_read: 0,
            });
        };
        let len = len.expect("an open file was measured");
        if len < self.commit {
            return Err(SourceBuildError::SourceRewound {
                detail: format!("length {len} below the committed point {}", self.commit),
            });
        }
        if let Some(previous) = self.observed[selected]
            && len < previous
        {
            return Err(SourceBuildError::SourceRewound {
                detail: format!("length {len} below the previously observed length {previous}"),
            });
        }
        self.observed[selected] = Some(len.max(self.observed[selected].unwrap_or(0)));
        let grok_session =
            (backend == Backend::Grok).then(|| record.request.session.target_id().to_string());
        let antigravity_binding = if let (
            Backend::Antigravity,
            Some(crate::worker::task::BackendState::Antigravity(state)),
        ) = (backend, record.backend())
        {
            state
                .binding
                .as_ref()
                .map(|binding| binding.external_session_id.clone())
        } else {
            None
        };
        let (nl_end, trailing_partial, unbound_prompt, bytes_read) = self.stream(
            &mut open,
            len,
            grok_session.as_deref(),
            antigravity_binding.as_deref(),
            writer,
        )?;
        if unbound_prompt {
            return Err(SourceBuildError::UnboundPromptFrames);
        }
        let end = self.projection.finish_build(writer)?;
        self.commit = nl_end;
        Ok(BuildStep {
            end,
            read_through_ms: read_through,
            complete: terminal,
            source_missing: false,
            never_started: false,
            source_len: Some(len),
            trailing_partial: terminal && trailing_partial,
            events_truncated,
            source_gap: gap_of(backend, events_truncated),
            bytes_read,
        })
    }

    /// A build whose authoritative record still proves no backend.
    /// Nothing can be converted — the conversion is per-backend — so
    /// no file is read. The two canonical candidates were already
    /// measured BEFORE the record read (`probes`, at `probed_at`);
    /// while the record does not prove the writes stopped, the answer
    /// rests on that observation alone — re-probing would move it
    /// after the record it must inform. Once the record does prove
    /// the writes stopped, one final observation supersedes it: the
    /// writers can never write again, so its bytes and its clock are
    /// the snapshot's cutoff. Both files may legitimately exist (grok
    /// keeps its final message in `received` while its traffic lives
    /// in the log): unattributable bytes count as physical content
    /// either way, and nothing is guessed from them.
    fn build_unproven(
        &mut self,
        store: &WorkTaskStore,
        record: WorkTaskRecord,
        probes: [Result<Measure, SourceBuildError>; 2],
        writer: &mut impl Write,
    ) -> Result<BuildStep, SourceBuildError> {
        let terminal = is_stopped(&record.status);
        let never_started = record.owner_run_id.is_none()
            && (matches!(record.status, WorkTaskStatus::Pending)
                || (matches!(record.status, WorkTaskStatus::Failed) && record.attempt == 0));
        // The answer's observations: while the record does not prove
        // the writes stopped, the probes alone — nothing may be
        // re-probed after the record. Once it does prove the stop,
        // one final observation supersedes them, but their successful
        // sightings still count as physical evidence of this build:
        // a file seen at the first look and gone at the final one
        // vanished, which is corruption, never an empty page.
        let (observations, initial): (
            Vec<Result<Measure, SourceBuildError>>,
            &[Result<Measure, SourceBuildError>],
        ) = if terminal {
            (
                [false, true]
                    .into_iter()
                    .map(|grok_log| self.measure(store, grok_log))
                    .collect(),
                &probes,
            )
        } else {
            (probes.into_iter().collect(), &[])
        };
        let mut content = 0u64;
        let mut missing = true;
        let mut read_through = 0u64;
        // Successful first looks fold into the per-path history before
        // the final observation is judged, so the final probe is
        // compared against both. First-look io errors are superseded
        // with the rest of the first look; rewind evidence never is.
        for (index, outcome) in initial.iter().enumerate() {
            if let Ok(measured) = outcome
                && let Some((_, len)) = &measured.file
            {
                self.note_presence(index, *len)?;
            }
        }
        for (index, observation) in observations.into_iter().enumerate() {
            let measured = observation?;
            read_through = read_through.max(measured.at);
            match measured.file {
                Some((_, len)) => {
                    missing = false;
                    content += len;
                    self.note_presence(index, len)?;
                }
                None => self.note_absence(index)?,
            }
        }
        let end = self.projection.finish_build(writer)?;
        Ok(BuildStep {
            end,
            // The latest of the observations the answer rests on —
            // taken with each measure, never at packaging time.
            read_through_ms: read_through,
            // `complete` claims the last readable byte was projected;
            // bytes that exist but cannot be attributed are not
            // projected, so only absent or empty sources complete.
            complete: terminal && content == 0,
            source_missing: missing,
            never_started,
            source_len: if missing { None } else { Some(content) },
            trailing_partial: false,
            events_truncated: false,
            source_gap: None,
            bytes_read: 0,
        })
    }

    /// Streams `[C, newline-before-L)` of the open source, converting
    /// each complete line through the replayer into the derived
    /// writer. Reads exactly up to L, one line of memory at a time.
    /// Returns the commit candidate, whether a partial line follows
    /// it, whether an unbound antigravity prompt frame appeared, and
    /// the bytes read.
    fn stream(
        &mut self,
        file: &mut fs::File,
        len: u64,
        grok_session: Option<&str>,
        antigravity_binding: Option<&str>,
        writer: &mut impl Write,
    ) -> Result<(u64, bool, bool, u64), SourceBuildError> {
        file.seek(SeekFrom::Start(self.commit))?;
        let mut position = self.commit;
        let mut nl_end = self.commit;
        let mut bytes_read = 0u64;
        let mut line: Vec<u8> = Vec::new();
        let mut line_start = self.commit;
        let mut unbound_prompt = false;
        let mut chunk = [0u8; 64 * 1024];
        while position < len {
            let want = ((len - position) as usize).min(chunk.len());
            let read = file.read(&mut chunk[..want])?;
            if read == 0 {
                return Err(SourceBuildError::SourceRewound {
                    detail: format!("source ended at {position} below the measured length {len}"),
                });
            }
            bytes_read += read as u64;
            for &byte in &chunk[..read] {
                position += 1;
                line.push(byte);
                if byte == b'\n' {
                    self.line(
                        &line,
                        line_start,
                        grok_session,
                        antigravity_binding,
                        &mut unbound_prompt,
                        writer,
                    )?;
                    nl_end = position;
                    line.clear();
                    line_start = position;
                }
            }
        }
        Ok((nl_end, !line.is_empty(), unbound_prompt, bytes_read))
    }

    /// Validates one line against what the writers can emit and
    /// converts it. Everything else is corruption at `offset`, never
    /// silent noise. The parse is layered through `RawValue`: the
    /// fixed persistent envelope is deserialized shallowly, and the
    /// wrapped message is then parsed with the full depth budget for
    /// its own bytes — the live adapters' parser accepts the same
    /// nesting for a wire message, so persisting it inside the
    /// envelope must not push the line past the limit. The raw borrow
    /// captures validate the bytes without copying them; no whole
    /// line is parsed twice and no copy of a message is retained.
    fn line(
        &mut self,
        line: &[u8],
        offset: u64,
        grok_session: Option<&str>,
        antigravity_binding: Option<&str>,
        unbound_prompt: &mut bool,
        writer: &mut impl Write,
    ) -> Result<(), SourceBuildError> {
        let corrupt = |detail: &str| SourceBuildError::CorruptSource {
            offset,
            detail: detail.to_owned(),
        };
        /// The shallow persistent envelope: `field` plain, `value`
        /// a REQUIRED borrowed raw capture — `Option` here would
        /// conflate a missing key with an explicit JSON null, and
        /// null is a legal value of real records: pi's Inspect/
        /// Import/Configure answer `Ok(null)` into `native_result`
        /// (pi_worker.rs:804/430), the adapter reports
        /// `finalText: null` into `final_message` (:433/436), and
        /// generic's RPC success result is null (acp.rs:494,
        /// generic_worker.rs:771). The capture validates the bytes
        /// iteratively, so no recursion budget is spent on the
        /// wrapped message here.
        #[derive(Deserialize)]
        struct Envelope<'a> {
            field: Option<String>,
            #[serde(borrow)]
            value: &'a RawValue,
        }
        /// The persistent wrapper of one event record: prompt-backed
        /// backends and pi differ in the stamp key; generic stores
        /// the raw ACP message and never reaches this struct.
        #[derive(Deserialize)]
        struct Wrapper<'a> {
            prompt: Option<bool>,
            phase: Option<String>,
            #[serde(borrow)]
            message: Option<&'a RawValue>,
        }
        /// True whenever the key is present, whatever it holds —
        /// real grok replies can carry `result: null`, and `Option`
        /// captures could not tell that from an absent key. The
        /// content is skipped iteratively: `sent`/`reply` frames are
        /// transport records the conversion never consumes.
        fn present<'de, D>(deserializer: D) -> Result<bool, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            serde::de::IgnoredAny::deserialize(deserializer).map(|_| true)
        }
        /// One grok log line: `prompt` plus exactly the frames of the
        /// wire — `message`, `sent` or `reply`.
        #[derive(Deserialize)]
        struct GrokLine<'a> {
            prompt: Option<bool>,
            #[serde(borrow)]
            message: Option<&'a RawValue>,
            #[serde(default, deserialize_with = "present")]
            sent: bool,
            #[serde(default, deserialize_with = "present")]
            reply: bool,
        }
        /// Parses the captured bytes into a `Value` with the full
        /// depth budget the live wire parse has.
        fn deep<'x>(
            raw: &RawValue,
            corrupt: impl Fn(&str) -> SourceBuildError + 'x,
        ) -> Result<Value, SourceBuildError> {
            serde_json::from_str(raw.get()).map_err(|error| {
                corrupt(&format!("the wrapped message is not valid JSON: {error}"))
            })
        }
        let delta = match self.backend {
            Some(Backend::Grok) => {
                let parsed: GrokLine = serde_json::from_slice(line).map_err(|error| {
                    corrupt(&format!("not the JSON object the writers emit: {error}"))
                })?;
                let message = match (parsed.message, parsed.sent, parsed.reply) {
                    (Some(message), false, false) => deep(message, &corrupt)?,
                    (None, true, false) | (None, false, true) => {
                        // `sent`/`reply` frames convert nothing; the
                        // skip already validated their bytes.
                        return Ok(());
                    }
                    // Writers emit exactly one of the three keys per
                    // line: none or several at once is corruption.
                    _ => {
                        return Err(corrupt(
                            "grok log lines carry exactly one of message, sent or reply",
                        ));
                    }
                };
                let frame = crate::worker::activity::Frame {
                    message: &message,
                    stamp: crate::worker::activity::Stamp::Prompt(parsed.prompt.unwrap_or(false)),
                    binding: grok_session,
                };
                self.replayer.project(Backend::Grok, frame)
            }
            Some(backend) => {
                let envelope: Envelope = serde_json::from_slice(line).map_err(|error| {
                    corrupt(&format!("not the JSON object the writers emit: {error}"))
                })?;
                let Some(field) = envelope.field else {
                    return Err(corrupt("received records carry a string field"));
                };
                let value = envelope.value;
                if field != "event" {
                    // delivery chunks, observations, results — nulls
                    // included: not display traffic. The capture
                    // already validated the bytes; nothing deeper is
                    // needed.
                    return Ok(());
                }
                if value.get().trim() == "null" {
                    // Wire messages are objects (acp.rs requires
                    // jsonrpc 2.0 and a method): a null EVENT value
                    // is corruption, unlike the null results above.
                    return Err(corrupt("event values are messages, never null"));
                }
                let (message, prompt, phase) = if backend == Backend::Generic {
                    // Generic persists the raw ACP message as the
                    // event value itself — an object, like on the wire.
                    let message = deep(value, &corrupt)?;
                    if !message.is_object() {
                        return Err(corrupt("generic event values are ACP messages"));
                    }
                    (message, None, None)
                } else {
                    let wrapper: Wrapper = serde_json::from_str(value.get())
                        .map_err(|error| corrupt(&format!("event values are objects: {error}")))?;
                    // What each writer stamps: pi `phase`, the others
                    // `prompt`; all carry `message`.
                    if backend == Backend::Pi {
                        if wrapper.phase.is_none() {
                            return Err(corrupt("event values carry phase"));
                        }
                    } else if wrapper.prompt.is_none() {
                        return Err(corrupt("event values carry prompt"));
                    }
                    if backend == Backend::Antigravity
                        && antigravity_binding.is_none()
                        && wrapper.prompt == Some(true)
                    {
                        *unbound_prompt = true;
                    }
                    let message = wrapper
                        .message
                        .ok_or_else(|| corrupt("event values carry message"))?;
                    (deep(message, &corrupt)?, wrapper.prompt, wrapper.phase)
                };
                // The borrowed frame the replayer converts: the parsed
                // message with the stamp and binding the line carried —
                // no synthetic record is re-encoded.
                let stamp = if backend == Backend::Generic {
                    crate::worker::activity::Stamp::Raw
                } else if backend == Backend::Pi {
                    crate::worker::activity::Stamp::Phase(phase.as_deref().unwrap_or(""))
                } else {
                    crate::worker::activity::Stamp::Prompt(prompt.unwrap_or(false))
                };
                let frame = crate::worker::activity::Frame {
                    message: &message,
                    stamp,
                    binding: antigravity_binding,
                };
                self.replayer.project(backend, frame)
            }
            // No backend: no source was ever opened for it, so a line
            // here cannot be attributed at all rather than skipped.
            None => {
                return Err(corrupt(
                    "the record names no backend, so no conversion is defined",
                ));
            }
        };
        if let Some(delta) = delta {
            self.projection.push(writer, &delta)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{ProjectIdentity, RuagentPaths};
    use crate::worker::lookback::derived::ReverseReader;
    use crate::worker::task::encode_received_line;
    use crate::worker::{CheckoutMode, WorkRequest, WorkerSession};
    use serde_json::{Value, json};
    use std::io::Write;
    use std::path::PathBuf;

    struct Fx {
        tree: crate::testing::util::TempTree,
        project_root: PathBuf,
        paths: RuagentPaths,
        project: ProjectIdentity,
    }

    impl Fx {
        fn new() -> Self {
            let tree = crate::testing::util::TempTree::unique("worker-source");
            let home = tree.path().join("home");
            let project_root = tree.path().join("project");
            fs::create_dir_all(&home).unwrap();
            fs::create_dir_all(&project_root).unwrap();
            let paths = RuagentPaths::from_root_for_test(home);
            let project = ProjectIdentity::from_recorded_root(&project_root, true).unwrap();
            Self {
                tree,
                project_root,
                paths,
                project,
            }
        }

        fn store(&self, session: uuid::Uuid) -> WorkTaskStore {
            WorkTaskStore::open(&self.paths, self.project.clone(), Some(session.to_string()))
                .unwrap()
        }

        fn create(&self, task_id: &str, mode: CheckoutMode) -> uuid::Uuid {
            let session = uuid::Uuid::new_v4();
            self.store(session)
                .create_pending(&WorkRequest {
                    worker_profile: Some("profile".into()),
                    pi_operation: Default::default(),
                    task_id: task_id.into(),
                    prompt: "p".into(),
                    cwd: self.project_root.clone(),
                    session_cwd: None,
                    session: WorkerSession::New {
                        session_id: session,
                    },
                    checkout_mode: mode,
                    baseline: None,
                    system_prompt: None,
                    rules_hash: None,
                })
                .unwrap();
            session
        }
    }

    fn task_file(root: &PathBuf, task_id: &str) -> PathBuf {
        root.join("home")
            .join("projects")
            .join(
                ProjectIdentity::from_recorded_root(&root.join("project"), true)
                    .unwrap()
                    .key,
            )
            .join("tasks")
            .join(format!("{task_id}.json"))
    }

    fn received_file(fx: &Fx, task_id: &str) -> PathBuf {
        task_file(&fx.tree.path().to_path_buf(), task_id)
            .with_extension("received")
            .join("content.jsonl")
    }

    fn grok_file(fx: &Fx, task_id: &str) -> PathBuf {
        task_file(&fx.tree.path().to_path_buf(), task_id).with_extension("grok.events.jsonl")
    }

    /// Rewrites the persisted record through the store's own shape:
    /// load, mutate, atomically write — no constructor is faked. The
    /// outer session id only constrains creation; any store of the
    /// project loads the same record.
    fn mutate_at(root: &PathBuf, task_id: &str, mutation: impl FnOnce(&mut WorkTaskRecord)) {
        let probe = WorkTaskStore::open(
            &RuagentPaths::from_root_for_test(root.join("home")),
            ProjectIdentity::from_recorded_root(&root.join("project"), true).unwrap(),
            Some(uuid::Uuid::new_v4().to_string()),
        )
        .unwrap();
        let mut record = probe.load(task_id).unwrap().unwrap();
        mutation(&mut record);
        let json = serde_json::to_string_pretty(&record).unwrap();
        crate::persist::atomic_write(&task_file(root, task_id), &json).unwrap();
    }

    fn mutate(fx: &Fx, task_id: &str, mutation: impl FnOnce(&mut WorkTaskRecord)) {
        mutate_at(&fx.tree.path().to_path_buf(), task_id, mutation);
    }

    fn write_source(path: &PathBuf, bytes: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn append_source(path: &PathBuf, bytes: &str) {
        let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
        file.write_all(bytes.as_bytes()).unwrap();
        file.sync_data().unwrap();
    }

    fn start_build(fx: &Fx, task_id: &str) -> (SourceBuilder, PathBuf) {
        // One directory per derived journal: test data hygiene only —
        // the write lock never collapsed across journals
        // (`with_extension` keeps the full stem), and the real root
        // cause of the parallel-run flakiness was never identified.
        let dir = fx.tree.path().join(format!("derived-{task_id}"));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("context.jsonl");
        // Created empty; builds append through per-build writers.
        fs::File::create(&path).unwrap();
        (SourceBuilder::new(task_id), path)
    }

    /// The test build's writer: appending at the end, like the
    /// production positional writer at the committed offset — tests
    /// never write before the end, so append-mode is the same bytes.
    fn build_writer(path: &PathBuf) -> impl Write {
        fs::OpenOptions::new().append(true).open(path).unwrap()
    }

    /// The display entries the derived file reassembles to: tools at
    /// their newest unit as `tool:<status>`, text/thinking concatenated
    /// from unit 0.
    fn derived_entries(path: &PathBuf) -> Vec<(String, String)> {
        let bytes = fs::read(path).unwrap();
        let mut units: Vec<(u64, u64, String, String)> = Vec::new();
        for raw in bytes.split_inclusive(|byte| *byte == b'\n') {
            if raw.is_empty() {
                continue;
            }
            let line: Value = serde_json::from_slice(raw).unwrap();
            let (o, u, k, d) = (
                line["o"].as_u64().unwrap(),
                line["u"].as_u64().unwrap(),
                line["k"].as_str().unwrap().to_owned(),
                line["d"].as_str().unwrap().to_owned(),
            );
            match units.iter_mut().find(|unit| unit.0 == o && unit.1 == u) {
                Some(unit) => unit.3.push_str(&d),
                None => units.push((o, u, k, d)),
            }
        }
        let mut ordinals: Vec<u64> = Vec::new();
        for unit in &units {
            if !ordinals.contains(&unit.0) {
                ordinals.push(unit.0);
            }
        }
        let mut entries = Vec::new();
        for ordinal in ordinals {
            let mine: Vec<&(u64, u64, String, String)> =
                units.iter().filter(|unit| unit.0 == ordinal).collect();
            match mine[0].2.as_str() {
                "tool" => {
                    let newest = mine.iter().max_by_key(|unit| unit.1).unwrap();
                    let tool: Value = serde_json::from_str(&newest.3).unwrap();
                    entries.push((
                        format!("tool:{}", tool["status"].as_str().unwrap()),
                        tool["title"].as_str().unwrap().to_owned(),
                    ));
                }
                kind => {
                    let mut sorted = mine.clone();
                    sorted.sort_by_key(|unit| unit.1);
                    let mut content = String::new();
                    for unit in sorted {
                        content.push_str(&unit.3);
                    }
                    entries.push((kind.to_owned(), content));
                }
            }
        }
        entries
    }

    fn received_event(prompt: bool, message: Value) -> String {
        let mut line = encode_received_line(&json!({
            "field": "event",
            "value": {"prompt": prompt, "message": message},
        }));
        line.push('\n');
        line
    }

    fn tool_call_frame(id: &str, title: &str) -> Value {
        json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":id,"title":title,"kind":"execute"}}})
    }

    fn text_message(text: &str) -> Value {
        json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{
            "sessionUpdate":"agent_message_chunk",
            "content":{"type":"text","text":text},
        }}})
    }

    fn tool_open(id: &str, title: &str) -> Value {
        json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{
            "sessionUpdate":"tool_call",
            "toolCallId": id,
            "title": title,
            "kind": "read",
            "rawInput": {"path": "/tmp/report.rs"},
        }}})
    }

    fn tool_done(id: &str) -> Value {
        json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{
            "sessionUpdate":"tool_call_update",
            "toolCallId": id,
            "status": "completed",
        }}})
    }

    fn running_codex(fx: &Fx, task_id: &str) -> uuid::Uuid {
        let session = fx.create(task_id, CheckoutMode::CurrentDirectory);
        mutate(fx, task_id, |record| {
            record.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Codex(Box::default()),
            ));
            record.owner_run_id = Some("run-1".into());
            record.attempt = 1;
            record.status = WorkTaskStatus::Running;
        });
        session
    }

    #[test]
    fn partial_line_is_re_read_once_and_committed_lines_never_again() {
        let fx = Fx::new();
        running_codex(&fx, "task");
        let source = received_file(&fx, "task");
        let first = received_event(true, text_message("first "));
        let second = received_event(true, text_message("second "));
        let half = &second[..second.len() / 2];
        write_source(&source, &format!("{first}{half}"));
        let store = fx.store(uuid::Uuid::new_v4());
        let (mut builder, derived) = start_build(&fx, "task");
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        assert!(!step.complete);
        assert!(!step.trailing_partial);
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "first ".to_owned())]
        );
        assert_eq!(step.bytes_read, (first.len() + half.len()) as u64);
        // Finish the half line, then more complete content.
        let rest = &second[second.len() / 2..];
        let third = format!(
            "{}{}{}",
            received_event(true, tool_open("r1", "Read")),
            received_event(true, tool_done("r1")),
            received_event(true, text_message("third")),
        );
        append_source(&source, &format!("{rest}{third}"));
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        // The committed first line is never re-read: the second build
        // covers exactly the remnant — the half line — plus the new
        // bytes after it.
        assert_eq!(
            step.bytes_read,
            (half.len() + rest.len() + third.len()) as u64
        );
        assert_eq!(
            derived_entries(&derived),
            vec![
                ("text".to_owned(), "first second ".to_owned()),
                (
                    "tool:completed".to_owned(),
                    "Read /tmp/report.rs".to_owned()
                ),
                ("text".to_owned(), "third".to_owned()),
            ]
        );
    }

    /// Arms the pre-measurement or post-record timing point of `task`
    /// builds with one synchronous write effect.
    fn arm_effect(point: &str, task_id: &str, effect: impl Fn() + Send + Sync + 'static) -> String {
        install_test_effect(point, task_id, effect)
    }

    #[test]
    fn append_between_length_and_record_waits_while_running() {
        let fx = Fx::new();
        // The task id is unique per effect-using test: effects are
        // keyed by it, and parallel tests must never fire each other's.
        running_codex(&fx, "appendrace");
        let source = received_file(&fx, "appendrace");
        let store = fx.store(uuid::Uuid::new_v4());
        let (mut builder, derived) = start_build(&fx, "appendrace");
        // A first build adopts the backend while the source does not
        // exist yet; the racing build below is the second one, where
        // the measurement precedes the effect.
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        assert!(step.source_missing);
        write_source(&source, &received_event(true, text_message("committed ")));
        let appended = received_event(true, text_message("appended"));
        let appended_len = appended.len() as u64;
        let hook_source = source.clone();
        let key = arm_effect("pre", "appendrace", move || {
            append_source(&hook_source, &appended);
        });
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        disarm_test_effect(&key);
        assert!(!step.complete);
        // The append landed after L, inside the record-read window:
        // this build cannot include it.
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "committed ".to_owned())]
        );
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "committed appended".to_owned())]
        );
        // The second build read only the appended line itself.
        assert_eq!(step.bytes_read, appended_len);
    }

    #[test]
    fn terminal_record_re_measures_and_completes_in_one_build() {
        let fx = Fx::new();
        running_codex(&fx, "termrace");
        let source = received_file(&fx, "termrace");
        // A quiet first build adopts the backend while the source is
        // absent; the racing build below then measures before the
        // effect fires. The append and the terminal write both land
        // inside that build — after L, before the record is read — so
        // the terminal re-measure makes the line part of the final
        // read.
        let store = fx.store(uuid::Uuid::new_v4());
        let (mut builder, derived) = start_build(&fx, "termrace");
        builder.build(&store, &mut build_writer(&derived)).unwrap();
        write_source(&source, &received_event(true, text_message("committed ")));
        let hook_source = source.clone();
        let root = fx.tree.path().to_path_buf();
        let key = arm_effect("pre", "termrace", move || {
            append_source(
                &hook_source,
                &received_event(true, text_message("appended")),
            );
            mutate_at(&root, "termrace", |record| {
                record.status = WorkTaskStatus::Completed;
            });
        });
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        disarm_test_effect(&key);
        assert!(step.complete);
        assert!(!step.source_missing);
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "committed appended".to_owned())]
        );
        // Completion released the state: repeated builds rescan
        // nothing and re-read no source bytes.
        let again = builder.build(&store, &mut build_writer(&derived)).unwrap();
        assert!(again.complete);
        assert_eq!(again.end, step.end);
    }

    #[test]
    fn backendless_record_build_sees_source_and_completion_in_one_pass() {
        // The one-way production sequence of the review: A reads a
        // record with no backend at all, then — all inside the same
        // build, before the authoritative record read — the backend
        // state is saved, a valid event is written, and the task
        // finishes. The SAME build must project the event and
        // complete, never latching the backendless state as missing.
        let fx = Fx::new();
        fx.create("backendless", CheckoutMode::CurrentDirectory);
        let root = fx.tree.path().to_path_buf();
        let source = received_file(&fx, "backendless");
        let key = arm_effect("pre", "backendless", move || {
            mutate_at(&root, "backendless", |record| {
                record.backend = crate::worker::task::BackendField(Some(
                    crate::worker::task::BackendState::Codex(Box::default()),
                ));
                record.owner_run_id = Some("run-1".into());
                record.attempt = 1;
                record.status = WorkTaskStatus::Completed;
            });
            write_source(&source, &received_event(true, text_message("the event")));
        });
        let store = fx.store(uuid::Uuid::new_v4());
        let (mut builder, derived) = start_build(&fx, "backendless");
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        disarm_test_effect(&key);
        assert!(step.complete);
        assert!(!step.source_missing);
        assert!(!step.never_started);
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "the event".to_owned())]
        );
        // The next build is the released terminal cache: no rescan.
        let again = builder.build(&store, &mut build_writer(&derived)).unwrap();
        assert!(again.complete);

        // A backend already known from an earlier build whose source
        // is absent at the first open (ENOENT), then is created before
        // the terminal record read: the same build must re-open and
        // complete, exactly the design §6 line-144 race.
        let fx = Fx::new();
        running_codex(&fx, "latereopen");
        let root = fx.tree.path().to_path_buf();
        let source = received_file(&fx, "latereopen");
        let store = fx.store(uuid::Uuid::new_v4());
        let (mut builder, derived) = start_build(&fx, "latereopen");
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        assert!(step.source_missing);
        let key = arm_effect("pre", "latereopen", move || {
            write_source(
                &source,
                &received_event(true, text_message("late creation")),
            );
            mutate_at(&root, "latereopen", |record| {
                record.status = WorkTaskStatus::Interrupted;
            });
        });
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        disarm_test_effect(&key);
        assert!(step.complete);
        assert!(!step.source_missing);
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "late creation".to_owned())]
        );
    }

    #[test]
    fn completion_states_follow_the_write_order_evidence() {
        for (status, expect_complete) in [
            (WorkTaskStatus::Completed, true),
            (WorkTaskStatus::Failed, true),
            (WorkTaskStatus::NeedsReview, true),
            (WorkTaskStatus::Interrupted, true),
            (WorkTaskStatus::Unknown, true),
            (WorkTaskStatus::Abandoned, false),
            (WorkTaskStatus::Pending, false),
            (WorkTaskStatus::Running, false),
        ] {
            let fx = Fx::new();
            fx.create("task", CheckoutMode::CurrentDirectory);
            mutate(&fx, "task", |record| {
                record.backend = crate::worker::task::BackendField(Some(
                    crate::worker::task::BackendState::Codex(Box::default()),
                ));
                if !matches!(status, WorkTaskStatus::Pending) {
                    record.owner_run_id = Some("run-1".into());
                    record.attempt = 1;
                }
                record.status = status.clone();
            });
            write_source(
                &received_file(&fx, "task"),
                &received_event(true, text_message("text")),
            );
            let (mut builder, derived) = start_build(&fx, "task");
            let step = builder
                .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
                .unwrap();
            assert_eq!(step.complete, expect_complete, "{status:?}");
        }
    }

    #[test]
    fn trailing_partial_is_reported_only_at_terminal() {
        let fx = Fx::new();
        running_codex(&fx, "task");
        let source = received_file(&fx, "task");
        let complete_line = received_event(true, text_message("whole"));
        let partial = "{\"field\":\"event\",\"value\":{\"prompt\":true,\"mes";
        write_source(&source, &format!("{complete_line}{partial}"));
        let store = fx.store(uuid::Uuid::new_v4());
        let (mut builder, derived) = start_build(&fx, "task");
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        assert!(!step.trailing_partial);
        mutate(&fx, "task", |record| record.status = WorkTaskStatus::Failed);
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        assert!(step.complete);
        assert!(step.trailing_partial);
    }

    #[test]
    fn missing_source_distinguishes_never_started_zero_bytes_and_unproven() {
        let fx = Fx::new();
        fx.create("pending", CheckoutMode::CurrentDirectory);
        let (mut builder, derived) = start_build(&fx, "pending");
        let step = builder
            .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
            .unwrap();
        assert!(step.source_missing);
        assert!(step.never_started);
        assert_eq!(step.source_len, None);
        assert!(!step.complete);

        // mark_pending_failure's shape: Failed, no owner, attempt 0.
        fx.create("preclaim", CheckoutMode::CurrentDirectory);
        mutate(&fx, "preclaim", |record| {
            record.status = WorkTaskStatus::Failed;
        });
        let (mut builder, derived) = start_build(&fx, "preclaim");
        let step = builder
            .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
            .unwrap();
        assert!(step.source_missing);
        assert!(step.never_started);
        assert!(step.complete);

        // Ran but nothing readable: never-started cannot be claimed.
        fx.create("ran", CheckoutMode::CurrentDirectory);
        mutate(&fx, "ran", |record| {
            record.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Codex(Box::default()),
            ));
            record.owner_run_id = Some("run-1".into());
            record.attempt = 1;
            record.status = WorkTaskStatus::Completed;
        });
        let (mut builder, derived) = start_build(&fx, "ran");
        let step = builder
            .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
            .unwrap();
        assert!(step.source_missing);
        assert!(!step.never_started);
        assert!(step.complete);

        // A real zero-byte source — grok creates its log before saving
        // backend state — is neither missing nor content: len 0.
        fx.create("empty", CheckoutMode::Worktree);
        mutate(&fx, "empty", |record| {
            record.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Grok(Box::default()),
            ));
            record.owner_run_id = Some("run-1".into());
            record.attempt = 1;
            record.status = WorkTaskStatus::Running;
        });
        write_source(&grok_file(&fx, "empty"), "");
        let (mut builder, derived) = start_build(&fx, "empty");
        let step = builder
            .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
            .unwrap();
        assert!(!step.source_missing);
        assert_eq!(step.source_len, Some(0));
        assert_eq!(derived_entries(&derived), Vec::<(String, String)>::new());
    }

    #[test]
    fn grok_attribution_uses_the_record_session_target() {
        let fx = Fx::new();
        let session = fx.create("task", CheckoutMode::Worktree);
        mutate(&fx, "task", |record| {
            record.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Grok(Box::default()),
            ));
            record.owner_run_id = Some("run-1".into());
            record.attempt = 1;
            record.status = WorkTaskStatus::Running;
        });
        let target = session.to_string();
        let foreign = uuid::Uuid::new_v4().to_string();
        let grok_line = |session: Option<&str>, text: &str| {
            let mut message = text_message(text);
            if let Some(session) = session {
                message["params"]["sessionId"] = Value::String(session.into());
            }
            let mut line = json!({"prompt": true, "message": message}).to_string();
            line.push('\n');
            line
        };
        let mut sent = json!({"prompt": true, "sent": {"method": "session/prompt"}}).to_string();
        sent.push('\n');
        write_source(
            &grok_file(&fx, "task"),
            &format!(
                "{}{}{}{}",
                grok_line(None, "no session"),
                grok_line(Some(&foreign), "foreign"),
                sent,
                grok_line(Some(&target), "mine"),
            ),
        );
        let (mut builder, derived) = start_build(&fx, "task");
        builder
            .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
            .unwrap();
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "mine".to_owned())]
        );
    }

    #[test]
    fn antigravity_binding_filters_and_unbound_prompt_frames_fail() {
        let fx = Fx::new();
        let session = fx.create("task", CheckoutMode::CurrentDirectory);
        mutate(&fx, "task", |record| {
            let mut state = crate::worker::backend::antigravity::AntigravityTaskRecord::default();
            state.binding = Some(crate::worker::backend::antigravity::AntigravityBinding {
                profile_id: "profile".into(),
                external_session_id: "ext-1".into(),
                local_session_id: session,
                cwd: record.request.cwd.clone(),
                command: record.request.cwd.join("ag"),
            });
            record.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Antigravity(Box::new(state)),
            ));
            record.owner_run_id = Some("run-1".into());
            record.attempt = 1;
            record.status = WorkTaskStatus::Running;
        });
        let mut foreign = text_message("foreign");
        foreign["params"]["sessionId"] = Value::String("ext-2".into());
        let mut own = text_message("own");
        own["params"]["sessionId"] = Value::String("ext-1".into());
        write_source(
            &received_file(&fx, "task"),
            &format!(
                "{}{}",
                received_event(true, foreign),
                received_event(true, own)
            ),
        );
        let (mut builder, derived) = start_build(&fx, "task");
        builder
            .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
            .unwrap();
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "own".to_owned())]
        );

        // Prompt frames without any binding contradict the write order:
        // the build fails and the builder is unusable afterwards.
        let fx = Fx::new();
        fx.create("task", CheckoutMode::CurrentDirectory);
        mutate(&fx, "task", |record| {
            record.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Antigravity(Box::default()),
            ));
            record.owner_run_id = Some("run-1".into());
            record.attempt = 1;
            record.status = WorkTaskStatus::Running;
        });
        write_source(
            &received_file(&fx, "task"),
            &received_event(true, text_message("prompt frame")),
        );
        let (mut builder, derived) = start_build(&fx, "task");
        let error = builder
            .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
            .unwrap_err();
        assert!(
            matches!(error, SourceBuildError::UnboundPromptFrames),
            "expected UnboundPromptFrames, got {error}"
        );
        assert!(matches!(
            builder
                .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
                .unwrap_err(),
            SourceBuildError::Poisoned
        ));
    }

    #[test]
    fn legal_noise_is_skipped_corruption_is_located_not_skipped() {
        let fx = Fx::new();
        running_codex(&fx, "task");
        let source = received_file(&fx, "task");
        // Legal non-display noise the writers do emit.
        let mut noise = encode_received_line(&json!({
            "field": "delivery_chunk",
            "value": "noise",
        }));
        noise.push('\n');
        let good = received_event(true, text_message("kept"));
        // A line no writer can emit after the noise: its byte offset
        // must be exactly the noise line's encoded length.
        write_source(&source, &format!("{noise}{good}{{not json}}\n"));
        let store = fx.store(uuid::Uuid::new_v4());
        let (mut builder, derived) = start_build(&fx, "task");
        let error = builder
            .build(&store, &mut build_writer(&derived))
            .unwrap_err();
        match error {
            SourceBuildError::CorruptSource { offset, .. } => {
                assert_eq!(offset, (noise.len() + good.len()) as u64);
            }
            other => panic!("expected CorruptSource, got {other}"),
        }
        assert!(matches!(
            builder
                .build(&store, &mut build_writer(&derived))
                .unwrap_err(),
            SourceBuildError::Poisoned
        ));

        // Noise alone commits fine and projects nothing — distinguishable
        // from a zero-byte source by source_len.
        let fx = Fx::new();
        running_codex(&fx, "task");
        write_source(&received_file(&fx, "task"), &noise);
        let (mut builder, derived) = start_build(&fx, "task");
        let step = builder
            .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
            .unwrap();
        assert_eq!(step.source_len, Some(noise.len() as u64));
        assert_eq!(derived_entries(&derived), Vec::<(String, String)>::new());

        // A bare `null` line is corruption too, at offset 0.
        let fx = Fx::new();
        running_codex(&fx, "task");
        write_source(&received_file(&fx, "task"), "null\n");
        let (mut builder, derived) = start_build(&fx, "task");
        match builder
            .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
            .unwrap_err()
        {
            SourceBuildError::CorruptSource { offset, .. } => assert_eq!(offset, 0),
            other => panic!("expected CorruptSource, got {other}"),
        }
    }

    #[test]
    fn a_seen_source_vanishing_or_shrinking_is_never_an_empty_page() {
        // Read good lines, then remove the source before a terminal
        // build: the error is rewinding, not a missing-source page.
        let fx = Fx::new();
        running_codex(&fx, "task");
        let source = received_file(&fx, "task");
        write_source(&source, &received_event(true, text_message("there")));
        let store = fx.store(uuid::Uuid::new_v4());
        let (mut builder, derived) = start_build(&fx, "task");
        builder.build(&store, &mut build_writer(&derived)).unwrap();
        fs::remove_file(&source).unwrap();
        mutate(&fx, "task", |record| {
            record.status = WorkTaskStatus::Completed
        });
        let error = builder
            .build(&store, &mut build_writer(&derived))
            .unwrap_err();
        assert!(
            matches!(error, SourceBuildError::SourceRewound { .. }),
            "expected SourceRewound, got {error}"
        );

        // Shrinking below the committed point is the same class.
        let fx = Fx::new();
        running_codex(&fx, "task");
        let source = received_file(&fx, "task");
        write_source(&source, &received_event(true, text_message("committed")));
        let store = fx.store(uuid::Uuid::new_v4());
        let (mut builder, derived) = start_build(&fx, "task");
        builder.build(&store, &mut build_writer(&derived)).unwrap();
        fs::write(&source, "x\n").unwrap();
        let error = builder
            .build(&store, &mut build_writer(&derived))
            .unwrap_err();
        assert!(
            matches!(error, SourceBuildError::SourceRewound { .. }),
            "expected SourceRewound, got {error}"
        );
    }

    #[test]
    fn probe_sequence_matches_live_merge_over_real_files() {
        // The design's acceptance sequence: a tool completes, text A,
        // the same id reopens and completes, text B — ordinal 0 shows
        // the second tool, ordinal 1 the merged text AB.
        let fx = Fx::new();
        running_codex(&fx, "task");
        let first_done = json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{
            "sessionUpdate":"tool_call",
            "toolCallId": "k",
            "title": "first",
            "status": "completed",
        }}});
        write_source(
            &received_file(&fx, "task"),
            &format!(
                "{}{}{}{}{}",
                received_event(true, first_done),
                received_event(true, text_message("A")),
                received_event(true, tool_open("k", "second")),
                received_event(true, tool_done("k")),
                received_event(true, text_message("B")),
            ),
        );
        mutate(&fx, "task", |record| {
            record.status = WorkTaskStatus::NeedsReview
        });
        let (mut builder, derived) = start_build(&fx, "task");
        let step = builder
            .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
            .unwrap();
        assert!(step.complete);
        assert_eq!(
            derived_entries(&derived),
            vec![
                (
                    "tool:completed".to_owned(),
                    "second /tmp/report.rs".to_owned()
                ),
                ("text".to_owned(), "AB".to_owned()),
            ]
        );
        let file = fs::File::open(&derived).unwrap();
        let mut reader = ReverseReader::new(file);
        let page = reader
            .paginate(
                step.end,
                None,
                crate::worker::lookback::derived::PAGE_MAX_BYTES as u64,
            )
            .unwrap();
        assert_eq!(page.b, 0);
        assert_eq!(page.e, step.end);
    }

    #[test]
    fn events_truncated_flags_only_for_the_budgeted_sources() {
        let fx = Fx::new();
        let session = fx.create("task", CheckoutMode::Worktree);
        mutate(&fx, "task", |record| {
            let grok = crate::worker::backend::grok::GrokTaskRecord {
                events_truncated: true,
                ..Default::default()
            };
            record.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Grok(Box::new(grok)),
            ));
            record.owner_run_id = Some("run-1".into());
            record.attempt = 1;
            record.status = WorkTaskStatus::Running;
        });
        let target = session.to_string();
        let mut message = text_message("kept");
        message["params"]["sessionId"] = Value::String(target);
        let mut line = json!({"prompt": true, "message": message}).to_string();
        line.push('\n');
        write_source(&grok_file(&fx, "task"), &line);
        let (mut builder, derived) = start_build(&fx, "task");
        let step = builder
            .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
            .unwrap();
        assert!(step.events_truncated);
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "kept".to_owned())]
        );

        // codex's flag is about its wire log, never the received source.
        let fx = Fx::new();
        running_codex(&fx, "task");
        mutate(&fx, "task", |record| {
            match record.backend.0.as_mut().unwrap() {
                crate::worker::task::BackendState::Codex(codex) => {
                    codex.events_truncated = true;
                }
                _ => unreachable!(),
            }
        });
        write_source(
            &received_file(&fx, "task"),
            &received_event(true, text_message("full")),
        );
        let (mut builder, derived) = start_build(&fx, "task");
        let step = builder
            .build(&fx.store(uuid::Uuid::new_v4()), &mut build_writer(&derived))
            .unwrap();
        assert!(!step.events_truncated);
    }

    // ---------- production-shaped regressions (guard API, real envelopes) ----------

    /// Claims the task for real and returns store plus guard: fixtures
    /// write exactly what the production writers write.
    fn claim_task(
        fx: &Fx,
        task: &str,
        mode: CheckoutMode,
    ) -> (WorkTaskStore, crate::worker::task::WorkTaskGuard) {
        let session = fx.create(task, mode);
        let store = fx.store(session);
        let guard = store
            .claim(task, "test-run", store.try_lock_session(session).unwrap())
            .unwrap();
        (store, guard)
    }

    #[test]
    fn generic_raw_acp_envelope_projects() {
        // Generic persists the raw ACP message as the event value — no
        // prompt/message wrapper — so envelope validation must not
        // reject what the writer actually emits.
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "genraw", CheckoutMode::TaskDirectory);
        guard
            .set_backend(crate::worker::task::BackendState::Generic(Box::default()))
            .unwrap();
        guard
            .save_received("event", &text_message("real generic activity"))
            .unwrap();
        let (mut builder, derived) = start_build(&fx, "genraw");
        let step = builder.build(&store, &mut build_writer(&derived));
        assert!(
            step.is_ok(),
            "a writer-produced message must project: {step:?}"
        );
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "real generic activity".to_owned())]
        );
    }

    /// The legacy pre-decoupling shape: a GenericAgent record written
    /// onto a CURRENT-DIRECTORY task. Fresh writes cannot produce it
    /// anymore (`set_backend` refuses), so this fixture mutates the
    /// persisted record directly — exactly how the shape exists in
    /// stores written by older binaries — and the lookback build must
    /// project it unchanged.
    #[test]
    fn legacy_current_directory_generic_record_projects() {
        let fx = Fx::new();
        let (store, guard) = claim_task(&fx, "galegacy", CheckoutMode::CurrentDirectory);
        guard
            .save_received("event", &text_message("legacy generic activity"))
            .unwrap();
        drop(guard);
        mutate(&fx, "galegacy", |record| {
            record.backend = crate::worker::task::BackendField(Some(
                crate::worker::task::BackendState::Generic(Box::default()),
            ));
        });
        assert_eq!(
            store
                .load("galegacy")
                .expect("the legacy record loads")
                .expect("it exists")
                .checkout
                .mode,
            CheckoutMode::CurrentDirectory,
            "the fixture is the legacy shape"
        );
        let (mut builder, derived) = start_build(&fx, "galegacy");
        let step = builder.build(&store, &mut build_writer(&derived));
        assert!(step.is_ok(), "a legacy generic record projects: {step:?}");
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "legacy generic activity".to_owned())]
        );
    }

    #[test]
    fn grok_empty_log_before_backend_state_is_present_not_missing() {
        // Grok creates its event log BEFORE saving backend state; a
        // crash in between leaves a real zero-byte file with a
        // backendless record. The build must report the file as
        // present (len 0), never as missing — and later, with a
        // terminal record, report the same.
        let fx = Fx::new();
        let (store, guard) = claim_task(&fx, "grokearly", CheckoutMode::Worktree);
        let name = guard.event_log_path(crate::worker::Backend::Grok);
        let handle = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&name)
            .unwrap();
        let (mut builder, derived) = start_build(&fx, "grokearly");
        let first = builder.build(&store, &mut build_writer(&derived)).unwrap();
        drop(handle);
        drop(guard);
        let mut stopped = SourceBuilder::new("grokearly");
        let last = stopped.build(&store, &mut build_writer(&derived)).unwrap();
        assert_eq!(
            (
                first.source_len,
                first.source_missing,
                last.source_len,
                last.source_missing
            ),
            (Some(0), false, Some(0), false)
        );
    }

    #[test]
    fn adopt_binding_written_after_the_record_read_does_not_error() {
        // The adopt race of the review: the record read inside the
        // build carries the antigravity backend but no binding yet;
        // the writer then persists the binding and prompt frames —
        // inside the length the adopt path measures afterwards. Facts
        // must be re-read after that measurement instead of judging
        // the frames with the stale binding-less record.
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "agrace", CheckoutMode::CurrentDirectory);
        guard
            .set_backend(crate::worker::task::BackendState::Antigravity(
                Box::default(),
            ))
            .unwrap();
        static AG_GUARD: std::sync::Mutex<Option<crate::worker::task::WorkTaskGuard>> =
            std::sync::Mutex::new(None);
        *AG_GUARD.lock().unwrap() = Some(guard);
        let cwd = fx.project_root.clone();
        let session = store
            .load("agrace")
            .unwrap()
            .unwrap()
            .request
            .session
            .target_id();
        let key = arm_effect("post", "agrace", move || {
            let mut state = crate::worker::backend::antigravity::AntigravityTaskRecord::default();
            state.binding = Some(crate::worker::backend::antigravity::AntigravityBinding {
                profile_id: "profile".into(),
                external_session_id: "native".into(),
                local_session_id: session,
                command: cwd.join("fixture-command"),
                cwd: cwd.clone(),
            });
            let mut message = text_message("new binding");
            message["params"]["sessionId"] = json!("native");
            let mut slot = AG_GUARD.lock().unwrap();
            let guard = slot.as_mut().unwrap();
            guard
                .set_backend(crate::worker::task::BackendState::Antigravity(Box::new(
                    state.clone(),
                )))
                .unwrap();
            guard
                .save_received("event", &json!({"prompt": true, "message": message}))
                .unwrap();
        });
        let (mut builder, derived) = start_build(&fx, "agrace");
        let first = builder.build(&store, &mut build_writer(&derived));
        disarm_test_effect(&key);
        let next = builder.build(&store, &mut build_writer(&derived));
        drop(AG_GUARD.lock().unwrap().take());
        assert!(first.is_ok(), "stale-binding false error: {first:?}");
        assert!(next.is_ok(), "{next:?}");
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "new binding".to_owned())]
        );
    }

    #[test]
    fn trimming_only_the_partial_tail_is_rewound_not_complete() {
        // A partial tail truncated away between builds never drops
        // below the commit point: only the remembered length detects
        // it — the file is append-only, so any shortening is corruption.
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "partial", CheckoutMode::CurrentDirectory);
        guard
            .set_backend(crate::worker::task::BackendState::Codex(Box::default()))
            .unwrap();
        let path = received_file(&fx, "partial");
        guard
            .save_received(
                "event",
                &json!({"prompt": true, "message": text_message("prefix")}),
            )
            .unwrap();
        let committed = fs::metadata(&path).unwrap().len();
        append_source(&path, "{\"field\":\"event\"");
        let (mut builder, derived) = start_build(&fx, "partial");
        builder.build(&store, &mut build_writer(&derived)).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(committed)
            .unwrap();
        drop(guard);
        let last = builder.build(&store, &mut build_writer(&derived));
        assert!(
            matches!(last, Err(SourceBuildError::SourceRewound { .. })),
            "expected SourceRewound, got {last:?}"
        );
    }

    #[test]
    fn terminal_cache_repeats_without_reading_source_or_record() {
        // The real invariant after completion: paging and repeats read
        // neither the source nor the record again.
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "cached", CheckoutMode::CurrentDirectory);
        guard
            .set_backend(crate::worker::task::BackendState::Codex(Box::default()))
            .unwrap();
        guard
            .save_received(
                "event",
                &json!({"prompt": true, "message": text_message("prefix")}),
            )
            .unwrap();
        drop(guard);
        let count = Arc::new(AtomicUsize::new(0));
        let calls = count.clone();
        let _observe =
            crate::testing::read_hook::install(&fx.paths.task_dir(&fx.project), move || {
                calls.fetch_add(1, Ordering::SeqCst);
            });
        let (mut builder, derived) = start_build(&fx, "cached");
        let first = builder.build(&store, &mut build_writer(&derived)).unwrap();
        assert!(first.complete, "dropped guard writes Unknown: {first:?}");
        let loads_after_first = count.load(Ordering::SeqCst);
        // Even the source file vanishing afterwards cannot matter: the
        // completed builder re-reads nothing.
        fs::remove_file(received_file(&fx, "cached")).unwrap();
        let again = builder.build(&store, &mut build_writer(&derived)).unwrap();
        assert_eq!(again.bytes_read, 0);
        assert_eq!(count.load(Ordering::SeqCst), loads_after_first);
    }

    #[test]
    fn canonical_paths_ignore_unrelated_files_and_bad_paths_error() {
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "codexok", CheckoutMode::CurrentDirectory);
        guard
            .set_backend(crate::worker::task::BackendState::Codex(Box::default()))
            .unwrap();
        // A directory at the OTHER backend's canonical path is
        // irrelevant to a codex task: only the selected canonical
        // source is ever touched.
        fs::create_dir(grok_file(&fx, "codexok")).unwrap();
        guard
            .save_received(
                "event",
                &json!({"prompt": true, "message": text_message("mine")}),
            )
            .unwrap();
        let (mut builder, derived) = start_build(&fx, "codexok");
        assert!(builder.build(&store, &mut build_writer(&derived)).is_ok());
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "mine".to_owned())]
        );

        // Symmetrically for a grok task: a file replacing the received
        // directory is irrelevant, the grok log projects.
        let (gstore, mut gguard) = claim_task(&fx, "grokok", CheckoutMode::Worktree);
        let target = gstore
            .load("grokok")
            .unwrap()
            .unwrap()
            .request
            .session
            .target_id()
            .to_string();
        gguard
            .set_backend(crate::worker::task::BackendState::Grok(Box::default()))
            .unwrap();
        fs::write(
            received_file(&fx, "grokok").parent().unwrap(),
            b"not a directory",
        )
        .unwrap();
        let mut message = text_message("grok mine");
        message["params"]["sessionId"] = json!(target);
        write_source(
            &grok_file(&fx, "grokok"),
            &format!("{}\n", json!({"prompt": true, "message": message})),
        );
        let (mut grok, gpath) = start_build(&fx, "grokok");
        assert!(grok.build(&gstore, &mut build_writer(&gpath)).is_ok());
        assert_eq!(
            derived_entries(&gpath),
            vec![("text".to_owned(), "grok mine".to_owned())]
        );

        // The SELECTED path being unusable is an error, and the builder
        // poisons — never an empty page.
        let (badstore, mut badguard) = claim_task(&fx, "bad", CheckoutMode::CurrentDirectory);
        badguard
            .set_backend(crate::worker::task::BackendState::Codex(Box::default()))
            .unwrap();
        fs::write(
            received_file(&fx, "bad").parent().unwrap(),
            b"bad source path",
        )
        .unwrap();
        let (mut bad, derived) = start_build(&fx, "bad");
        let outcome = bad.build(&badstore, &mut build_writer(&derived));
        assert!(outcome.is_err(), "expected an error, got {outcome:?}");
        assert!(matches!(
            bad.build(&badstore, &mut build_writer(&derived)),
            Err(SourceBuildError::Poisoned)
        ));
    }

    #[test]
    fn a_directory_at_the_source_path_is_rejected() {
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "dirsource", CheckoutMode::Worktree);
        guard
            .set_backend(crate::worker::task::BackendState::Grok(Box::default()))
            .unwrap();
        let path = guard.event_log_path(crate::worker::Backend::Grok);
        fs::create_dir(&path).unwrap();
        assert!(store.open_activity_source("dirsource", true).is_err());
        // Through the build the same condition is an error, never a
        // missing source or an empty page.
        let (mut builder, derived) = start_build(&fx, "dirsource");
        let outcome = builder.build(&store, &mut build_writer(&derived));
        assert!(outcome.is_err(), "expected an error, got {outcome:?}");
    }

    #[test]
    fn grok_zero_byte_log_appearing_before_unknown_is_not_missing() {
        // The review's exact race, in one build: the record read will
        // observe a backendless task whose grok log was created after
        // the task started but before the guard dropped (writing
        // Unknown). The probe must run after the record read, so the
        // zero-byte file is present in this same build's report — a
        // stale pre-record probe would report missing forever, because
        // the terminal outcome latches.
        use std::sync::{Arc, Mutex};
        let fx = Fx::new();
        let (store, guard) = claim_task(&fx, "grokz", CheckoutMode::Worktree);
        let log_path = guard.event_log_path(crate::worker::Backend::Grok);
        let slot = Arc::new(Mutex::new(Some(guard)));
        let effect_slot = slot.clone();
        let key = arm_effect("pre", "grokz", move || {
            // Grok creates the log before it ever saves backend state.
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&log_path)
                .unwrap();
            // Crashing before the state save: the guard's Drop writes
            // Unknown with no backend recorded.
            drop(effect_slot.lock().unwrap().take());
        });
        let (mut builder, derived) = start_build(&fx, "grokz");
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        disarm_test_effect(&key);
        assert!(!step.source_missing, "the zero-byte log exists: {step:?}");
        assert_eq!(step.source_len, Some(0));
        assert!(step.complete, "terminal with an empty source: {step:?}");
    }

    // ---------- final-review regressions: real call sequences ----------

    /// The cold-route race: the probe observes nothing, then — after
    /// the probe and before the authoritative record read — the task
    /// is claimed, backend state saved and events written. The record
    /// read proves the backend, so the build adopts it; the snapshot
    /// cutoff is the probe, so a running task reports the source
    /// missing while a terminal one takes its final observation and
    /// projects everything in the same build.
    fn cold_unclaimed_then_writes(task: &'static str, stop: bool) {
        use std::sync::{Arc, Mutex};
        let fx = Fx::new();
        let session = fx.create(task, CheckoutMode::CurrentDirectory);
        let store = fx.store(session);
        let producer = fx.store(session);
        let retained: Arc<Mutex<Option<crate::worker::task::WorkTaskGuard>>> =
            Arc::new(Mutex::new(None));
        let retained_writer = retained.clone();
        let (mut builder, derived) = start_build(&fx, task);
        let key = arm_effect("pre", task, move || {
            let mut guard = producer
                .claim(task, "review", producer.try_lock_session(session).unwrap())
                .unwrap();
            guard
                .set_backend(crate::worker::task::BackendState::Codex(Box::default()))
                .unwrap();
            guard
                .save_received(
                    "event",
                    &json!({"prompt": true, "message": text_message("new")}),
                )
                .unwrap();
            if stop {
                drop(guard);
            } else {
                *retained_writer.lock().unwrap() = Some(guard);
            }
        });
        let first = builder.build(&store, &mut build_writer(&derived)).unwrap();
        disarm_test_effect(&key);
        if stop {
            // Terminal: the final observation after the record read
            // finds the file, and the whole content is projected in
            // this one build.
            let actual_len = fs::metadata(received_file(&fx, task)).unwrap().len();
            assert_eq!(
                (
                    first.complete,
                    first.source_len,
                    first.bytes_read,
                    first.source_missing,
                    derived_entries(&derived)
                ),
                (
                    true,
                    Some(actual_len),
                    actual_len,
                    false,
                    vec![("text".to_owned(), "new".to_owned())]
                ),
                "{first:?}"
            );
        } else {
            // Running: the snapshot's cutoff is the probe, which
            // observed nothing; nothing is re-probed after the
            // record, and the next build reads the content.
            assert_eq!(
                (
                    first.complete,
                    first.source_missing,
                    first.never_started,
                    first.bytes_read,
                    derived_entries(&derived).len()
                ),
                (false, true, false, 0, 0),
                "{first:?}"
            );
            let second = builder.build(&store, &mut build_writer(&derived)).unwrap();
            let actual_len = fs::metadata(received_file(&fx, task)).unwrap().len();
            assert_eq!(
                (
                    second.source_len,
                    second.bytes_read,
                    derived_entries(&derived)
                ),
                (
                    Some(actual_len),
                    actual_len,
                    vec![("text".to_owned(), "new".to_owned())]
                ),
                "{second:?}"
            );
        }
    }

    /// Writes landing after the record read are beyond the build's
    /// snapshot cutoff entirely: the record still proves nothing and
    /// is not stopped, so the answer rests on the probe alone — no
    /// second look, no waiting for the start that already happened.
    #[test]
    fn cold_writes_after_the_record_read_belong_to_the_next_build() {
        use std::sync::{Arc, Mutex};
        let fx = Fx::new();
        let session = fx.create("late", CheckoutMode::CurrentDirectory);
        let store = fx.store(session);
        let producer = fx.store(session);
        let retained: Arc<Mutex<Option<crate::worker::task::WorkTaskGuard>>> =
            Arc::new(Mutex::new(None));
        let retained_writer = retained.clone();
        let (mut builder, derived) = start_build(&fx, "late");
        let key = arm_effect("post", "late", move || {
            let mut guard = producer
                .claim(
                    "late",
                    "review",
                    producer.try_lock_session(session).unwrap(),
                )
                .unwrap();
            guard
                .set_backend(crate::worker::task::BackendState::Codex(Box::default()))
                .unwrap();
            guard
                .save_received(
                    "event",
                    &json!({"prompt": true, "message": text_message("new")}),
                )
                .unwrap();
            *retained_writer.lock().unwrap() = Some(guard);
        });
        let first = builder.build(&store, &mut build_writer(&derived)).unwrap();
        disarm_test_effect(&key);
        assert_eq!(
            (
                first.complete,
                first.source_missing,
                first.never_started,
                first.bytes_read,
                derived_entries(&derived).len()
            ),
            (false, true, true, 0, 0),
            "{first:?}"
        );
        // The next build adopts the now-recorded backend and reads
        // through the selected canonical source at once.
        let second = builder.build(&store, &mut build_writer(&derived)).unwrap();
        let actual_len = fs::metadata(received_file(&fx, "late")).unwrap().len();
        assert_eq!(
            (
                second.source_len,
                second.bytes_read,
                derived_entries(&derived)
            ),
            (
                Some(actual_len),
                actual_len,
                vec![("text".to_owned(), "new".to_owned())]
            ),
            "{second:?}"
        );
    }

    #[test]
    fn cold_pending_becomes_running() {
        cold_unclaimed_then_writes("newrunning", false);
    }

    #[test]
    fn cold_pending_becomes_terminal() {
        cold_unclaimed_then_writes("newterminal", true);
    }

    #[test]
    fn unknown_route_grok_finish_reads_only_the_log() {
        // The same cold route for grok, finished before the record
        // read: traffic in the log and the final message in
        // `received` — only the log is the source; its length, not
        // their sum, is read and reported.
        use std::sync::Mutex;
        let fx = Fx::new();
        let (store, guard) = claim_task(&fx, "both", CheckoutMode::Worktree);
        let session = store
            .load("both")
            .unwrap()
            .unwrap()
            .request
            .session
            .target_id();
        let mut message = text_message("shown");
        message["params"]["sessionId"] = json!(session);
        let log_path = guard.event_log_path(crate::worker::Backend::Grok);
        let slot = Mutex::new(Some(guard));
        let (mut builder, derived) = start_build(&fx, "both");
        let key = arm_effect("pre", "both", move || {
            let mut guard = slot.lock().unwrap().take().unwrap();
            let mut log = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&log_path)
                .unwrap();
            let mut state = crate::worker::backend::grok::GrokTaskRecord::default();
            state.event_log = Some(log_path.clone());
            guard
                .set_backend(crate::worker::task::BackendState::Grok(Box::new(
                    state.clone(),
                )))
                .unwrap();
            writeln!(log, "{}", json!({"prompt": true, "message": message})).unwrap();
            guard
                .save_received("final_message", &json!("shown"))
                .unwrap();
            drop(log);
            drop(guard);
        });
        let result = builder.build(&store, &mut build_writer(&derived)).unwrap();
        disarm_test_effect(&key);
        let expected = fs::metadata(grok_file(&fx, "both")).unwrap().len();
        assert_eq!(
            (
                result.source_len,
                result.bytes_read,
                result.complete,
                derived_entries(&derived)
            ),
            (
                Some(expected),
                expected,
                true,
                vec![("text".to_owned(), "shown".to_owned())]
            ),
            "{result:?}"
        );
    }

    #[test]
    fn nested_metadata_accepted_live_round_trips() {
        // ACP messages nested deeper than the envelope budget admits
        // as a whole: live accepts them at the wire depth, so the
        // persisted envelope must strip its own layers before the
        // depth budget applies.
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "metadata", CheckoutMode::CurrentDirectory);
        guard
            .set_backend(crate::worker::task::BackendState::Codex(Box::default()))
            .unwrap();
        let mut message = text_message("from ACP");
        let mut metadata = json!(true);
        for _ in 0..123 {
            metadata = Value::Array(vec![metadata]);
        }
        message["params"]["update"]["_meta"] = json!({"details": metadata});
        // The same parser the live wire uses accepts this message.
        let accepted: Value =
            serde_json::from_slice(&serde_json::to_vec(&message).unwrap()).unwrap();
        guard
            .save_received("event", &json!({"prompt": true, "message": accepted}))
            .unwrap();
        drop(guard);
        let (mut builder, derived) = start_build(&fx, "metadata");
        let result = builder.build(&store, &mut build_writer(&derived));
        assert!(
            result.as_ref().is_ok_and(|step| step.complete),
            "{result:?}"
        );
        assert_eq!(
            derived_entries(&derived),
            vec![("text".to_owned(), "from ACP".to_owned())]
        );
        // Corrupt lines still report their exact offset: one valid
        // noise line, then garbage.
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "metabad", CheckoutMode::CurrentDirectory);
        guard
            .set_backend(crate::worker::task::BackendState::Codex(Box::default()))
            .unwrap();
        guard
            .save_received("delivery_chunk", &json!("noise"))
            .unwrap();
        let path = received_file(&fx, "metabad");
        let noise_len = fs::metadata(&path).unwrap().len();
        append_source(&path, "{oops}\n");
        let (mut builder, derived) = start_build(&fx, "metabad");
        match builder.build(&store, &mut build_writer(&derived)) {
            Err(SourceBuildError::CorruptSource { offset, .. }) => assert_eq!(offset, noise_len),
            other => panic!("expected CorruptSource at the noise length, got {other:?}"),
        }
    }

    #[test]
    fn final_absence_readthrough_is_the_last_observation() {
        // Both observations miss and the task finishes in between:
        // the reported read-through is the FINAL absence observation,
        // taken after the record proved the stop — never the build's
        // earlier measurement. The controlled sequence clock makes
        // observation order visible without any real sleeping: the
        // sequence captured inside the pre-record effect strictly
        // predates the post-record final observation, and a
        // read-through copied from the first measurement predates
        // the effect sequence itself.
        use std::sync::Mutex;
        install_test_clock();
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "missingclock", CheckoutMode::CurrentDirectory);
        guard
            .set_backend(crate::worker::task::BackendState::Codex(Box::default()))
            .unwrap();
        let (mut builder, derived) = start_build(&fx, "missingclock");
        assert!(
            builder
                .build(&store, &mut build_writer(&derived))
                .unwrap()
                .source_missing
        );
        use std::sync::{Arc, Mutex as SyncMutex};
        let effect_sequence = Arc::new(SyncMutex::new(0u64));
        let captured = effect_sequence.clone();
        let slot = Mutex::new(Some(guard));
        let key = arm_effect("pre", "missingclock", move || {
            drop(slot.lock().unwrap().take());
            *captured.lock().unwrap() = clock_ms().unwrap();
        });
        let result = builder.build(&store, &mut build_writer(&derived)).unwrap();
        disarm_test_effect(&key);
        // The measurement sequence strictly predates the pre-record
        // effect; the final observation strictly postdates it. A
        // read-through of the first measurement can never exceed the
        // effect's sequence.
        let effect_sequence = *effect_sequence.lock().unwrap();
        assert!(result.complete && result.source_missing);
        assert!(
            result.read_through_ms > effect_sequence,
            "read-through {} is not the final observation after sequence {effect_sequence}",
            result.read_through_ms
        );
    }

    #[test]
    fn loss_of_a_probed_grok_file_is_rewound_not_missing() {
        // The zero-length log was physically observed by the unproven
        // probe; once the backend is proven, that same path vanishing
        // is corruption, never an ordinary missing source.
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "grokloss", CheckoutMode::Worktree);
        let log_path = guard.event_log_path(crate::worker::Backend::Grok);
        let log = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&log_path)
            .unwrap();
        let (mut builder, derived) = start_build(&fx, "grokloss");
        let first = builder.build(&store, &mut build_writer(&derived)).unwrap();
        assert_eq!(first.source_len, Some(0));
        let mut state = crate::worker::backend::grok::GrokTaskRecord::default();
        state.event_log = Some(log_path.clone());
        guard
            .set_backend(crate::worker::task::BackendState::Grok(Box::new(
                state.clone(),
            )))
            .unwrap();
        drop(log);
        drop(guard);
        fs::remove_file(log_path).unwrap();
        let next = builder.build(&store, &mut build_writer(&derived));
        assert!(
            matches!(next, Err(SourceBuildError::SourceRewound { .. })),
            "expected SourceRewound, got {next:?}"
        );
    }

    #[test]
    fn six_real_sources_preserve_multiframe_text() {
        // Every backend's real envelope, written through the guard,
        // must project losslessly — multi-fragment unicode text
        // included.
        let fx = Fx::new();
        for name in ["codex", "claude", "pi", "generic", "antigravity", "grok"] {
            let mode = match name {
                "grok" => CheckoutMode::Worktree,
                "generic" => CheckoutMode::TaskDirectory,
                _ => CheckoutMode::CurrentDirectory,
            };
            let (store, mut guard) = claim_task(&fx, name, mode);
            let session = store
                .load(name)
                .unwrap()
                .unwrap()
                .request
                .session
                .target_id();
            let mut log = None;
            match name {
                "codex" => guard
                    .set_backend(crate::worker::task::BackendState::Codex(Box::default()))
                    .unwrap(),
                "claude" => guard
                    .set_backend(crate::worker::task::BackendState::Claude(Box::default()))
                    .unwrap(),
                "pi" => guard
                    .set_backend(crate::worker::task::BackendState::Pi(Box::default()))
                    .unwrap(),
                "generic" => guard
                    .set_backend(crate::worker::task::BackendState::Generic(Box::default()))
                    .unwrap(),
                "antigravity" => {
                    let mut state =
                        crate::worker::backend::antigravity::AntigravityTaskRecord::default();
                    state.binding = Some(crate::worker::backend::antigravity::AntigravityBinding {
                        profile_id: "profile".into(),
                        external_session_id: "native".into(),
                        local_session_id: session,
                        command: fx.project_root.join("fixture"),
                        cwd: fx.project_root.clone(),
                    });
                    guard
                        .set_backend(crate::worker::task::BackendState::Antigravity(Box::new(
                            state.clone(),
                        )))
                        .unwrap();
                }
                "grok" => {
                    let log_path = guard.event_log_path(crate::worker::Backend::Grok);
                    log = Some(
                        fs::OpenOptions::new()
                            .create_new(true)
                            .write(true)
                            .open(&log_path)
                            .unwrap(),
                    );
                    let mut state = crate::worker::backend::grok::GrokTaskRecord::default();
                    state.event_log = Some(log_path);
                    guard
                        .set_backend(crate::worker::task::BackendState::Grok(Box::new(
                            state.clone(),
                        )))
                        .unwrap();
                }
                _ => unreachable!(),
            }
            let expected = "源\"\\\n".repeat(4400);
            for text in [expected.as_str(), "尾"] {
                let mut message = text_message(text);
                message["params"]["sessionId"] = if name == "grok" {
                    json!(session)
                } else {
                    json!("native")
                };
                match name {
                    "grok" => writeln!(
                        log.as_mut().unwrap(),
                        "{}",
                        json!({"prompt": true, "message": message})
                    )
                    .unwrap(),
                    "generic" => guard.save_received("event", &message).unwrap(),
                    "pi" => guard
                        .save_received("event", &json!({"phase": "current", "message": message}))
                        .unwrap(),
                    _ => guard
                        .save_received("event", &json!({"prompt": true, "message": message}))
                        .unwrap(),
                }
            }
            drop(log);
            drop(guard);
            let (mut builder, derived) = start_build(&fx, name);
            let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
            assert!(step.complete, "{name}: {step:?}");
            assert_eq!(
                derived_entries(&derived),
                vec![("text".to_owned(), format!("{expected}尾"))],
                "{name}"
            );
        }
    }

    // ---------- four-path review regressions ----------

    /// Explicit JSON null is a legal value of real non-display
    /// records: pi's Inspect/Import/Configure answer `Ok(null)` into
    /// `native_result` (pi_worker.rs:804/430), the adapter's
    /// `finalText: null` lands in `final_message` (:433/436), and a
    /// successful generic RPC result is null (acp.rs:494). They must
    /// skip cleanly at their exact offsets while display traffic
    /// around them converts.
    fn null_valued_record(backend: &'static str, field: &str, value: Value) {
        let fx = Fx::new();
        let mode = if backend == "pi" {
            CheckoutMode::CurrentDirectory
        } else {
            CheckoutMode::TaskDirectory
        };
        let (store, mut guard) = claim_task(&fx, backend, mode);
        let shown = text_message("kept");
        if backend == "pi" {
            guard
                .set_backend(crate::worker::task::BackendState::Pi(Box::default()))
                .unwrap();
            guard
                .save_received("event", &json!({"phase": "current", "message": shown}))
                .unwrap();
        } else {
            guard
                .set_backend(crate::worker::task::BackendState::Generic(Box::default()))
                .unwrap();
            guard.save_received("event", &shown).unwrap();
        }
        let path = received_file(&fx, backend);
        let good_bytes = fs::metadata(&path).unwrap().len();
        let (mut builder, output) = start_build(&fx, backend);
        assert_eq!(
            builder
                .build(&store, &mut build_writer(&output))
                .unwrap()
                .bytes_read,
            good_bytes
        );
        assert!(value.is_null());
        guard.save_received(field, &value).unwrap();
        drop(guard);
        let stored = fs::metadata(&path).unwrap().len();
        let last = builder.build(&store, &mut build_writer(&output)).unwrap();
        assert!(last.complete);
        assert_eq!(last.bytes_read, stored - good_bytes);
        assert_eq!(
            derived_entries(&output),
            vec![("text".into(), "kept".into())]
        );
    }

    #[test]
    fn pi_null_native_result_and_null_final_message_are_skipped() {
        null_valued_record("pi", "native_result", Value::Null);
        // The adapter's null finalText reaches persistence through
        // the same response extraction the live wire uses.
        let result = crate::worker::acp::review_response(
            &json!({"jsonrpc":"2.0","id":9,"result":{"stopReason":"end_turn","_meta":{"piAcp":{"version":1,"outcome":"control_completed","ran":false,"finalText":null}}}}),
        );
        null_valued_record(
            "pi",
            "final_message",
            result
                .pointer("/_meta/piAcp")
                .unwrap()
                .get("finalText")
                .unwrap()
                .clone(),
        );
    }

    #[test]
    fn generic_null_rpc_native_result_is_skipped() {
        let result =
            crate::worker::acp::review_response(&json!({"jsonrpc":"2.0","id":9,"result":null}));
        null_valued_record("generic", "native_result", result);
    }

    #[test]
    fn bad_lines_keep_their_offsets_and_null_events_stay_corrupt() {
        for bad_line in [
            "{\"field\":\"native_result\"}\n",
            "{\"field\":\"native_result\",\"value\":]}\n",
            "null\n",
            "{\"field\":\"event\",\"value\":null}\n",
        ] {
            let fx = Fx::new();
            let (store, mut guard) = claim_task(&fx, "badrow", CheckoutMode::CurrentDirectory);
            guard
                .set_backend(crate::worker::task::BackendState::Pi(Box::default()))
                .unwrap();
            guard
                .save_received(
                    "event",
                    &json!({"phase": "current", "message": text_message("good")}),
                )
                .unwrap();
            let path = received_file(&fx, "badrow");
            let before = fs::metadata(&path).unwrap().len();
            append_source(&path, bad_line);
            let (mut builder, derived) = start_build(&fx, "badrow");
            assert!(
                matches!(builder.build(&store, &mut build_writer(&derived)), Err(SourceBuildError::CorruptSource { offset, .. }) if offset == before),
                "{bad_line:?}"
            );
            assert!(matches!(
                builder.build(&store, &mut build_writer(&derived)),
                Err(SourceBuildError::Poisoned)
            ));
        }
    }

    #[test]
    fn grok_skipped_oversized_line_keeps_the_later_short_lines() {
        // The grok writer drops a line that does not fit the budget but
        // keeps writing lines that do (§SourceGap::SkippedLines): a
        // mid-file gap is not the end of the log. The lookback must
        // surface the frames before AND after the gap, and report the
        // gap itself through the truncated flag.
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "grokgap", CheckoutMode::Worktree);
        let session = store
            .load("grokgap")
            .unwrap()
            .unwrap()
            .request
            .session
            .target_id();
        let log_path = guard.event_log_path(crate::worker::Backend::Grok);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&log_path)
            .unwrap();
        let mut state = crate::worker::backend::grok::GrokTaskRecord::default();
        state.event_log = Some(log_path);
        state.events_truncated = true;
        guard
            .set_backend(crate::worker::task::BackendState::Grok(Box::new(
                state.clone(),
            )))
            .unwrap();
        let mut before = text_message("before the gap");
        before["params"]["sessionId"] = json!(session);
        // The oversized frame the writer skipped is simply ABSENT from
        // the file; the later short frame is what proves writing
        // continued past the gap.
        let mut after = text_message("after the gap");
        after["params"]["sessionId"] = json!(session);
        for line in [
            json!({"prompt":true,"message":before}),
            json!({"prompt":true,"message":after}),
        ] {
            writeln!(file, "{line}").unwrap();
        }
        drop(file);
        drop(guard);
        let (mut builder, output) = start_build(&fx, "grokgap");
        let step = builder.build(&store, &mut build_writer(&output)).unwrap();
        assert!(step.complete, "{step:?}");
        assert_eq!(
            derived_entries(&output),
            vec![("text".into(), "before the gapafter the gap".into()),],
            "both surviving frames project, merged like live chunks"
        );
    }

    #[test]
    fn foreign_first_tool_frame_never_enters_the_lookback() {
        // A foreign completion (or opening) returns before the
        // conversion, so the tool table never learns the id: even the
        // own-session completion that follows has nothing to merge into
        // a visible call, because its opening was foreign. The lookback
        // of real persisted lines must reflect exactly that.
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "foreign-first", CheckoutMode::CurrentDirectory);
        let binding = crate::worker::backend::antigravity::AntigravityBinding {
            profile_id: "profile".into(),
            external_session_id: "ext-1".into(),
            local_session_id: store
                .load("foreign-first")
                .unwrap()
                .unwrap()
                .request
                .session
                .target_id(),
            cwd: fx.project_root.clone(),
            command: fx.project_root.join("ag"),
        };
        guard
            .set_backend(crate::worker::task::BackendState::Antigravity(Box::new(
                crate::worker::backend::antigravity::AntigravityTaskRecord {
                    binding: Some(binding),
                    ..Default::default()
                },
            )))
            .unwrap();
        let mut foreign_open = tool_call_frame("t", "foreign open");
        foreign_open["params"]["sessionId"] = json!("ext-foreign");
        let mut own_done = json!({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed"}}});
        own_done["params"]["sessionId"] = json!("ext-1");
        guard
            .save_received("event", &json!({"prompt": true, "message": foreign_open}))
            .unwrap();
        guard
            .save_received("event", &json!({"prompt": true, "message": own_done}))
            .unwrap();
        drop(guard);
        let (mut builder, output) = start_build(&fx, "foreign-first");
        let step = builder.build(&store, &mut build_writer(&output)).unwrap();
        assert!(step.complete, "{step:?}");
        assert!(
            derived_entries(&output).is_empty(),
            "the foreign opening advanced no tool state, so nothing ever displays: {:?}",
            derived_entries(&output)
        );
    }

    #[test]
    fn antigravity_write_failure_leaves_live_delta_out_of_the_source() {
        // The writer failed to persist a frame (disk error on the
        // received file): the live run still emitted its delta, but the
        // source file never carries the frame, so the lookback — which
        // projects ONLY the persisted bytes — shows nothing of it, and
        // the truncated flag records that persistence stopped. What is
        // simulated here is the exact end state of that failure: the
        // file holds everything up to the failure and nothing after.
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "writefail", CheckoutMode::CurrentDirectory);
        let session = store
            .load("writefail")
            .unwrap()
            .unwrap()
            .request
            .session
            .target_id();
        let binding = crate::worker::backend::antigravity::AntigravityBinding {
            profile_id: "profile".into(),
            external_session_id: "ext-1".into(),
            local_session_id: session,
            cwd: fx.project_root.clone(),
            command: fx.project_root.join("ag"),
        };
        let mut shown = text_message("persisted");
        shown["params"]["sessionId"] = json!("ext-1");
        guard
            .save_received("event", &json!({"prompt": true, "message": shown}))
            .unwrap();
        // From here the writer fails: the frame below is what the live
        // adapter still displayed (the conversion is independent of the
        // persistence) but what never reached the file. events_truncated
        // is how the record proves persistence stopped.
        let mut lost = text_message("live-only");
        lost["params"]["sessionId"] = json!("ext-1");
        let mut state = crate::worker::backend::antigravity::AntigravityTaskRecord {
            binding: Some(binding),
            events_truncated: true,
            ..Default::default()
        };
        state.events_truncated = true;
        guard
            .set_backend(crate::worker::task::BackendState::Antigravity(Box::new(
                state,
            )))
            .unwrap();
        drop(guard);
        let (mut builder, output) = start_build(&fx, "writefail");
        let step = builder.build(&store, &mut build_writer(&output)).unwrap();
        assert!(step.complete, "{step:?}");
        assert_eq!(
            derived_entries(&output),
            vec![("text".into(), "persisted".into())],
            "the live-only frame is not in the source, so it is not in the page"
        );
    }

    #[test]
    fn grok_real_sent_reply_frames_with_null_results_are_skipped() {
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "wire", CheckoutMode::Worktree);
        let session = store
            .load("wire")
            .unwrap()
            .unwrap()
            .request
            .session
            .target_id();
        let log_path = guard.event_log_path(crate::worker::Backend::Grok);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&log_path)
            .unwrap();
        let mut state = crate::worker::backend::grok::GrokTaskRecord::default();
        state.event_log = Some(log_path);
        guard
            .set_backend(crate::worker::task::BackendState::Grok(Box::new(
                state.clone(),
            )))
            .unwrap();
        let mut shown = text_message("only message");
        shown["params"]["sessionId"] = json!(session);
        for line in [
            json!({"prompt":false,"sent":{"method":"initialize","params":{}}}),
            json!({"prompt":true,"sent":{"jsonrpc":"2.0","id":4,"result":{"outcome":{"outcome":"cancelled"}}}}),
            json!({"prompt":true,"reply":{"method":"session/prompt","result":null}}),
            json!({"prompt":false,"reply":{"method":"session/close","error":"closed"}}),
            json!({"prompt":true,"message":shown}),
        ] {
            writeln!(file, "{line}").unwrap();
        }
        drop(file);
        drop(guard);
        let (mut builder, output) = start_build(&fx, "wire");
        assert!(
            builder
                .build(&store, &mut build_writer(&output))
                .unwrap()
                .complete
        );
        assert_eq!(
            derived_entries(&output),
            vec![("text".into(), "only message".into())]
        );
    }

    #[test]
    fn each_path_measurement_carries_its_own_observation_time() {
        // The received probe happens first; a line physically
        // appended before the grok measure is inside the grok
        // measurement, so the reported read-through must be the
        // grok measure's own time — after the append — never the
        // earlier received probe's. The sequence clock makes the
        // order exact without any real sleeping.
        install_test_clock();
        use std::sync::{Arc, Mutex};
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "grokstamp", CheckoutMode::Worktree);
        let session = store
            .load("grokstamp")
            .unwrap()
            .unwrap()
            .request
            .session
            .target_id();
        let log_path = guard.event_log_path(crate::worker::Backend::Grok);
        let log = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&log_path)
            .unwrap();
        let mut state = crate::worker::backend::grok::GrokTaskRecord::default();
        state.event_log = Some(log_path);
        guard
            .set_backend(crate::worker::task::BackendState::Grok(Box::new(
                state.clone(),
            )))
            .unwrap();
        let file = Mutex::new(log);
        let stamp = Arc::new(Mutex::new(0u64));
        let when = stamp.clone();
        let key = arm_effect("between_probes", "grokstamp", move || {
            *when.lock().unwrap() = clock_ms().unwrap();
            let mut message = text_message("after received probe");
            message["params"]["sessionId"] = json!(session);
            writeln!(
                file.lock().unwrap(),
                "{}",
                json!({"prompt": true, "message": message})
            )
            .unwrap();
        });
        let (mut builder, output) = start_build(&fx, "grokstamp");
        let result = builder.build(&store, &mut build_writer(&output)).unwrap();
        disarm_test_effect(&key);
        assert_eq!(
            derived_entries(&output),
            vec![("text".into(), "after received probe".into())]
        );
        let before_append = *stamp.lock().unwrap();
        assert!(
            result.read_through_ms > before_append,
            "read-through {} predates the appended line at sequence {before_append}",
            result.read_through_ms
        );
    }

    #[test]
    fn a_missing_observation_is_stamped_at_the_measure_not_the_answer() {
        // The running measure finds nothing; a write lands before
        // the record read. The missing answer's read-through is the
        // measure's own time — strictly before the physical write —
        // never a packaging-time stamp after it.
        install_test_clock();
        use std::sync::{Arc, Mutex};
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "clockmiss", CheckoutMode::CurrentDirectory);
        guard
            .set_backend(crate::worker::task::BackendState::Codex(Box::default()))
            .unwrap();
        let (mut builder, output) = start_build(&fx, "clockmiss");
        assert!(
            builder
                .build(&store, &mut build_writer(&output))
                .unwrap()
                .source_missing
        );
        let owner = Arc::new(Mutex::new(guard));
        let effect_owner = owner.clone();
        let stamp = Arc::new(Mutex::new(0u64));
        let when = stamp.clone();
        let key = arm_effect("pre", "clockmiss", move || {
            effect_owner
                .lock()
                .unwrap()
                .save_received(
                    "event",
                    &json!({"prompt": true, "message": text_message("after cutoff")}),
                )
                .unwrap();
            *when.lock().unwrap() = clock_ms().unwrap();
        });
        let missed = builder.build(&store, &mut build_writer(&output)).unwrap();
        disarm_test_effect(&key);
        let appended_at = *stamp.lock().unwrap();
        let next = builder.build(&store, &mut build_writer(&output)).unwrap();
        assert!(missed.source_missing && !missed.complete && !missed.never_started);
        assert_eq!(
            derived_entries(&output),
            vec![("text".into(), "after cutoff".into())]
        );
        assert!(next.bytes_read > 0);
        assert!(
            missed.read_through_ms < appended_at,
            "missing read-through {} is not before the write at sequence {appended_at}",
            missed.read_through_ms
        );
    }

    #[test]
    fn same_build_first_sighting_lost_at_the_terminal_recheck_is_rewound() {
        // Grok creates its empty log before saving backend state. The
        // first probe of THIS build sees Some(0); the terminal write
        // and an injected deletion land before the record read; the
        // final observation sees nothing. The first sighting is
        // physical evidence of this same build: Some(0) → None is a
        // rewind, never a clean empty page.
        use std::sync::Mutex;
        let fx = Fx::new();
        let (store, guard) = claim_task(&fx, "samebuildloss", CheckoutMode::Worktree);
        let path = guard.event_log_path(crate::worker::Backend::Grok);
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let slot = Mutex::new(Some(guard));
        let key = arm_effect("pre", "samebuildloss", move || {
            drop(slot.lock().unwrap().take());
            fs::remove_file(&path).unwrap();
        });
        let (mut builder, derived) = start_build(&fx, "samebuildloss");
        let result = builder.build(&store, &mut build_writer(&derived));
        disarm_test_effect(&key);
        assert!(
            matches!(result, Err(SourceBuildError::SourceRewound { .. })),
            "expected SourceRewound, got {result:?}"
        );
    }

    #[test]
    fn grok_missing_log_never_borrows_the_received_length() {
        // Grok's final message legitimately lives in `received` while
        // its traffic log does not exist. A grok-backend task must
        // only look at its own canonical source: the absent log is a
        // missing source, not `received`'s length.
        let fx = Fx::new();
        let (store, mut guard) = claim_task(&fx, "grokonly", CheckoutMode::Worktree);
        guard
            .set_backend(crate::worker::task::BackendState::Grok(Box::default()))
            .unwrap();
        guard
            .save_received("final_message", &Value::String("the final text".into()))
            .unwrap();
        let (mut builder, derived) = start_build(&fx, "grokonly");
        let step = builder.build(&store, &mut build_writer(&derived)).unwrap();
        assert!(step.source_missing, "the grok log does not exist: {step:?}");
        assert_eq!(step.source_len, None);
        assert!(!step.complete, "running tasks never complete: {step:?}");
    }
}
