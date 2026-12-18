# Antigravity worker (`backend = "antigravity"`)

ruagent can delegate worker tasks to an installed, signed-in Antigravity
CLI. The CLI is executed directly as `agy acp` (a stdio JSON-RPC server),
one process per task, reusing the user's existing login and settings.
ruagent supplies the task boundaries, event persistence, permission
forwarding, cancellation and process cleanup; the CLI owns the model
calls, agent loop, native tools and its session store. Antigravity is a
worker backend, not a model provider — it does not appear in the main
model picker.

## Requirements

- The official `agy` binary installed and signed in. Sign in yourself
  once, interactively: `agy acp --login` (the CLI's documented ACP
  terminal login), or the interactive `agy` session flow. The ACP server
  then uses the cached credentials. ruagent never runs `authenticate`
  and never opens a browser or the keychain itself — though the CLI may
  consult its own credential store.
- ACP protocol version 1 on both sides; a server replying with a
  different version fails at initialize.

## Configuration

```toml
[workers.profiles.antigravity]
backend = "antigravity"
command = "/absolute/path/to/agy"        # required, absolute
description = "optional description shown to the main agent"
sandbox = false                          # true appends --sandbox to every launch
dangerouslySkipPermissions = false       # true appends --dangerously-skip-permissions
                                         # to every launch: tool auto-approval is
                                         # delegated to agy; requests the CLI still
                                         # emits are forwarded as usual. Tool
                                         # approvals only — no OS permissions or
                                         # sandboxing. Enable only for tasks you
                                         # fully trust.

# [workers.profiles.antigravity.env]
# Non-secret overrides only (e.g. proxy variables the CLI needs). No
# credentials; ruagent does not manage the CLI's login or settings.
```

Example on this machine: `command = "/Users/cx/.local/bin/agy"`.
Whether `env` needs proxy variables depends on your network: on this
verification machine they are needed in non-interactive contexts; most
setups need no `env` block at all.

ruagent spawns `agy acp [--sandbox] [--dangerously-skip-permissions]
--log-file <task>.antigravity.cli.log` in the task's project directory
(own process group). Arbitrary extra arguments, `--login`, `--gemini-dir`,
`--app-data-dir`, MCP servers and IDE bridges are not exposed.

## Behavior

- Each task = one `agy acp` process, one native session, one prompt.
  Resume (`resume_work_agent` / `worker resume`) starts a new process and
  calls `session/resume` with the saved id; if the server returns a
  different session id, ruagent adopts it. There is no `session/load`
  replay, no `session/list` and no steering/follow-up channel — continue
  work with `resume_work_agent`.
- Tool calls, thinking and text stream into the task event log and the
  `worker/tool`, `worker/thinkingDelta`, `worker/activityDelta` events.
  `session/request_permission` becomes a `worker/inputRequested` question
  answered by an attached interactive client with the exact offered
  option id; headless runs (`ruagent worker run`) never auto-approve and
  end `needs_input` → interrupted instead.
  `dangerouslySkipPermissions = true` delegates tool auto-approval to
  `agy` (the flag is passed on every launch — first run and each resume);
  if the CLI still emits a request, ruagent forwards it as usual, and a
  headless run that meets one still ends `needs_input`.
- The turn ends at the `session/prompt` response once no tool call or
  permission request is still open; anything still open keeps processing
  until the task deadline, which cancels the session (`session/cancel`),
  withdraws pending questions and reaps the process group, recorded as
  `timeout`/`interrupted`.
- Session models, modes and `configOptions` the server reports are saved
  into the task record for inspection (`worker/get`); there is no write
  path — sessions run with the CLI's own defaults.
- The CLI's process identity and every observed command process-group
  leader are persisted; close checks kill leftover groups and only then
  confirm cleanup (`cleanup_confirmed`). A descendant group whose identity
  could not be verified sets `ownership_gap` in the record, which blocks
  checkout release / `worker recover` until after a reboot — the check
  cannot prove all unverifiable descendants exited.
- `session/close` is called only because the server advertises it; it is
  bookkeeping, not proof the business result is known. Task status
  `unknown`/`interrupted` plus the event log is the audit surface; resume
  with new instructions, never auto-replay.

## Verification so far

Validated against `agy` 1.5.15 (Darwin arm64): ACP v1 handshake with
`clientInfo {name:"ruagent"}`, `session/new`, a real permissioned run
(allow and deny), headless `needs_input` on permission, `session/cancel`
and EOF exit, `session/resume` cross-process context continuity, and
clean process-group exit. A/B on an identical
`echo MARK > file` prompt in one isolated fixture: the default run
emitted exactly one `session/request_permission` for that command and
ended `needs_input` without executing it; the
`dangerouslySkipPermissions = true` run emitted zero permission frames,
executed the command (`completed`, marker on disk) and returned
`end_turn` — tool auto-approval happened inside the CLI; ruagent never
auto-approves. See the task's `*.antigravity.events.jsonl` and
`*.antigravity.cli.log` for wire detail.
