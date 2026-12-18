# ruagent — Architecture, Design, and Usage

[简体中文](OVERVIEW.md)

This document describes how ruagent works, its architecture, its core mechanisms, and its day-to-day use, written against the repository's current source code. Readers interested in the product can stop after the first two chapters and the openings of the remaining chapters. Daily users should focus on chapters 4, 9, 10, and 11. Chapter 12 is a good entry point for reading the code itself. The full details of installation and configuration validation live in [INSTALL.md](INSTALL.md) in the same directory, which is currently available in Chinese only, and are not repeated here.

The source code determines how the system behaves. This document distinguishes three layers throughout. Behavior enforced by the program is labeled as enforced, guiding wording inside prompts is labeled as prompt guidance, and the model's own latitude is labeled as its autonomous choice. Keeping these layers apart is essential for understanding the system correctly. Source links in the text are relative paths without line-number anchors. Line numbers drift, while file names and type names are more stable.

## Table of contents

1. [How ruagent works as a whole](#1-how-ruagent-works-as-a-whole)
2. [Overall architecture and the flow of one request](#2-overall-architecture-and-the-flow-of-one-request)
3. [The main agent's runtime mechanics and tools](#3-the-main-agents-runtime-mechanics-and-tools)
4. [Six kinds of workers and multi-agent collaboration](#4-six-kinds-of-workers-and-multi-agent-collaboration)
5. [Self-directed segmented context compression](#5-self-directed-segmented-context-compression)
6. [Permanent memory and knowledge accumulation](#6-permanent-memory-and-knowledge-accumulation)
7. [Dreaming and wiki publishing](#7-dreaming-and-wiki-publishing)
8. [Projects, sessions, isolated branches, and local data](#8-projects-sessions-isolated-branches-and-local-data)
9. [Desktop, phone, and terminal](#9-desktop-phone-and-terminal)
10. [Day-to-day use and configuration approach](#10-day-to-day-use-and-configuration-approach)
11. [Reliability, permissions, and known boundaries](#11-reliability-permissions-and-known-boundaries)
12. [Source navigation, tests, and extension points](#12-source-navigation-tests-and-extension-points)

## 1. How ruagent works as a whole

ruagent is a personal multi-backend agent runtime written in Rust. It is built around four things, namely autonomously orchestrated multi-agent collaboration, self-directed segmented context compression, permanent memory, and dreaming. The first step toward understanding it is separating the three kinds of roles in the system and seeing what each of them actually controls.

**The user (the developer)** only raises requirements, sets direction, and makes the final calls. Important judgment points, such as trade-offs between plans, scope changes, and operations with unclear authorization, are designed to come back to the user for a decision. The system prompt explicitly requires the main agent to stop and ask at these moments and to avoid deciding on the user's behalf (see `src/prompt/agent.md`).

**The main agent** is the party the user talks to directly, driven by the main model the user configures. The main model service must support the Responses or Anthropic Messages protocol. Concrete capabilities and options, such as the context window, effort levels, and thinking configuration, depend on the provider's actual implementation. Writing something into the configuration does not mean the provider accepts it. The main agent's context is the main thread of the session. It does not write code or run commands itself, and its tool table does not even contain edit-file or execute-command tools. Its job is understanding requirements, breaking down tasks, dispatching them to workers, verifying deliveries, and maintaining memory and its own context. One deliberate design decision is that the main agent's read, list, and search file tools exist only for verification. The real execution loop of reading, editing, running, and testing happens entirely on the worker side.

**Workers** are the coding agents already installed on the user's machine, six kinds grouped by backend. They are Claude Code, Codex, Pi, Grok, GenericAgent, and Antigravity, all connected uniformly through ACP (Agent Client Protocol). Every worker task is a real dispatch. The worker works inside its own session with its own tool loop, and when finished it brings a distilled delivery back into the main agent's context. The contexts of the main agent and the workers are separate by nature. A worker may run hundreds of tool calls, yet only one delivery and a reviewable event record return to the main thread.

The main model and the worker models are two fully independent configurations. The main model connects directly to its provider with the API key in `config.toml`, while workers use the login state of their own CLI installations. Neither affects the other. The main model can be switched at any time within the same session. ruagent maintains a protocol-independent internal message format and assembles it into the target protocol's shape when sending a request, so switching models does not change the context. The worker side is the same. Which backend does the work is decided per task by the `worker_profile`, independently of the main model.

Around these roles the system has four basic concepts. A **project** is a working directory. Git repositories are identified by the hash of the git root path, plain directories by the hash of the directory path, and the two are different project identities. A **session** is a conversation thread under a project, with its own context storage, event log, and lock. A **turn** is the full round trip from one user input to the main agent's final answer, possibly containing many model steps in between. A **task** is one worker dispatch, with its own record, event log, and delivery.

A typical round of collaboration looks like this. The user shares an idea. The main agent first discusses the requirement until it is clear. For a large task, a worker first writes a plan into the plan file. After the user or the main agent reviews the plan, implementation is authorized. The worker implements and tests on its own. The main agent verifies the delivery. If unsatisfied, it resumes the same worker session for corrections. In the end, conclusions, evidence, and remaining problems are delivered to the user. Most of this flow is prompt guidance (`src/prompt/agent.md`, `src/prompt/delegate.md`), and the model autonomously decides when to follow it and when to adapt. The parts the program enforces are another layer. Examples include the inability to dispatch most workers in a non-Git project, the boundary validation of compression ranges, and locks coordinating worker use of directories. Multi-model division of labor, such as letting Claude write the plan, Codex pick flaws, Pi write the implementation, and Codex review it again, is one optional usage demonstrated by the README author. The system does not hard-code this flow and does not guarantee that every task automatically passes through cross-review.

The main source files for this chapter are [src/prompt/agent.md](../src/prompt/agent.md), [src/prompt/delegate.md](../src/prompt/delegate.md), and [src/project.rs](../src/project.rs) (`ProjectIdentity`).

## 2. Overall architecture and the flow of one request

ruagent's process structure has three layers. Innermost is the **Rust kernel**. The same codebase compiles into the CLI/TUI binary and is also embedded into the desktop app as a sidecar. Inside the kernel, `SessionHost` is the runtime of one session. It holds the model client, the tool table, the context runtime, the worker dispatcher, and the event hub. In the middle is the **daemon**, a user-level background process that accepts local connections over a Unix socket (`$RUAGENT_HOME/daemon/daemon.sock`) and optionally opens a loopback-only WebSocket port for the phone. The daemon hosts all sessions, and clients disconnecting cancels nothing. Inside it runs an **app-server** that exposes every session, worker, memory, and dreaming operation through a JSON-RPC-style protocol, currently version v8. Outermost are the three clients, the Tauri desktop app (macOS arm64), the SwiftUI iPhone app, and the terminal TUI.

The hosting relationships are worth keeping distinct. In daemon mode, every open session has one SessionHost instance. The desktop, phone, and TUI clients all connect to and operate the same host object and see different projections of the same event stream. The dreaming scheduler likewise works inside the daemon, and the dream sessions it manages are daemon-hosted sessions with their own hosts. The TUI also has a standalone mode, entered through `ruagent --standalone` or as a local fallback when the daemon is unreachable. This mode bypasses the daemon entirely and creates an independent SessionHost for the session inside the terminal process. The functionality is the same, but there is no hosting, so when the terminal exits the session stops. Dream session hosts live inside the daemon and are hosted by it like normal sessions.

```mermaid
flowchart TB
  user["User"] --> desktop["Desktop app Tauri"]
  user --> tui["Terminal TUI"]
  user --> iphone["iPhone SwiftUI"]
  desktop -- "Unix socket JSON-RPC v8" --> daemon["Daemon hosting center"]
  iphone -- "Tailscale Serve reverse proxy to loopback WebSocket" --> daemon
  tui -- "client mode Unix socket" --> daemon
  tui -- "standalone mode in-process direct" --> local["Standalone SessionHost inside the terminal process"]
  daemon --> host["SessionHost one per session"]
  daemon --> dreamhost["Dream session host"]
  host --> ctx["ContextRuntime context storage and projection"]
  host --> runner["WorkAgentRunner worker dispatch"]
  host -- "HTTP Responses or Anthropic Messages" --> llm["Main model provider"]
  runner -- "ACP stdio JSON-RPC" --> backends["Worker backend processes"]
  ctx --> disk["$RUAGENT_HOME local persistence"]
  runner --> disk
  local --> disk
```

The main agent's model calls and worker execution are two completely different paths. The main model goes over HTTP. The kernel assembles the internal message format into a Responses or Anthropic Messages request, sends it to the provider, and streams the reply back. Workers go over ACP. The kernel starts a backend process, or adapter process, for each task and communicates over stdio JSON-RPC. Permission questions, cancellation, and resumption all travel through this channel.

The full flow of one user message looks roughly like this. The user types in any client and `turn/start` reaches the host, which claims the turn. The kernel first assembles runtime material such as the memory prefix, working state, and budget line together with the projected history into a request, and sends it to the main model. The model's streaming output is rendered live by the clients. If the model replies with tool calls, the kernel executes them by concurrency groups. Read-only tools run at most four concurrently, delegation-class tools run concurrently within their group, and results are persisted into the context before the next request is sent. The loop continues until the model gives a final answer and the turn closes.

```mermaid
sequenceDiagram
  participant U as Client
  participant H as SessionHost
  participant C as ContextRuntime
  participant M as Main model
  participant W as Worker
  U->>H: turn/start user message
  H->>C: Assemble request (memory prefix, projected history, working state)
  H->>M: HTTP streaming request
  M-->>H: Tool call work_agent
  H->>W: Dispatch task over ACP
  W-->>H: Delivery and events
  H->>C: Persist tool results
  H->>M: Next request
  M-->>H: Final answer
  H->>C: Close protocol turn
  H-->>U: Event stream projected and rendered
```

Events here split into several streams, each with its own destination. The context content itself, meaning messages, compression blocks, and working state, is written to `context.journal` in the session directory. Events of the agent loop, covering steps, tools, and model replies, are written to `trace.jsonl` and mirrored into `events.jsonl` at the same time. `events.jsonl` additionally holds session lifecycle records, covering creation, resumption, archival, and recovery-repair facts, and crash recovery is decided from it. Worker events are first persisted in order into the task record at the dispatch layer, then enter the host through a channel. The real-time side is the `EventHub`. It assigns sequence numbers to persisted events and sends them over a broadcast channel to all subscribed clients. The broadcast does not block, and a client that falls behind receives a Lagged marker and reattaches. For agent events, writing to the trace happens before publishing to the hub. For worker events, landing in the task record happens before entering the hub. Both orderings are guaranteed by code. The hub broadcast itself does not wait for disk writes, and a slow client cannot hold back a turn. Additionally, every real user message carries a time marker in front of it, in a form like `〔2026-12-07 Mon 13:14〕`. This attachment is enforced by the program (`user_marker` in `src/context/clock.rs`).

The main source files for this chapter are [src/host/session.rs](../src/host/session.rs) (`SessionHost`), [src/host/hub.rs](../src/host/hub.rs) (`EventHub`, `HostSink`), [src/host/worker_events.rs](../src/host/worker_events.rs), [src/event.rs](../src/event.rs) (`JsonlEventSink`), [src/daemon/serve.rs](../src/daemon/serve.rs), [src/app_server/server.rs](../src/app_server/server.rs), [src/protocol.rs](../src/protocol.rs) (`PROTOCOL_VERSION`), and [src/agent.rs](../src/agent.rs) (`run_agent`).

## 3. The main agent's runtime mechanics and tools

The main agent's loop lives in `run_agent` ([src/agent.rs](../src/agent.rs)). A turn begins with `TurnStarted`. Each step first checks the stop gate, then hands the pending input to the model. Model output has four forms. A final answer completes the turn, commentary continues the loop, a refusal ends the turn, and tool calls execute and then continue the loop. The step limit per turn defaults to 999 and can be adjusted with `maxAgentSteps`, the timeout of a single model request defaults to 600 seconds, and the worker task limit defaults to 6 hours. All three knobs live in the configuration.

Tool call concurrency works by groups. Consecutive same-group calls within one response are grouped, executed concurrently inside the group, and their results are written back in call order. Members of the read-only group are batched at most four at a time (`MAX_READ_GROUP`). The delegation group, meaning `work_agent` and `resume_work_agent`, also runs concurrently within its group. Write-class tools and unknown tools always stand alone. Stop semantics are classified per tool. Atomic-class tools, meaning writes and dispatches, must run to completion once started. Abandonable-class tools, the read-only ones, race the stop gate when the user stops. If the gate wins, the underlying work is abandoned in the background and exits on its own at the next cooperative cancellation checkpoint.

Thirteen tools are currently registered, defined in `build_tools` ([src/host/bootstrap.rs](../src/host/bootstrap.rs)). Classified by responsibility, they are as follows.

**File verification** (read-only, concurrency group ReadOnly, abandonable on stop)

- `file_read` reads UTF-8 text page by page, with line numbers and truncation markers
- `list_files` browses directories while respecting ignore rules
- `search_files` searches file contents with regular expressions

**Delegation and resumption** (concurrency group Delegation)

- `work_agent` dispatches a new task to a given worker profile
- `resume_work_agent` resumes a verified worker session

**Context management**

- `compress_context` compresses one or more concluded ranges (detailed in chapter 5)
- `context_status` reads the occupancy, cache, and partition statistics of the last send and the next preview
- `working_state_update` updates the working state (goal, notes, todos)

**History and memory recall** (read-only, ReadOnly group)

- `context_outline` lists record identities and previews by scope
- `search_context` full-text searches history, tasks, or memory
- `read_context` reads back exact record content by reference
- `read_delivery` reads the summary, final_message, and delivery fields of a task delivery

**Memory writing**

- `memory_write` creates, updates, or invalidates a memory entry (detailed in chapter 6)

The tool tables of dream sessions and normal sessions are almost identical. The only difference is the memory-writing slot. In a dream session `memory_write` is replaced by `publish_wiki` (chapter 7). In other words, the main agent has no file-writing or command-execution tools, and this is deliberate. `src/prompt/agent.md` tells the model exactly that in its opening. Execution-layer capability is carried entirely by the workers' native loops.

The prompt is assembled in several layers. The core layer is `agent.md` (identity and core rules), `delegate.md` (delegation rules), `review.md` (delivery review), `keeping.md` (memory habits), and `communication.md` (expression). The capability layer concatenates the six modules `grok.md`, `pi.md`, `ga.md`, `claude.md`, `codex.md`, and `antigravity.md` according to the backends that are configured or have been used historically. Dream sessions add `dream.md` on top (`agent_bundle` in `src/prompt.rs`). The request manifest of every request records the identity hash of the full model configuration, a joint digest of the provider, endpoint, model, protocol, window, effort, and other fields (`model_config_identity` in `src/model.rs`). When the configuration changes this identity changes, and same-configuration comparisons such as cache ratios become invalid along with it. The bytes of the system prompt itself do not enter the hash separately. Prompt changes alter the request bytes and therefore realistically affect the cache, but the program has no dedicated layer of prompt invalidation detection. User rules and accepted lessons are attached to workers automatically by the program. The main agent does not need to copy them.

The exact semantics of stopping are often misunderstood, so they get their own explanation here. After `turn/stop` arrives, the stop gate is marked. Tool calls that have not started are all written into the context as well-formed error results of kind StoppedByUser. Tool pairs must close, which is a protocol integrity requirement. Atomic tools already started run to completion and write their results normally. Abandonable read-only calls race the stop gate. If the gate wins, the call is marked abandoned, late real output is discarded, and what enters the context is an error payload representing the stop. The session's abandon slot stays occupied until the background task exits. An in-flight model HTTP request likewise races the stop gate (dispatch/select in `src/agent.rs`). If the gate wins, the turn stops waiting immediately and the uncommitted reply is not persisted as a success record. A request already sent to the provider cannot be withdrawn, and network transmission and provider billing happen on the provider's side regardless. What ruagent does is stop waiting for the reply and avoid persisting the uncommitted response as part of the session. A manually stopped turn produces no system notification, since the user initiated the stop themselves.

The main source files for this chapter are [src/agent.rs](../src/agent.rs), [src/agent/tool_group.rs](../src/agent/tool_group.rs), [src/host/bootstrap.rs](../src/host/bootstrap.rs) (`build_tools`), [src/tool.rs](../src/tool.rs) (`ConcurrencyGroup`, `StopClass`, `MAX_READ_GROUP`), and [src/prompt.rs](../src/prompt.rs).

## 4. Six kinds of workers and multi-agent collaboration

ruagent natively integrates six worker backends, all over ACP. Native integration means each backend uses its own tools, its own loop, and its own model. ruagent does not rewrite their execution layer. It provides task boundaries, event persistence, permission forwarding, cancellation, and process cleanup. The six backends differ greatly, and knowing their differences accurately matters more than remembering what they share.

| Backend | Integration | Version and verification | Working directory | Login and configuration |
| --- | --- | --- | --- | --- |
| Pi | Patched pi-acp adapter plus local Pi CLI | Adapter build artifacts and supporting files are verified item by item against the SHA-256 values in the build manifest. The upstream Pi version is on record | The session's current checkout | Pi's own authentication, models, and skills all live in Pi's own configuration |
| Claude Code | claude-agent-acp adapter | At initialization the adapter's self-reported name and version are checked, and a mismatch is rejected | The session's current checkout | Reuses the machine's Claude Code login and settings |
| Codex | codex-acp adapter | Same as Claude, the adapter's self-reported name and version are checked at initialization | The session's current checkout | codexHome can share the existing home or use a dedicated directory, the user's choice |
| Grok | The grok CLI started directly in ACP mode | Its private field format is strictly checked, and verification ran against 1.0.92 | A git worktree created per task | The grok CLI is installed and authenticated by the user. Note that it auto-updates |
| GenericAgent | Compatibility-edition GA ACP frontend plus the TMWD browser extension | compatibility 0.2.0, extension 2.2.0 | An independent task directory outside the session checkout | The user's browser login state plus GA model credentials |
| Antigravity | The `agy acp` subcommand of the official agy CLI | Verified against 1.5.15 | The session's current checkout | Reuses the user's existing login. ruagent does not run authentication on its behalf |

Each of these checks has a precise scope. Pi's artifact hash verification happens every time a dispatch loads the build manifest (`AdapterBuild::load` in `src/config/workers.rs`). The integrity of the npm dependencies is a matter of the install and build stage, and it is not re-verified at runtime. The Claude and Codex checks only look at the adapter's self-reported name and version in the ACP initialize reply. There is no artifact-hash layer there. Grok auto-updates itself. If the private field format changes after an update, tasks will fail at strict parsing, and the only option is waiting for adaptation to catch up. This boundary is written into the install manual.

**Checkout access and concurrency rules** are the key to understanding multi-worker collaboration. The session's current checkout means the session's own working directory. For a normal session this is the project's main directory, and for an isolated session it is the session's worktree (chapter 8). Pi, Claude, Codex, and Antigravity work inside this checkout (CurrentDirectory mode). Only one such task may use a given checkout at a time, coordinated by the `direct-worker.lock` sentinel lock and lease markers ([src/worker/checkout.rs](../src/worker/checkout.rs)). Grok does not acquire exclusive access to the session checkout. It builds a git worktree from the baseline for every task (Worktree mode), so multiple Grok tasks can run in parallel. In isolated sessions Grok is refused, since its own worktree would conflict with the isolated checkout. GenericAgent works outside the checkout as well, in an independent task directory, `tasks/<task_id>.artifacts` (TaskDirectory mode). Browser resources, however, serialize per `browserResource`, so one browser serves only one GA task at a time. Lease coordination lives in `$RUAGENT_HOME/browser-resources/` (`BrowserLease` in [src/worker/backend/generic.rs](../src/worker/backend/generic.rs)). Multiple `work_agent` calls in one response can be dispatched concurrently. Whether they truly run in parallel depends on the access and lease rules above.

Grok's baseline and candidate mechanism works as follows. At dispatch time the program captures an internal snapshot commit as the baseline. HEAD is the parent, and a temporary index collects the working-tree state at dispatch time according to Git tracking and ignore rules, including uncommitted changes that can be included in the snapshot. The baseline is stored under `refs/ruagent/baselines/` (`capture_baseline` in [src/worker/candidate.rs](../src/worker/candidate.rs)), and Grok's worktree is built from it. After the task ends, the program captures another snapshot in the same worktree, producing a candidate commit, a changed-file list, and a patch file, all recorded in the task. Nothing is merged automatically. Merging is performed by a worker in the project-directory session following the guide at `$RUAGENT_HOME/grok-merge.md`. This snapshot mechanism applies only to Worktree-mode tasks, which means Grok. The CurrentDirectory tasks of Pi, Claude, Codex, and Antigravity have no baseline or candidate snapshots, and the candidate state in their task records is NotApplicable. Verifying what such a worker changed relies on its own delivery statement, event records, and Git status. The worktree provides code-directory isolation so that parallel experiments do not step on each other. The worker process itself keeps its original system permissions. Chapter 11 returns to this topic.

**The task lifecycle** is exposed to the main agent as two tools. `work_agent` opens a new task and requires a self-contained task brief, since the worker cannot see any of the main session's content. `resume_work_agent` resumes an existing worker session for corrections and continuation. Backend capability differences, verified against the code, are as follows.

| Capability | Pi | Claude | Codex | Grok | GenericAgent | Antigravity |
| --- | --- | --- | --- | --- | --- | --- |
| Resume after a task ends (`resume_work_agent`) | Supported | Supported | Supported | Supported | Not supported | Supported |
| Mid-run instructions (steer/followUp) | Supported | Not supported | Not supported | Not supported | Not supported | Not supported |
| Permission questions and answer forwarding | Supported | Supported | Supported | Unexpected requests are rejected outright | Supported | Supported |

The preconditions for resumption are strict. The task record must be in a resumable terminal state, its binding must still be valid, and cleanup must be proven (`validate_resume_source` in `src/worker/task.rs`). GenericAgent tasks keep no session between tasks. Continuing work happens by having a new task reference the old task's notes file. Mid-run instructions are currently implemented only by Pi. Other backends respond to this kind of control with an explicit unsupported reply. For cancellation, every backend has its corresponding protocol path, and cancellation counts as confirmed only by the backend's native reply. An unproven cancellation is not recorded as cancelled. Pi, Claude, Codex, GenericAgent, and Antigravity forward permission questions from the backend to the clients. The user answers on the desktop, in the TUI, or on the phone (`worker/answer` is in the remote method set). The main agent side can also see the question events. Each CLI has its own native approval rules, permission modes and yolo-style flags, which differ from one another, and ruagent does not unify them. Grok is the special case. It runs in yoloMode and tool approval happens inside Grok itself. ruagent answers any unexpected `session/request_permission` directly with a cancelled rejection (`src/worker/backend/grok.rs`). That request never reaches any client.

At dispatch time the program automatically attaches the applicable user rules and accepted lessons to the worker. Rule content is filtered per backend and its hash is recorded in the task. On resumption, if the rules changed, the complete rules are delivered again. If unchanged, they are not sent again (`rules_delivery` in `src/prompt.rs`). Claude Code and Codex receive instructions as system prompts. The other backends receive them in the first message.

Task output has three layers. The delivery returns to the main agent's context as a tool result. The event log is persisted by sequence number in the task record and can be recalled with `search_context` and `read_context`. Grok tasks additionally have candidate snapshots recording file-level changes. `read_delivery` can read the full delivery back field by field. The prompt has explicit requirements for what a task brief should contain, covering goal and motivation, paths and symbols, known facts and decisions, previous attempts, and completion criteria. That layer is guidance only, and the quality depends on how well the main model follows it.

The main source files for this chapter are [src/tool/work_agent.rs](../src/tool/work_agent.rs), [src/worker/candidate.rs](../src/worker/candidate.rs), [src/worker/checkout.rs](../src/worker/checkout.rs), [src/worker/acp.rs](../src/worker/acp.rs), [src/worker/backend/](../src/worker/backend) (backend implementations), [integrations/](../integrations) (adapters and patches), and [src/config/workers.rs](../src/config/workers.rs).

## 5. Self-directed segmented context compression

This is ruagent's most important mechanism, explained layer by layer.

### 5.1 The raw layer and the projection layer

Every message of a session is persisted locally, in the incremental journal `context.journal` or the older whole-file format `context.json`, and assigned a stable reference number increasing as `m00001`, `m00002`, and so on (`MessageRef` in [src/context/refs.rs](../src/context/refs.rs)). Compression blocks are numbered too, in the form `b00001`.

What is sent to the model is the projection layer. The projection rules live in [src/context/project.rs](../src/context/project.rs). The raw messages are traversed, and every message covered by some active compression block is hidden as a whole. A summary record is inserted at the position of the block's first message. The summary record appears with the user role and contains the compression block's structured summary. The compression operation itself only adds compression block records and changes the projection. It neither rewrites nor deletes raw messages, and the original text can be read back by number at any time. This raw-layer invariance applies only to the compression operation. User-initiated `/clear`, undo, and session deletion each modify data according to their own semantics. The system makes no global promise that a message once written is never destroyed.

```mermaid
flowchart LR
  subgraph raw["Raw layer: compression does not rewrite it"]
    m1["m00001 user message"]
    m2["m00011 to m00099 working process"]
    m3["m00100 onward current work"]
  end
  subgraph proj["Projection layer: what is sent to the model"]
    s1["m00001 user message"]
    b1["b00001 summary block covering m00011 to m00099"]
    s3["m00100 onward original text preserved"]
  end
  raw -- "compression only changes the projection" --> proj
  m2 -. "can be read back by number at any time, appended at the tail" .-> s3
```

### 5.2 Self-selected ranges and boundary validation

The compression decision has two layers. Under normal circumstances the power of choosing segments belongs entirely to the model. The `compress_context` tool accepts a `ranges` array. One call can compress multiple ranges, each giving `start_ref`, `end_ref`, `topic`, and four sections of structured content. The model judges for itself which ranges have concluded and would yield little benefit by staying in the context. The program guards the boundaries with a whole set of hard validations (`apply_ranges` in [src/context/transaction.rs](../src/context/transaction.rs)).

- Ranges must be continuous and correctly directed, and the referenced refs must exist
- A range endpoint must lie before the start of the current response group. Compression must not cover the work currently in progress
- The most recent real user message cannot be compressed. The user's own words are first-class citizens
- A range must not split a tool call and result pair, and must not split a response group. The reasoning and tool items of one model response are an indivisible protocol unit
- When a range intersects an existing active compression block, it must cover the block completely, and the old block is invalidated in the process. Partial coverage is not allowed
- Multiple ranges must not overlap one another
- `topic` must be non-empty, and `state` must have at least one non-empty entry

When validation fails nothing is committed, and the error lists the problems of each `ranges[i]` one by one. For repairable boundary problems the error also carries a suggested completion of start_ref and end_ref. The suggestion is computed by the fixed-point algorithm of `complete_range`, expanding outward until split pairs, half-covered groups, and blocks are all closed. The suggestion is only a suggestion. Submission never silently widens a range.

The other layer is budget enforcement. When occupancy grows so high that a full request no longer fits, the program stops waiting for the model to compress on its own. It sends a restricted request instead, carrying only the two maintenance tools `compress_context` and `context_outline`, and the model must first reduce occupancy through compression (`src/context/request_budget.rs`). The budget line starts appearing with requests once the occupancy rate enters the warning zone at 80%. Above 90% in the high-pressure zone the prompting grows stronger. The restricted request is the final enforcement. The accurate statement is therefore that choosing segments is the model's power, while compression becomes mandatory once the budget is exceeded.

### 5.3 Structured summaries and the working state

The summary of each range follows a fixed structure. `state` records the facts currently established and how far verification has gone. `decisions` records the decisions that still constrain subsequent work, with their reasons. `constraints` records user requirements still in effect, each with an m reference. `refs` records recall anchors. After submission these sections are rendered into Markdown and stored in the compression block, and two lines of facts are mechanically appended at the tail, the archived user message references of the range and the delegated task ids (`render_summary`).

What to do next is deliberately kept out of the summary. Development is linear and incremental, and a next step written into a historical summary easily goes stale or even contradicts a later one. In its place stands a small independent working state. `working_state_update` maintains goal, notes, and todos, and can be updated at any time. Goal plus notes have a budget ceiling of 2048 tokens and 16 KiB ([src/context/working_state.rs](../src/context/working_state.rs)). The working state is independent of the message stream and does not participate in compression. It lets the current goal and todos keep updating independently of historical summaries. The model still has to maintain and follow this state correctly.

### 5.4 Archiving and recalling the user's own words

Real user messages inside a compression block's coverage are archived. Their references are listed at the tail of the summary. Their bodies no longer appear verbatim in the projection, but `read_context` can read the original text back by reference at any time. A read-back is an ordinary tool result appended at the tail of the context, and it rewrites nothing before it. The system offers no decompression operation. Cancelling a compression block and recompressing carries the risk of blowing up the context, and the benefit is low. Compressed history contributes little to current work anyway, and reading details back by number is enough when truly needed.

The recall tool family has four members. `search_context` performs full-text search with word terms or regular expressions, filtering and sorting, with four scopes available, namely the session, the project's sessions, tasks, and memory. `context_outline` lists record identities and previews, trimmable by range, compression block, or user turn. `read_context` reads exactly one record, a range, a compression block, or a call pair, with pagination, JSON pointers, and line windows. `read_delivery` reads task delivery fields. Query results are budget-limited. Read-only calls concurrent in the same group share the remaining result budget, preventing one round from stuffing the context full again.

### 5.5 Budget, occupancy, and caching

Occupancy estimation is a local method explicitly labeled as an estimate, UTF-8 JSON byte count divided by three (`src/context/budget.rs`). Local estimates are computed from serialized UTF-8 JSON size. The estimator does not invoke a model tokenizer. The usage of each request is recorded, and the actual-to-local ratio of the most recent valid sample calibrates the next estimate. `usageCalibration` is on by default, samples persist with the session, and at most 20 are kept. The occupancy rate is computed as the estimate plus an error margin, divided by the effective capacity. Capacity is `min(contextWindow − maxOutputTokens, maxInputTokens)`.

For caching, ruagent's design orientation is prefix stability. The memory snapshot prefix freezes on the first real send, and later changes are appended as tail notifications. Read-back history is likewise appended at the tail. Compression itself rewrites middle segments, so the request bytes after a compression differ from the previous ones. How cache hits change depends on the provider's cache semantics, and the system promises no hit rate. The cached_read and cached_created values reported by the provider are recorded in the request manifest, and `context_status` can read the cache-read ratio of the last request. Cross-model switching, compression commits, and prompt changes all alter the request bytes. The point of append-style read-back is reducing needless prefix churn.

The occupancy numbers in the README animation, 91.7% dropping to 16.4%, are example values inside a demonstration animation. They illustrate the mechanism's effect and represent no measurement benchmark or promise.

The main source files for this chapter are [src/context/compress.rs](../src/context/compress.rs), [src/context/transaction.rs](../src/context/transaction.rs), [src/context/project.rs](../src/context/project.rs), [src/context/refs.rs](../src/context/refs.rs), [src/context/working_state.rs](../src/context/working_state.rs), [src/context/request_budget.rs](../src/context/request_budget.rs), [src/context/journal.rs](../src/context/journal.rs), [src/tool/compress_context.rs](../src/tool/compress_context.rs), and [src/tool/context_query.rs](../src/tool/context_query.rs).

## 6. Permanent memory and knowledge accumulation

One sentence in the README states the memory system's design motivation. Model capability is rented, while accumulated project knowledge stays in your own hands. ruagent's memory lives entirely in local files, Markdown entries with TOML headers, directly viewable, with no database and no vector index. Day-to-day maintenance of entries should go through `memory_write` and the user-facing management controls. When editing files by hand you must keep the TOML header and hash semantics correct yourself. Never modify published wiki version directories directly. A version declares its content hash, and modification makes the directory inconsistent with the declaration.

### 6.1 Scopes and kinds

Memory has two scopes. Global memory lives in `$RUAGENT_HOME/memory/` and applies across projects. Project memory lives in `$RUAGENT_HOME/projects/<key>/memory/` and belongs to that project alone.

Entry kinds are strictly limited by the current write logic, a point old documents easily mislead about. In the `memory_write` schema, `kind` accepts only three values ([src/tool/memory.rs](../src/tool/memory.rs)).

- **note**, the scratchpad note, the only high-frequency write type in daily use. It exists only in project scope, needs only a title and a body, and sources are optional
- **user_rule**, a user rule. It can only be created and cannot be modified by the model. It must quote the user's own words, and the quote must be an exact substring of some real user message. This is enforced by the program (the quote validation in the write path of `src/memory.rs`)
- **proposal**, an improvement suggestion raised by the main agent. It must carry audience, backends, and evidence

Older versions also used three more kinds, lesson, fact, and procedure, whose current states differ. A lesson cannot be written directly by the model. Its only source is the user accepting a proposal, and the acceptance action makes the program generate a lesson automatically. fact and procedure are archived and read-only. Old files remain on disk and can still be read through exact references, while writes are rejected with advice to write a note instead. This contraction is driven by lessons from real use. Models tend to keep appending, state maintenance becomes messier and messier, and the finer the layering the more visible the problem.

The entry lifecycle is create, update, invalidate. Updates and invalidations require the `expected_hash` optimistic lock. The hash comes from the last write result or from reading back with `read_context`. A mismatch rejects the whole write and reports a conflict. The model cannot modify existing user_rule and lesson entries. Invalidating these two kinds and accepting or rejecting proposals are things only the user can do. The user side has two kinds of entry points, the `/memory` command family in the TUI and operations in the desktop memory page. Underneath they go through two local methods, `memory/revoke` and `memory/decide`. These are not in the remote method set, so the phone cannot call them. See chapter 9. Every write also records the creating session id. Before writing, the program scans for secret signatures. A hit of SecretDetected rejects the write outright and never echoes the value.

### 6.2 The reference system

The sources, evidence, and quote_ref of memory entries must all be typed references. Free text is illegal here. Valid forms include a message of this session `m00001`, a cross-session message `s<uuid>/m00001`, a task delivery `t<id>/delivery` and task events `t<id>/events#<n>`, a memory entry `global:<id>` or `project:<key>:<id>`, and a wiki page `project:<key>:wiki/<slug>` (`ObjectRef` in [src/context/identity.rs](../src/context/identity.rs)). At write time the program parses each reference and verifies that it genuinely resolves. Bare `m` references are rewritten into session-qualified form so that they remain resolvable in future sessions. References that fail to resolve reject the write outright.

### 6.3 The session prefix and inheritance by new sessions

The first request of every new session freezes a memory prefix. Its content includes all effective user_rule entries, accepted lessons, and the catalog lines of both scopes' wikis, one line per listed page. Once frozen the prefix is never re-rendered. Later changes enter as persistent tail notifications ([src/context/memory_prefix.rs](../src/context/memory_prefix.rs)), so the prefix bytes stay stable. Wiki catalog lines have a total budget of 4000 characters, shared by the listed lines of the project scope and the global scope, and publishing that would exceed it is rejected (the check logic in `src/tool/publish_wiki.rs`).

New sessions therefore automatically inherit the accumulated project knowledge. User rules, lessons, and the wiki catalog are all present at the opening. Procedural details of old sessions can be searched and read back across sessions at any time. Starting a new session is cheap, which is one reason the README recommends rotating sessions often.

Viewing memory is straightforward for the user. All entries are Markdown files with TOML headers stored in per-kind directories, such as `notes/`, `user-rules/`, `lessons/`, and `proposals/`. The wiki lives under `wiki/versions/vNNNN/`, and the `CURRENT` file points to the current version. The desktop has a full memory management page. The phone has a read-only project memory panel that can view and search without the ability to accept or invalidate. The TUI has the `/memory` command family.

The main source files for this chapter are [src/memory.rs](../src/memory.rs) (`MemoryService`, `Kind`, `WriteRequest`), [src/tool/memory.rs](../src/tool/memory.rs) (the `memory_write` schema), [src/memory/commands.rs](../src/memory/commands.rs), [src/context/memory_prefix.rs](../src/context/memory_prefix.rs), and [src/context/identity.rs](../src/context/identity.rs).

## 7. Dreaming and wiki publishing

Dreaming is ruagent's background knowledge-organizing mechanism. Memory entries are scratchpad notes taken in the middle of work. Dreaming is a background agent that cross-checks the scratchpad notes against code changes and distills them into immutable versions of the project knowledge encyclopedia, the wiki. This chapter walks through the four steps of triggering, workspace, publishing, and notification.

### 7.1 Trigger policy and inputs

Dreaming is configured per project in `projects/<key>/dream/config.toml`, with three policy levels (`DreamStrategy` in [src/memory/dream.rs](../src/memory/dream.rs)). `off` disables automatic triggering while manual triggering stays available. `notes` triggers whenever unprocessed notes exist. `notes_and_branch` additionally considers commit changes of the bound branch. The bound branch must be a local branch reference, `refs/heads/...`. HEAD, remote references, and ruagent's internal session branches are not accepted, and its real existence is verified at configuration time.

Manual triggering goes through the `dream/run` RPC. This is a local method the phone cannot reach. Automatic triggering is driven by an independent periodic loop in the daemon, scanning once every thirty minutes by default. Test environments can shorten the interval through an environment variable without changing the behavior. The trigger decision is the pure function `decide`. Its inputs include whether unprocessed notes exist, whether the bound branch head differs from the checked position recorded in the wiki, whether the last automatic run ended within the four-hour cooldown, and whether the material fingerprint matches that of the last failed or unpublished attempt. An identical fingerprint does not re-trigger. The cooldown and the fingerprint constrain automatic triggering only. Manual triggering ignores both.

The input of a run is frozen. This is a key design decision. When a run starts, the program copies the notes to be processed byte for byte into the run directory's `inputs/notes/`, copies the baseline wiki pages into `inputs/base_pages/` and prefills the candidate directory. In notes_and_branch mode it freezes the `git diff` from the last checked position to the current branch head into `inputs/source.diff`, falling back to a full `ls-tree` listing when the old OID has become invalid. All of this, together with hashes, is written into a run manifest. The dream agent reviews frozen material. The branch moving forward in the meantime does not affect this review.

### 7.2 The dream session and its workspace

Dreaming does not run inside a user session. The daemon maintains an independent Git project at `$RUAGENT_HOME/dreaming/`, carrying a `.ruagent-dreaming` marker to prevent accidentally occupying a user directory. Each source project has one persistent dream session living in this workspace. The dream session's tool table is almost identical to a normal session's, except that the memory-writing slot is `publish_wiki`. Worker configuration comes from the source project, and the query view is the source project's multi-source read-only view. When the session's model drifts, when more than half of the context is used, or when the session itself cannot be opened, the scheduler creates a blank successor session.

The dream agent has no file-writing tools, just like the normal main agent. Candidate pages in the run directory are written by dispatched workers. The dreaming workspace is itself a Git project, so workers can work in it normally. The automated division of labor in dreaming looks like this. The scheduler prepares the material and starts the turn. The dream agent has workers produce the candidate files, then calls the publish tool to verify and publish. Every step remains ordinary agent-and-worker collaboration.

Globally only one run executes at a time, guaranteed by the scheduling loop's slot. `state.running` records the in-flight run. After a daemon restart it is reconciled against the wiki version chain. A run whose version was committed is recorded as published. One without a committed version is recorded as interrupted, and the trigger flags it consumed are re-armed. If the version chain itself is corrupt and unreadable, reconciliation reaches no conclusion. The run's in-flight record stays in place and project scheduling pauses until the chain is repaired manually and reconciliation runs again. This mechanism looks at disk facts only, never at process memory.

### 7.3 publish_wiki and immutable versions

After the dream agent finishes reviewing the material and workers have written candidate pages into the run directory's `candidate/`, it calls `publish_wiki` to commit. Publishing is atomic and heavily validated ([src/tool/publish_wiki.rs](../src/tool/publish_wiki.rs)).

- Candidate pages are scanned byte by byte for secret signatures. Titles and summaries are length-limited, and sources must be fully qualified references that genuinely resolve
- `manifest_revision` must match the current manifest. A mismatch means the material was refreshed and a fresh review is required
- At publish time the program rereads the notes this run actually depends on, the processed ones plus the ones cited by candidate pages, and byte-compares them against the live files. If any of them changed after the run started, the whole publish fails, nothing is committed, the input directory and the manifest are refreshed, the revision increments by one, and the model reviews the new material and publishes again. Notes the run neither processed nor cited do not block publishing even if they changed
- The 4000-character catalog-line budget is enforced here. The global wiki's existing lines count toward it too, and exceeding it rejects the publish
- For a run that already published successfully, a retried call returns the original result. A second version is impossible

The product of a successful publish is an immutable version directory `wiki/versions/vNNNN/` containing all page files, `publish.toml` (version number, base, content hash, source run, checked branch position, one-line summary), and `consumed.toml` (the cumulative record of processed notes). The `CURRENT` file switches to the new version atomically. Old version directories are kept intact, and versions chain through the base field. The `content_version` algorithm is public and reproducible. All pages are sorted by slug, and each page is concatenated as slug bytes, NUL, page bytes, NUL, in that order. The whole sequence is hashed with SHA-256 (`wiki_content_version` in `src/memory.rs`). Anyone can recompute it from the bytes on disk and verify that the version directory matches the declaration.

```mermaid
flowchart TB
  trig["Trigger: manual dream/run or automatic policy"] --> scan["Scheduler scan with one global run slot"]
  scan --> freeze["Freeze material: inputs notes, source.diff, manifest"]
  freeze --> session["Dream session in the independent dreaming workspace"]
  session --> review["Cross-check code and scratchpad notes. Workers write candidate pages into candidate/"]
  review --> pub["publish_wiki atomic publish"]
  pub -- "a depended-on note changed" --> refresh["Nothing committed. Inputs and manifest refreshed, reviewed again"] --> review
  pub -- "success" --> version["wiki/versions/vNNNN immutable version"]
  version --> current["CURRENT switches atomically"]
  current --> notice["One-sentence notification appended at the tail of active sessions"]
```

### 7.4 How new versions are announced and what they cost

When a new wiki is published, running sessions do not re-render the memory prefix. The change enters their contexts as a persistent tail notification, a one-sentence-level wiki update summary in the form of a `[wiki]` notification. Details can be looked up through references. This design likewise serves prefix stability. The prefix stays put and new information is appended. The screenshot of a one-sentence summary in the README shows exactly this notification. A wiki update notification commits atomically with the request only at the next real send. Undo and errors leave no half-finished state behind.

Cost-wise, dreaming is a real model session and consumes main-model quota. Worker dispatches additionally consume worker quota. Manual triggering is entirely under user control, and the automatic policies sit behind two gates, the four-hour cooldown and fingerprint deduplication. Processed notes do not trigger repeated runs. Notes judged unworthy of the wiki during review can likewise be marked processed in `consumed`. `dream/status` shows each project's configuration, pending trigger flags, in-flight runs, and last results.

The wiki produced by dreaming feeds back into normal sessions. The memory prefix of a new session carries the wiki catalog lines. `read_context` can read any page through `project:<key>:wiki/<slug>`, and the sources of `memory_write` may cite wiki pages. Knowledge thereby forms a closed loop. Daytime work leaves scratchpad notes, dreaming distills them into the wiki, and new sessions start work with the wiki catalog in hand.

The main source files for this chapter are [src/memory/dream.rs](../src/memory/dream.rs) (state, policy, `decide`, workspace), [src/app_server/dream_runner.rs](../src/app_server/dream_runner.rs) (scheduling, run lifecycle, restart reconciliation), [src/tool/publish_wiki.rs](../src/tool/publish_wiki.rs), [src/memory.rs](../src/memory.rs) (`commit_wiki_version`, `wiki_content_version`, `publish_wiki_dream`), and [src/prompt/dream-sop.md](../src/prompt/dream-sop.md) (the dream working rules).

## 8. Projects, sessions, isolated branches, and local data

### 8.1 Project identity and the Git threshold

Projects are identified by their working directory. A Git project's key is the SHA-256 of the git root path text. A plain directory uses a hash with the `directory:` prefix, and the two are different projects ([src/project.rs](../src/project.rs)). If a directory is first used as a plain directory and `git init` happens afterwards, it is recognized as a new project and old sessions stay under the old identity. The correct move is reopening the project after initializing. Worker dispatch has a Git threshold. Pi, Claude, Codex, Antigravity, and Grok all require a Git project. GenericAgent and ordinary main-model sessions can work in plain directories. Grok additionally requires the repository to already have at least one commit, since it derives the baseline from `HEAD^{commit}`, and an empty repository fails at the capture-baseline step. Isolated sessions likewise require existing commits, since they are built out of HEAD.

### 8.2 The session lifecycle

Session state transitions include creation, resumption, forking, archival, and deletion. Every open session holds a file lock (`src/session/lock.rs`), preventing two hosts from writing one context at the same time. Sessions can be tagged, renamed, and archived. The CLI has the `sessions`, `rename`, `archive`, `delete`, and `tag` subcommands, and the desktop has corresponding entries. `turn/undo` supports withdrawing the most recent turn, but strict rejection conditions apply. Withdrawal is impossible if the turn completed normally, if a worker did work during the turn, if memory was written during the turn, or if the context was rewritten afterwards (`src/host/undo.rs`). The reason is simple. Withdrawal only rolls back the context files. A worker's physical changes and memory entries cannot be rolled back.

**Forking** copies a session's complete context into a new session, and the two go their own ways after the fork point. A fork has two destinations, the main directory or an isolated branch, with different baselines. When a normal session forks into an isolated branch, the isolated environment is built from the project main directory's HEAD commit at that moment. When an isolated session forks again into an isolated branch, the new environment is built from the source isolated branch's tip at that moment. The source checkout must additionally be in a consistent state, meaning the checkout exists and HEAD matches the branch tip, otherwise the fork is refused (`src/session/fork.rs`). A fresh isolated checkout contains only the committed content of that baseline. Uncommitted changes in the source checkout are not copied over. Forking into the main directory uses the existing project working directory. Normal sessions share its files and uncommitted changes among themselves, and disk side effects are mutually visible. Whichever the destination, the program makes the environment's relationship to its source explicit in the context.

The `resume_grants` of `fork.json` are frozen only in the single combination of a normal session forking into the main directory. Each grant corresponds to a worker task the source session successfully invoked, whose ownership verification passed, and which is still the unique tip (`freeze_resume_grants`). Forking into an isolated branch, and forking again from an isolated session, both leave this list empty. Worker sessions in the source checkout cannot be resumed in the new session. Open new tasks with `work_agent` when needed.

### 8.3 Isolated-branch sessions

An isolated session is a code isolation mechanism. At creation a git worktree is built from the main directory's HEAD commit into `$RUAGENT_HOME/w/<session-id>`, with branch name `ruagent/<session-id>` ([src/session/checkout.rs](../src/session/checkout.rs)). Uncommitted changes in the main directory are not carried into the isolated environment. The starting point is the committed state of the repository. The session's default working directory is this checkout, and ordinary relative-path operations land there. Pi, Claude, Codex, and Antigravity, the CurrentDirectory-mode workers, all work inside the checkout. Grok is refused in isolated sessions because its own worktree mechanism would conflict. GenericAgent works in its independent task directory as usual. In the session endnotes the program explicitly tells the model to commit its changes on the isolated branch before delivering and to keep the working tree clean, then report the branch name and the full tip OID. Merging is performed in the main-directory session following the guide at `$RUAGENT_HOME/session-merge.md`, and the merge itself is executed by a worker. After the main agent verifies the result, the user makes the final call. Deleting an isolated session cleans up the worktree, and deletion is refused while processes with unconfirmed stops exist.

The isolated branch's effect is switching the default working directory to the isolated checkout so that ordinary relative-path operations land there. Processes can still access any other paths their system permissions allow, including the main directory. Isolation is not an operating-system-level sandbox. Its value lies in default behavior and parallel experiments that do not interfere with each other. Chapter 11 covers process permissions uniformly.

### 8.4 The RUAGENT_HOME data layout

All runtime data lives under `$RUAGENT_HOME`, which defaults to `~/.ruagent`. The important parts include the following.

- `config.toml`, the user-level configuration. Project-level configuration lives in the project directory's `.ruagent/config.toml`
- `projects/<key>/`, each project's data, containing `sessions/<id>/` (context journals, events, metadata), `tasks/` (worker task records and events), `files/` (the shared plan file directory), `memory/` (project memory and wiki), and `dream/` (dreaming configuration and state)
- `memory/`, global memory and the global wiki
- `dreaming/`, the dreaming workspace, an independent Git project
- `daemon/`, socket, locks, and logs
- `browser-resources/`, browser resource lease markers
- `w/`, the worktrees of isolated sessions
- `session-merge.md` and `grok-merge.md`, merge guides maintained automatically by the program
- `notify-state.json`, the notification switch state

Inside a session directory, `context.journal` is the incremental context storage, append-style frames plus commit frames, with damaged frames classified during recovery. `events.jsonl` is the session lifecycle record, covering creation, resumption, archival, and repair facts, plus a mirror of agent events. `trace.jsonl` is the complete event trail of the agent loop. The division of labor among the three is this. The journal stores the context truth. Events store lifecycle boundaries and recovery facts. The trace stores the detailed stream of model and tool events. The context projection, meaning what is sent to the model, is computed on demand from journal state and is never written to disk.

The main source files for this chapter are [src/project.rs](../src/project.rs), [src/session/checkout.rs](../src/session/checkout.rs), [src/session/fork.rs](../src/session/fork.rs), [src/session/lock.rs](../src/session/lock.rs), [src/host/undo.rs](../src/host/undo.rs), and [src/context/journal.rs](../src/context/journal.rs).

## 9. Desktop, phone, and terminal

Three clients connect to the same daemon and see the same sessions. The event stream is the shared source of state, and the clients differ only in their projections.

**The desktop app** (Tauri 2, macOS arm64 only) is the primary client. It embeds the kernel sidecar and takes charge of the managed daemon. The managed service is registered through SMAppService. The plist, `ru.agent.daemon.plist` with Label `ru.agent.daemon` and no KeepAlive, is packaged inside the app bundle. On first launch the desktop runs a one-time install registration flow. Afterwards the "Settings → Daemon service" page can view state, start, stop, and repair the registration. A manual path also exists. The `ruagent daemon` command family prints a manual plist for the user to install into `~/Library/LaunchAgents`, with the same Label. When both paths exist, the desktop identifies ownership through launchd evidence. A manually started CLI instance is not taken over and is only used as a connection. The interface can create projects, open sessions, pick models and effort, view context occupancy with compression visualization and projection, manage memory and dreaming configuration, view the wiki, answer worker questions, and handle pairing and project authorization. The interface is bilingual in Chinese and English, and the appearance can follow the system or be set manually. Quitting the desktop by default only disconnects, and sessions keep running in the daemon. The desktop also has Mac system notification banners, provided the daemon is the managed install. A manual CLI instance has no notification identity. Banners are posted by the daemon through a one-shot poster inside the bundle. Their content is only generic templates containing no session content, and clicking jumps precisely to the corresponding session.

**The iPhone app** (SwiftUI, minimum deployment target iOS 17) connects through a Tailscale Serve reverse proxy to the daemon's loopback WebSocket. Pairing uses a one-time invitation code valid for ten minutes. The desktop's "Devices & access" page provides the pairing controls. Approval and authorization require a local connection on the Mac, and a remote device cannot approve itself. `pair/approve` is not in the remote method set, so the phone cannot approve itself. Device credentials live in the iPhone Keychain. Authorization is per device and per project, and unauthorized projects are completely invisible to the phone. On the phone you can create new sessions, with the first message sent together with the creation, send messages, switch the main model and effort, watch streaming output and worker progress, answer worker questions, view project memory in read-only mode, and stop the current turn. The phone offers no controls for closing sessions, force-exiting workers, force-exiting the daemon, accepting or rejecting proposals, or configuring dreaming. These are things only the Mac itself can do, enforced at the protocol layer through the method eligibility table. `dream/*`, `session/delete`, `worker/control`, `worker/recover`, `daemon/shutdown`, `memory/decide`, and others are all absent from the remote method set. Dropping the network or killing the app cancels nothing. Work keeps running on the Mac, and reconnecting backfills automatically. Commands whose connection dropped after sending show an unknown result. Clients never resend automatically. The user can choose to resend or give up, and resending has an explicit second confirmation.

Push notifications are an optional configuration. The daemon connects directly to APNs, and the key lives in the `[apns]` section of the user-level configuration. The content again consists of generic templates and opaque ids only. The regular scheme installs with free signing but has no push. The Push scheme needs a provisioning profile with push capability. This document was written with only source-level and configuration-level checks. No on-device builds, on-device pushes, or network-path tests were performed. The actual usability of these capabilities depends on their build and configuration prerequisites.

**The terminal TUI** is the earliest form. `ruagent` without arguments defaults to client mode. It first probes daemon reachability and falls back to standalone local mode when unreachable. If the daemon is reachable it initiates a connection. When the connection phase fails and the daemon is genuinely unreachable at that moment, it likewise falls back to local mode. Once the session phase is entered, however, later failures no longer fall back. The operation may already have been accepted by the server, and exiting with a direct error is safer than blindly starting another copy of the session locally. `--standalone` explicitly skips the daemon. Slash commands include `/model`, `/context`, `/memory`, `/worker`, `/stop`, `/undo`, `/clear`, `/theme`, `/mouse`, and others. The CLI also has non-interactive subcommands, including the `sessions` list, `search`, `fork`, `export` and `import`, `audit` and `replay`, the `worker run` smoke test, the `memory` command family, `config` for viewing effective configuration, and the `daemon` management commands. In the author's own daily use the TUI has largely been replaced by the desktop app, and the README is candid about this. It remains a maintained client though, and its PTY behavior is covered by acceptance tests.

Disconnection semantics are worth remembering separately. The point of daemon hosting is that a client connection is merely a subscription. Turns and worker tasks belong to the daemon. When the desktop, TUI, and phone are online at the same time they see the same session synchronized in real time, and a message sent from any client is visible on all of them.

The main source files for this chapter are [src/app_server/connection.rs](../src/app_server/connection.rs), [src/protocol/methods.rs](../src/protocol/methods.rs) (the method eligibility table), [src/daemon/serve.rs](../src/daemon/serve.rs), [src/notify/](../src/notify) (macOS and APNs delivery), [desktop/src-tauri/src/service.rs](../desktop/src-tauri/src/service.rs) (managed service orchestration), [desktop/](../desktop), [mobile/](../mobile), [src/tui/](../src/tui), and [NOTIFICATIONS.md](../NOTIFICATIONS.md).

## 10. Day-to-day use and configuration approach

This chapter walks through a real usage path in time order. Examples are limited to genuinely valid configuration and commands. Complete installation steps are governed by [INSTALL.md](INSTALL.md).

### 10.1 The first step after installation

The minimum bar after installation is a working main-model configuration. With a main model you can open sessions and work. Even a plain directory works, and even with zero workers configured the main agent's thinking, verification, and memory abilities are all present. Workers are added on demand. Configure whichever backends you want to use. `defaultProfile` must be set only when any profile appears in the configuration. Worker dispatch has prerequisites. The five Git backends require the project to be a Git repository, Grok additionally requires the repository to already have at least one commit, and GenericAgent is free of these restrictions. The daemon is the prerequisite for the desktop app, the phone, and the TUI's hosted mode. A standalone terminal does not need it.

The configuration skeleton. Writing the main-model section first is enough to start. The minimal shape of `$RUAGENT_HOME/config.toml` is as follows.

```toml
defaultProvider = "anthropic"
defaultModel = "<model ID>"

[providers.anthropic]
baseUrl = "https://api.anthropic.com"
api = "anthropic_messages"
apiKey = "<your key>"

[[providers.anthropic.models]]
id = "<model ID>"
name = "display name"
contextWindow = 200000
maxInputTokens = 160000
maxOutputTokens = 32000
supportedEfforts = ["low", "medium", "high"]
defaultEffort = "medium"
```

`defaultModel` and the `id` of the model entry are the same value. The capacity numbers above are format examples only. Actual values must be filled in according to the model and provider documentation you use. The three numbers must satisfy the relation that the effective input capacity equals the window minus the output budget, further capped by the input limit. Effort levels must likewise match what the model genuinely supports. Protocol validation checks only syntactic legality, meaning values inside the protocol enum without duplicates. Whether the model actually accepts them depends on the provider. To use workers, add the `[workers]` section. Copy the complete profile examples for the backends you chose from the corresponding sections of INSTALL.md and `config.example.toml`. Pi, for instance, needs the two absolute paths buildManifest and piCommand.

Configuration is strictly validated. Unknown keys reject startup outright, and errors report line numbers without content, a deliberate anti-leak design. Fields requiring absolute paths, such as a worker's command and buildManifest, must be filled as INSTALL requires. TOML does not expand `~` or `$HOME` by itself. Individual fields allow relative paths. `traceFilePath`, for example, resolves against the session's working directory. Details are governed by INSTALL.

### 10.2 Discuss, dispatch, review, deliver

The daily loop is clarifying the requirement before acting. Small tasks, such as fixing a typo, an already-located bug, or adding a configuration item, can be dispatched directly by stating the goal, background, and completion criteria. Large tasks, meaning new mechanisms, cross-module work, or hard-to-undo changes, follow the prompt-guided flow. First a worker researches and writes a plan into the project's shared plan directory, `$RUAGENT_HOME/projects/<key>/files/`. The main agent reviews the plan against the source code and has the worker revise it on resumption when needed. Implementation is authorized only after the plan passes. Human plan review is the step of the whole flow most worth spending time on.

Reviewing a delivery is more than reading its self-report. The main agent can verify code with the file tools, read the full delivery with `read_delivery`, dig through a worker's event records with `search_context` and `read_context`, and dispatch another worker for an independent review. The README author demonstrated a multi-model cross-review workflow, Claude writing the plan, Codex picking flaws, Pi implementing, Codex reviewing the result, which is valuable as a reference example. It depends on the user's own model configuration and the main model's orchestration. The system neither guarantees nor enforces this flow.

### 10.3 Session strategy

Rotating sessions often is the usage the README recommends. New sessions automatically inherit user rules, lessons, and the wiki catalog, so accumulated project knowledge is all there. Continue old topics in old sessions. Open new sessions for new features. Fork major changes into isolated branches. After forking into isolation, the session's default working directory switches to the isolated checkout and ordinary relative-path operations land there. What you receive in the end is the delivered branch and OID. Within one session the main model can be switched at any time with the context unchanged. After switching, the request bytes change, and cache behavior plus estimate calibration restart under the new configuration. This is expected behavior and needs no treatment as a malfunction.

### 10.4 Common maintenance actions

Context occupancy is directly visible on the desktop, and the TUI uses `/context`. When occupancy runs high the model itself receives budget reminders, and the user can also directly tell it to compress history. The working state, goal and todos, is visible in the context panel. Memory is viewed and managed on the desktop memory page or through the TUI's `/memory`, and phones can only view it. Dreaming is configured in the desktop's dreaming panel. `dream/run` triggers manually and `dream/status` shows state. A stuck worker can be stopped by stopping the turn. When a task lease marker becomes abnormal, use `worker/recover` to clean up, `/worker recover` in the TUI, with a corresponding operation on the desktop task details page. It verifies process state before cleaning and refuses when verification fails. The exact semantics of stopping and resuming are in the next chapter.

The main source files for this chapter are [src/config.rs](../src/config.rs), [src/app.rs](../src/app.rs), [src/prompt/delegate.md](../src/prompt/delegate.md), and [src/prompt/review.md](../src/prompt/review.md).

## 11. Reliability, permissions, and known boundaries

This chapter covers the important points organized by real risk.

**Concurrency and occupancy.** Sessions have file locks, and one session has only one host at a time. The daemon has the `daemon.lock` single-instance lock. Worker use of a project directory is coordinated by sentinel locks and lease markers. When a worker exits abnormally, its marker does not disappear by itself. The next claim must first verify that the process truly stopped. Process identity is checked with a start token, so PID reuse causes no misjudgment. When verification fails, dispatch is refused with a pointer to `worker/recover`. Browser resources serialize in the same way. These locks are single-machine semantics. `$RUAGENT_HOME` cannot be cloud-synced or shared across machines. This is a hard constraint written into the install manual.

**Stopping and exiting.** A normal stop, `turn/stop`, is cooperative. Chapter 3 gives the exact semantics. The key points are that the turn stops waiting immediately, atomic work already started runs to completion, and the replies of in-flight HTTP requests are not persisted as session facts, while requests already sent cannot be withdrawn from the provider's side. Closing a session has a normal wind-down. `session/forceExit` and `daemon/forceExit` are emergency exits. They kill only process targets whose identity can be verified, where verification means the start token matches and the process-group membership agrees. Targets that cannot be verified are recorded as unconfirmed and nothing is done to them. One limitation should be stated plainly. If the process group leader is dead while member processes remain, the group cannot be safely attributed, is classified as unverifiable, and receives no signal, so leftover processes may survive. After a force exit the daemon does not revive automatically. The plist has no KeepAlive, and this is by design. The daemon's graceful exit is the drain mechanism. After receiving SIGTERM it refuses new work and waits for in-flight work to finish. After an abnormal exit, a power loss or crash, opening a session goes through the recovery flow. Unanswered tool calls either receive Interrupted results by rule or the session refuses to open. Torn event tails are quarantined, and recovery facts are written into the event stream. Interrupted dream runs are reconciled against the wiki chain, as described earlier.

**Permission boundaries.** Worker processes are ordinary user processes, and each backend's own permission mode applies, such as Claude's permissionMode, Codex's mode, and Antigravity's optional skip-permissions flag. ruagent forwards their questions to the clients. Main-agent tools cover read-only inspection, delegation, and structured context and memory updates. They provide no general file-editing or shell-execution interface. The most dangerous physical operations all sit on the worker side, which is exactly why task briefs should be written with care. GenericAgent operates the login state of the user's real browser. Which browser the extension is installed into is the user's own decision, and both its capability and its risk come from that login state. On the remote-access side, what the phone can do is strictly limited by the protocol method table, and pairing plus authorization all require manual confirmation on the Mac itself.

**Models and user review.** Models make mistakes and deliveries exaggerate. This is a common problem of all agent systems. The mechanism ruagent offers against it is the evidence chain. Grok tasks have candidate snapshots recording real file changes. Every backend's event log can be recalled by sequence number. Every claim in a worker delivery can be checked. The prompt forbids the main agent from fabricating verification results. The prompt is only guidance though, and critical review is ultimately a human responsibility. In the README the author calls human plan review the most important step of the whole flow. This judgment deserves to be taken seriously.

**Versions and migration.** Two version numbers here are easy to confuse. The RPC protocol version, currently v8, is the wire protocol between clients and the daemon. It is checked at handshake, and mismatched clients need updating. The disk data schema is a separate one. Session metadata has a schema version, v1 for normal sessions and v2 for isolated ones. Task records and context journals each have their own versions too. A binary only serves the schemas it recognizes. `src/session/migrate.rs` is the implementation behind the CLI command `ruagent migrate --from <old-path>`, with an additional interactive `--auto`. It handles migrating sessions from an old project identity to a new one after a project directory moves. It is neither an RPC method nor a version upgrade tool. The practical upgrade and downgrade rules are written in INSTALL. After upgrading, restart the daemon before creating new isolated sessions. Before downgrading, isolated sessions must be deleted first, because schema v2 records cannot be read by old binaries.

**Platforms and verification status.** What code can statically prove and real platform verification are two different things. The only verified platform at present is macOS on Apple Silicon, and the desktop app supports arm64 only. Linux has partial code branches but no verification. Windows is unsupported because the implementation depends on flock and Unix sockets. All worker backends were verified on macOS and nowhere else. The daemon's login autostart is macOS launchd-specific. This round of writing only performed source review and ran no builds, on-device tests, or network tests. Where platform prerequisites are cited from INSTALL and mobile/README, those documents' own phrasing governs.

**Other known boundaries.** Grok's auto-updates may break private-format parsing. Codex's computer use is unavailable on macOS because of system permissions. Claude's plan mode is explicitly refused, an adapter upstream issue. Isolated sessions cannot use Grok.

The main source files for this chapter are [src/session/lock.rs](../src/session/lock.rs), [src/worker/stop.rs](../src/worker/stop.rs), [src/host/force_exit.rs](../src/host/force_exit.rs), [src/stop_gate.rs](../src/stop_gate.rs), [src/daemon/serve.rs](../src/daemon/serve.rs), [src/session.rs](../src/session.rs) (the schema constants), and [src/session/migrate.rs](../src/session/migrate.rs).

## 12. Source navigation, tests, and extension points

### 12.1 Key directory responsibilities

- `src/agent.rs` and `src/agent/` — the main agent loop, grouped tool concurrency, stop semantics
- `src/host/` — the session host, bootstrap assembling the runtime, the hub event center, undo and force_exit
- `src/context/` — the context subsystem, journal storage, compression transactions, projection, budget, queries, working state, memory prefix
- `src/tool/` — the implementations of the thirteen tools
- `src/worker/` — the worker layer, ACP transport, the six backends, task storage, candidate snapshots, directory leasing, stop verification
- `src/memory.rs` and `src/memory/` — the memory service and dreaming
- `src/app_server/` — the daemon's RPC service, method dispatch, the dream scheduler
- `src/daemon/` — the daemon lifecycle, LaunchAgent, managed installation
- `src/protocol/` — the wire types of protocol v8, exported as TypeScript for the desktop
- `src/session/` — session locks, forking, isolated checkouts, migration, deletion
- `src/model/` — the HTTP clients of the two protocols, responses and anthropic_messages
- `src/prompt/` — all prompt modules
- `src/notify/` — Mac banners and APNs
- `src/tui/`, `desktop/`, `mobile/` — the three clients
- `integrations/` — the adapters, patches, and version pins of each worker

### 12.2 Tracing one request through the source

To trace a request lifecycle end to end, this route is recommended. The entry is `run` in `src/app.rs` for the CLI path, or `src/app_server/server.rs` for the daemon path. Session assembly is `open_session_runtime` in `src/host/bootstrap.rs`. Turns are `claim_turn` in `src/host/session.rs` and `src/host/turn.rs`. The loop is `run_agent` in `src/agent.rs`. Request assembly is the runtime material in `src/context/runtime.rs` and the projection in `src/context/project.rs`. Protocol serialization is `src/model/responses.rs` and `src/model/anthropic.rs`. Tool execution is back in `src/agent/tool_group.rs` and `src/tool/`. Worker dispatch goes from `src/tool/work_agent.rs` into the matching backend in `src/worker/backend/`. The event stream is `src/host/hub.rs` and `src/event.rs`.

### 12.3 Tests

The repository's tests are mainly Rust unit tests and integration tests embedded directly in the modules, a large number of `*_tests.rs` files, plus two integration tests under `tests/`. Common commands are as follows.

```sh
cargo test                 # all unit and integration tests
cargo test --test daemon   # daemon integration tests (UDS, remote WS authentication, lifecycle)
```

The desktop has Node-side tests and browser-driven acceptance testing, `desktop/tests/` and `desktop/scripts/`. The mobile side uses SwiftPM, `cd mobile && swift test`, with the driver `swift run ruagent-driver`. The pi-acp adapter has its own build-time tests, `npm --prefix integrations/pi-acp run build:adapter`, which includes typecheck and adapter tests. Writing this document only verified that these commands exist and what they are for. No build or test execution happened in this round.

### 12.4 Extension points

Adding a new worker backend touches these surfaces. The profile enum in `src/config/workers.rs`, a new backend implementation in `src/worker/backend/` following the existing six, the `Backend` enum and the backend state slot of task records, the backend description module in `src/prompt/`, the dispatch branching in `src/tool/work_agent.rs`, and the protocol wire types. Adding a main-agent tool means implementing the `Tool` trait in `src/tool/` and registering in `build_tools`. Note that the choice of concurrency group and stop class affects loop behavior. Tool schemas share one strict JSON schema across both protocols. Adding a client means implementing a subset of protocol v8 methods starting from the `initialize` handshake. References are the eligibility table in `src/protocol/methods.rs` and the existing clients in `desktop/src-tauri/` or `mobile/Sources/`.

Changing persistence formats requires special care. This project's compatibility discipline is strict. Old files either have a migration path or are explicitly rejected. Before writing a new format, read the schema handling in `src/session.rs` and the existing handling in `src/context/journal.rs`.
