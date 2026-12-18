// Appearance-store behavior tests: the resolution rule, the pinned
// classes on <html>, and the system-change path. Run:
//   node scripts/test-delegation.mjs tests/appearance.test.ts
//
// Node has no shell and no media query: inShell is false, so the store
// starts resolved on `system` and the tests drive the state directly —
// the same zustand surface the production matchMedia listener and the
// picker write into. Nothing here waits on anything: every assertion is
// synchronous store truth.
import assert from 'node:assert/strict';
import { test } from 'node:test';

// A minimal document before any production module evaluates: the module
// applies the pinned classes on <html> at import time and subscribes the
// store — the subscription is exactly what these tests exercise.
const classes = new Set<string>();
(globalThis as any).document = {
  documentElement: {
    classList: {
      toggle: (name: string, on: boolean) => {
        if (on) classes.add(name);
        else classes.delete(name);
      },
      contains: (name: string) => classes.has(name),
    },
  },
};

const { useAppearance, resolveAppearance } = await import('../src/appearance.ts');

test('system resolution defers to the media-query truth, pins override it', () => {
  assert.equal(resolveAppearance('system', true), 'dark');
  assert.equal(resolveAppearance('system', false), 'light');
  assert.equal(resolveAppearance('dark', false), 'dark', 'pinned dark overrides a light system');
  assert.equal(resolveAppearance('light', true), 'light', 'pinned light overrides a dark system');
});

test('node fallback: resolved on system, the effective light class is already applied', () => {
  const state = useAppearance.getState();
  assert.equal(state.preference, 'system');
  assert.equal(state.resolved, true);
  assert.equal(state.systemDark, false, 'no media query in node');
  // The classes are the EFFECTIVE appearance, exactly one of them,
  // applied synchronously at module evaluation: node resolves light.
  assert.deepEqual([...classes].sort(), ['light']);
});

test('the root classes are the effective appearance on every write', () => {
  useAppearance.setState({ preference: 'dark' });
  assert.deepEqual([...classes].sort(), ['dark'], 'pinned dark applies dark');
  useAppearance.setState({ preference: 'light' });
  assert.deepEqual([...classes].sort(), ['light'], 'pinned light swaps to light');
  useAppearance.setState({ preference: 'system', systemDark: true });
  assert.deepEqual([...classes].sort(), ['dark'], 'a follower on a dark system carries dark too — one mechanism');
  useAppearance.setState({ systemDark: false });
  assert.deepEqual([...classes].sort(), ['light'], 'the system flip moves the follower live');
  useAppearance.setState({ preference: 'system', systemDark: false });
});

test('a system change flips the resolution only under the system preference', () => {
  useAppearance.setState({ preference: 'system', systemDark: false });
  assert.equal(resolveAppearance(useAppearance.getState().preference, useAppearance.getState().systemDark), 'light');
  useAppearance.setState({ systemDark: true });
  assert.equal(resolveAppearance(useAppearance.getState().preference, useAppearance.getState().systemDark), 'dark', 'following the system flips with it');
  assert.deepEqual([...classes].sort(), ['dark'], 'and the class flips in the same store write');
  // … and the pin is immune to the same system flip: the resolution
  // stays light whatever the media query does.
  useAppearance.setState({ preference: 'light' });
  assert.deepEqual([...classes].sort(), ['light']);
  assert.equal(resolveAppearance(useAppearance.getState().preference, useAppearance.getState().systemDark), 'light', 'the pin is immune to the system flip');
  useAppearance.setState({ systemDark: false });
  assert.deepEqual([...classes].sort(), ['light'], 'still light after the system clears');
  useAppearance.setState({ preference: 'system', systemDark: false });
});
