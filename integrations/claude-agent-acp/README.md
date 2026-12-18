# Claude Code worker (claude-agent-acp)

ruagent runs Claude Code as a worker through the ACP adapter
[`@agentclientprotocol/claude-agent-acp`](https://github.com/agentclientprotocol/claude-agent-acp)
(Apache-2.0; the renamed `@zed-industries/claude-code-acp`). The adapter is built on the
Claude Agent SDK, which ships its own native Claude Code binary. Version 0.117.1 is pinned
here; it bundles Claude Agent SDK 0.3.341 and Claude Code 2.1.341.

## Install

```sh
cd integrations/claude-agent-acp
npm ci
```

`npm ci` installs exactly what `package-lock.json` records. Do not run `npm install` or
`npm update` here: ruagent checks the adapter's reported version at startup and refuses
any version other than 0.117.1 before it opens a session. Node 22 or newer is required.

## Configure

Add a profile to `~/.ruagent/config.toml` (with a ruagent build that knows the
`claude_code` backend; older builds refuse to start with it):

```toml
[workers.profiles.claude]
backend = "claude_code"
command = "/absolute/path/to/agent_rust/integrations/claude-agent-acp/node_modules/.bin/claude-agent-acp"
# permissionMode = "bypassPermissions"   # default; also "default", "acceptEdits", "auto"
# [workers.profiles.claude.env]          # optional extra environment for Claude Code
```

- `command` must be absolute, so the pinned install runs and not a global one found on `PATH`.
- `permissionMode` is set on every session, because Claude Code otherwise takes the mode from
  the resumed transcript or from `settings.json`. `plan` is rejected: leaving plan mode can
  switch Claude Code to a new session id that the adapter does not report (adapter issue #906).
  Without a bypass mode (for example as root), the task fails before the prompt is sent.
- `CLAUDE_CODE_EXECUTABLE` is rejected in `env` and in ruagent's own environment: it would make
  the adapter run another, possibly auto-updating, Claude Code.

## Login, relay and proxy

ruagent does not configure login; the worker uses the machine's Claude Code configuration.

- A relay or API key goes in the `env` section of `~/.claude/settings.json`
  (`ANTHROPIC_BASE_URL`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_MODEL`, ...). The adapter loads the
  user, project and local settings.
- A subscription or Console login is made in a terminal with `claude`. Credentials live in
  `CLAUDE_CONFIG_DIR` (default `~/.claude`) and the keychain. Setting another `CLAUDE_CONFIG_DIR`
  in the profile means another login and another set of session records.
- A proxy must use `http://`; a `socks5://` proxy is not read and the session never starts.
- Without a login the prompt fails with the adapter's authentication error, recorded in the task.

## Capabilities and boundaries

| Area | Behaviour |
| --- | --- |
| Execution | Claude Code's own tools run inside its CLI; ruagent declares no client fs/terminal capability. Hooks, MCP servers, permission rules and CLAUDE.md from the user's settings apply |
| Sessions | New and resume (`session/resume`, no replay). The session id is the Claude Code session id, so `claude --resume <id>` continues it in a terminal. Claude Code has no lock on a session: do not use it from a terminal while ruagent runs it. A missing session fails the task; no replacement is created |
| Permissions | Requests go to the TUI (`/worker select <q-id> <optionId>`, `/worker dismiss <q-id>`). Without a frontend the turn ends with `needs_input`. Choosing an "always allow" option writes a rule into Claude Code's settings, possibly `.claude/settings.local.json` in the project |
| Limits | The run is bounded by `workerRunTimeoutSecs` (default 21600) |
| Cancellation | `session/cancel`, then close. Claude Code ends its foreground and `run_in_background` commands on cancel and on a normal close |
| Workspace | Git checkout, current directory only; no worktree |
| Unavailable | AskUserQuestion (no ACP elicitation), steering and follow-up, plan mode, tool allowlists |

Stop confirmation covers the adapter process and its process group (the Claude Code CLI and
MCP servers). A process that a command detaches itself (`nohup ... &`, `setsid`, `disown`)
re-parents to init in a new process group before ruagent can see it, so it is outside that
boundary and may keep running after the task. The worker prompt forbids such commands, but the
model does not always comply. Recovery never signals stale processes.

When a task ends with `cleanup_confirmed: false` (the adapter group did not empty within 10 s
of the adapter exiting, or the adapter did not close), the same ruagent instance keeps the
worker slot and the checkout occupied, and the next worker reports `still active`. Once the
processes have exited, run `/worker recover <task>` in the TUI or
`ruagent worker recover <task>`: it re-checks the saved adapter identity and process group,
marks the task interrupted with `cleanup_confirmed: true`, and releases both. A new ruagent
instance also releases the checkout automatically on its next claim once the group is empty.

See `TESTING.md` for the recorded probes.
