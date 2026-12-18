# Codex worker (codex-acp)

ruagent runs OpenAI Codex as a worker through the ACP adapter
[`@agentclientprotocol/codex-acp`](https://github.com/agentclientprotocol/codex-acp)
(Apache-2.0; the successor of the archived `zed-industries/codex-acp`). The adapter runs the
`codex app-server` of the `@openai/codex` package it depends on. Version 2.14.1 is pinned here;
`package-lock.json` resolves its Codex to 0.177.4.

## Install

```sh
cd integrations/codex-acp
npm ci
```

`npm ci` installs exactly what `package-lock.json` records. ruagent checks the adapter's reported
name and version at startup and refuses any version other than 2.14.1. Node 22 or newer is required.

## Choose a Codex home for the worker

`codexHome` picks the `CODEX_HOME` the worker's Codex runs with. Either choice
is supported and the user decides which one to configure.

- **A dedicated directory** keeps ruagent worker configuration, logins and thread
  records separate from your everyday Codex use. Create one and put the model
  provider into its `config.toml` (mode 0600), meaning the `model_provider`,
  `model` and `[model_providers.<name>]` entries of your Codex configuration,
  or log in with `CODEX_HOME=<codexHome> codex login`. Leave out `notify`,
  MCP servers and projects. Without a provider or login the task fails with
  "Codex requires authentication".
- **Your existing Codex home** (usually `~/.codex`) reuses the configuration and
  login already there, with nothing to copy and no second login. The settings,
  MCP servers, hooks and rules in that home apply to the worker as well.
  The worker's threads are written into the same directory, where the Codex
  app or CLI can see them. A thread that is open in one client cannot be
  continued by another at the same time. ruagent keeps its own resume binding,
  and Codex itself refuses a thread that already has an active writer. After
  changing `codexHome`, an old binding no longer matches and cannot be resumed.
  New sessions work fine, and nothing is migrated or deleted.

Every `codex` command meant for a dedicated home needs that `CODEX_HOME`,
including `codex --version`. Without it the command writes into `~/.codex`.
ruagent never copies credentials between homes.

## Configure

Add a profile to `~/.ruagent/config.toml` (with a ruagent build that knows the `codex` backend;
older builds refuse to start with it):

```toml
[workers.profiles.codex]
backend = "codex"
command = "/absolute/path/to/agent_rust/integrations/codex-acp/node_modules/.bin/codex-acp"
codexHome = "/absolute/path/to/codex-home"   # a dedicated directory, or your existing ~/.codex
# mode = "agent-full-access"     # default; also "read-only", "workspace-write", "agent"
# description = "..."            # shown to the main agent next to the profile name
# [workers.profiles.codex.env]   # optional extra environment
```

- `command` and `codexHome` must be absolute. `codexHome` must exist; it is resolved to its
  canonical path (Codex compares its managed paths literally, so `/tmp` becomes `/private/tmp`).
- `mode` is set on every session, because codex-acp starts new and resumed sessions in its own
  default mode. Modes other than `agent-full-access` ask for approval.
- `CODEX_HOME`, `CODEX_CONFIG`, `CODEX_PATH` and `INITIAL_AGENT_MODE` are rejected in `env`; `CODEX_PATH` and
  `INITIAL_AGENT_MODE` are also rejected in ruagent's own environment.

## System prompt and goals

The worker instructions are the session's system prompt. ruagent sends them in `session/new`
only: Codex writes them into the thread history as a developer message, and a resumed thread
keeps that one message. Sending the same text again on resume adds nothing and a different text
has no effect (checked against a recording model provider), so a changed set of user rules
reaches a resumed session in the task message instead. The message of a task starts with a
`## Task` or `## New Instructions` heading, so a task text that starts with `/` is not taken for a
codex-acp command.

Codex offers goal tools (`create_goal`, `get_goal`, `update_goal`) to the model by default, and an
active goal keeps running in further turns with nobody to pause it. ruagent starts the adapter
with `CODEX_CONFIG={"features":{"goals":false}}`, which removes the goal tools and stops Codex from
continuing or restoring goals. `CODEX_CONFIG` is set by ruagent like `CODEX_HOME`. Goals that an
older ruagent left in `<codexHome>/goals_1.sqlite` stay in that file; a thread opened outside
ruagent (for example `CODEX_HOME=<codexHome> codex resume`) without this setting continues them.

## Capabilities and boundaries

| Area | Behaviour |
| --- | --- |
| Execution | Codex's own tools; ruagent declares no client fs, terminal or elicitation capability |
| Sessions | New and resume. A session open in another Codex client, or one deleted from codexHome, fails the task; no replacement is created |
| Approvals | Requests go to the TUI or desktop client (`/worker select <q-id> <optionId>`, dismiss). Without a frontend the turn ends with `needs_input`. Dismissing a request ends the turn (`cancelled`) |
| Limits | The run is bounded by `workerRunTimeoutSecs` (default 21600) |
| Cancellation | `session/cancel`, then close. Codex ends running commands when the adapter closes, not on cancel |
| Workspace | Git checkout, current directory only; no worktree |
| Unavailable | Steering and follow-up, fork, plan mode, browser control |

Codex starts every command in a new process group, outside the adapter's group. The worker records
the leaders of those groups in the task's `later_processes` while it runs, stops what is left of
them at close, and sets `cleanup_confirmed` only when the adapter group and every recorded group
are empty. `ruagent worker recover <task>` re-checks the same identities after a crash. A process
that a command detaches itself (`nohup`, `setsid`, double fork) and that is re-parented before the
next check is outside that boundary.

## Recorded acceptance — 2026-12-16 (adapter 2.14.1, @openai/codex 0.177.4)

macOS, Node 26.0.0, ruagent built into `target/debug/`, relay provider in a fixture
codexHome copied from `~/.ruagent/codex-home/config.toml`.

- New task `worker run codex c1`: `needs_review`, termination `returned`, stop `end_turn`,
  file edited, mode `agent-full-access`, adapter 2.14.1, `cleanup_confirmed` true, the
  adapter pid and the recorded command-group leader (`later_processes`) both gone.
- Resume `worker resume c1 c2`: same session id, the reply named the earlier change.
- Resume after `session/delete` (0.177 stores threads in `thread_history_1.sqlite` — the
  file-level rollout of 0.165 no longer exists): `failed` with "the Codex session no
  longer exists in codexHome; no replacement session was created (ACP error -32603 …
  thread not found …)", binding unchanged.
- Resume while a manually spawned adapter holds the same session open: `failed` with
  "the Codex session is open in another Codex client …", binding unchanged.
- Goals: asked by name to use `create_goal`, the model replied `NO_GOAL_TOOL`; zero
  create_goal tool calls in the event log and zero rows in `thread_goals` (the
  `goals_1.sqlite` file itself is created by schema migration regardless).
- Workspace-write mode (TUI): writing into `$HOME` (outside the workspace; note that the
  system temp directories ARE writable inside the codex sandbox) produced one permission
  request with options `allow_once` / `accept_execpolicy_amendment` (kind
  `allow_always`) / `cancel`; answering `allow_once` in the TUI completed the write,
  termination `returned`, `cleanup_confirmed` true.
- Cancel (TUI): `/worker cancel` while `./wait.sh` ran in the foreground: termination
  `cancelled`, the wait process gone after close, `cleanup_confirmed` true.
- Background command: a backgrounded shell loop the model started (17 ticks written)
  stopped at close — no leftover processes, tick count frozen, `cleanup_confirmed` true.

## Computer use: blocked on a macOS permission

Computer use is loaded through the desktop app's `node_repl` MCP server and the
`computer-use@openai-bundled` plugin; the skill appears as `$computer-use:computer-use` and `/mcp`
shows `node_repl` connected. No desktop action has succeeded yet. Every call fails with
`Sky Computer Use native pipe startup failed`, for two reasons found on 2026-10-31 (codex-acp 2.5.0,
ChatGPT.app 26.1016.51333, helper 26.1015.1001540):

1. **Sandbox.** node_repl runs the Sky client under `codex sandbox` (Seatbelt). A mode without
   network grants no AF_UNIX connect, so the helper socket
   `~/Library/Group Containers/2DC432GLL2.com.openai.sky.CUAService/IPC/computeruse.sock` gives
   `EPERM`. node_repl passes `NODE_REPL_SANDBOX_ALLOWED_UNIX_SOCKETS` to `codex sandbox
   --allow-unix-socket`, which makes the connect succeed. The codexHome preparation below sets it.
2. **Desktop folder permission of the helper.** The helper (`com.openai.sky.CUAService`,
   `~/.codex/computer-use/Codex Computer Use.app`) checks the code signature of each client's
   ancestor processes before it answers. When ruagent or its build lives under `~/Desktop`, that
   check opens files there, and macOS asks whether "ChatGPT Computer Use" may access the Desktop
   folder. Until that prompt is answered the helper's IPC queue waits inside the check, and no
   client gets an answer, the ChatGPT app's own computer use included. The system log shows the
   request (`tccd ... AUTHREQ_PROMPTING ... service=kTCCServiceSystemPolicyDesktopFolder,
   subject=com.openai.sky.CUAService`) for `.../Desktop/agent_rust/.../ruagent.app`.

What the user has to do: answer that prompt, or in System Settings > Privacy & Security >
Files and Folders allow the Desktop folder for ChatGPT Computer Use. Keeping ruagent and this
repository outside `~/Desktop`, `~/Documents` and `~/Downloads` avoids the prompt. After that,
run the smoke test again: whether the helper then accepts a client started by ruagent (an ad-hoc
signed program) is not verified.

To prepare a computer-use codexHome (once the above is resolved), copy the desktop app's
`mcp_servers.node_repl` entry into the codexHome's `config.toml` and change its `env`:
`CODEX_HOME` and the `~/.codex` part of `NODE_REPL_TRUSTED_CODE_PATHS` to the codexHome,
`SKY_CUA_SERVICE_PATH` to `~/.codex/computer-use/Codex Computer Use.app`, and both
`SKY_CUA_SERVICE_NATIVE_PIPE_PATH` and `NODE_REPL_SANDBOX_ALLOWED_UNIX_SOCKETS` to the helper
socket path above. Set `approval_mode = "approve"` for the `js` and `js_reset` tools, enable
`computer-use@openai-bundled`, and copy the bundled marketplace to
`<codexHome>/.tmp/bundled-marketplaces/openai-bundled` (and the plugin into
`<codexHome>/plugins/cache/openai-bundled/computer-use/<version>`). Use a mode that asks for
approval (`workspace-write`): with `agent-full-access` the per-app approval is refused.
