// SSR-test seeding helper.
//
// zustand's vanilla createStore closure-captures the state OBJECT it was
// created with: `getInitialState()` returns that same object forever,
// and zustand/react feeds it to React as the SERVER snapshot of every
// renderToStaticMarkup. setState merges shallowly INTO A COPY, so the
// live state drifts away from the captured one — SSR would always render
// a freshly-created store. These tests drive the production components
// with seeded stores, so seeding mutates the captured initial object in
// place (shallow, per-key) and applies the same keys through setState:
// server snapshot and live state then agree, because they are the same
// object. Production bundles never import this file.
import type { useSessions } from '../src/store/sessions';

type Store = typeof useSessions;

export function seedStore<T extends object>(store: Store, partial: Partial<T>): void {
  const initial = (store as unknown as { getInitialState(): T }).getInitialState() as Record<string, unknown>;
  const patch = partial as Record<string, unknown>;
  for (const key of Object.keys(patch)) initial[key] = patch[key];
  store.setState(patch as never);
}
