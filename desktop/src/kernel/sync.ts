// The kernel's single orchestration layer — the ONLY module that imports
// effects and actions. It owns the event application pipeline (batcher,
// routing, release of held events), the catalog/changed handling, history
// paging, shell-message routing, the notification-click state machine and
// the connection lifecycle. The leaf modules it orchestrates:
//   catalog.ts — project/session lists and newest-history reads;
//   attach.ts  — the held-event buffer, creation window, bare attach;
//   managed.ts — the daemon-managed subscription coordinator;
//   effects.ts — what follows accepted events; actions.ts — user actions.
// Module initialization wires the two injected hooks (attach release and
// the coordinator's onAttached) to the release implemented here, so the
// leaf modules never import back into this file.
import type { SessionEventNotification } from '../protocol/generated/SessionEventNotification';
import type { CatalogChangedNotification } from '../protocol/generated/CatalogChangedNotification';
import { kernelRunning, reportError, useConnection } from '../store/connections';
import { dispatch, dispatchEvents, timeline, useSessions } from '../store/sessions';
import { FrameBatcher } from './batcher';
import { describeError, request, subscribe, type KernelStatus, type ShellMessage } from './client';
import { routeEvents } from './routing';
import { afterEvents, jumpToQuestion, newSession, onFocusRefresh, requestQuit } from './effects';
import { selectSession as selectSessionAction } from './actions';
import { onDreamChanged } from './dreaming';
import {
  attachedSessions,
  attaching,
  clearAttachTransport,
  configureAttach,
  holdEvents,
  isCreating,
  takeHeld,
} from './attach';
import {
  attach,
  configureManaged,
  managedIds,
  noteKernelExited,
  observeHostedLifecycle,
  observeHostClose,
  reconcileManaged,
  resetManagedCoordinator as resetManagedCoordinatorState,
  resync,
  viewingManaged,
} from './managed';
import { loadProjects, loadSessions, projectOf } from './catalog';
import { t } from '../l10n/t';

// —— Facade re-exports: sync.ts is the orchestration surface the UI and
// the tests speak to; the implementations live in the leaf modules.
export { attach, resync, managedIds } from './managed';
export { projectOf, loadNewest, refreshNewest, loadProjects, loadSessions } from './catalog';
export { beginCreate, endCreate, isCreating } from './attach';
export { newSession } from './effects';

function applyEvents(events: SessionEventNotification[]) {
  const routed = routeEvents(events, { attached: attachedSessions(), attaching, creating: isCreating() });
  holdEvents(routed.hold);
  for (const [sessionId, list] of routed.apply) {
    const accepted = dispatchEvents(sessionId, list, Date.now());
    // The close-driven rehost follows only what the reducer ACCEPTED:
    // a duplicate or obsolete close proves nothing twice, so it must
    // never bump the host generation (M2 review B1).
    observeHostClose(accepted);
    afterEvents(sessionId, accepted);
  }
}

const batcher = new FrameBatcher(applyEvents);

/// Applies the events held while the session's snapshot was on its way;
/// the reducer drops those the snapshot already contains.
export function release(sessionId: string) {
  const mine = takeHeld(sessionId);
  if (mine.length > 0) {
    const accepted = dispatchEvents(sessionId, mine, Date.now());
    observeHostClose(accepted);
    afterEvents(sessionId, accepted);
  }
}

// —— Orchestration wiring (module initialization): the leaf modules
// attach.ts and managed.ts invoke these hooks where the pre-split code
// called `release` and `batcher.flush` directly. Neither leaf may import
// this module — the injection is what keeps the dependency graph acyclic.
configureAttach({ release, flushPending: () => batcher.flush() });
configureManaged({ onAttached: release });

// Every completed (or failed) catalog load is a fresh fact a staged
// notification click revalidates against — consumption is idempotent and
// reads the store as it is NOW, so any change of these slices is exactly
// the right trigger (the loads themselves live in catalog.ts, which must
// not know about the click state machine).
useSessions.subscribe((state, previous) => {
  if (state.projects !== previous.projects || state.sessions !== previous.sessions) retryPendingTap();
});

/// `catalog/changed` (plan §11): content-free signal listing every
/// hosted session. Newly hosted sessions get attached so their events
/// (a phone's turn text, replies, progress) stream into an open window
/// without a restart; sessions that vanished detach; project/session
/// lists refresh for the names.
///
/// Notifications may arrive faster than a refresh completes: refreshes
/// coalesce — at most one runs at a time and a pending flag re-runs it
/// once, so an older response never lands after a newer notification.
let catalogRunning = false;
let catalogPending: CatalogChangedNotification | null = null;

export function onCatalogChanged(change: CatalogChangedNotification) {
  // The hosted-lifecycle fact is extracted from EVERY notification
  // before coalescing: a close-then-rehost pair coalesced into the
  // final catalog would otherwise hide the death of the first host
  // (and with it, of every subscription).
  observeHostedLifecycle(change);
  // Keep the newest: projectKeys is a full listing, older payloads are
  // already stale.
  catalogPending = change;
  if (catalogRunning) return;
  catalogRunning = true;
  void (async () => {
    try {
      while (catalogPending) {
        const next = catalogPending;
        catalogPending = null;
        await applyCatalogChanged(next);
      }
    } finally {
      catalogRunning = false;
    }
  })();
}

async function applyCatalogChanged(change: CatalogChangedNotification) {
  const hosted = new Set(change.sessions.map(session => session.sessionId));
  const managedInCatalog = new Set<string>();
  for (const session of change.sessions) {
    projectOf.set(session.sessionId, session.projectKey);
    if (session.daemonManaged) {
      managedIds.add(session.sessionId);
      managedInCatalog.add(session.sessionId);
    } else {
      managedIds.delete(session.sessionId);
    }
  }
  // Attach sessions this daemon now hosts — unless an attach is already
  // in flight for them (`attaching` also covers the reply-window hold).
  // Daemon-managed dream sessions never auto-attach (§5): only the
  // session the user is looking at may be subscribed.
  const timelines = useSessions.getState().timelines;
  const toAttach = change.sessions.filter(
    session =>
      !timelines[session.sessionId]?.attached &&
      !attaching.has(session.sessionId) &&
      (!session.daemonManaged || viewingManaged(session.sessionId)),
  );
  await Promise.all(
    toAttach.map(session =>
      attach(session.sessionId).catch(error =>
        useSessions.setState(state => ({
          loadErrors: {
            ...state.loadErrors,
            [session.sessionId]: describeError(error),
          },
        })),
      ),
    ),
  );
  // An attached session that is no longer hosted (closed/released by
  // another client) must detach — otherwise the timeline sits stale.
  // Managed dream sessions are EXCLUDED: the catalog is a hosted-sessions
  // listing, not a record of this connection's subscriptions, and a
  // catalog emitted before this client's attach must never clear it —
  // the subscription coordinator owns their local subscription state.
  const detached = Object.values(useSessions.getState().timelines).filter(
    timeline => timeline.attached && !hosted.has(timeline.sessionId) && !managedIds.has(timeline.sessionId),
  );
  for (const timeline of detached) {
    dispatch(timeline.sessionId, { type: 'detached' });
  }
  // The catalog is a subscription-relevant fact for every managed
  // session it names: hosted-state may have changed, and any concurrent
  // attach/detach of ours settles in the same chain.
  for (const sessionId of managedInCatalog) reconcileManaged(sessionId);
  // Content-free signal: re-pull names/counts. projectKeys lists every
  // granted/known project (not only changed ones); refresh what we show.
  await loadProjects().catch(error => reportError(t("catalog 刷新失败：{{v0}}", { v0: describeError(error) })));
}

export async function loadOlder(sessionId: string) {
  const state = timeline(sessionId);
  const projectKey = projectOf.get(sessionId);
  if (!state || !projectKey || !state.hasMoreBefore || state.firstMessageId === null) return;
  const page = await request('session/history', {
    projectKey,
    sessionId,
    beforeMessageId: state.firstMessageId,
    limit: 100,
  });
  dispatch(sessionId, { type: 'history', page, mode: 'older' });
}

export function onMessage(message: ShellMessage) {
  if (message.type === 'notification' && !useConnection.getState().initialize) return;
  switch (message.type) {
    case 'notification':
      if (message.method === 'session/event') {
        batcher.push(message.params);
      } else if (message.method === 'session/lagged') {
        batcher.flush();
        dispatch(message.params.sessionId, { type: 'lagged' });
        void resync(message.params.sessionId);
      } else if (message.method === 'catalog/changed') {
        batcher.flush();
        void onCatalogChanged(message.params);
      } else if (message.method === 'dream/changed') {
        void onDreamChanged(message.params.projectKey);
      }
      // Any other daemon notification isn't modeled; it is NOT lagged.
      return;
    case 'kernel/exited':
      batcher.flush();
      clearAttachTransport();
      noteKernelExited();
      for (const sessionId of Object.keys(useSessions.getState().timelines)) dispatch(sessionId, { type: 'detached' });
      resetConnected();
      useConnection.setState(state => ({
        kernel: { state: 'exited', code: message.code, signal: message.signal, stderrTail: message.stderrTail, logPath: state.kernel?.state === 'running' || state.kernel?.state === 'exited' ? state.kernel.logPath : '' },
        initialize: null,
        quit: { phase: 'idle' },
      }));
      return;
    case 'kernel/status': {
      // Cold-start race resolution: the startup connection settled AFTER
      // this window subscribed. The fresh status replaces the never-
      // attempted placeholder and the session view restores itself.
      // connected() is deduplicated — if sync.start already ran it (the
      // other order), this never re-attaches (attachHosted skips already
      // attached sessions as well, doubly safe).
      const status = message.status as unknown as KernelStatus;
      applyStatus(status);
      if (status.kernel.state === 'running' && status.initialize) {
        void connected();
      }
      return;
    }
    case 'kernel/protocolError':
      reportError(message.message);
      return;
    case 'app/quitRequested':
      void requestQuit();
      return;
    case 'app/newSession':
      newSession();
      return;
    case 'app/reopened': {
      setTimeout(() => {
        // The deferral lets a reopen-first click message land first
        // (same ordered channel); ownership is receipt-based, so by
        // the time this fires the attribution is settled either way.
        if (!clickOwnsActivation()) jumpToQuestion();
      }, 0);
      return;
    }
    case 'notify/tap': {
      // A system notification was clicked (plan stop-notifications):
      // route to EXACTLY the session it came from — never the "oldest
      // unread" guess the pre-notification UI used. The ids are opaque
      // locators, validated against the loaded catalog before any
      // navigation: a revoked project or a deleted session is an honest
      // error, never a misroute.
      const userinfo = message.userinfo as { sid?: unknown; pk?: unknown };
      if (typeof userinfo.sid === 'string' && typeof userinfo.pk === 'string') {
        routeNotifyTap(userinfo.pk, userinfo.sid);
      }
      return;
    }
    case 'window/focus':
      useConnection.setState({ focused: message.focused });
      if (!message.focused) {
        // Deactivation boundary: taps consumed before this belong to
        // the closing activation and can never suppress a future
        // reopen's fallback jump (Codex reproduction mac-stale).
        activationEpoch += 1;
      }
      if (message.focused && kernelRunning(useConnection.getState())) {
        void onFocusRefresh().catch(error => reportError(describeError(error)));
      }
      return;
  }
}

// ---------------------------------------------------------------------------
// Notification click routing (plan stop-notifications)
//
// One semantic covers everything: ACTIVATION epochs advance exactly on
// window blur; a notification click OWNS the activation it was received
// in — recorded at RECEIPT, whatever its target later proves to be
// (valid, deleted, revoked, unverifiable). Consequences:
//   - no question-jump may run in an activation a click owns, through
//     any entry point (the reopen fallback);
//   - a click whose catalog proof arrives in a LATER activation may
//     still navigate (the user asked for it), unless the selection has
//     since been claimed — by the user or a jump — because then the
//     late navigation would steal the new activation's outcome.
// ---------------------------------------------------------------------------

/// Advances exactly on window blur: the activation boundary both the
/// shell correlation and the frontend ownership use.
let activationEpoch = 0;
/// The activation the latest notification click was RECEIVED in.
/// Receipt-time attribution, never consumption-time: a click owns its
/// activation even while its target is still being proven, and even
/// when the target turns out gone.
let tapReceiptEpoch = -1;
/// Monotonic selection claims: every programmatic or user navigation
/// bumps it. A tap whose async proof lands after the selection moved
/// must not override the newer claim.
let selectionVersion = 0;
/// The selection version at the moment the pending click was received.
let tapReceiptSelectionVersion = -1;
/// The click waiting for the catalog: the locator ids are staged until
/// the project/session lists actually prove the target. At most one is
/// pending — a newer click replaces an unrouted older one (the user
/// asked for the newer target).
let pendingTap: { projectKey: string; sessionId: string } | null = null;

/// Whether a notification click owns the CURRENT activation: every
/// question-jump entry point funnels through this guard.
function clickOwnsActivation(): boolean {
  return tapReceiptEpoch === activationEpoch;
}

useSessions.subscribe((state, previous) => {
  if (state.selection !== previous.selection) selectionVersion += 1;
});

/// Validates the tap target against the CURRENT catalog and navigates
/// exactly there. The catalog is re-read at consumption time, so a tap
/// staged before the connection was ready can never act on stale facts.
/// Deleted or revoked targets surface their own error — nothing ever
/// navigates to a different session as a fallback.
function consumeNotifyTap(): 'navigated' | 'waiting' | 'error' {
  const tap = pendingTap;
  if (!tap) return 'error';
  // No consumption before the connection is initialized: an RPC fired
  // into a not-yet-initialized socket returns NOT_INITIALIZED noise,
  // and concluding anything from it is a false terminal state (Codex
  // reproduction: the cold click errored before the handshake even
  // finished). Completion of the handshake re-triggers consumption via
  // the catalog-load subscription above.
  if (!useConnection.getState().initialize) return 'waiting';
  const state = useSessions.getState();
  // Catalog not loaded yet: trigger the load once and wait — never
  // guess, and never strand the click when nothing else would load it.
  if (!state.projects.value || state.projects.loading) {
    if (!state.projects.loading) {
      if (state.projects.error) {
        // The project list failed with no data at all: retrying inside
        // the tap path would loop forever. The failure is terminal for
        // THIS click — honest end, the user clicks again when the
        // connection is healthy (never a blind navigation).
        reportError(t("无法验证通知指向的会话：{{v0}}", { v0: state.projects.error }));
        pendingTap = null;
        return 'error';
      }
      void loadProjects();
    }
    return 'waiting';
  }
  const project = state.projects.value.find(p => p.key === tap.projectKey);
  if (!project) {
    reportError(t("通知指向的项目不可用（授权可能已撤销）"));
    pendingTap = null;
    return 'error';
  }
  const entry = state.sessions[tap.projectKey];
  if (entry?.error && !entry.loading && !entry.value) {
    // The catalog provably cannot verify the target right now: honest
    // failure, never a blind navigation — and never a retry loop.
    reportError(t("无法验证通知指向的会话：{{v0}}", { v0: entry.error }));
    pendingTap = null;
    return 'error';
  }
  const sessions = entry?.value;
  if (!sessions) {
    // The project's session list has not loaded: trigger it once and
    // wait for the retry after the load completes.
    if (!entry?.loading) void loadSessions(tap.projectKey);
    return 'waiting';
  }
  if (entry?.loading) {
    // A refresh of the list is in flight: the tap target might be a
    // session created after the list we hold — wait for THIS refresh
    // exactly once (its completion re-runs consumption) instead of
    // erroring on data we know is mid-update.
    return 'waiting';
  }
  if (!sessions.some(session => session.id === tap.sessionId)) {
    reportError(t("通知指向的会话已不存在"));
    pendingTap = null;
    return 'error';
  }
  pendingTap = null;
  if (tapReceiptEpoch !== activationEpoch && selectionVersion !== tapReceiptSelectionVersion) {
    // The proof landed in a LATER activation whose selection has
    // already been claimed (by the user or the fallback jump):
    // navigating now would steal the new activation's outcome. The
    // click is honestly consumed — its ownership ended with its
    // activation; the user clicks again if they still want it.
    return 'error';
  }
  selectSessionAction(tap.projectKey, tap.sessionId).catch(error =>
    reportError(t("打开通知指向的会话失败：{{v0}}", { v0: error instanceof Error ? error.message : String(error) })),
  );
  return 'navigated';
}

function routeNotifyTap(projectKey: string, sessionId: string) {
  // Ownership attaches at RECEIPT: whatever this click's target proves
  // to be, no question-jump may claim this activation's selection.
  tapReceiptEpoch = activationEpoch;
  tapReceiptSelectionVersion = selectionVersion;
  pendingTap = { projectKey, sessionId };
  consumeNotifyTap();
}

/// Called when a catalog fact changed: a staged click revalidates
/// against the fresh truth and either navigates or dies honestly.
function retryPendingTap() {
  if (pendingTap) consumeNotifyTap();
}

export function applyStatus(status: KernelStatus) {
  const previous = useConnection.getState();
  if (!status.initialize || previous.initialize?.pid !== status.initialize.pid) resetConnected();
  useConnection.setState({ kernel: status.kernel, initialize: status.initialize, subscribeError: null });
  // v8: the handshake itself guarantees the exact protocol version —
  // the presence of initialize IS the fact, no comparison remains.
  if (status.initialize && !notificationMigration) {
    notificationMigration = migrateLegacyNotificationPref().finally(() => { notificationMigration = null; });
  }
}

// ---------------------------------------------------------------------------
// Legacy notification pref migration (plan stop-notifications)
// ---------------------------------------------------------------------------

/// One-time migration of the pre-notification pref. It runs on the FIRST
/// successful v7 connection — never gated on the user opening settings
/// (Codex review) — because the migration is a server-side write that
/// needs the daemon. The marker is written ONLY after the server
/// confirmed (or there was nothing to migrate): a failed attempt is
/// retried on the next connection, never half-applied.
let notificationMigration: Promise<void> | null = null;
async function migrateLegacyNotificationPref() {
  if (localStorage.getItem('ruagent-notify-migrated')) return;
  let off = false;
  try {
    const raw = localStorage.getItem('ruagent-desktop-prefs');
    const prefs = raw ? (JSON.parse(raw) as { state?: { notifications?: boolean } }) : null;
    off = prefs?.state?.notifications === false;
  } catch {
    // A corrupt pref blob is not evidence of a choice; nothing migrates,
    // and nothing blocks the marker (there was no readable choice).
  }
  if (off) {
    try {
      await request('notify/setMacBanner', { enabled: false });
    } catch (error) {
      // Not confirmed: NO marker — the next successful connection retries.
      console.warn('notification pref migration failed, will retry:', error);
      return;
    }
  }
  localStorage.setItem('ruagent-notify-migrated', '1');
}

/// Test-only reset of the coordinator's module state and this module's
/// connection one-shot: production never discards subscription beliefs
/// mid-connection. The invariants the tests assert are per-scenario;
/// without this, one test's managed ids would reconcile inside the next
/// test's wire.
export function resetManagedCoordinator() {
  resetManagedCoordinatorState();
  resetConnected();
}

/// Sessions this kernel hosts (after a reload they keep running): attach
/// all of them so the sidebar and notifications follow their events.
async function attachHosted() {
  const hosted = await request('kernel/status', {});
  await Promise.all(
    hosted.map(async status => {
      projectOf.set(status.sessionId, status.projectKey);
      if (status.daemonManaged) {
        managedIds.add(status.sessionId);
        // Dream sessions are daemon-managed (§5): the coordinator decides
        // — attach only while viewed, and probe-detach otherwise. The
        // probe is what ends the subscription a previous window of this
        // same connection left behind (a page reload resets this store
        // while the daemon keeps forwarding: belief unknown → detach).
        reconcileManaged(status.sessionId);
        return;
      }
      managedIds.delete(status.sessionId);
      if (useSessions.getState().timelines[status.sessionId]?.attached) return;
      try {
        await attach(status.sessionId);
      } catch (error) {
        useSessions.setState(state => ({ loadErrors: { ...state.loadErrors, [status.sessionId]: describeError(error) } }));
      }
    }),
  );
}

async function restoreConnection(epoch: number) {
  await loadProjects();
  if (epoch !== connectionEpoch || !kernelRunning(useConnection.getState())) return;
  const error = useSessions.getState().projects.error;
  if (error) throw new Error(error);
  await attachHosted();
}

/// connected() at most once per connection: the cold-start race means
/// BOTH the subscribe reply and the pushed kernel/status may arrive
/// initialized — the second one must not re-pull projects or re-attach.
let connectedDone = false;
let connectionEpoch = 0;
let connectedPending: Promise<void> | null = null;
function resetConnected() {
  connectedDone = false;
  connectedPending = null;
  connectionEpoch++;
  useConnection.setState({ restoring: false, restoreError: null });
}
export async function connected() {
  const state = useConnection.getState();
  if (!kernelRunning(state)) return;
  if (connectedPending) return connectedPending;
  if (connectedDone) return;
  const epoch = connectionEpoch;
  useConnection.setState({ restoring: true, restoreError: null });
  const pending = restoreConnection(epoch).then(() => { if (epoch === connectionEpoch) connectedDone = true; }).catch(error => {
    if (epoch === connectionEpoch) useConnection.setState({ restoreError: describeError(error) });
  }).finally(() => {
    if (connectedPending === pending) {
      connectedPending = null;
      useConnection.setState({ restoring: false });
    }
  });
  connectedPending = pending;
  return pending;
}

export async function start() {
  try {
    const status = await subscribe(onMessage);
    applyStatus(status);
    if (status.kernel.state === 'running' && status.initialize) await connected();
  } catch (error) {
    // A failed subscribe/initialize must surface in the shell — with
    // settings reachable — not as an endless spinner: the store carries
    // both the banner text and a failed kernel state so the shell renders.
    const message = describeError(error);
    useConnection.setState({
      subscribeError: message,
      kernel: { state: 'failed', message: t("初始化后台连接失败：{{v0}}", { v0: message }) },
    });
  }
}
