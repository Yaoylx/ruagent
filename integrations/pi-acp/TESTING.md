# Pi ACP maintenance and testing

Build instructions and supported capabilities are in [README.md](README.md).
[upstream.json](upstream.json) pins Pi 1.4.0, pi-acp 0.0.34 at commit
`04d0a15d6bb42bb65cce5c9caedcdcb2cdcb6905`, and ACP SDK 0.26.0.

## Run the checks

Commands below run from the repository root. Build the adapter first; its build
script runs the patched upstream typecheck and test suite. `cargo test` runs the
Rust tests present in the current checkout.

A protocol smoke test uses the installed Pi and a dummy credential without making
a provider request. Replace the executable and adapter paths; `--out` must be new:

```sh
XAI_API_KEY=probe-unused node integrations/pi-acp/probe.mjs \
  --pi-command /absolute/path/to/pi \
  --adapter /absolute/path/from/build.json/source/dist/index.js \
  --native --scenario handled --out target/pi-acp-probes/handled-run
```

`--pi-command` defaults to `PI_ACP_PI_COMMAND`, then `pi` from PATH. Scenarios
include `select`, `input`, `editor`, `empty-resume`, `empty-config`, `missing-session`,
`command-conflict`, `crash` and `crash-resume`. `empty-config` needs two discoverable
models. `retry`, `retry-fail`, `compaction-fail`, `oversize`, `resources` and
`cancel-queue` use the real Pi process with a local controlled HTTP provider.
`stream-interrupt` and `stream-interrupt-control` serve the Anthropic Messages API
and send an `event: error` inside an HTTP 200 stream, using the relay error text
recorded by a failed task. `stream-interrupt` expects Pi's default policy to retry
`Upstream response stream was interrupted` and then succeed, through ACP and native
RPC. `stream-interrupt-control` changes only the error text and expects no retry and
a failed prompt. Both show Pi's retry state machine, not how a real relay behaves.

For real-model execution, supply your Pi model configuration and an available
model. The `task` scenario writes/reads a fixture file and reloads its session:

```sh
node integrations/pi-acp/probe.mjs \
  --pi-command /absolute/path/to/pi \
  --adapter /absolute/path/from/build.json/source/dist/index.js \
  --models /absolute/path/to/models.json --model provider/model \
  --native --scenario task --out target/pi-acp-probes/model-run
```

Other model scenarios are `steer`, `cancel`, `cleanup`, `kill-native` and `cli`.
`--env-file` supplies credential environment variables; `--thinking` optionally
selects a model-supported effort. Probes use isolated configuration and fixture
trust; keep their generated files and credentials out of commits. Authentication
failure is not evidence that model/tool execution passed.

For host-crash recovery, checkout contention, terminal UI and output pressure,
build ruagent and run these in order, using the same adapter build and fixture:

```sh
cargo build
node integrations/pi-acp/recovery-probe.mjs \
  --binary target/debug/ruagent --pi /absolute/path/to/pi \
  --build /absolute/path/to/build.json --out target/pi-acp-probes/lifecycle-run
python3 integrations/pi-acp/tui-probe.py \
  --binary target/debug/ruagent --build /absolute/path/to/build.json \
  --fixture target/pi-acp-probes/lifecycle-run
node integrations/pi-acp/stress-probe.mjs \
  --binary target/debug/ruagent --fixture target/pi-acp-probes/lifecycle-run
```

Python 3 and a Unix PTY are needed for the terminal probe. For adapter-crash refusal,
run `recovery-probe.mjs` separately with `--kill-adapter` and another fresh `--out`.
It checks that recovery is refused while the held native command still runs, and that
the next direct worker releases the checkout automatically once that command exits.

## Patch and bridge contract

The patch began with Pi 0.81.0 fixes for swallowed provider errors and hangs after
handled input or native exit. Pi 1.3.0 adds three compatibility requirements, which
Pi 1.4.0 still requires (see the 1.4.0 acceptance record below):

- Respect `prompt` disposition: `started`/`queued` cannot finish in an idle gap before `agent_start`.
- Clear native queues before abort, retain removed text, and reject steering during cancellation. Use `agent_settled.aborted` to recognize cancellation even if the last message says `error`; preserve errors already observed before cancellation.
- Before loading a setup-only v3 session, read model/thinking from its active branch and pass Pi's native startup flags. Sessions containing messages use Pi's own restoration; no synthetic messages or history rewrites are needed.

Negotiate `initialize.clientCapabilities._meta.piAcp.version = 1` and check
`agentCapabilities._meta.piAcp` before extension calls. ruagent also requires
`processOwnership: true`. The Node preload reports child ownership over separate
IPC; its artifact hash and token-bound cleanup receipt are checked by the client.

| Method | Direction and payload beyond `sessionId` |
| --- | --- |
| `_pi/state` | Client → adapter; safe native state and leaf ID, excluding model headers/credentials |
| `_pi/commands` | Client → adapter; native command discovery |
| `_pi/command` | Client → adapter; idle slash command in `command`, with native name precedence |
| `_pi/steer`, `_pi/follow_up` | Client → adapter; active-run input in `message` |
| `_pi/input` | Adapter → client; `requestId`, `method`, `title`, `placeholder`, `prefill`; reply `{value: string}` or `{cancelled: true}` |

Select/confirm use ACP permission requests with exact option IDs; choices must not
be automatically accepted. Queue updates use `session_info_update._meta.piAcp.queue`
with `steering`/`followUp` arrays; `clearedQueue` records input removed on cancel.
Prompt `_meta.piAcp` includes `version`, `outcome`, `ran`, `finalText`,
`finalTextTruncated`, `nativeStopReason` and `maintenanceErrors`. Final text excludes
thinking/tool output; handled commands may return `ran:false` without final text.
Provider failures are JSON-RPC errors, not a successful `end_turn`.

Control text is journalled before dispatch. Acknowledgement does not prove delivery;
late, uncertain or undrained input requires review and is never automatically replayed.
Controls are limited to 128 messages and 1 MiB of text per invocation. Wire/event
limits, backpressure and truncation indicators preserve bounded output handling.

## Recorded acceptance — 2026-10-29 (Pi 1.4.0)

Validated on macOS with Node 26.0.0 and system Pi 1.4.0 (`/opt/homebrew/bin/pi`).
Adapter build: `04d0a15d6bb4-61f6ed62a1e9ee2e`; build.mjs wrote its build.json only after
the patched upstream typecheck and tests passed (the test count was not logged).
Probes ran without host Pi/ruagent session variables (`PI_ACP_*`, `PI_CODING_AGENT_DIR`,
`NODE_OPTIONS`, `PI_SESSION_*`). Evidence paths are local, ignored artifacts under
`target/pi-acp-probes/pi-1.4-retry/`.

- Red baseline, Pi 1.3.0 installed under `/tmp` with the 1.3.0 adapter build
  `04d0a15d6bb4-e64e761181ba27ba`: `stream-interrupt` **failed** with
  `Upstream response stream was interrupted` after 1 provider request and no
  `auto_retry_start`; `stream-interrupt-control` passed (no retry). `red-1.3.0/suite-summary.json`.
- Pi 1.4.0 `stream-interrupt` **passed**: ACP reported `Retrying (attempt 1/3, waiting 2s)...`
  then `Retry finished successfully.` and final text `CONTROLLED_PI_OK`; the native session kept
  the failed attempt with the exact relay errorMessage; native RPC `auto_retry_start` carried
  that errorMessage with `maxAttempts: 3`, `delayMs: 2000` (Pi defaults, no retry setting).
  `stream-interrupt-control` **passed**: no retry events, prompt failed with the control text.
  `release-new/suite-summary.json`.
- Protocol probes: **16 of 16 passed** (the same list as the 1.3.0 record, covering the three
  compatibility requirements above). `release/suite-summary.json`.
- Host crash, UI and pressure, with ruagent built into `target/context-refactor/`: recovery
  (import, competing-writer rejection, host SIGKILL with a closed receipt, recovery to
  `interrupted`, one original dispatch), terminal UI (select/confirm/multiline input/editor/
  dismiss/thinking `low`/cancel with cleanup) and output pressure (timeout termination,
  truncated delivery, 2958112-byte event log, cleanup) **passed**.
  `lifecycle-2/{summary,tui-summary,stress-summary}.json`.
- Adapter crash: missing cleanup proof kept the checkout blocked and unsafe recovery was
  refused. `adapter-kill/summary.json`.
- Probe updates: since ruagent commit d9715f8, CLI results replace `native.binding` and
  `native.event_log` with `{original_ref, pointer}` references (`src/context/result_view.rs`).
  `recovery-probe.mjs` now reads the binding and `stress-probe.mjs` the event log path from the
  task record, and both assert the reference shape. An earlier run with the old recovery probe
  failed at that check (`lifecycle/`).

The controlled HTTP provider drives the real Pi process, Anthropic SDK, SSE decoding and
adapter. It establishes Pi's retry state machine for this relay error text, not when or how
a real relay interrupts its streams. Real-model probes were not run for 1.4.0.

## Recorded acceptance — 2026-10-20 (Pi 1.3.0, historical)

Validated on macOS with Node 26.0.0 and system Pi 1.3.0. Adapter build:
`04d0a15d6bb4-e64e761181ba27ba`. Evidence paths below are local, ignored artifacts
under `target/`, not files included in a fresh clone. These are recorded results,
not a claim that this documentation edit reran the tests.

| Check | Recorded result and evidence |
| --- | --- |
| Adapter | Typecheck/build and **212 tests passed**; `target/pi-1.3-adapter-build.log` |
| Rust and live model | **17 tests passed** in the then-tested checkout; native read/fail/edit/pass, preserved user changes, session/input recovery, model switch/reload and steer/follow-up; `target/pi-1.3-rust-native-final.log` |
| Protocol probes | **16 passed**, including empty-session configuration, error/retry/compaction, resources and cancellation with no queued model request; `target/pi-acp-probes/pi-1.3-release/suite-summary.json` |
| Host crash, UI and pressure | Recovery without replay, competing writer rejection, select/confirm/multiline input/editor/dismiss/thinking/cancel, bounded output and cleanup; `target/pi-acp-probes/pi-1.3-release-lifecycle/{summary,tui-summary,stress-summary}.json` |
| Adapter crash | Missing cleanup proof kept the checkout blocked; `target/pi-acp-probes/pi-1.3-adapter-kill/summary.json` |
| Additional live model probes | Cancel during bash, native SIGKILL cleanup, ACP → Pi CLI → ACP; `target/pi-acp-probes/pi-1.3-real-final/suite-summary.json` |
| Installed CLI | Actual user config loaded system Pi, apizn/gpt-6-astra and medium thinking; import/inspect/management and cleanup passed; `target/pi-acp-probes/pi-1.3-installed-smoke/summary.json` |

The recorded Rust real-provider test and its fixture sources are no longer present
in this checkout; the historical 17-test result cannot be reproduced here by that
test name. The maintained scripts above still cover their respective probe paths.
Grok's earlier regression used a synthetic ACP peer with real Git operations, not
a new live Grok model call. Controlled HTTP providers establish native state-machine
behavior; separate live tests used apizn/gpt-6-astra with `low` effort.

The adapter-crash and additional live cancel/kill/CLI probes preceded the final
setup-only-session fix; the final-build Rust and lifecycle runs covered that fix.
Old Pi 0.81.0 logs are historical exploration, not the current compatibility target.
