use super::ModelOutput;
use crate::context::exchange::ModelResponse;
use crate::model::ModelError;
use std::io::Write;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum ModelTextKind {
    Answer,
    Reasoning,
    Commentary,
    Refusal,
}

#[derive(Clone, Debug)]
pub(crate) enum ModelProgress {
    /// The text of a partial message REPLACED by a resync snapshot —
    /// unlike `TextDelta` it sets, never appends (re-attach must not
    /// duplicate streamed text).
    PartialSync {
        kind: ModelTextKind,
        text: String,
    },
    ResponseStarted {
        step: usize,
    },
    CompressionRequired {
        occupancy: f64,
    },
    Started {
        response_id: String,
    },
    Waiting {
        elapsed_secs: u64,
    },
    Reasoning,
    ToolCall {
        name: String,
        call_id: String,
    },
    TextDelta {
        kind: ModelTextKind,
        delta: String,
        /// Display-only identity of the provider content block this delta
        /// belongs to (Anthropic block index; Responses output_index +
        /// content_index). `None` for producers without block identity
        /// (legacy streams, TUI remote replay). Never part of persistence
        /// or retry semantics.
        block: Option<TextBlockId>,
    },
    MessageCompleted {
        kind: ModelTextKind,
        text: String,
        /// The persisted message this completion IS the display of: the
        /// response's own record in context.json, set only by producers
        /// that commit before completing (both native backends). Absent
        /// for legacy/unkeyed producers and for lines the agent itself
        /// synthesizes — an absent source never dedups against history.
        source_message_id: Option<u64>,
    },
    /// Display-only authoritative final text of every visible text block
    /// of one successful response, emitted once after the output is
    /// committed. CLI/TUI ignore it (they consume deltas + completions);
    /// the host uses it to complete each block by identity, covering
    /// blocks that never streamed a delta. Never emitted for failed,
    /// incomplete, cancelled or stopped responses.
    ///
    /// `source_message_id` is the record this response committed in the
    /// context (both backends persist one response as exactly one
    /// assistant record — Anthropic one `vec![record]`, Responses one
    /// grouped assistant-turn record). Blocks of one response share it;
    /// the per-block completions the host expands this into inherit it.
    ResponseBlocks {
        blocks: Vec<(TextBlockId, ModelTextKind, String)>,
        source_message_id: Option<u64>,
    },
    /// A display-only notice line (checkpoint hint, pending intents):
    /// rendered as commentary but never merged with message text and
    /// never suppressed by `ResponseBlocks`.
    Notice {
        text: String,
    },
    ResponseCompleted,
    ResponseFailed {
        message: String,
    },
    /// The current attempt terminally failed with a transient verdict and
    /// the SAME frozen request is redispatched after `delay_ms`. Emitted
    /// only after the failed attempt is fully over, never for the first
    /// dispatch; mid-retry it is the ONLY progress of that kind — a
    /// terminal failure is a `ResponseFailed`.
    /// `discard_ids` is empty at the producing backend; the host router
    /// fills it with the unconfirmed display rows of the failed attempt
    /// before publishing. `deadline_ms` is unix epoch ms of the next
    /// dispatch, for client-side countdowns.
    RetryScheduled {
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        deadline_ms: u64,
        reason: super::RetryReason,
        discard_ids: Vec<String>,
    },
}

/// Identity of one text block inside a single provider response. The
/// output index is the Anthropic content block index or the Responses
/// output array index; `content` is the Responses content part index
/// when the stream reports one (otherwise 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct TextBlockId {
    pub(crate) output: u64,
    pub(crate) content: u64,
}

pub(crate) struct ModelProgressDisplay<W: Write> {
    writer: W,
    open_line: Option<ModelTextKind>,
    text: std::collections::HashMap<ModelTextKind, String>,
}

impl<W: Write> ModelProgressDisplay<W> {
    pub(crate) fn new(writer: W) -> Self {
        Self {
            writer,
            open_line: None,
            text: Default::default(),
        }
    }

    fn close_line(&mut self) {
        if self.open_line.take().is_some() {
            let _ = writeln!(self.writer);
        }
    }

    pub(crate) fn show(&mut self, progress: ModelProgress) {
        if let ModelProgress::TextDelta { kind, delta, .. } = progress {
            if delta.is_empty() {
                return;
            }
            if self.open_line != Some(kind) {
                self.close_line();
                let label = match kind {
                    ModelTextKind::Answer => "assistant streaming",
                    ModelTextKind::Reasoning => "assistant thinking",
                    ModelTextKind::Commentary => "assistant commentary",
                    ModelTextKind::Refusal => "assistant refusal",
                };
                let _ = write!(self.writer, "[{label}] ");
                self.open_line = Some(kind);
            }
            let _ = write!(self.writer, "{delta}");
            self.text.entry(kind).or_default().push_str(&delta);
        } else {
            self.close_line();
            match progress {
                // Remote resync: replaces the open line's text — the
                // plain writer just emits it once.
                ModelProgress::PartialSync { kind, text } => {
                    let label = match kind {
                        ModelTextKind::Answer => "answer",
                        ModelTextKind::Reasoning => "thinking",
                        ModelTextKind::Commentary => "commentary",
                        ModelTextKind::Refusal => "refusal",
                    };
                    let _ = writeln!(self.writer, "[{label}] {text}");
                    self.text.insert(kind, text.clone());
                }
                ModelProgress::CompressionRequired { occupancy } => {
                    let _ = writeln!(
                        self.writer,
                        "上下文占用 {:.1}%，超过 90%，先压缩上下文",
                        occupancy * 100.0
                    );
                }
                ModelProgress::Started { response_id } => {
                    let _ = writeln!(
                        self.writer,
                        "[model] response={response_id:?} generating..."
                    );
                }
                ModelProgress::Waiting { elapsed_secs } => {
                    let _ = writeln!(
                        self.writer,
                        "[model] waiting for response completion... elapsed={elapsed_secs}s"
                    );
                }
                ModelProgress::Reasoning => {
                    let _ = writeln!(self.writer, "[model] reasoning...");
                }
                ModelProgress::ToolCall { name, call_id } => {
                    let _ = writeln!(
                        self.writer,
                        "[model] preparing tool={name:?} call_id={call_id:?} (not executed yet)"
                    );
                }
                ModelProgress::MessageCompleted { kind, text, .. }
                    if kind == ModelTextKind::Reasoning =>
                {
                    let displayed = self.text.get(&kind).map(String::as_str).unwrap_or("");
                    if displayed != text {
                        let _ = writeln!(
                            self.writer,
                            "[assistant thinking] {}",
                            text.strip_prefix(displayed).unwrap_or(&text)
                        );
                    }
                }
                ModelProgress::TextDelta { .. } => unreachable!(),
                ModelProgress::Notice { text } => {
                    let _ = writeln!(self.writer, "[notice] {text}");
                }
                // Display-only projection record: the plain writer consumes
                // deltas and completions, ignoring it keeps CLI/TUI output
                // identical.
                ModelProgress::RetryScheduled {
                    attempt,
                    max_attempts,
                    delay_ms,
                    reason,
                    ..
                } => {
                    // The failed attempt's preview is not the authoritative
                    // baseline of the retried stream: drop it, or `finish`
                    // would wrongly strip the retried answer's prefix.
                    self.text.clear();
                    let reason = match reason {
                        super::RetryReason::Transport => "transport",
                        super::RetryReason::ServerError => "server error",
                        super::RetryReason::RateLimited => "rate limited",
                        super::RetryReason::Overloaded => "overloaded",
                    };
                    let _ = writeln!(
                        self.writer,
                        "[model] retry {attempt}/{max_attempts} in {:.1}s ({reason})",
                        delay_ms as f64 / 1000.0
                    );
                }
                ModelProgress::ResponseBlocks { .. }
                | ModelProgress::ResponseStarted { .. }
                | ModelProgress::MessageCompleted { .. }
                | ModelProgress::ResponseCompleted
                | ModelProgress::ResponseFailed { .. } => {}
            }
        }
        let _ = self.writer.flush();
    }

    pub(crate) fn finish(&mut self, result: &Result<ModelOutput, ModelError>) {
        self.close_line();
        match result {
            Ok(output) => {
                let text = match &output.response {
                    ModelResponse::FinalAnswer(text) => Some((ModelTextKind::Answer, text)),
                    ModelResponse::Commentary(text) => Some((ModelTextKind::Commentary, text)),
                    ModelResponse::Refusal(text) => Some((ModelTextKind::Refusal, text)),
                    ModelResponse::ToolCalls(_) => None,
                };
                if let Some((kind, text)) = text {
                    let displayed = self.text.get(&kind).map(String::as_str).unwrap_or("");
                    if displayed != text {
                        if let Some(suffix) = text.strip_prefix(displayed) {
                            let _ = writeln!(self.writer, "[assistant] {suffix}");
                        } else {
                            let _ =
                                writeln!(self.writer, "[assistant authoritative result]\n{text}");
                        }
                    }
                }
                if let Some(usage) = &output.usage {
                    let _ = writeln!(
                        self.writer,
                        "[usage] input_tokens={} output_tokens={} total_tokens={} cached_tokens={:?} cache_write_tokens={:?} reasoning_tokens={:?}",
                        usage
                            .complete_input_tokens
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "unknown".into()),
                        usage.output_tokens,
                        usage
                            .total_tokens
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "unknown".into()),
                        usage.cached_tokens,
                        usage.cache_write_tokens,
                        usage.reasoning_tokens,
                    );
                }
            }
            Err(_) if !self.text.is_empty() => {
                let _ = writeln!(
                    self.writer,
                    "[model] Stream preview was not committed as an answer; response failed or was interrupted. No tools from this response were executed."
                );
            }
            Err(_) => {}
        }
        let _ = self.writer.flush();
    }
}
