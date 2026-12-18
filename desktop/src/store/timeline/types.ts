import type { ContextStatus } from '../../protocol/generated/ContextStatus';
import type { SessionCheckoutInfo } from '../../protocol/generated/SessionCheckoutInfo';
import type { HistoryRow } from '../../protocol/generated/HistoryRow';
import type { HostStatus } from '../../protocol/generated/HostStatus';
import type { JsonValue } from '../../protocol/generated/serde_json/JsonValue';
import type { MessageKind } from '../../protocol/generated/MessageKind';
import type { MessageRange } from '../../protocol/generated/MessageRange';
import type { ModelIdentity } from '../../protocol/generated/ModelIdentity';
import type { ModelState } from '../../protocol/generated/ModelState';
import type { SessionEventNotification } from '../../protocol/generated/SessionEventNotification';
import type { SessionHistoryResult } from '../../protocol/generated/SessionHistoryResult';
import type { Snapshot } from '../../protocol/generated/Snapshot';
import type { UndoOffer } from '../../protocol/generated/UndoOffer';
import type { ToolOutcome } from '../../protocol/generated/ToolOutcome';
import type { ToolOutputPreview } from '../../protocol/generated/ToolOutputPreview';
import type { TurnOutcome } from '../../protocol/generated/TurnOutcome';
import type { WorkerActivityEntry } from '../../protocol/generated/WorkerActivityEntry';
import type { WorkerPhase } from '../../protocol/generated/WorkerPhase';
import type { CandidateState } from '../../protocol/generated/CandidateState';
import type { WorkerAddress } from '../../protocol/generated/WorkerAddress';
import type { WorkerQuestion } from '../../protocol/generated/WorkerQuestion';
import type { WorkingState } from '../../protocol/generated/WorkingState';
import type { WorkResult } from '../../protocol/generated/WorkResult';

export type { HistoryRow, JsonValue, MessageKind, MessageRange, SessionEventNotification };

/// A history row with its place: `sort` orders rows (message ids times 4;
/// a compression point sits just before the message it covers first).
export type HistoryItem = { key: string; sort: number; row: HistoryRow };

export type LiveItem =
  | {
      kind: 'message';
      messageId: string;
      messageKind: MessageKind;
      text: string;
      complete: boolean;
      /// The persisted message this completion displays (the wire's
      /// `message/completed.sourceMessageId` / snapshot partial): the
      /// ONE identity a history row can be matched against. Absent —
      /// including every streaming, unfinished message — the row is
      /// unmatchable by construction: text equality with a committed
      /// message is never an identity.
      sourceMessageId?: number;
    }
  | {
      kind: 'tool';
      callId: string;
      toolName: string;
      step: number;
      argumentsPreview: string;
      argumentsTruncated: boolean;
      taskId?: string;
      started: boolean;
      outcome?: ToolOutcome;
      elapsedMs?: number;
      outputChars?: number;
      /// Display preview of the output, present once the finish event
      /// carried one. Absent on old kernels and trace replays — that is
      /// NOT an empty output: a present preview with empty text is.
      outputPreview?: ToolOutputPreview;
    }
  | { kind: 'notice'; tone: 'info' | 'warning' | 'error'; text: string };

export type LiveTurn = {
  turnId: string;
  text: string;
  startedAtMs: number;
  step?: number;
  stopRequested: boolean;
  /// `lastMessageId` when the turn was claimed: the turn's own messages
  /// are the ids AFTER it. A resultless history row only counts as
  /// running when its id is beyond this boundary — rows of earlier,
  /// finished turns are orphans, never revived by a later turn.
  beforeMessageId?: number;
  items: LiveItem[];
  /// The turn was rebuilt from a snapshot: history may already hold its
  /// persisted part, so rows it shares with history are not shown twice.
  fromSnapshot: boolean;
  /// `user_input` or `runtime_continuation` (§3.2); absent on kernels
  /// before the field — those turns are user input by definition.
  origin?: string;
};

export type TurnTail = {
  turnId: string;
  outcome: TurnOutcome;
  stepsUsed?: number;
  elapsedMs?: number;
  messageIds?: MessageRange;
  error?: string;
  traceError?: string;
  taskIds: string[];
  /// The event-built rows, shown until history replaces them.
  items: LiveItem[];
  userText: string;
  /// Same meaning as `LiveTurn.origin` — a scheduled turn's input is a
  /// system row, never a user bubble.
  origin?: string;
  merged: boolean;
  /// Reading this turn's messages from history failed.
  mergeError?: string;
  /// Where the tail sits among history rows.
  anchor: number;
};

export type LiveWorker = {
  taskId: string;
  address?: WorkerAddress;
  /// The shared transition-table phase; waiting is derived, never
  /// stored.
  phase: WorkerPhase;
  activity: WorkerActivityEntry[];
  pendingQuestions: WorkerQuestion[];
  delegationPrompt?: string;
  resumedFrom?: string;
  /// The task message the worker actually received.
  prompt?: string;
  result?: WorkResult;
  error?: string;
  candidate?: CandidateState;
  controlResults: string[];
  workerSessionId?: string;
};

export type Notice = { key: string; anchor: number; tone: 'info' | 'warning' | 'error'; text: string };

export type TimelineState = {
  sessionId: string;
  epoch: string | null;
  seq: number;
  attached: boolean;
  needsResync: boolean;
  status: HostStatus | null;
  model: ModelIdentity | null;
  context: ContextStatus | null;
  workingState: WorkingState | null;
  adminRunning: { label: string; opId: string } | null;
  hostPid: number | null;
  /// Isolated-checkout facts of the hosted session (protocol 5): the
  /// branch for display, the path only when connected locally.
  checkout: SessionCheckoutInfo | null;
  history: HistoryItem[];
  firstMessageId: number | null;
  hasMoreBefore: boolean;
  legacyFormat: boolean;
  historyLoaded: boolean;
  needsHistoryReload: boolean;
  compressionBlocks: string[];
  activeTurn: LiveTurn | null;
  modelStatus: ModelState | null;
  /// Elapsed milliseconds of finished tool calls by callId, captured from
  /// `tool/finished` events. History rows carry no elapsed time, so when a
  /// merged tail or the active turn is replaced by history rows this cache
  /// keeps the known fact attached to the history row — never invented,
  /// only remembered.
  toolElapsedMs: Record<string, number>;
  tails: TurnTail[];
  workers: LiveWorker[];
  notices: Notice[];
  /// `taskId requestId` → when the question was seen (ms).
  questionSince: Record<string, number>;
  /// A finished turn whose messages must be fetched to replace its rows.
  pendingMerges: string[];
  noticeCounter: number;
  /// Whether the latest finished turn can be undone, as the kernel decided.
  undo: UndoOffer | null;
  /// The message of a turn just undone, waiting to go back in the composer.
  restoredText: string | null;
};

export type TimelineAction =
  | { type: 'attached'; snapshot: Snapshot; now: number }
  | { type: 'detached' }
  /// `newest` replaces what is loaded; `older` adds the page before it;
  /// `range` adds a finished turn's messages; `refresh` merges the newest
  /// page into what is loaded (window focus), keeping older pages.
  | { type: 'history'; page: SessionHistoryResult; mode: 'newest' | 'older' | 'range' | 'refresh' }
  | { type: 'restoredTaken' }
  | { type: 'turnMerged'; turnId: string }
  | { type: 'mergeFailed'; turnId: string; error: string }
  | { type: 'lagged' }
  | { type: 'event'; event: SessionEventNotification; now: number }
  | { type: 'events'; events: SessionEventNotification[]; now: number };

export const ACTIVITY_BYTES = 64 * 1024;

/// For selectors of a session with no timeline yet: a selector must return
/// the same value while the store is unchanged (a fresh `[]` each call
/// makes React re-render without end, error #185).
export const NO_WORKERS: readonly LiveWorker[] = [];

export function emptyTimeline(sessionId: string): TimelineState {
  return {
    sessionId,
    epoch: null,
    seq: 0,
    attached: false,
    needsResync: false,
    status: null,
    model: null,
    context: null,
    workingState: null,
    adminRunning: null,
    hostPid: null,
    checkout: null,
    history: [],
    firstMessageId: null,
    hasMoreBefore: false,
    legacyFormat: false,
    historyLoaded: false,
    needsHistoryReload: false,
    compressionBlocks: [],
    activeTurn: null,
    modelStatus: null,
    // Null-prototype: a callId like "constructor" is a valid wire value
    // and must never read an inherited property as a known elapsed time.
    toolElapsedMs: Object.create(null) as Record<string, number>,
    tails: [],
    workers: [],
    notices: [],
    questionSince: {},
    pendingMerges: [],
    noticeCounter: 0,
    undo: null,
    restoredText: null,
  };
}
