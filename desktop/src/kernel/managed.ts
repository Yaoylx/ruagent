// The managed-session subscription coordinator (§5). ONE invariant, one
// path: a managed session has a live subscription on this connection
// exactly while `viewingManaged` is true. Every attach/detach of a
// managed session goes through `reconcileManaged` → the serialized
// chain — never a bare request — so a late reply, a racing catalog push,
// a lagged resync, a reconnect and the user's navigation can interleave
// freely and the session still converges: at most one subscription,
// none while nobody is looking. `open` is NOT a subscription
// (session/open only hosts); the chain orders open before the attach
// that needs it.
//
// What a successful attach triggers afterwards — replaying the held
// events and running their effects — belongs to the orchestrator
// (sync.ts), which injects it through `configureManaged`. The default
// THROWS: attaching without the release would silently drop the events
// the reply window held, and there is no honest fallback.
import type { CatalogChangedNotification } from '../protocol/generated/CatalogChangedNotification';
import type { SessionEventNotification } from '../protocol/generated/SessionEventNotification';
import { reportError, useConnection } from '../store/connections';
import { dispatch, timeline, useSessions } from '../store/sessions';
import { describeError, request } from './client';
import { attachNow, dropHeld } from './attach';
import { loadNewest, loadSessions, projectOf } from './catalog';
import { t } from '../l10n/t';

/// Sessions the daemon manages itself (dream sessions, §5): the desktop
/// never attaches automatically — it subscribes only while the user is
/// looking at the session, and detaches the moment that stops being true.
export const managedIds = new Set<string>();

/// Whether this window is currently showing the dream session: the main
/// view with exactly this session selected. `dreaming` and `settings`
/// are separate views, so leaving the session for either flips this.
export function viewingManaged(sessionId: string): boolean {
  const state = useSessions.getState();
  return state.view === 'main' && state.selection.kind === 'session' && state.selection.sessionId === sessionId;
}

/// What this client believes about its wire subscription: `undefined`
/// means unknown (fresh store after a window reload — the daemon may
/// still forward to this connection), so unsubscribing then must SEND
/// the detach rather than skip it; `SESSION_NOT_ATTACHED` answers to
/// that probe are the expected silent case.
const subscribed = new Map<string, boolean | undefined>();
/// The host/connection lifecycle generation a managed session's wire
/// facts belong to. A close teardown detaches every forwarder, EOF
/// detaches the whole connection, and a rehost is a NEW host — so any
/// of those events (catalog absence, a host-close event, kernel exit)
/// bumps the generation. An async operation captured the generation at
/// its start; if it changed before the reply lands, the reply is about
/// a dead host and must be DISCARDED — never written into the belief
/// or the timeline. This is what keeps a slow attach reply of the old
/// host from resurrecting a subscription the close already killed.
const hostGeneration = new Map<string, number>();
const generationOf = (sessionId: string) => hostGeneration.get(sessionId) ?? 0;
function bumpHostGeneration(sessionId: string) {
  hostGeneration.set(sessionId, generationOf(sessionId) + 1);
  // The belief, whatever it was, described a forwarder of the dead
  // host. Unknown — not false: the wire answer is re-established by the
  // coordinator's next probe, and nothing here loops on its own.
  subscribed.delete(sessionId);
}
/// There is deliberately no per-operation invalidation token here.
/// Every operation of one session is a work item of the SAME serialized
/// chain, so a newer item can only start after the running one finished
/// — queueing an intent must never invalidate work in flight (an intent
/// that does so starves its own successor: the old loop keeps failing
/// its own stale credential, retries forever, and the correction behind
/// it can never run). The sequence of wire facts is ordered by the chain
/// itself; replies of dead hosts are discarded by the lifecycle
/// generation above, and navigation goals are re-read at every round.
const managedChains = new Map<string, Promise<void>>();
const chainQueued = new Set<string>();

export function serializeManaged<T>(sessionId: string, task: () => Promise<T>): Promise<T> {
  const previous = managedChains.get(sessionId) ?? Promise.resolve();
  const result = previous.then(() => task());
  // The chain itself never rejects (the caller owns `result`), so later
  // steps still run after a failed earlier one — a failed attach must not
  // block the correcting detach.
  managedChains.set(sessionId, result.then(
    () => undefined,
    () => undefined,
  ));
  return result;
}

export type ManagedHooks = {
  /// Runs after a successful attach of a managed session: replays the
  /// events held for the reply window and applies their effects. Owned
  /// by the orchestrator (sync.ts).
  onAttached(sessionId: string): void;
};

let hooks: ManagedHooks = {
  onAttached() {
    throw new Error('managed coordinator not configured');
  },
};

/// The orchestrator (sync.ts) installs the hooks exactly once, at module
/// initialization.
export function configureManaged(next: ManagedHooks): void {
  hooks = next;
}

const setLoadError = (sessionId: string, message: string) =>
  useSessions.setState(state => ({ loadErrors: { ...state.loadErrors, [sessionId]: message } }));

/// One chain task: loop until the belief matches the viewing condition.
/// Each round re-evaluates the condition, so a goal change mid-flight is
/// corrected by the very next round of the same chain slot — a detach
/// can never overtake the attach it corrects, and vice versa.
async function settleSubscription(sessionId: string): Promise<void> {
  // A discarded stale reply is not an error: the loop simply takes the
  // next round, which re-captures BOTH the goal and the generation. It
  // can never spin on its own — a retry requires a NEW lifecycle event
  // (close, rehost, EOF) to have invalidated the previous attempt, and
  // those events arrive finitely. Steady state converges in one round.
  for (;;) {
    // A dead connection answers everything with local errors; triggers
    // during the outage are dropped and `attachHosted` re-evaluates all
    // managed sessions once the reconnect lands.
    if (useConnection.getState().kernel?.state !== 'running') return;
    if (viewingManaged(sessionId)) {
      if (subscribed.get(sessionId) === true) return;
      try {
        const established = await subscribeFlow(sessionId);
        if (!established) continue;
      } catch (error) {
        setLoadError(sessionId, describeError(error));
        return; // external triggers (catalog, navigation) retry, no loop
      }
    } else {
      if (subscribed.get(sessionId) === false) return;
      await unsubscribeFlow(sessionId);
      return;
    }
  }
}

/// attach — hosted or, when the daemon answers SESSION_NOT_HOSTED, after
/// `session/open` (open only hosts; the subscription is still the
/// attach). The navigation check before attach is what keeps a cold
/// open whose user already left from ever subscribing.
async function subscribeFlow(sessionId: string): Promise<boolean> {
  // Already subscribed: nothing to do (a resync that needs a fresh
  // snapshot clears the belief first, which is the one deliberate
  // re-attach). This is what makes concurrent catalog/attachHosted/user
  // triggers collapse into at most one in-flight attach per session.
  if (subscribed.get(sessionId) === true || !viewingManaged(sessionId)) return true;
  // The lifecycle generation captured BEFORE the first byte goes out:
  // the catalog absence or host-close event that arrives while the
  // attach is in flight bumps it, and the reply then provably describes
  // a dead host — it is discarded (attachNow returns false), never
  // written into the belief or the timeline.
  const generation = generationOf(sessionId);
  const fresh = () => generationOf(sessionId) === generation;
  let established = false;
  try {
    established = await attachNow(sessionId, () => !fresh());
  } catch (error) {
    const notHosted =
      typeof error === 'object' && error !== null && (error as { code?: string }).code === 'SESSION_NOT_HOSTED';
    if (!notHosted) throw error;
    const projectKey = projectOf.get(sessionId);
    if (!projectKey) throw error;
    try {
      await request('session/open', { projectKey, sessionId });
    } finally {
      void loadSessions(projectKey);
    }
    if (!fresh() || !viewingManaged(sessionId)) return false;
    established = await attachNow(sessionId, () => !fresh());
  }
  if (established && fresh()) {
    // Events held for the reply window are applied only while the session
    // is actually shown: a managed session the user already left must not
    // merge them — a queued worker question would otherwise notify for a
    // session nobody is looking at, moments before the subscription ends.
    if (!viewingManaged(sessionId)) {
      dropHeld(sessionId);
      return false;
    }
    hooks.onAttached(sessionId);
    // The release itself may have bumped the generation: an accepted
    // host-close event of the dead host is exactly what `fresh()` exists
    // to catch — the attach this round established answers for a corpse,
    // and the belief must not be written. The loop's next round re-attaches
    // against the live host.
    if (!fresh()) return false;
    if (timeline(sessionId)?.needsResync) {
      // The replay of the held events just proved this snapshot obsolete
      // (an even newer host's event cannot apply to it): the resync
      // already queued its corrective round by forgetting the belief —
      // reporting success here would let subscribeFlow write
      // `subscribed = true` back over that intent and strand the session
      // on the dead epoch. Returning false instead makes
      // settleSubscription take the next round immediately, which IS the
      // resync's re-attach; no third path ever attaches.
      return false;
    }
    subscribed.set(sessionId, true);
    return true;
  }
  return false;
}

async function unsubscribeFlow(sessionId: string): Promise<void> {
  // Unknown belief (post-reload) still sends the probe detach — that is
  // what ends the subscription a previous window of this connection
  // left behind. SESSION_NOT_ATTACHED is the expected answer when none
  // existed. ONLY success or that answer may clear the belief: any
  // other failure means the subscription state is unknown — the
  // forwarder may still be live and events still flowing — so the
  // belief is reset to unknown and the local timeline stays attached.
  // There is no loop here; the NEXT external trigger (navigation back
  // and away, a catalog, a resync, a reconnect) compensates.
  let ended = false;
  try {
    await request('session/detach', { sessionId });
    ended = true;
  } catch (error) {
    const notAttached =
      typeof error === 'object' && error !== null && (error as { code?: string }).code === 'SESSION_NOT_ATTACHED';
    ended = notAttached;
    if (!notAttached) reportError(t("做梦会话取消订阅失败：{{v0}}", { v0: describeError(error) }));
  }
  if (ended) {
    subscribed.set(sessionId, false);
    if (!viewingManaged(sessionId)) dispatch(sessionId, { type: 'detached' });
  } else {
    subscribed.delete(sessionId);
  }
}

/// The catalog lists HOSTED sessions — a lifecycle fact that is
/// independent of this connection's subscriptions, with one decisive
/// exception: a session the catalog does NOT list has no host at all,
/// and the server's close teardown detaches every forwarder of every
/// connection. Our belief in a subscription of an unhosted session is
/// therefore certainly dead — clearing it is what makes the coordinator
/// re-attach after a close→rehost instead of trusting a corpse. The
/// reverse is never inferred: a stale catalog (emitted before our own
/// attach) must not detach anything, so presence proves nothing and
/// managed sessions are excluded from the hosted sweep below.
export function observeHostedLifecycle(change: CatalogChangedNotification) {
  const listed = new Set(change.sessions.map(session => session.sessionId));
  for (const sessionId of managedIds) {
    if (listed.has(sessionId)) continue;
    // No host at all — every forwarder of it is dead, including the one
    // an in-flight attach of ours is about to be answered for. Bumping
    // the generation discards that reply when it lands.
    bumpHostGeneration(sessionId);
    reconcileManaged(sessionId);
  }
}

/// A `host/status{closed}` event is the other half of the same proof:
/// the host is torn down, so every subscription of it dies with it —
/// the belief must not survive into the rehost.
export function observeHostClose(events: SessionEventNotification[]) {
  for (const event of events) {
    if (event.kind !== 'host/status' || event.payload.status.state !== 'closed') continue;
    if (!managedIds.has(event.sessionId)) continue;
    bumpHostGeneration(event.sessionId);
    reconcileManaged(event.sessionId);
  }
}

/// Brings the session's subscription in line with the viewing condition.
/// Coalesced per session: at most one queued chain slot, and the slot
/// itself loops until convergence — bursty triggers cost nothing extra.
export function reconcileManaged(sessionId: string): void {
  if (!managedIds.has(sessionId) || chainQueued.has(sessionId)) return;
  chainQueued.add(sessionId);
  void serializeManaged(sessionId, async () => {
    chainQueued.delete(sessionId);
    await settleSubscription(sessionId);
  });
}

// Any store change re-evaluates every managed session: navigation away
// ends the subscription, coming back re-attaches — both through the
// same serialized chain as every other trigger.
useSessions.subscribe((state, previous) => {
  if (state.view === previous.view && state.selection === previous.selection && state.timelines === previous.timelines) return;
  for (const sessionId of managedIds) reconcileManaged(sessionId);
});

/// EOF teardown (kernel/exited): EOF detaches every subscription of this
/// connection server-side, so the belief is known-false — NOT unknown:
/// a reconnect must not probe-detach sessions nothing leaks into. (The
/// reload leak this client repairs exists only while the connection
/// stays alive.) Every generation is bumped so a reply of the dead
/// connection still in flight is discarded instead of reviving a ghost
/// subscription.
export function noteKernelExited(): void {
  for (const sessionId of managedIds) {
    bumpHostGeneration(sessionId);
    subscribed.set(sessionId, false);
  }
  chainQueued.clear();
}

/// Test-only reset of the coordinator's module state: production never
/// discards subscription beliefs mid-connection. The invariants the
/// tests assert are per-scenario; without this, one test's managed ids
/// would reconcile inside the next test's wire.
export function resetManagedCoordinator() {
  managedIds.clear();
  subscribed.clear();
  chainQueued.clear();
  hostGeneration.clear();
}

export async function attach(sessionId: string) {
  if (!managedIds.has(sessionId)) {
    const established = await attachNow(sessionId);
    if (established) hooks.onAttached(sessionId);
    return;
  }
  // Managed sessions never attach outside the coordinator: the caller's
  // attach is exactly what the coordinator would do — trigger it and
  // wait out the same chain, so duplicates collapse into the one
  // in-flight attempt and no second path can ever issue a subscribe flow
  // with credentials of its own.
  reconcileManaged(sessionId);
  await serializeManaged(sessionId, async () => undefined);
}

const resyncing = new Set<string>();
/// A `seq` gap, an epoch change or `session/lagged`: attach again and read
/// the visible history again.
export async function resync(sessionId: string) {
  if (resyncing.has(sessionId)) return;
  resyncing.add(sessionId);
  try {
    if (managedIds.has(sessionId)) {
      // A late `session/lagged` for a managed session re-subscribes only
      // through the coordinator and only while the user is still looking
      // at it; otherwise the resync is abandoned entirely — no
      // subscription may outlive the viewing. The resync itself performs
      // no subscription operation, so it needs no chain slot of its own:
      // it triggers the coordinator and then waits out the chain.
      if (!viewingManaged(sessionId)) return;
      // A resync must re-attach even when the subscription is healthy —
      // events were lost, so only a fresh snapshot can reset the seq.
      // Forgetting the belief makes the coordinator run the subscribe
      // flow once more; the daemon replaces the forwarder server-side.
      subscribed.delete(sessionId);
      reconcileManaged(sessionId);
      await serializeManaged(sessionId, async () => undefined);
      if (!useSessions.getState().timelines[sessionId]?.attached || !viewingManaged(sessionId)) return;
    } else {
      await attach(sessionId);
    }
    await loadNewest(sessionId);
  } catch (error) {
    useSessions.setState(state => ({ loadErrors: { ...state.loadErrors, [sessionId]: t("重新同步失败：{{v0}}", { v0: describeError(error) }) } }));
  } finally {
    resyncing.delete(sessionId);
  }
}
