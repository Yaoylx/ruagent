# GenericAgent browser worker

GenericAgent is selected when a task needs the user's real browser: rendered or
interactive pages, ordinary requests blocked by anti-scraping measures, or an
existing account session. Pi remains the preferred coding worker. GA retains its
native models, tools, memory and browser profile; no Cookie export is required.

## Compatibility and installation

This implementation requires the compatible GA ACP frontend and TMWD extension
2.2.0. Stock upstream ACP lacks the native outcome/input/cleanup contract and is
rejected before task execution. The necessary source changes are reproducible from
[upstream.json](upstream.json) and [patches](patches/); upstream integration is pending.

The compatibility source distribution includes GA and its extension. Extract the
archive, then use Python 3.10–3.13:

```sh
python3 -m venv .venv
.venv/bin/python -m pip install -e .
.venv/bin/python assets/configure_mykey.py
```

Install `assets/tmwd_cdp_bridge/` as an unpacked extension in the browser profile
you actually use. Reload it after an update. Start the shared native driver outside
worker task processes:

```sh
.venv/bin/python TMWebDriver.py
```

Existing browser services must use the compatible driver. After an update, restart
the shared driver and reload the extension: managed execution requires the
service and extension to advertise `errorOutcome`, and older components are
rejected with `incompatible_browser_service`. Unknown services are
not killed automatically. Normal worker shutdown leaves the browser, account login
and shared driver running. A provider credential configures GA's model; browser
login is managed independently by the browser.

Configure ruagent using the independently installed GA path:

```toml
[workers.profiles.generic]
backend = "generic_agent"
command = "/absolute/path/to/GenericAgent/.venv/bin/python"
args = ["-u", "/absolute/path/to/GenericAgent/frontends/genericagent_acp_bridge.py"]
launchDirectory = "/absolute/path/to/GenericAgent"
description = "Real browser access, rendered pages, browser interaction and existing login sessions"
browserResource = "tmwebdriver:127.0.0.1:18766"
```

`browserResource` must match the frontend's reported resource, so aliases cannot
create independent locks for the same browser. Locks coordinate ruagent processes
using the same ruagent home; they are not a sandbox or a lock on other browser users.

Keep Pi as the default and let the main agent select `worker_profile = "generic"`.
Browser tasks work from ordinary directories as well as Git projects. GA's native
working directory remains its own `temp`. Every task gets its own artifact directory
`<ruagent home>/projects/<key>/tasks/<task_id>.artifacts/`, which is also its ruagent
task directory: ruagent reports it as `generic.artifact_directory` in the task result.
GenericAgent occupies no checkout — neither the project directory nor an isolated
session's worktree — so it runs alongside any other worker, and dispatching is
refused when `RUAGENT_HOME` itself sits inside the project. When a task names
another destination, it must be an absolute path outside the project and its git
worktrees; deliverables that belong inside the project are copied in by a worker
occupying the checkout. One `browserResource` runs one task at a time: a second
task on the same browser fails immediately.

## Use and control

Start `ruagent new` and describe the browser task. Direct invocation is also available:

```sh
ruagent worker run generic TASK_ID "Read the requested page and return its source URL and findings"
```

In the TUI, `/worker run generic TASK_ID PROMPT` invokes the worker directly.
While running, use `/worker cancel`, `/worker select q1 choice-1`,
`/worker answer q1 TEXT` (multiline), or `/worker dismiss q1`.
GenericAgent keeps no session between tasks. Every task starts a new native
session, and ruagent closes the adapter when the task ends. To continue earlier
work, start a new task and name the earlier task, its notes file (`generic.notes_file`
in the task result, next to the browser journal) and what to continue; GenericAgent
reads them first. `resume_work_agent` refuses GenericAgent tasks. Reliable
steering/follow-up queues are not advertised.

A browser result is unknown only when a command was dispatched and no definite
answer came back: the driver wait timed out, the tab reloaded during the wait, the
page navigated, closed or crashed, the execution context was destroyed, the
debugger detached, or the extension reported an error without an outcome (older
extension, other custom commands). A page-script exception and an ordinary CDP
protocol error are returned to the model as `script_error`; a failed debugger
attach is returned as `not_executed`. GA's own page reads (web_scan and the
web_execute_js change monitor) never record unknown; their failure is reported as
`monitor_error` or a tool error. After an unknown result GA executes no further
tool and makes one final model request with `tool_choice: "none"` to write the
complete report, so the delivered text is a full report rather than a summary
line. `tool_choice` is implemented only for OpenAI-compatible requests and has been
tested only with the Responses API; with other backends that final request fails
and the outcome stays `needs_review`.

An unknown browser result stays in the task record (`generic.observations`, the
browser journal and the notes file) for the main agent's review. It does not block
the next task: when the task ends ruagent closes the adapter, checks the native
ownership receipt and the OS process table, and if the adapter process has exited
and its process group and every process recorded in the ownership receipt are
gone it records `stop_confirmed` and releases the browser
occupancy. Frontend-reported process events are not part of `stop_confirmed` —
the frontend's own observation evidence is what `idle_confirmed` records instead.
It never rolls back or retries the webpage action. If the stop check still hasn't
passed after ten seconds, the resource stays blocked and
`ruagent worker recover TASK_ID` (TUI: `/worker recover TASK_ID`) releases it once
ruagent's stop check passes — which covers only the adapter, its process group and
processes recorded in the receipt, and which can also pass across a reboot or on a prior
confirmation, without observing any process exit.

## Boundaries and maintenance

- A returned native turn is delivered as `needs_review` until the parent/user
  evaluates its evidence. Raw output, native termination, questions, action journal
  and user review are retained separately. The parent receives bounded native tool
  observations and the actual model identity, in addition to the final text.
- Targets are checked when dispatching. Closed targets and changed connection
  generations are rejected; unknown JS results are not replayed through another
  execution mechanism. Existing queued webpage requests may still finish after cancel.
- The supported browser mode is one extension connection. Multiple browser/profile
  connections are rejected. Arbitrary desktop scripts remain native GA capabilities
  and are outside a complete browser-only isolation guarantee.
- The upstream extension's global dialog/CSP behavior remains: browser `confirm`
  may be auto-accepted. It is not evidence of a human decision. Use the explicit
  GA question interface for user input; native page-dialog choice is not yet exposed.
- Long tasks keep evidence in a notes file next to the action journal,
  `<browser_journal without .jsonl>.notes.md`; the frontend gives GA its path in
  the system prompt. Older tool results are truncated or dropped as GA's context
  grows, so the final reply is written from these notes.
- Validated platform: macOS. Platform-specific browser/process behavior elsewhere
  has not been accepted.

Maintainers build the source archive, rather than asking users to apply patches:

```sh
python3 integrations/generic-agent/package_compat.py \
  --ga-root /path/to/upstream/GenericAgent --out target/generic-agent-release
```

The builder uses the pinned Git commit plus the tracked patch, ignores local
credentials/configuration, and includes MIT licensing, source hashes and install
instructions. Archives have SHA-256 sidecars. No public release was published by
this task; the generated local archive is the installable delivery artifact.
