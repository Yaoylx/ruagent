// The shell's five commands (desktop/src-tauri/src/kernel.rs). Requests go
// through `kernel_request`; notifications arrive on one channel per window.
import { Channel, invoke } from '@tauri-apps/api/core';
import type { ClientMethods, WebviewMethod } from '../protocol/generated/methods';
import type { ErrorCode } from '../protocol/generated/ErrorCode';
import type { InitializeResult } from '../protocol/generated/InitializeResult';
import type { RpcError } from '../protocol/generated/RpcError';
import { PROTOCOL_VERSION } from '../protocol/generated/protocolVersion';
import type { SessionEventNotification } from '../protocol/generated/SessionEventNotification';
import type { SessionLaggedNotification } from '../protocol/generated/SessionLaggedNotification';
import type { CatalogChangedNotification } from '../protocol/generated/CatalogChangedNotification';
import type { DreamChangedNotification } from '../protocol/generated/DreamChangedNotification';
import type { SessionDeleteResult } from '../protocol/generated/SessionDeleteResult';
import { version } from '../../package.json';
import { t } from '../l10n/t';

/// Codes the shell itself returns, besides the kernel's `ErrorCode`s.
export type ShellErrorCode = 'KERNEL_UNAVAILABLE' | 'SHELL_REFUSED';

export class KernelError extends Error {
  readonly code: ErrorCode | ShellErrorCode | null;
  readonly rpc: RpcError;
  constructor(method: string, rpc: RpcError) {
    super(rpc.message);
    this.name = t("{{v0}} 失败", { v0: method });
    this.rpc = rpc;
    this.code = (rpc.data?.code as ErrorCode | ShellErrorCode | undefined) ?? null;
  }
}

function asRpcError(value: unknown): RpcError {
  if (value && typeof value === 'object' && 'message' in value) return value as RpcError;
  return { code: -32603, message: typeof value === 'string' ? value : JSON.stringify(value) };
}

/// The methods the WebView may send. `initialize` is the shell's, and
/// `memory/decide|revoke` and `session/delete` need the shell's native
/// confirmation (D3) — deletions go through `session_delete_confirmed`.
export type Method = WebviewMethod;

/// The shell's native-confirmation delete flow (kernel.rs
/// `session_delete_confirmed`): inspect → dialog → confirm, re-asked when
/// the digest changed. `cancelled` means no request was sent.
export async function sessionDeleteConfirmed(
  projectKey: string,
  sessionId: string,
): Promise<{ cancelled: boolean; result?: SessionDeleteResult }> {
  try {
    return await invoke('session_delete_confirmed', { params: { projectKey, sessionId } });
  } catch (error) {
    throw new KernelError('session/delete', asRpcError(error));
  }
}

export async function request<M extends Method>(
  method: M,
  params: ClientMethods[M]['params'],
): Promise<ClientMethods[M]['result']> {
  try {
    return await invoke<ClientMethods[M]['result']>('kernel_request', { method, params });
  } catch (error) {
    throw new KernelError(method, asRpcError(error));
  }
}

export type KernelState =
  | { state: 'connecting' }
  | { state: 'blocked'; service: import('../ui/settings/Service').ServiceState; message?: string }
  | { state: 'running'; pid: number; program: string; logPath: string }
  | { state: 'failed'; message: string }
  | { state: 'exited'; code: number | null; signal: number | null; stderrTail: string; logPath: string };

export type ShellMessage =
  | { type: 'notification'; method: 'session/event'; params: SessionEventNotification }
  | { type: 'notification'; method: 'session/lagged'; params: SessionLaggedNotification }
  | { type: 'notification'; method: 'catalog/changed'; params: CatalogChangedNotification }
  | { type: 'notification'; method: 'dream/changed'; params: DreamChangedNotification }
  | { type: 'kernel/status'; status: { kernel: KernelState; initialize: InitializeResult | null } }
  | { type: 'kernel/exited'; code: number | null; signal: number | null; stderrTail: string }
  | { type: 'kernel/protocolError'; message: string }
  | { type: 'app/quitRequested' }
  | { type: 'app/newSession' }
  | { type: 'app/reopened'; notificationClick?: boolean }
  | { type: 'notify/tap'; userinfo: Record<string, unknown> }
  | { type: 'window/focus'; focused: boolean };

export type KernelStatus = { kernel: KernelState; initialize: InitializeResult | null };

/// Registers this window's channel (a reload replaces the old one) and has
/// the shell send `initialize` once per kernel process.
export async function subscribe(onMessage: (message: ShellMessage) => void): Promise<KernelStatus> {
  const channel = new Channel<ShellMessage>();
  channel.onmessage = onMessage;
  const client = { clientInfo: { name: 'ruagent-desktop', version }, protocolVersion: PROTOCOL_VERSION };
  try {
    return await invoke<KernelStatus>('kernel_subscribe', { channel, client });
  } catch (error) {
    throw new KernelError('initialize', asRpcError(error));
  }
}

/// Reconnect helper for service operations (start/restart/migrate): the
/// shell's kernel_restart refuses while a connection is live, and the EOF
/// state means a reconnect is due. "ensure" semantics: already-connected
/// is success, not an error — callers invoke it unconditionally after a
/// lifecycle operation so the window restores its view by itself.
export async function ensureConnected(): Promise<KernelStatus> {
  return restartKernel();
}

export async function restartKernel(): Promise<KernelStatus> {
  try {
    return await invoke<KernelStatus>('kernel_restart');
  } catch (error) {
    throw new KernelError('kernel_restart', asRpcError(error));
  }
}

export type MemoryAction = 'accept' | 'reject' | 'revoke';

/// The shell shows a native dialog; `cancelled` when the user declined.
export async function decideMemory(params: {
  sessionId: string;
  id: string;
  scope?: 'global' | 'project';
  action: MemoryAction;
}): Promise<{ cancelled: boolean; result?: unknown }> {
  try {
    return await invoke('memory_decide_confirmed', { params });
  } catch (error) {
    throw new KernelError('memory_decide_confirmed', asRpcError(error));
  }
}

export async function quitConfirmed(): Promise<void> {
  await invoke('quit_confirmed');
}

/// Opens a local absolute path through the shell's controlled command
/// (src-tauri/src/open_local.rs): whitelisted document types open in
/// their default application, everything else is revealed in Finder.
export async function openLocalPath(path: string): Promise<{ action: 'opened' | 'revealed'; path: string }> {
  return await invoke('open_local_path', { path });
}

/// One line for an inline error: the code and the original text.
/// Stable protocol error codes → localized explanations. The kernel's
/// original message is always preserved verbatim after the explanation
/// (it may carry instance detail users need). Unknown codes and free-text
/// errors are NEVER translated or rewritten.
// One entry per protocol code in desktop/src/protocol/generated/ErrorCode.ts —
// all 19, each with an ACCURATE localized explanation of the kernel's real
// semantics (src/app_server/connection.rs `remote_message`). A Map is used
// deliberately: plain objects would resolve exotic codes like "constructor"
// through Object.prototype and produce garbage output.
const ERROR_CODE_TEXT: { [K in ErrorCode]: () => string } = {
  NOT_INITIALIZED: () => t("错误码：操作需要先初始化"),
  PROTOCOL_MISMATCH: () => t("错误码：协议版本不匹配"),
  NOT_AUTHORIZED: () => t("错误码：未授权"),
  DEVICE_REVOKED: () => t("错误码：该设备授权已被撤销"),
  GRANT_STALE: () => t("错误码：项目授权已过期，需要重新授权"),
  TURN_MISMATCH: () => t("错误码：目标操作已变化"),
  DRAINING: () => t("错误码：后台正在关闭"),
  SESSION_OWNED: () => t("错误码：会话被其他方持有"),
  SESSION_NOT_HOSTED: () => t("错误码：会话未在此后台托管"),
  SESSION_NOT_ATTACHED: () => t("错误码：会话未在此连接上接入"),
  TURN_RUNNING: () => t("错误码：已有回合或管理操作在运行"),
  NOT_RUNNING: () => t("错误码：当前没有运行中的回合"),
  UNDO_REFUSED: () => t("错误码：撤回被拒绝"),
  CONFIRMATION_REQUIRED: () => t("错误码：操作需要确认"),
  WORKER_NOT_ACTIVE: () => t("错误码：worker 不在活跃状态"),
  WORKER_GENERATION_CHANGED: () => t("错误码：worker 代次已变化"),
  INVALID_PATH: () => t("错误码：路径无效"),
  LIMIT_EXCEEDED: () => t("错误码：超出限制"),
  KERNEL_ERROR: () => t("错误码：操作失败"),
  INVALID_PARAMS: () => t("错误码：参数无效"),
} satisfies Record<ErrorCode, () => string>;

export function describeError(error: unknown): string {
  if (error instanceof KernelError) {
    const localized =
      error.code && Object.hasOwn(ERROR_CODE_TEXT, error.code)
        ? ERROR_CODE_TEXT[error.code as ErrorCode]()
        : undefined;
    if (localized) return t("{{v0}}：{{v1}}（{{v2}}）", { v0: error.code, v1: localized, v2: error.message });
    // unknown stable code or no code: protocol code shown raw, message
    // preserved untranslated — never guess.
    return error.code ? `${error.code}：${error.message}` : error.message;
  }
  if (error instanceof Error) return error.message;
  if (error && typeof error === 'object' && 'message' in error
    && typeof error.message === 'string' && error.message.trim()) return error.message;
  return String(error);
}
