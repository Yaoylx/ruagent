// Attach mechanics: the held-event buffer, the creation window and the
// bare `session/attach` round trip. This module knows nothing about
// subscriptions, coordinators or effects — the two places that used to
// reach those layers (`release` after a successful attach, and the
// batcher flush before the snapshot) are injected by the orchestrator
// (sync.ts) through `configureAttach`, and the unconfigured default
// throws: a held event must never be silently dropped, and a snapshot
// must never install over unflushed deltas.
import type { SessionEventNotification } from '../protocol/generated/SessionEventNotification';
import { dispatch, timeline, useSessions } from '../store/sessions';
import { request } from './client';
import { projectOf } from './catalog';

/// Sessions whose `session/attach` has not returned yet: their events
// are held for the reply window (routing.ts).
export const attaching = new Set<string>();
let creating = 0;
/// Events held while a session's snapshot (or creation) is on its way.
/// Reassigned rather than mutated in place — every write goes through
/// the helpers below so the buffer has exactly one owner.
let held: SessionEventNotification[] = [];

export type AttachHooks = {
  /// Replays the events held for the session against the snapshot that
  /// just installed: dispatch, then the after-events effects. Owned by
  /// the orchestrator; called on the two paths an attach completes —
  /// the subscribe flow's `onAttached` hook and the creation window.
  release(sessionId: string): void;
  /// Flushes the frame batcher's pending deltas before the snapshot
  /// installs, so their routing still sees the pre-attach world and a
  /// dead-epoch delta cannot slip past the epoch filter below.
  flushPending(): void;
};

const unconfigured: AttachHooks = {
  release() {
    throw new Error('attach coordinator not configured');
  },
  flushPending() {
    throw new Error('attach coordinator not configured');
  },
};
let hooks: AttachHooks = unconfigured;

/// The orchestrator (sync.ts) installs the hooks exactly once, at module
/// initialization. There is no production path that runs an attach or a
/// creation without them.
export function configureAttach(next: AttachHooks): void {
  hooks = next;
}

/// Adds events to the hold buffer (the routing layer's `hold` output).
export function holdEvents(events: SessionEventNotification[]): void {
  held.push(...events);
}

/// Removes and returns every event held for the session, in arrival order.
export function takeHeld(sessionId: string): SessionEventNotification[] {
  const mine = held.filter(event => event.sessionId === sessionId);
  held = held.filter(event => event.sessionId !== sessionId);
  return mine;
}

/// Drops every event held for the session (a discarded obsolete reply:
/// the host those events belonged to is gone).
export function dropHeld(sessionId: string): void {
  held = held.filter(event => event.sessionId !== sessionId);
}

/// Drops the held events of one epoch only: a re-attach answers for a
/// new host, and events of the dead host's epoch that were held for the
/// reply window must never be released against the new epoch — the
/// reducer cannot tell a replayed leftover from a genuine rollover of
/// an even newer host, so it would read the epoch mismatch as a gap and
/// force a resync the wire never warranted. Events of any OTHER epoch
/// (including a truly newer host's) are kept: those ARE rollover
/// evidence.
export function dropHeldEpoch(sessionId: string, epoch: string | null): void {
  held = held.filter(event => event.sessionId !== sessionId || event.epoch !== epoch);
}

/// EOF teardown: the kernel process died, nothing is attaching and no
/// held event can ever be released meaningfully.
export function clearAttachTransport(): void {
  attaching.clear();
  held = [];
}

export const isCreating = () => creating > 0;
export function beginCreate() {
  creating += 1;
}
export function endCreate(sessionId: string | null) {
  creating -= 1;
  if (sessionId) hooks.release(sessionId);
  if (creating === 0) held = held.filter(event => attaching.has(event.sessionId));
}

export function attachedSessions(): Set<string> {
  const timelines = useSessions.getState().timelines;
  return new Set(Object.values(timelines).filter(t => t.attached).map(t => t.sessionId));
}

/// Returns whether the reply was fresh enough to apply: an obsolete
/// reply (the host/connection generation moved on while the request was
/// on the wire) is DISCARDED — no timeline update, no held events —
/// because the host it describes no longer exists.
///
/// The held events are NOT replayed here: the replay is an effect of
/// the orchestrator, invoked through the injected hook by whoever owns
/// the attach flow (the managed coordinator's `onAttached`, or the
/// creation window's `endCreate`).
export async function attachNow(sessionId: string, obsolete?: () => boolean): Promise<boolean> {
  hooks.flushPending();
  attaching.add(sessionId);
  let snapshot;
  try {
    snapshot = await request('session/attach', { sessionId });
  } finally {
    attaching.delete(sessionId);
  }
  if (obsolete?.()) {
    dropHeld(sessionId);
    return false;
  }
  projectOf.set(sessionId, snapshot.session.projectKey);
  // The epoch this attach REPLACES, captured before the snapshot
  // installs (see dropHeldEpoch): the filter runs while `previousEpoch`
  // still names the epoch this snapshot answers for.
  const previousEpoch = timeline(sessionId)?.epoch;
  dispatch(sessionId, { type: 'attached', snapshot, now: Date.now() });
  if (previousEpoch !== undefined && snapshot.epoch !== previousEpoch) {
    dropHeldEpoch(sessionId, previousEpoch);
  }
  return true;
}
