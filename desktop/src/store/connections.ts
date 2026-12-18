import { create } from 'zustand';
import type { KernelState } from '../kernel/client';
import type { InitializeResult } from '../protocol/generated/InitializeResult';
import type { KernelSessionStatus } from '../protocol/generated/KernelSessionStatus';

/// Cmd+Q (plan §8.2): ask, wait for running work, or close the kernel.
export type QuitState =
  | { phase: 'idle' }
  | { phase: 'checking' }
  | { phase: 'confirm'; status: KernelSessionStatus[] }
  | { phase: 'waiting'; status: KernelSessionStatus[] }
  | { phase: 'closing'; status: KernelSessionStatus[] }
  | { phase: 'error'; message: string; status?: KernelSessionStatus[] };

/// Closing one hosted session from the desktop (D10): the same choices as
/// quitting, for that session only.
export type CloseState =
  | { phase: 'checking' }
  | { phase: 'confirm'; status: KernelSessionStatus }
  | { phase: 'waiting'; status: KernelSessionStatus }
  | { phase: 'closing' }
  | { phase: 'error'; message: string };

export type ConnectionState = {
  /// `null` until the first `kernel_subscribe` returns.
  kernel: KernelState | null;
  initialize: InitializeResult | null;
  subscribeError: string | null;
  /// Failures with no place of their own (kernel protocol errors, links
  /// that cannot open): a dismissable banner each.
  errors: { id: number; text: string }[];
  restoring: boolean;
  restoreError: string | null;
  quit: QuitState;
  /// Close requests by session id; absent when none is in progress.
  closing: Record<string, CloseState>;
  focused: boolean;
};

export const useConnection = create<ConnectionState>(() => ({
  kernel: null,
  initialize: null,
  subscribeError: null,
  errors: [],
  restoring: false,
  restoreError: null,
  quit: { phase: 'idle' },
  closing: {},
  focused: true,
}));

let nextError = 0;
export function reportError(text: string) {
  nextError += 1;
  const id = nextError;
  useConnection.setState(state => ({ errors: [...state.errors, { id, text }] }));
}

export function dismissError(id: number) {
  useConnection.setState(state => ({ errors: state.errors.filter(e => e.id !== id) }));
}

export const kernelRunning = (state: ConnectionState) =>
  state.kernel?.state === 'running' && state.initialize !== null;
