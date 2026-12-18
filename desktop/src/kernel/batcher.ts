// Streaming deltas are merged per message / task and applied once per
// frame; every other event first flushes what is pending, so order holds
// (plan §8.3, after pid:apps/desktop/src/lib/frame-batcher.ts).
import type { SessionEventNotification } from '../protocol/generated/SessionEventNotification';

type Delta = Extract<SessionEventNotification, { kind: 'message/delta' | 'worker/activityDelta' | 'worker/thinkingDelta' }>;

/// A worker's message text and thinking share one key: a delta of the other
/// kind flushes first, so their order holds.
const deltaKey = (event: SessionEventNotification): string | null => {
  if (event.kind === 'message/delta') return `${event.sessionId} m ${event.payload.messageId}`;
  if (event.kind === 'worker/activityDelta' || event.kind === 'worker/thinkingDelta') {
    return `${event.sessionId} w ${event.payload.taskId}`;
  }
  return null;
};

function merge(into: Delta, next: Delta): Delta {
  if (into.kind === 'message/delta' && next.kind === 'message/delta') {
    return { ...into, payload: { ...into.payload, delta: into.payload.delta + next.payload.delta } };
  }
  if (
    (into.kind === 'worker/activityDelta' && next.kind === 'worker/activityDelta') ||
    (into.kind === 'worker/thinkingDelta' && next.kind === 'worker/thinkingDelta')
  ) {
    return { ...into, payload: { ...into.payload, text: into.payload.text + next.payload.text } };
  }
  return next;
}

export class FrameBatcher {
  private pending = new Map<string, Delta>();
  private scheduled = false;
  constructor(private readonly apply: (events: SessionEventNotification[]) => void) {}

  push(event: SessionEventNotification) {
    const key = deltaKey(event);
    if (key === null) {
      this.flush();
      this.apply([event]);
      return;
    }
    const delta = event as Delta;
    const pending = this.pending.get(key);
    if (pending && pending.kind !== delta.kind) this.flush();
    const before = this.pending.get(key);
    this.pending.set(key, before ? merge(before, delta) : delta);
    if (!this.scheduled) {
      this.scheduled = true;
      requestAnimationFrame(() => this.flush());
    }
  }

  flush() {
    this.scheduled = false;
    if (this.pending.size === 0) return;
    const events = [...this.pending.values()];
    this.pending.clear();
    this.apply(events);
  }
}
