# Claude Code worker testing

## Unit tests

`cargo test --lib` covers the scripted-peer dispatch and ordering tests of
`src/worker/tests/` (the inline unit tests of `claude.rs` no longer exist as such;
the ordering contract lives in `worker::tests::order_tests`) and the profile checks
of `src/config/workers.rs`.

## Real runs

The probes use the real `HOME` and `~/.claude` configuration, so they send model requests
through the configured relay. They drop host `PI_*`, `RUAGENT_*`, `NODE_OPTIONS` and
`CLAUDE_CODE_EXECUTABLE` variables and point `RUAGENT_HOME` at the fixture.

```sh
cargo build
B=target/debug/ruagent
F=/tmp/claude-probe
node integrations/claude-agent-acp/probe.mjs --binary $B --out $F --scenario setup
node integrations/claude-agent-acp/probe.mjs --binary $B --out $F --scenario r1   # new task
node integrations/claude-agent-acp/probe.mjs --binary $B --out $F --scenario r4   # resume, missing session
node integrations/claude-agent-acp/probe.mjs --binary $B --out $F --scenario r5   # ruagent SIGKILL, recovery
node integrations/claude-agent-acp/probe.mjs --binary $B --out $F --scenario r6   # needs_input without frontend
python3 integrations/claude-agent-acp/tui-probe.py --fixture $F --binary $B      # R2 permissions, R3 cancel
```

R4 needs R1's task; R5, R6 and the TUI probe need fresh task ids, so run them in a fixture
where they have not run yet. Each scenario writes `<scenario>.json` (TUI: `tui-summary.json`)
into the fixture and asserts its expectations.

## Pre-implementation adapter probe — 2026-10-29

Direct ACP probes against 0.99.0 (no ruagent) established the adapter behaviour the worker
relies on: the bundled Claude Code works through the relay in `~/.claude/settings.json`;
`session/new` returns the Claude Code session id; the final reply is the text of the last
`messageId`; Claude Code ends foreground commands on `session/cancel` and foreground and
`run_in_background` commands on a normal close (stdin EOF), within 5 s each time; a command
the model detaches with `nohup ... &` survives a normal close and is not a descendant of the
adapter by then; `session/resume` restores the conversation and the transcript's permission mode, and
`session/set_mode` changes it; resuming an unknown session returns -32002 without creating one.
Untested: whether a `run_in_background` command survives when `close` has to escalate to
SIGTERM on the adapter group (the model never used `run_in_background` in three attempts).

## Recorded acceptance — 2026-12-16 (adapter 0.117.1, Claude Agent SDK 0.3.341, Claude Code 2.1.341)

macOS, Node 26.0.0, ruagent built into `target/debug/`.

- R1 `worker run claude r1`: `needs_review`, termination `returned`, stop `end_turn`, final
  message `CHANGED`, `a.txt` first line `OK`, mode `bypassPermissions`, adapter 0.117.1,
  `cleanup_confirmed` true, adapter process gone. The event log carries no
  `current_mode_update` or other mode notification after `session/set_mode
  bypassPermissions` — no downgrade — and zero permission requests in bypass mode.
- R4 `worker resume r1 r4`: same session id; the reply named the changed line. Resume with an
  empty `CLAUDE_CONFIG_DIR`: `failed`, error `ACP error -32002: Resource not found`, binding
  unchanged, no session file created.
- R5: ruagent SIGKILLed while `./wait.sh` ran in the foreground. The adapter, `wait.sh` and the
  adapter group exited (stdin EOF). The next `worker run` claimed the checkout through the
  stop check of the saved adapter identity; `r5` became `interrupted` with `cleanup_confirmed`
  true; `worker resume r5 r5c` continued the same session.
- R6 `worker run claude-ask r6` (`permissionMode = "default"`, no frontend): one permission
  request, termination `needs_input`, task `interrupted`, `cleanup_confirmed` true, file not written.
- R2 (TUI, `default` mode): a wrong optionId left the request open (nothing written, task still
  running); `allow-once` wrote `x.txt`; the second request was dismissed and `y.txt` was not
  written; `returned`, `cleanup_confirmed` true. Note: option ids are kebab-case since at
  least 0.117.1 (`allow-once`, `allow-with-updates`, `reject`); they are read off the request,
  never hardcoded.
- R3 (TUI): `/worker cancel` during `./wait.sh`: termination `cancelled`, task `interrupted`,
  `wait.sh` gone, `cleanup_confirmed` true.
- Adapter close timing (direct probe): the adapter process exits ~140 ms after stdin EOF and
  the process group is empty within ~800 ms — far inside the 10 s group-exit window.
- The TUI probe exposed a pre-existing TUI bug fixed in this round: pasting a
  `/worker select` command while the question drawer held focus landed in the question
  draft composer of a permission page (which has no text input), so the answer never
  reached the wire. The paste now reflows to the input composer unless the focused
  question is a text-input page.

## Recorded acceptance — 2026-10-29 (adapter 0.99.0, Claude Code 2.1.312)

macOS, Node 26.0.0, ruagent built into `target/context-refactor/`.

- R1 `worker run claude r1`: `needs_review`, termination `returned`, stop `end_turn`, final
  message `CHANGED`, `a.txt` first line `OK`, mode `bypassPermissions`, adapter 0.99.0,
  `cleanup_confirmed` true, adapter process gone. A first run reported the adapter group still
  busy: the CLI and MCP servers exit a few seconds after the adapter. The worker now waits up to
  10 s for the group to empty.
- R4 `worker resume r1 r4`: same session id; the reply named the changed line. Resume with an
  empty `CLAUDE_CONFIG_DIR`: `failed`, error `ACP error -32002: Resource not found`, binding
  unchanged, no session file created.
- R5: ruagent SIGKILLed while `./wait.sh` ran in the foreground. The adapter, `wait.sh` and the
  adapter group exited (stdin EOF). The next `worker run` claimed the checkout through the
  stop check of the saved adapter identity; `r5` became `interrupted` with `cleanup_confirmed`
  true; `worker resume r5 r5c` continued the same session.
- R6 `worker run claude-ask r6` (`permissionMode = "default"`, no frontend): one permission
  request, termination `needs_input`, task `interrupted`, `cleanup_confirmed` true, file not written.
- R2 (TUI, `default` mode): a wrong optionId left the request open (nothing written, task still
  running); `allow_once` wrote `x.txt`; the second request was dismissed and `y.txt` was not
  written; `returned`, `cleanup_confirmed` true.
- R3 (TUI): `/worker cancel` during `./wait.sh`: termination `cancelled`, task `interrupted`,
  `wait.sh` gone, `cleanup_confirmed` true.
