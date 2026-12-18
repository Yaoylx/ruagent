# Pi worker via ACP

ruagent calls an independently installed Pi through a patched version of
[svkozak/pi-acp](https://github.com/svkozak/pi-acp). This directory contains the
upstream version pin, patches, build script and regression probes. The current
validated combination is **Pi 1.4.0 on macOS**; see [TESTING.md](TESTING.md).

## Install and configure

Install and configure Pi separately. Building the adapter requires Node >=22.19
(tested with 26.0.0), npm and Git. Run from the ruagent repository root:

```sh
pi --version
npm --prefix integrations/pi-acp run build:adapter
```

The script downloads the commit in [upstream.json](upstream.json), applies
[patches](patches/), installs the upstream lockfile dependencies, typechecks and
runs adapter tests. It writes `target/pi-acp/<build-id>/build.json`, including
paths and hashes for the adapter and its process-ownership preload. It does not
install Pi. To reuse a local upstream clone, pass `--source /absolute/path/to/pi-acp`
to `node integrations/pi-acp/build.mjs`; its uncommitted changes are not copied.

Add the following to your ruagent global or project configuration:

```toml
[workers]
defaultProfile = "pi"

[workers.profiles.pi]
backend = "pi"
buildManifest = "/absolute/path/to/target/pi-acp/<build-id>/build.json"
piCommand = "/absolute/path/to/your/installed/pi"
cancelGraceSecs = 5
```

Use the executable path, such as `/opt/homebrew/bin/pi`, rather than Pi's package
directory. The runtime verifies the adapter artifacts and exact Pi version.
Pi authentication, default model (`defaultProvider`/`defaultModel`), thinking,
skills, extensions and project trust remain in Pi's native configuration;
ruagent's main model is configured separately.

Optional `[workers.profiles.pi.env]` entries `PI_CODING_AGENT_DIR` and
`PI_ACP_DATA_DIR` select the native Pi configuration/session directory and adapter
mapping directory respectively. Both require absolute paths. Adapter data defaults
to `pi-acp` under the ruagent home; it is not an executable or installation folder.

From a Git project, run `ruagent config` to check the default worker and
`ruagent new` to start. Pi works in the project directory. Runtime currently depends on the locally built patched adapter;
stock pi-acp and a standalone published adapter package are not supported by this setup.

## Controls

Select the worker in the TUI. Question IDs and valid option IDs are displayed.

| When | Commands |
| --- | --- |
| Running | `/worker cancel`, `/worker steer <text>`, `/worker follow-up <text>` |
| Awaiting input | `/worker select q1 <optionId>`, `/worker answer q1 <text>` (multiline), `/worker dismiss q1` |
| Idle | `/worker inspect`, `/worker config model <provider/model>`, `/worker config thought_level <value>`, `/worker command /<native-command>` |
| Import/recover | `/worker import <profile> <native-session-id> [cwd]`, `/worker recover <task-id>` |

Idle operations are also available from the CLI; replace the uppercase placeholders:

```sh
ruagent worker inspect LATEST_TASK_ID
ruagent worker config LATEST_TASK_ID model PROVIDER/MODEL
ruagent worker command LATEST_TASK_ID /session
ruagent worker import pi NATIVE_SESSION_ID /absolute/project/path
ruagent worker recover INTERRUPTED_TASK_ID
```

Each idle operation advances the local task chain; use its returned task ID next.
A command requiring user input without an interactive frontend ends with
`needs_input`; resume explicitly in the TUI. Pi CLI continuation is sequential:
finish managed execution before using the CLI, then resume/import the native session.

## Capabilities and boundaries

| Area | Support |
| --- | --- |
| Execution | Native read/edit/write/bash, custom tools, skills, templates and extensions; text/thinking/tool/diff/terminal output; native retry and compaction |
| Sessions | New/load, explicit interrupted-task recovery, native CLI import/continuation, leaf tracking; model/thinking and native commands while idle |
| Interaction | Select/confirm/input/editor, cancellation, steering and follow-up with native queue events |
| Results | Raw delivery and native errors retained; structured reports are optional and worker claims remain separate from independent verification |
| Workspace | Git checkout/subdirectories; Pi writes directly and does not create worktrees. Grok retains its own worktree/candidate workflow |
| Unavailable | Non-Git projects, fork/tree mutation from ruagent, terminal widgets/header/footer, text status/title/draft helpers, image/audio input, client-injected ACP MCP servers |
| Platforms | macOS accepted; Linux/Windows require platform acceptance |

The main delegation is synchronous, with a separate user control channel. Each
invocation owns one adapter/Pi process pair and later calls load the native session.
Bindings retain build/profile, cwd and native-directory identity; incompatible
changes or missing sessions refuse resume instead of creating a replacement.

Checkout exclusion covers ruagent processes sharing the same home, not unrelated
editors or Pi CLI processes, and is not a filesystem sandbox. Cleanup tracks native
and direct child processes, including detached groups, using an ownership receipt
and OS checks. Independently daemonized/re-parented descendants are outside that
boundary. Missing cleanup proof keeps the checkout blocked. Recovery never replays
a task automatically, rolls back files or signals stale PIDs. Late or uncertain
control inputs retain their text for explicit review.
