// Which session an incoming event belongs to, and whether it can apply now
// (plan §8.3: one subscription, events dispatched by `sessionId`).
import type { SessionEventNotification } from '../protocol/generated/SessionEventNotification';

export type RouteContext = {
  /// Sessions with an attached timeline.
  attached: ReadonlySet<string>;
  /// Sessions whose `session/attach` has not returned: the snapshot decides
  /// which of their events are new, so they wait.
  attaching: ReadonlySet<string>;
  /// A `session/create` is in flight; its session id is not known yet.
  creating: boolean;
};

export type Routed = {
  apply: Map<string, SessionEventNotification[]>;
  hold: SessionEventNotification[];
};

export function routeEvents(events: SessionEventNotification[], context: RouteContext): Routed {
  const apply = new Map<string, SessionEventNotification[]>();
  const hold: SessionEventNotification[] = [];
  for (const event of events) {
    const id = event.sessionId;
    if (context.attaching.has(id) || (!context.attached.has(id) && context.creating)) {
      hold.push(event);
    } else if (context.attached.has(id)) {
      const list = apply.get(id);
      if (list) list.push(event);
      else apply.set(id, [event]);
    }
    // Otherwise: a session this window is not attached to (it detached, or
    // its attach failed); nothing to update.
  }
  return { apply, hold };
}
