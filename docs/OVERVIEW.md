# ruagent 详细介绍——架构、设计与使用

本文档介绍 ruagent 的整体工作方式、架构、核心机制与日常使用，内容按仓库当前源码撰写。想了解产品的人可以只读前两章和各章开头，日常使用者重点读第四、九、十、十一章，准备读代码的人从第十二章进入。安装步骤与配置校验的全部细节见同目录的 [INSTALL.md](INSTALL.md)，本文不重复。

文中所有机制描述以源码为准。程序硬性强制的行为标注为强制，提示词里的指导性措辞标注为提示词指导，模型自己的选择空间标注为自主策略，这三层经常被混为一谈，分清它们才能正确理解这套系统。文内源码链接都是相对路径，不带行号锚点，行号会漂移，文件名和类型名更稳定。

## 目录

1. [ruagent 的整体工作方式](#1-ruagent-的整体工作方式)
2. [总体架构与一次请求流转](#2-总体架构与一次请求流转)
3. [主 agent 的运行机制与工具](#3-主-agent-的运行机制与工具)
4. [六种 worker 与多 agent 协作](#4-六种-worker-与多-agent-协作)
5. [Context 自主分段压缩](#5-context-自主分段压缩)
6. [永久记忆与知识积累](#6-永久记忆与知识积累)
7. [做梦与 wiki 发布](#7-做梦与-wiki-发布)
8. [项目、会话、隔离分支与本地数据](#8-项目会话隔离分支与本地数据)
9. [桌面、手机与终端](#9-桌面手机与终端)
10. [日常使用与配置思路](#10-日常使用与配置思路)
11. [可靠性、权限与已知边界](#11-可靠性权限与已知边界)
12. [源码导航、测试与扩展入口](#12-源码导航测试与扩展入口)

## 1. ruagent 的整体工作方式

ruagent 是一个个人多后端 agent 运行时，用 Rust 写成。它围绕四件事构建，多 agent 协作自主编排、context 自主分段压缩、永久记忆、做梦（dreaming）。理解它的第一步是分清系统里的三类角色，以及每一类角色手里实际握着什么。

**用户（开发者）**只负责提需求、定方向、拍板。重要的判断点，例如方案取舍、范围变更、授权不明的操作，按设计应该回到用户面前。系统提示词里明确要求主 agent 在这些时刻停下来问，不要替用户决定（见 `src/prompt/agent.md`）。

**主 agent** 是用户直接对话的对象，由用户配置的主模型驱动。主模型服务需要支持 Responses 或 Anthropic Messages 协议，具体能力与选项（上下文窗口、effort 档位、思考配置）以服务商的实际实现为准，配置里怎么写不代表服务商就认。主 agent 的上下文是会话的主线，它自己不写代码、不跑命令，工具表里甚至没有编辑文件和执行命令这两个工具。它的职责是理解需求、拆解任务、派发给 worker、验收交付、维护记忆和自己的上下文。一个刻意的设计是，主 agent 的 read/list/search 文件工具只用于核查，真正的执行层循环（读改跑测）全部发生在 worker 那边。

**worker** 是用户机器上已经装好的各家 coding agent，按后端分六种，Claude Code、Codex、Pi、Grok、GenericAgent、Antigravity，统一通过 ACP（Agent Client Protocol）接入。每个 worker 任务是一次真实的派发，worker 在自己的会话里用自己的工具循环干活，干完把精炼交付（delivery）带回主 agent 的上下文。主 agent 与 worker 的上下文天然分离，worker 跑几百次工具调用，回到主线里的只有一份交付和可回查的事件记录。

主模型与 worker 模型是两套完全独立的配置。主模型走 `config.toml` 里的 API key 直连服务商，worker 走各家 CLI 自己的登录态，互不影响。主模型可以在同一会话里随时切换，ruagent 自己维护了一份协议无关的内部消息格式，发请求时再组装成目标协议的格式，切换模型不换上下文。worker 侧也一样，哪个后端干活由每个任务的 `worker_profile` 决定，与主模型无关。

围绕这套角色，系统有四个基本概念。**项目**是一个工作目录，Git 仓库按 git 根路径哈希识别，普通目录按目录路径哈希识别，二者是不同的项目身份。**会话**是项目下的一条对话主线，有自己的上下文存储、事件日志和锁。**回合（turn）**是一次用户输入到主 agent 最终回答的完整往返，中间可能包含很多个模型步骤。**任务（task）**是一次 worker 派发，有自己的记录、事件日志和交付。

典型的一轮协作长这样。用户说想法，主 agent 先讨论清楚需求，大任务先派 worker 写方案到计划文件，用户或主 agent 审过方案后再授权实现，worker 实现并自测，主 agent 验收交付，不满意就在同一个 worker 会话里续接修正，最后向用户交付结论、证据和遗留问题。这个流程的大部分是提示词指导（`src/prompt/agent.md`、`src/prompt/delegate.md`），模型自主决定什么时候照做什么时候变通。程序强制的部分是另一层，例如非 Git 项目派不出大部分 worker、压缩区间的边界校验、worker 目录占用锁。多模型分工，比如让 Claude 出方案、Codex 挑刺、Pi 写实现、Codex 再审一遍，是 README 作者演示的一种可选使用方式，系统不硬编码这个流程，也不保证每个任务自动经过交叉审查。

本章涉及的主要源码有 [src/prompt/agent.md](../src/prompt/agent.md)、[src/prompt/delegate.md](../src/prompt/delegate.md)、[src/project.rs](../src/project.rs)（`ProjectIdentity`）。

## 2. 总体架构与一次请求流转

ruagent 的进程结构分三层。最里面是 **Rust 内核**，同一个代码库既编译出 CLI/TUI 二进制，也作为 sidecar 嵌进桌面应用。内核里 `SessionHost` 是一个会话的运行时，持有模型客户端、工具表、上下文运行时、worker 派发器和事件中枢。中间是 **daemon**，一个用户级后台进程，通过 Unix socket（`$RUAGENT_HOME/daemon/daemon.sock`）接受本地连接，可选地开一个只绑回环的 WebSocket 端口给手机用。daemon 托管所有会话，客户端断开不取消任何任务，内部跑一个 **app-server**，用 JSON-RPC 风格的协议（当前版本 v8）对外提供全部会话、worker、记忆、做梦操作。最外面是三个客户端，Tauri 桌面端（macOS arm64）、SwiftUI iPhone 端、终端 TUI。

宿主关系要分清。在 daemon 模式下，每个打开的会话有一个 SessionHost 实例，桌面、手机、TUI 这些客户端连接操作的都是同一个宿主对象，看到的是同一份事件流的不同投影。做梦调度器同样在 daemon 里工作，它管理的做梦会话也是 daemon 托管的会话，有各自的宿主。TUI 还有一种 standalone 模式（`ruagent --standalone` 或 daemon 不可达时的本地回退），这个模式完全绕过 daemon，在终端进程内部为会话创建一个独立的 SessionHost，功能相同但没有托管，终端退出会话就停。做梦会话的宿主活在 daemon 内，跟普通会话一样受 daemon 托管。

```mermaid
flowchart TB
  user["用户"] --> desktop["桌面端 Tauri"]
  user --> tui["终端 TUI"]
  user --> iphone["iPhone SwiftUI"]
  desktop -- "Unix socket JSON-RPC v8" --> daemon["daemon 托管中心"]
  iphone -- "Tailscale Serve 反代到回环 WebSocket" --> daemon
  tui -- "client 模式 Unix socket" --> daemon
  tui -- "standalone 模式 进程内直连" --> local["独立 SessionHost 终端进程内"]
  daemon --> host["SessionHost 每会话一个"]
  daemon --> dreamhost["做梦会话宿主"]
  host --> ctx["ContextRuntime 上下文存储与投影"]
  host --> runner["WorkAgentRunner worker 派发"]
  host -- "HTTP Responses 或 Anthropic Messages" --> llm["主模型服务商"]
  runner -- "ACP stdio JSON-RPC" --> backends["worker 后端进程"]
  ctx --> disk["$RUAGENT_HOME 本地持久化"]
  runner --> disk
  local --> disk
```

主 agent 的模型调用和 worker 的执行是两条完全不同的路径。主模型走 HTTP，内核把内部消息格式组装成 Responses 或 Anthropic Messages 的请求发给服务商，流式收回。worker 走 ACP，内核为每个任务起一个后端进程（或适配器进程），以 stdio JSON-RPC 通信，权限提问、取消、续接都走这条通道。

一次用户消息的完整流转大致如下。用户在任一客户端输入，`turn/start` 到达宿主，宿主认领回合。内核先把记忆前缀、工作状态、预算行等运行时材料和投影后的历史组装成请求，发给主模型。模型流式输出经客户端实时渲染。如果模型回复的是工具调用，内核按并发分组执行（只读工具最多四个并发，派发类工具同组并发），把结果持久化进上下文后再发下一轮请求。如此循环，直到模型给出最终回答，回合关闭。

```mermaid
sequenceDiagram
  participant U as 客户端
  participant H as SessionHost
  participant C as ContextRuntime
  participant M as 主模型
  participant W as worker
  U->>H: turn/start 用户消息
  H->>C: 组装请求（记忆前缀加投影历史加工作状态）
  H->>M: HTTP 流式请求
  M-->>H: 工具调用 work_agent
  H->>W: ACP 派发任务
  W-->>H: 交付与事件
  H->>C: 持久化工具结果
  H->>M: 下一轮请求
  M-->>H: 最终回答
  H->>C: 关闭协议回合
  H-->>U: 事件流投影渲染
```

事件在这里分成几股，各有各的去处。上下文内容本身（消息、压缩块、工作状态）写进会话目录的 `context.journal`。agent 循环的事件（步骤、工具、模型应答）写进 `trace.jsonl`，同时镜像一份进 `events.jsonl`。`events.jsonl` 里另有会话生命周期记录（创建、恢复、归档、恢复修复事实），崩溃恢复按它判定。worker 的事件在派发层先按序持久化进任务记录，再经通道进入宿主。实时的一面是 `EventHub`，它给持久化的事件分配序号、按广播通道发给所有订阅客户端，广播不阻塞，跟不上的客户端收到 Lagged 标记后重新附着。对 agent 事件而言，写入 trace 先于向 hub 发布，worker 事件则是先落任务记录再进 hub，这两股顺序都有代码保证。hub 的广播本身不等待落盘，慢客户端也不会拖住回合。还有一点，每条真实用户消息前面会带上时间标记（形如 `〔2026-12-07 周一 13:14〕`），这是程序强制附加的（`src/context/clock.rs` 的 `user_marker`）。

本章涉及的主要源码有 [src/host/session.rs](../src/host/session.rs)（`SessionHost`）、[src/host/hub.rs](../src/host/hub.rs)（`EventHub`、`HostSink`）、[src/host/worker_events.rs](../src/host/worker_events.rs)、[src/event.rs](../src/event.rs)（`JsonlEventSink`）、[src/daemon/serve.rs](../src/daemon/serve.rs)、[src/app_server/server.rs](../src/app_server/server.rs)、[src/protocol.rs](../src/protocol.rs)（`PROTOCOL_VERSION`）、[src/agent.rs](../src/agent.rs)（`run_agent`）。

## 3. 主 agent 的运行机制与工具

主 agent 的循环在 `run_agent`（[src/agent.rs](../src/agent.rs)）。一个回合从 `TurnStarted` 开始，每一步先检查停止门（stop gate），然后把待发输入交给模型。模型输出有四种形态，最终回答（回合完成）、旁白（commentary，继续）、拒绝（回合结束）、工具调用（执行后继续）。单回合步数上限默认 999（`maxAgentSteps` 可调），单次模型请求超时默认 600 秒，worker 任务上限默认 6 小时，这三个旋钮都在配置里。

工具调用的并发按分组进行。同一响应里连续的同组调用编成一组，组内并发执行，结果按调用顺序写回。只读组的成员最多四个一组（`MAX_READ_GROUP`），派发组（`work_agent`/`resume_work_agent`）也是同组并发，写类工具和未知工具永远单独成行。停止语义按工具分类，原子类（写操作、派发）一旦开始必须跑完，可放弃类（只读）在用户停止时与停止门竞速，门先赢就把底层任务遗弃在后台，它在下一个协作检查点自行退出。

当前注册的工具一共十三个，定义在 `build_tools`（[src/host/bootstrap.rs](../src/host/bootstrap.rs)）。按职责分类如下。

**核查文件**（只读，并发组 ReadOnly，停止时可放弃）

- `file_read` 按页读 UTF-8 文本，带行号和截断标记
- `list_files` 浏览目录，尊重 ignore 规则
- `search_files` 用正则搜索文件内容

**委派与续接**（并发组 Delegation）

- `work_agent` 派发新任务给指定 worker profile
- `resume_work_agent` 续接一个已验证的 worker 会话

**上下文管理**

- `compress_context` 压缩一个或多个收束区间（第五章详解）
- `context_status` 读取上次发送与下次预览的占用、缓存、分区统计
- `working_state_update` 更新工作状态（goal、notes、todos）

**历史与记忆回查**（只读，ReadOnly 组）

- `context_outline` 按作用域列出记录的身份与预览
- `search_context` 全文搜索历史、任务或记忆
- `read_context` 按引用精确读回记录原文
- `read_delivery` 读取任务交付的 summary/final_message/delivery 字段

**记忆写入**

- `memory_write` 创建、更新或作废一条记忆条目（第六章详解）

做梦会话与普通会话的工具表几乎相同，唯一的差别在记忆写入槽位，做梦会话的 `memory_write` 被替换成 `publish_wiki`（第七章）。也就是说主 agent 没有写文件和执行命令的工具，这是刻意的，`src/prompt/agent.md` 开篇就告诉模型这一点。执行层的能力全部由 worker 的原生循环承担。

提示词分几层组装。核心层是 `agent.md`（身份与铁律）、`delegate.md`（派发规范）、`review.md`（验收）、`keeping.md`（记忆习惯）、`communication.md`（表达），能力层按已配置或历史用过的后端拼接 `grok.md`、`pi.md`、`ga.md`、`claude.md`、`codex.md`、`antigravity.md` 六个模块，做梦会话再加 `dream.md`（`src/prompt.rs` 的 `agent_bundle`）。每次请求的请求清单（manifest）记录的是完整模型配置的身份哈希（provider、endpoint、模型、协议、窗口、effort 等字段的联合摘要，`src/model.rs` 的 `model_config_identity`），配置变化时这个身份变化，缓存比例之类的同配置比较随之失效。系统提示词本身的字节不单独进哈希，提示词变化会改变请求字节从而现实地影响缓存，但程序没有一层专门的「提示词失效检测」。用户规则与 accepted lessons 由程序自动附加给 worker，不需要主 agent 抄写。

停止的准确语义值得单独讲，因为它经常被误解。`turn/stop` 到达后，停止门被标记，未开始的工具调用全部以 StoppedByUser 的成型错误结果写进上下文（工具对子必须闭合，这是协议完整性的要求）。已经开始的原子类工具跑完并正常写结果。可放弃的只读调用与停止门竞速，门先赢则调用标记为遗弃，迟到的真实输出被丢弃，写进上下文的是一个表示停止的错误载荷，后台任务退出前会话的遗弃槽位一直被占着。在飞的模型 HTTP 请求同样与停止门竞速（`src/agent.rs` 的 dispatch/select），门先赢时回合立即结束等待，未提交的应答不作为成功记录持久化。需要坦白的是，已经发给服务商的请求本身无法撤回，网络传输和服务商计费按服务商侧的事实发生，ruagent 能承诺的只是不把这次应答当作会话事实写进上下文、不再等待它。手动停止的回合不会产生系统通知，自己的动作不是新闻。

本章涉及的主要源码有 [src/agent.rs](../src/agent.rs)、[src/agent/tool_group.rs](../src/agent/tool_group.rs)、[src/host/bootstrap.rs](../src/host/bootstrap.rs)（`build_tools`）、[src/tool.rs](../src/tool.rs)（`ConcurrencyGroup`、`StopClass`、`MAX_READ_GROUP`）、[src/prompt.rs](../src/prompt.rs)。

## 4. 六种 worker 与多 agent 协作

ruagent 原生接入六种 worker 后端，统一走 ACP。原生接入的意思是各家用各家的工具、自己的循环、自己的模型，ruagent 不重写它们的执行层，只提供任务边界、事件持久化、权限转发、取消与进程清理。六种后端的差异很大，准确认识它们比记住共性更重要。

| 后端 | 接入方式 | 版本与校验 | 工作目录 | 登录与配置 |
| --- | --- | --- | --- | --- |
| Pi | 打补丁的 pi-acp 适配器加本地 Pi CLI | 适配器构建产物与支撑文件按 build manifest 的 SHA-256 逐项核对，上游 Pi 版本记录在案 | 会话当前检出目录 | Pi 自己的认证、模型、skills 全在 Pi 配置里 |
| Claude Code | claude-agent-acp 适配器 | 初始化时核对适配器自报的 name 和 version，不符拒绝 | 会话当前检出目录 | 复用机器上 Claude Code 的登录与设置 |
| Codex | codex-acp 适配器 | 同 Claude，初始化核对适配器自报的 name 和 version | 会话当前检出目录 | codexHome 可共享现有 home 或专用目录，用户自选 |
| Grok | grok CLI 直接以 ACP 启动 | 严格核对其私有字段格式，验证时用的 1.0.92 | 每个任务自建的 git worktree | grok CLI 自行安装认证，注意它自动更新 |
| GenericAgent | 兼容版 GA ACP 前端加 TMWD 浏览器扩展 | compatibility 0.2.0，扩展 2.2.0 | 独立任务目录，不占检出 | 用户浏览器登录态加 GA 模型凭据 |
| Antigravity | 官方 agy CLI 的 `agy acp` 子命令 | 验证过 1.5.15 | 会话当前检出目录 | 复用用户已有登录，ruagent 不代跑认证 |

几个校验的边界要说准。Pi 的产物哈希核对发生在每次派发加载 build manifest 时（`src/config/workers.rs` 的 `AdapterBuild::load`），npm 依赖的完整性是安装构建阶段的事，运行期不重新验证。Claude 和 Codex 的核对只看 ACP initialize 回包里适配器自报的名字与版本，没有产物哈希这一层。Grok 会自己自动更新，更新后私有字段格式若变化，任务会在严格解析处失败，只能等适配跟上，这是安装手册写明的边界。

**目录占用与并发规则**是理解多 worker 协作的关键。「会话当前检出目录」指会话自己的工作目录，普通会话就是项目主目录，隔离会话是它的 worktree（第八章）。Pi、Claude、Codex、Antigravity 四家在这个检出目录里工作（CurrentDirectory 模式），同一检出同一时刻只有一个这类任务，占用由 `direct-worker.lock` 哨兵锁和占用标记协调（[src/worker/checkout.rs](../src/worker/checkout.rs)）。Grok 不占检出目录，它为每个任务从基线建一个 git worktree（Worktree 模式），多个 Grok 任务可以并行。隔离会话里 Grok 被拒绝，它自己的 worktree 与隔离检出冲突。GenericAgent 也不占检出目录，它在独立的任务目录（`tasks/<task_id>.artifacts`）工作（TaskDirectory 模式），但浏览器资源按 `browserResource` 串行，同一个浏览器同一时刻只服务一个 GA 任务，租用协调在 `$RUAGENT_HOME/browser-resources/`（[src/worker/backend/generic.rs](../src/worker/backend/generic.rs) 的 `BrowserLease`）。同一响应里多个 `work_agent` 调用可以并发派发，能不能真正并行取决于上面的占用规则。

Grok 的基线与候选机制值得单独说。派发时程序捕获一个内部快照提交作为基线，以 HEAD 为父、用临时索引按 Git 跟踪与忽略规则收集派发时刻的工作区状态（包括未提交且可纳入快照的改动），存在 `refs/ruagent/baselines/` 下（[src/worker/candidate.rs](../src/worker/candidate.rs) 的 `capture_baseline`），Grok 的 worktree 从这个基线建出来。任务结束后，程序在同一个 worktree 再捕获一次快照，产出候选提交（candidate）、变更文件清单、补丁文件，全部记录在任务里，什么都不自动合入，合入由项目目录会话里的 worker 按 `$RUAGENT_HOME/grok-merge.md` 指引执行。这套快照机制只适用于 Worktree 模式的任务，也就是 Grok。Pi、Claude、Codex、Antigravity 的 CurrentDirectory 任务没有基线和候选快照，它们的任务记录里候选状态是 NotApplicable，核对这类 worker 改了什么要靠它们自己的交付说明、事件记录和 Git 状态。worktree 提供的是代码目录隔离，让并行实验互不踩踏，worker 进程本身的系统权限不变，第十一章还会回到这个话题。

**任务的生命周期**对主 agent 暴露为两个工具。`work_agent` 开新任务，需要自包含的任务简报，worker 看不到主会话的任何内容。`resume_work_agent` 续接既有 worker 会话，用于修正和继续。后端的能力差异按代码核实如下。

| 能力 | Pi | Claude | Codex | Grok | GenericAgent | Antigravity |
| --- | --- | --- | --- | --- | --- | --- |
| 终态续接（`resume_work_agent`） | 支持 | 支持 | 支持 | 支持 | 不支持 | 支持 |
| 运行中追加指令（steer/followUp） | 支持 | 不支持 | 不支持 | 不支持 | 不支持 | 不支持 |
| 权限提问与回答转发 | 支持 | 支持 | 支持 | 意外请求直接拒绝 | 支持 | 支持 |

续接的前提条件严格，任务记录必须处于可续接的终态、绑定未失效、清理已证实（`src/worker/task.rs` 的 `validate_resume_source`）。GenericAgent 任务间不保留会话，延续工作靠新任务引用旧任务的 notes 文件。运行中追加指令目前只有 Pi 实现，其余后端收到这类控制会明确提示不支持。取消方面各家都有对应的协议路径，取消的确认以后端原生回包为准，没有证实的取消不按取消记录。权限交互一行需要解释，Pi、Claude、Codex、GenericAgent、Antigravity 把后端发出的权限提问转发到客户端，用户在桌面、TUI 或手机上回答（`worker/answer` 在远程方法集里），主 agent 侧也能看到提问事件，各家 CLI 自己的原生批准规则（权限模式、yolo 类旗标）各不相同，ruagent 不统一它们。Grok 是特例，它以 yoloMode 运行、工具批准发生在 Grok 内部，ruagent 把意外出现的 `session/request_permission` 直接按 cancelled 应答拒绝（`src/worker/backend/grok.rs`），这个请求不会到达任何客户端。

派发时程序会自动给 worker 附上适用的用户规则与 accepted lessons。规则内容按后端过滤，哈希记录在任务里，续接时如果规则变了会重新投递完整规则，没变就不重复发送（`src/prompt.rs` 的 `rules_delivery`）。Claude Code 和 Codex 把指令作为系统提示词，其余后端放在首条消息里。

任务的产出分三层。交付（delivery）回到主 agent 上下文成为工具结果，事件日志按编号持久化在任务记录里可供 `search_context`/`read_context` 回查，Grok 任务另有候选快照记录文件级改动。`read_delivery` 可以按字段读回交付全文。任务简报里该写什么，提示词有明确要求（目标与动机、路径与符号、已知事实与决定、既往尝试、完成标准），这一层只是指导，质量取决于主模型的遵循程度。

本章涉及的主要源码有 [src/tool/work_agent.rs](../src/tool/work_agent.rs)、[src/worker/candidate.rs](../src/worker/candidate.rs)、[src/worker/checkout.rs](../src/worker/checkout.rs)、[src/worker/acp.rs](../src/worker/acp.rs)、[src/worker/backend/](../src/worker/backend)（六个后端各自的目录）、[integrations/](../integrations)（适配器与补丁）、[src/config/workers.rs](../src/config/workers.rs)。

## 5. Context 自主分段压缩

这是 ruagent 最重要的机制，逐层讲清楚。

### 5.1 原始层与投影层

会话的每一条消息持久化在本地（增量日志 `context.journal`，旧格式是整体 `context.json`），分配一个稳定的引用编号 `m00001`、`m00002` 这样递增（[src/context/refs.rs](../src/context/refs.rs) 的 `MessageRef`）。压缩块也有编号，形如 `b00001`。

发给模型的内容是投影层。投影规则在 [src/context/project.rs](../src/context/project.rs)，遍历原始消息，凡是被某个活跃压缩块覆盖的消息整块隐藏，在该块的第一条消息位置插入一条摘要记录。摘要记录以 user 角色出现，内容是压缩块的结构化摘要。压缩操作本身只增加压缩块记录、改变投影，不改写或删除原始消息，原文随时可按编号读回。需要说明，这个「原始层不变」只针对压缩操作，用户主动执行的 `/clear`、undo、删除会话会按各自的语义改动数据，系统没有「消息一旦写入永不销毁」这种全局承诺。

```mermaid
flowchart LR
  subgraph raw["原始层 压缩不改写"]
    m1["m00001 用户消息"]
    m2["m00011 至 m00099 工作过程"]
    m3["m00100 以后 当前工作"]
  end
  subgraph proj["投影层 发给模型的内容"]
    s1["m00001 用户消息"]
    b1["b00001 摘要块 覆盖 m00011 至 m00099"]
    s3["m00100 以后 原文保留"]
  end
  raw -- "压缩只是改变投影" --> proj
  m2 -. "随时可按编号读回 追加在尾部" .-> s3
```

### 5.2 自主选段与边界校验

压缩决策分两层。常规情况下选段的权力完全在模型手里，`compress_context` 工具接受一个 `ranges` 数组，一次调用可以压多个区间，每个区间给出 `start_ref`、`end_ref`、`topic` 和四段结构化内容。模型自己判断哪些区间已经收束、继续留在上下文里收益很低。程序则用一整组硬校验守住边界（[src/context/transaction.rs](../src/context/transaction.rs) 的 `apply_ranges`）。

- 区间必须连续且方向正确，引用的 ref 必须存在
- 区间终点必须在当前响应组开始之前，压缩不能吃掉正在进行的这一轮
- 最新一条真实用户消息不能被压缩，用户原话是一等公民
- 区间不能劈开工具调用与结果的对子，不能劈开一个响应组（同一次模型响应的推理与工具项是不可分的协议单元）
- 与已有活跃压缩块相交时，必须完整覆盖它（旧块随之失效），不能半包半露
- 多个区间之间不能重叠
- `topic` 不能为空，`state` 至少要有一条非空内容

校验失败时什么都不会提交，错误里逐个列出每个 `ranges[i]` 的问题。对可修复的边界问题，错误还会附带补全建议的 start_ref/end_ref，这个建议由 `complete_range` 的不动点算法算出，把劈开的对子、半包的组和块向外补到闭合为止。建议只是建议，提交从不静默扩界。

另一层是预算强制。当占用高到一次完整请求装不下时，程序不再等待模型主动压缩，改发受限请求，只带 `compress_context` 和 `context_outline` 两个维护工具，模型必须先用压缩把占用降下来（`src/context/request_budget.rs`）。预算行从占用率进入预警区（80%）起就随请求出现，高压区（90% 以上）提示更强烈，受限请求是最后的强制手段。所以准确的说法是，选段是模型的，压缩义务在超预算时是程序的。

### 5.3 结构化摘要与工作状态

每个区间的摘要按固定结构组织。`state` 写当前成立的事实与验证到哪一步，`decisions` 写仍然约束后续工作的决定及理由，`constraints` 写仍生效的用户要求且每条带 m 引用，`refs` 写回查锚点。提交后这些段落渲染成 Markdown 存进压缩块，尾部机械地附上两行事实，本区间归档的用户消息引用和委派任务 id（`render_summary`）。

下一步做什么明确不写进摘要。开发是线性递增的，历史摘要里的下一步容易过时甚至前后打架。取而代之的是一小块独立的工作状态，`working_state_update` 维护 goal、notes、todos 三样，随时更新，goal 加 notes 有 2048 token 与 16 KiB 的预算上限（[src/context/working_state.rs](../src/context/working_state.rs)）。工作状态独立于消息流，不参与压缩，它让当前目标与待办独立于历史摘要持续更新，模型仍需正确维护和遵循这些状态。

### 5.4 用户原话归档与回查

压缩块覆盖范围内的真实用户消息被归档，它们的引用列在摘要尾部，正文不再逐字出现在投影里，但随时可用 `read_context` 按引用读回原文。读回是普通工具结果，追加在上下文尾部，不改写前序内容。系统不提供解压缩操作，把压缩块取消再重压既有挤爆上下文的风险，收益也低，被压缩的历史对当下工作贡献率本来就低，真需要细节按编号读回就够了。

回查的工具族有四个。`search_context` 全文搜索，支持词项或正则、过滤与排序，覆盖会话、项目各会话、任务、记忆四种作用域。`context_outline` 列出记录身份与预览，可以按区间、压缩块、用户回合裁剪。`read_context` 精确读单条记录、区间、压缩块或调用对，支持分页、JSON 指针和行窗口。`read_delivery` 读任务交付字段。查询结果有预算限制，同组并发的只读调用共享剩余结果预算，防止一轮把上下文又塞爆。

### 5.5 预算、占用与缓存

占用估算是一种明确标注为估算的本地方法（UTF-8 JSON 字节数除以三，`src/context/budget.rs`），与真实 tokenizer 无关。每次请求的用量（usage）被记录下来，最新一次有效样本的 actual/local 比率会校准下一次估算（`usageCalibration` 默认开启，样本随会话持久化，最多留 20 个）。占用率的计算是估算加误差余量再除以有效容量，容量取 `min(contextWindow − maxOutputTokens, maxInputTokens)`。

缓存方面，ruagent 的设计取向是前缀稳定。记忆快照前缀在第一次真实发送时冻结，之后的变化以尾部通知形式追加。读回历史也是追加在尾部。压缩本身会改写中间段，压缩之后的请求字节与前次不同，缓存命中如何变化取决于服务商的缓存语义，系统不承诺任何命中率。提供商回报的 cached_read/cached_created 会记录在请求清单里，`context_status` 可以读到上次请求的缓存读取比例。跨模型切换、压缩提交、提示词变化都会改变请求字节，追加式读回的作用是减少无谓的前缀变动。

README 动图里出现的占用数字（91.7% 降到 16.4%）是演示动画中的示例数值，用来说明机制效果，不代表任何测量基准或承诺。

本章涉及的主要源码有 [src/context/compress.rs](../src/context/compress.rs)、[src/context/transaction.rs](../src/context/transaction.rs)、[src/context/project.rs](../src/context/project.rs)、[src/context/refs.rs](../src/context/refs.rs)、[src/context/working_state.rs](../src/context/working_state.rs)、[src/context/request_budget.rs](../src/context/request_budget.rs)、[src/context/journal.rs](../src/context/journal.rs)、[src/tool/compress_context.rs](../src/tool/compress_context.rs)、[src/tool/context_query.rs](../src/tool/context_query.rs)。

## 6. 永久记忆与知识积累

README 里有句话点出了记忆系统的设计动机，模型能力是租来的，项目积累留在自己手里。ruagent 的记忆全部落在本地文件里，Markdown 条目加 TOML 头，可以直接查看，没有数据库和向量索引。条目的日常维护建议走 `memory_write` 和用户的管理入口，直接手改文件时需要自己保证 TOML 头与哈希语义不出错。已经发布的 wiki 版本目录不要直接改动，版本声明了内容哈希，改动会让目录与声明不再一致。

### 6.1 作用域与类型

记忆分两个作用域。全局记忆在 `$RUAGENT_HOME/memory/`，跨项目生效。项目记忆在 `$RUAGENT_HOME/projects/<key>/memory/`，只属于这个项目。

条目类型按当前写入逻辑严格受限，这一点特别容易被旧文档误导。`memory_write` 的 schema 里 `kind` 只接受三个值（[src/tool/memory.rs](../src/tool/memory.rs)）。

- **note** 随手记，日常唯一高频写入的类型，只在项目作用域，只需要标题和正文，sources 可选
- **user_rule** 用户规则，只能创建不能由模型修改，必须引用用户原话，quote 必须是某条真实用户消息的精确子串，程序强制校验（`src/memory.rs` 写路径里的 quote 校验）
- **proposal** 提案，主 agent 提出的改进建议，必须带 audience、backends、evidence

历史上的类型还有 lesson、fact、procedure 三种，它们的现状各不相同。lesson 不能由模型直接写，唯一的产生方式是用户接受 proposal，接受这个动作由程序自动生成一条 lesson。fact 和 procedure 已经归档只读，老文件还在磁盘上，按精确引用仍能读，写入会被拒绝并提示改写 note。这个收缩是实际使用中得到的教训驱动的，模型倾向于不停追加，状态维护越来越乱，分层越细越明显。

条目的生命周期是创建、更新、作废。更新和作废需要 `expected_hash` 乐观锁，哈希来自上次写入结果或用 `read_context` 读回，不匹配则整写拒绝并报冲突。模型不能修改已存在的 user_rule 和 lesson，这两类的作废和提案裁决只有用户能做。用户侧入口有两类，TUI 的 `/memory` 命令族和桌面端记忆页里的操作，底层走 `memory/revoke` 和 `memory/decide` 两个本地方法（不在远程方法集里，手机无法调用，详见第九章）。每次写入还会记录创建会话 id。写入前程序会扫描密钥特征，命中 SecretDetected 直接拒绝，且不回显该值。

### 6.2 引用体系

记忆条目的 sources、evidence、quote_ref 都必须是类型化引用，自由文本在这里不合法。合法形态包括本会话消息 `m00001`、跨会话消息 `s<uuid>/m00001`、任务交付 `t<id>/delivery` 与事件 `t<id>/events#<n>`、记忆条目 `global:<id>` 或 `project:<key>:<id>`、wiki 页 `project:<key>:wiki/<slug>`（[src/context/identity.rs](../src/context/identity.rs) 的 `ObjectRef`）。写入时程序逐条解析并验证它们真实可解析，裸 `m` 引用会被改写成会话限定形式，保证以后的会话里依然可解。解析失败的引用直接拒写。

### 6.3 会话前缀与新会话继承

每个新会话的第一次请求会冻结一份记忆前缀，内容包括全部生效的 user_rule、accepted lessons 和两个作用域 wiki 的目录行（listed 页面一行一条）。前缀冻结后不再重渲染，之后的变化以持久的尾部通知形式追加进来（[src/context/memory_prefix.rs](../src/context/memory_prefix.rs)），前缀字节因此稳定。wiki 目录行有一个 4000 字符的总预算，项目作用域和全局作用域的 listed 行共享这个额度，发布时超出会被拒绝（`src/tool/publish_wiki.rs` 里的核对逻辑）。

新会话因此自动继承项目积累，用户规则、教训、wiki 目录都在开场。旧会话的过程细节随时可跨会话搜索读回，开新会话的成本低，这也是 README 建议勤换会话的原因之一。

用户查看记忆很直接，所有条目是 Markdown 文件加 TOML 头，按类型分目录存放（`notes/`、`user-rules/`、`lessons/`、`proposals/` 等），wiki 在 `wiki/versions/vNNNN/` 下，`CURRENT` 文件指向当前版本。桌面端有完整的记忆管理页，手机端有只读的项目记忆面板（可以查看和搜索，不能接受或作废），TUI 有 `/memory` 命令族。

本章涉及的主要源码有 [src/memory.rs](../src/memory.rs)（`MemoryService`、`Kind`、`WriteRequest`）、[src/tool/memory.rs](../src/tool/memory.rs)（`memory_write` schema）、[src/memory/commands.rs](../src/memory/commands.rs)、[src/context/memory_prefix.rs](../src/context/memory_prefix.rs)、[src/context/identity.rs](../src/context/identity.rs)。

## 7. 做梦与 wiki 发布

做梦（dreaming）是 ruagent 的后台知识整理机制。记忆条目是工作过程中的随手记，做梦则是一个后台 agent，把随手记和代码变动核查一遍，蒸馏成项目知识百科（wiki）的不可变版本。这一章按触发、工作区、发布、通知四步讲。

### 7.1 触发策略与输入

做梦按项目配置，配置在 `projects/<key>/dream/config.toml`，策略有三档（[src/memory/dream.rs](../src/memory/dream.rs) 的 `DreamStrategy`）。`off` 关闭自动触发（手动触发仍然可用），`notes` 有未消化的 note 就触发，`notes_and_branch` 再加上绑定分支的提交变化。绑定的分支必须是本地分支引用（`refs/heads/...`），不能是 HEAD、远程引用或 ruagent 内部会话分支，配置时就验证它真实存在。

手动触发走 `dream/run` RPC，这是一个本地方法，手机碰不到。自动触发由 daemon 里一个独立的周期循环驱动，默认三十分钟扫一次（测试环境可用环境变量缩短间隔，行为不变）。触发决策是纯函数 `decide`，输入包括是否有未消化 note、绑定分支头是否与 wiki 记录的检查位置不同、上次自动 run 结束是否还在四小时冷却期内、材料指纹是否与上次失败或未发布的尝试相同，指纹相同不重复触发。冷却和指纹都只约束自动触发，手动触发不受它们限制。

一次 run 的输入是冻结的，这是关键设计。开跑时程序把要消化的 note 原文逐字节复制进 run 目录的 `inputs/notes/`，把基线 wiki 页面复制进 `inputs/base_pages/` 并预填候选目录，notes_and_branch 模式下把上次检查位置到当前分支头的 `git diff`（旧 OID 失效时退化为完整 `ls-tree`）冻结进 `inputs/source.diff`。所有这些连同哈希写进一份 run manifest。做梦 agent 审的是冻结材料，分支继续往前走不影响本次评审。

### 7.2 做梦会话与工作区

做梦不在用户会话里跑。daemon 维护一个独立的 Git 项目 `$RUAGENT_HOME/dreaming/`（带 `.ruagent-dreaming` 标记防止误占用户目录），每个源项目有一个持续的做梦会话活在这个工作区里。做梦会话的工具表与普通会话几乎一样，但记忆写入槽位是 `publish_wiki`，worker 配置来自源项目，查询视图是源项目的多源只读视图。会话模型漂移、上下文用到一半以上、或会话本身打不开时，调度器会创建一个空白继任会话。

做梦 agent 和普通主 agent 一样没有写文件的工具，run 目录里的候选页面是派 worker 写进去的。做梦工作区本身是 Git 项目，worker 可以在里面正常工作。做梦的自动化分工是，调度器准备材料并启动回合，做梦 agent 通过 worker 生成候选文件，再调用发布工具核验发布，每一步仍然是 agent 和 worker 的常规协作。

全局同一时刻只有一个 run 在跑，由调度循环的槽位保证。`state.running` 记录在飞的 run，daemon 重启后把它与 wiki 版本链对账，已提交版本的记为已发布，没提交的记为中断并重新武装它消耗的触发位。如果版本链本身损坏读不出来，对账给不出结论，这个 run 的在飞记录原地保留、项目暂停调度，直到链被人工修复后再次对账。这套机制只看磁盘事实，不看进程记忆。

### 7.3 publish_wiki 与不可变版本

做梦 agent 审完材料、worker 把候选页面写进 run 目录的 `candidate/` 之后，它调用 `publish_wiki` 提交。发布是原子的且高度校验（[src/tool/publish_wiki.rs](../src/tool/publish_wiki.rs)）。

- 候选页面逐字节扫描密钥特征，标题、摘要长度受限，sources 必须是完全限定引用且真实可解析
- `manifest_revision` 必须与当前清单一致，不一致说明材料刷新过，需要重新评审
- 发布时重新读取这次实际依赖的 note（已消化的加上候选页面引用的）并与活文件逐字节比对，任何一个在开跑后被改动，整个发布失败，什么都不提交，输入目录和清单被刷新、revision 加一，模型拿着新材料重审再发。本次 run 既没有消化也没有引用的 note 即使变动也不阻塞发布
- 4000 字符的目录行预算在这里强制，全局 wiki 的现有行也计入，超了拒发
- 已经成功发布的 run，重试调用返回原始结果，不可能产生第二个版本

发布成功的产物是一个不可变版本目录 `wiki/versions/vNNNN/`，里面有全部页面文件、`publish.toml`（版本号、基线、内容哈希、来源 run、检查的分支位置、一行摘要）和 `consumed.toml`（累计消化表）。`CURRENT` 文件原子地指向新版本，旧版本目录完整保留，版本之间通过 base 字段成链。`content_version` 的算法公开且可重算，所有页面按 slug 排序，每个页面按 slug 字节加 NUL 加页面字节加 NUL 的顺序拼接，整体取 SHA-256（`src/memory.rs` 的 `wiki_content_version`），任何人都能从磁盘字节重新计算验证版本目录与声明一致。

```mermaid
flowchart TB
  trig["触发 手动 dream/run 或自动策略"] --> scan["调度器扫描 全局单 run 槽位"]
  scan --> freeze["冻结材料 inputs notes 加 source.diff 加 manifest"]
  freeze --> session["做梦会话 独立 dreaming 工作区"]
  session --> review["核对代码与随手记 worker 写候选页面 candidate/"]
  review --> pub["publish_wiki 原子发布"]
  pub -- "依赖的 note 变动" --> refresh["全部不提交 刷新输入与 manifest 重审"] --> review
  pub -- "成功" --> version["wiki/versions/vNNNN 不可变版本"]
  version --> current["CURRENT 原子切换"]
  current --> notice["活跃会话尾部追加一句话通知"]
```

### 7.4 新版本的通知方式与成本

新 wiki 发布时，正在运行的会话不会重渲染记忆前缀。变化以持久尾部通知的形式进入上下文，内容是一句话级别的 wiki 更新摘要（`[wiki]` 通知），详细变化可以通过引用去查。这个设计同样服务于前缀稳定，前缀不动，新信息追加。README 里那张一句话摘要的截图展示的就是这个通知。wiki 更新通知只在下一次真实发送时随请求原子提交，撤销与异常不会留下半成品状态。

成本方面，做梦是一次真实的模型会话，消耗主模型的额度，worker 派发还会消耗 worker 的额度。手动触发完全由用户控制，自动策略有四小时冷却和指纹去重两道闸。消化过的 note 不再重复触发，评审后认为不值得进 wiki 的 note 也可以在 `consumed` 里标记消化。`dream/status` 能看每个项目的配置、待触发位、在飞 run 和上次结果。

做梦产出的 wiki 会反哺普通会话。新会话的记忆前缀里带着 wiki 目录行，`read_context` 可以按 `project:<key>:wiki/<slug>` 读任何页面，`memory_write` 的 sources 也可以引用 wiki 页。知识因此形成闭环，白天干活留随手记，做梦蒸馏成 wiki，新会话带着 wiki 目录开工。

本章涉及的主要源码有 [src/memory/dream.rs](../src/memory/dream.rs)（状态、策略、`decide`、工作区）、[src/app_server/dream_runner.rs](../src/app_server/dream_runner.rs)（调度、run 生命周期、重启对账）、[src/tool/publish_wiki.rs](../src/tool/publish_wiki.rs)、[src/memory.rs](../src/memory.rs)（`commit_wiki_version`、`wiki_content_version`、`publish_wiki_dream`）、[src/prompt/dream-sop.md](../src/prompt/dream-sop.md)（做梦工作规则）。

## 8. 项目、会话、隔离分支与本地数据

### 8.1 项目身份与 Git 门槛

项目按工作目录识别。Git 项目的 key 是 git 根路径文本的 SHA-256，普通目录用 `directory:` 前缀的哈希，两者是不同的项目（[src/project.rs](../src/project.rs)）。一个目录先作为普通目录用过再 `git init`，它会被识别为新项目，旧会话留在旧身份下，正确做法是初始化后重新打开项目。worker 派发有 Git 门槛，Pi、Claude、Codex、Antigravity、Grok 都要求 Git 项目，GenericAgent 和主模型普通会话可以在普通目录工作。Grok 额外要求仓库已有至少一个提交，它要从 `HEAD^{commit}` 派生基线，空仓库在捕获基线一步就会失败。隔离会话同样要求已有提交，它本身就是从 HEAD 建出来的。

### 8.2 会话生命周期

会话有创建、恢复、分叉、归档、删除几种状态变迁。每个会话打开时持有文件锁（`src/session/lock.rs`），防止两个宿主同时写一份上下文。会话可以打标签、重命名、归档，CLI 里有 `sessions`/`rename`/`archive`/`delete`/`tag` 子命令，桌面端有对应入口。`turn/undo` 支持撤回最近的回合，但有严格的拒绝条件，回合正常完成、回合里 worker 已经干过活、回合里写过记忆、或上下文之后又被改写过，都不能撤回（`src/host/undo.rs`）。原因很简单，撤回只回滚上下文文件，worker 的实体改动和记忆条目都回滚不了。

**分叉（fork）**复制一个会话的完整上下文到一个新会话，分叉点之后各走各路。fork 有两个去向，主目录或隔离分支，两者的基线不同。普通会话分叉到隔离分支时，隔离环境从项目主目录当时的 HEAD 提交建出。隔离会话再分叉到隔离分支时，新环境从源隔离分支当时的 tip 建出，源检出还必须处于一致状态（检出存在、HEAD 与分支 tip 吻合），否则分叉被拒绝（`src/session/fork.rs`）。新建隔离检出时只检出上述基线中的已提交内容，源检出的未提交改动不会复制过去。分叉到主目录时使用现有项目工作目录，普通会话之间共享其中的文件及未提交改动，磁盘副作用互相可见。无论哪种去向，上下文里程序都会明确提示环境与来源的关系。

续接授权要单独说。`fork.json` 的 `resume_grants` 只在普通会话分叉到主目录这一种组合里冻结，每个授权对应源会话成功调用过、归属验证通过且仍为唯一 tip 的 worker 任务（`freeze_resume_grants`）。分叉到隔离分支，或隔离会话再分叉，这份清单都是空的，源检出里的 worker 会话不能在新会话续接，需要时用 `work_agent` 开新任务。

### 8.3 隔离分支会话

隔离会话是一种代码隔离机制。创建时从主目录 HEAD 提交建一个 git worktree 到 `$RUAGENT_HOME/w/<session-id>`，分支名 `ruagent/<session-id>`（[src/session/checkout.rs](../src/session/checkout.rs)）。主目录的未提交改动不会带进隔离环境，起点是提交不是工作区。会话的默认工作目录就是这个检出，常规相对路径操作都落在那里，Pi、Claude、Codex、Antigravity 这些 CurrentDirectory 模式的 worker 都在检出里干活，Grok 在隔离会话里被拒绝（它自己的 worktree 机制会冲突），GenericAgent 照旧在自己的独立任务目录工作。会话尾注里程序明确告诉模型，交付前要把改动提交在隔离分支上并保持工作树干净，然后报告分支名和完整 tip OID，由主目录会话按 `$RUAGENT_HOME/session-merge.md` 指引合入，合入本身也由 worker 执行，主 agent 验收后用户拍板。删除隔离会话会清理 worktree，有未确认停止的进程时删除会被拒绝。

边界要说清楚。隔离分支的作用是把默认工作目录切到隔离检出，常规相对路径操作落在那里，进程仍然可以访问其系统权限允许的其他路径，包括主目录。隔离不是操作系统级的沙箱，它的价值在于默认行为与并行实验互不干扰，第十一章对进程权限有统一说明。

### 8.4 RUAGENT_HOME 数据布局

所有运行时数据在 `$RUAGENT_HOME`（默认 `~/.ruagent`）下。重要的部分包括以下这些。

- `config.toml` 用户级配置，项目级配置在项目目录的 `.ruagent/config.toml`
- `projects/<key>/` 每个项目的数据，含 `sessions/<id>/`（上下文日志、事件、元数据）、`tasks/`（worker 任务记录与事件）、`files/`（共享计划文件目录）、`memory/`（项目记忆与 wiki）、`dream/`（做梦配置与状态）
- `memory/` 全局记忆与全局 wiki
- `dreaming/` 做梦工作区，一个独立 Git 项目
- `daemon/` socket、锁与日志
- `browser-resources/` 浏览器资源租用标记
- `w/` 隔离会话的 worktree
- `session-merge.md`、`grok-merge.md` 程序自动维护的合入指引
- `notify-state.json` 通知开关状态

会话目录里 `context.journal` 是增量上下文存储（追加式帧加提交帧，损坏帧分类恢复），`events.jsonl` 是会话生命周期记录（创建、恢复、归档、修复事实）加 agent 事件镜像，`trace.jsonl` 是 agent 循环的完整事件轨迹。三者的分工是，journal 存上下文真相，events 存生命周期边界与恢复事实，trace 存模型与工具事件的详细流。上下文投影（发给模型的内容）是从 journal 状态临时算出来的，不落盘。

本章涉及的主要源码有 [src/project.rs](../src/project.rs)、[src/session/checkout.rs](../src/session/checkout.rs)、[src/session/fork.rs](../src/session/fork.rs)、[src/session/lock.rs](../src/session/lock.rs)、[src/host/undo.rs](../src/host/undo.rs)、[src/context/journal.rs](../src/context/journal.rs)。

## 9. 桌面、手机与终端

三个客户端连同一个 daemon，看到的是同一份会话。事件流是共享真相，各端只是投影不同。

**桌面端**（Tauri 2，仅 macOS arm64）是主力形态。它内置内核 sidecar，负责管理受管 daemon。受管服务通过 SMAppService 注册，plist（`ru.agent.daemon.plist`，Label `ru.agent.daemon`，无 KeepAlive）随应用打包在 bundle 内，首次启动时桌面会走一次性的安装登记流程，之后在「设置 → 后台服务（daemon）」页面可以查看状态、启动、停止、修复登记。手工路径也存在，`ruagent daemon` 命令族打印手工 plist 供用户自己安装到 `~/Library/LaunchAgents`，Label 相同。两条路同时存在时桌面按 launchd 归属证据识别，手工启动的 CLI 实例不被接管，只作连接使用。界面上可以建项目、开会话、选模型与 effort、看上下文占用与压缩可视化和投影、管理记忆与做梦配置、查看 wiki、处理 worker 提问、做配对与项目授权。界面中英双语，外观可跟随系统或手动。桌面退出默认只断开连接，会话在 daemon 继续跑。桌面端还有 Mac 系统通知横幅，前提是 daemon 是受管安装（手工 CLI 实例没有通知身份），横幅由 daemon 通过 bundle 内的一次性 poster 投递，内容只有通用模板不包含任何会话内容，点击精确跳转到对应会话。

**iPhone 端**（SwiftUI，最低部署目标 iOS 17）经 Tailscale Serve 反代连到 daemon 的回环 WebSocket。配对用一次性邀请码（有效期十分钟），桌面端的设备与访问页提供操作入口，批准与授权要求 Mac 本地连接，远程设备不能自行批准（`pair/approve` 不在远程方法集里，手机自己批不了自己）。设备凭据存在 iPhone Keychain。授权按设备乘项目粒度，未授权项目对手机完全不可见。手机上可以新建会话（首条消息随创建一起发）、发消息、切换主模型与 effort、看流式输出与 worker 进度、回答 worker 提问、查看项目记忆（只读）、停止当前回合。手机没有关闭会话、强退 worker、强退 daemon、裁决提案、配置做梦的入口，这些只有 Mac 本机能做，协议层用方法资格表强制（`dream/*`、`session/delete`、`worker/control`、`worker/recover`、`daemon/shutdown`、`memory/decide` 等都不在远程方法集里）。断开网络或杀掉 App 不取消任何任务，Mac 上继续跑，重连后自动补齐。发送后断线的命令显示结果未知，客户端永不自动重发，用户可选择重发或放弃，重发有明确的二次确认。

推送通知是可选配置，daemon 直连 APNs，密钥在用户级配置的 `[apns]` 节，内容同样只有通用模板与不透明 id。普通版 scheme 免费签名即可安装但无推送，Push 版需要含推送能力的 provisioning。本文撰写只做了源码与配置层面的核对，没有进行真机构建、真机推送或网络链路的实测，这些能力的实际可用性以构建与配置前提为准。

**终端 TUI** 是最早的形态。`ruagent` 不带参数默认 client 模式，先探测 daemon 可达性，不可达时退回 standalone 本地模式。daemon 可达则发起连接，连接阶段失败且 daemon 此刻确实不可达时同样退回本地，但一旦进入会话阶段，后续失败不再回退，因为操作可能已被服务端受理，直接报错退出比盲目在本地另起一份会话更稳妥。`--standalone` 显式跳过 daemon。斜杠命令包括 `/model`、`/context`、`/memory`、`/worker`、`/stop`、`/undo`、`/clear`、`/theme`、`/mouse` 等。CLI 还有非交互子命令，`sessions` 列表、`search`、`fork`、`export`/`import`、`audit`/`replay`、`worker run` 冒烟、`memory` 命令族、`config` 查看生效配置、`daemon` 系管理命令。TUI 在作者自己的日常里基本被桌面端取代，README 对此说得很坦率，但它仍是被维护的客户端，PTY 行为有验收测试覆盖。

断连语义值得单独记住。daemon 托管的意义就是客户端连接只是订阅，回合与 worker 任务的生命属于 daemon。桌面、TUI、手机同时在线时看到同一个会话的实时同步，任何一端发的消息各端都见。

本章涉及的主要源码有 [src/app_server/connection.rs](../src/app_server/connection.rs)、[src/protocol/methods.rs](../src/protocol/methods.rs)（方法资格表）、[src/daemon/serve.rs](../src/daemon/serve.rs)、[src/notify/](../src/notify)（macOS 与 APNs 投递）、[desktop/src-tauri/src/service.rs](../desktop/src-tauri/src/service.rs)（受管服务编排）、[desktop/](../desktop)、[mobile/](../mobile)、[src/tui/](../src/tui)、[NOTIFICATIONS.md](../NOTIFICATIONS.md)。

## 10. 日常使用与配置思路

这一章按时间顺序讲一遍真实使用路径，例子只选真实有效的配置与命令，完整安装步骤以 [INSTALL.md](INSTALL.md) 为准。

### 10.1 装好之后的第一步

装好的最低标准是主模型配置可用。有了主模型就可以开会话工作，普通目录也行，worker 一个都不配也行，主 agent 的思考、核查和记忆能力都在。worker 是按需添加的，想用哪几家配哪几家，配置里出现任何 profile 时才必须设 `defaultProfile`。worker 派发有前提，五家 Git 后端要求项目是 Git 仓库，Grok 还要求仓库已有至少一个提交，GenericAgent 不受这些限制。daemon 是桌面端与手机端、以及 TUI 托管模式的前提，standalone 终端不需要它。

配置骨架。先写主模型这一段就能用，`$RUAGENT_HOME/config.toml` 的最小形态如下。

```toml
defaultProvider = "anthropic"
defaultModel = "<模型ID>"

[providers.anthropic]
baseUrl = "https://api.anthropic.com"
api = "anthropic_messages"
apiKey = "<你的密钥>"

[[providers.anthropic.models]]
id = "<模型ID>"
name = "显示名"
contextWindow = 200000
maxInputTokens = 160000
maxOutputTokens = 32000
supportedEfforts = ["low", "medium", "high"]
defaultEffort = "medium"
```

`defaultModel` 和模型条目里的 `id` 是同一个值。上面的容量数字只是格式示例，实际数值必须按你使用的模型和服务商文档填写，三者要满足有效输入容量为窗口减输出再与输入上限取小的关系，effort 档位也要按该模型真实支持的范围填。协议校验只检查语法合法性（取值在协议枚举内且不重复），模型实际认不认是服务商侧的事。想用 worker 再加 `[workers]` 段，各后端的完整 profile 示例按你选了哪些后端从 INSTALL.md 和 `config.example.toml` 对应章节复制，例如 Pi 需要 buildManifest 和 piCommand 两个绝对路径。

配置是严格校验的，未知键直接拒绝启动，报错只给行号不给内容（防泄密的故意设计）。需要绝对路径的字段（worker 的 command、buildManifest 一类）按 INSTALL 的要求填写，TOML 不会自行展开 `~` 或 `$HOME`。个别字段允许相对路径，例如 traceFilePath 会按会话工作目录解析，细节以 INSTALL 为准。

### 10.2 讨论、派发、验收、交付

日常循环是聊清楚需求再动手。小任务（修个 typo、已定位的 bug、加个配置项）可以直接派，说清楚目标、背景、完成标准就行。大任务（新机制、跨模块、难撤销）按提示词指导的流程走，先派 worker 调研并写方案到项目的共享计划目录（`$RUAGENT_HOME/projects/<key>/files/`），主 agent 对照源码审方案，必要时让 worker 续接修改，方案过了再授权实现。人工审方案是全程最值得花时间的环节。

验收不只是看交付自述。主 agent 可以用文件工具核查代码，用 `read_delivery` 读交付全文，用 `search_context`/`read_context` 翻 worker 的事件记录，还可以再派一个 worker 做独立审查。README 作者演示过多模型交叉审查的工作流（Claude 出方案、Codex 挑刺、Pi 实现、Codex 验收），作为参考范例很有价值，它依赖用户自己的模型配置和主模型的编排，系统不保证也不强制这个流程。

### 10.3 会话策略

勤换会话是 README 建议的用法。新会话自动继承用户规则、教训和 wiki 目录，项目积累都在。继续旧话题用旧会话，开新功能开新会话，大改动分叉到隔离分支做。分叉隔离后，会话的默认工作目录切到隔离检出，常规相对路径操作落在那里，最后收的是交付的分支和 OID。同会话里可以随时切主模型，上下文不变，切换后请求字节变化，缓存表现和估算校准按新配置重新开始，这是事实，无需当作故障。

### 10.4 常用的维护动作

上下文占用在桌面端直接可见，TUI 用 `/context`。占用高了模型自己会收到预算提醒，用户也可以直接让它压缩历史。工作状态（goal、todo）在上下文面板可见。记忆在桌面端记忆页或 TUI 的 `/memory` 查看和管理，手机上只能查看。做梦配置在桌面端的做梦面板，`dream/run` 手动触发，`dream/status` 看状态。worker 卡住可以停回合，任务占用标记异常时用 `worker/recover` 清理（TUI 里是 `/worker recover`，桌面端任务详情页有对应操作），它会验证进程状态后再清理，验证不过就拒绝。停止与恢复的准确语义见下一章。

本章涉及的主要源码有 [src/config.rs](../src/config.rs)、[src/app.rs](../src/app.rs)、[src/prompt/delegate.md](../src/prompt/delegate.md)、[src/prompt/review.md](../src/prompt/review.md)。

## 11. 可靠性、权限与已知边界

这一章按实际风险讲重点。

**并发与占用**。会话级有文件锁，同一会话同时只有一个宿主。daemon 级有 `daemon.lock` 单实例锁。项目目录的 worker 占用有哨兵锁和占用标记，占用者异常退出时标记不会自动消失，下一次认领要先验证进程真的停了（进程身份用启动令牌核对，PID 复用不会造成误判），验证不过的拒绝派发并提示走 `worker/recover`。浏览器资源同理串行。这些锁是单机语义，`$RUAGENT_HOME` 不能用云同步或多机共享，这是写入安装手册的硬约束。

**停止与退出**。普通停止（`turn/stop`）是协作式的，准确语义见第三章，要点是回合立即停止等待，已开始的原子工作跑完，在飞 HTTP 请求的应答不作为会话事实持久化，但已发出的请求无法从服务商侧撤回。关闭会话有正常收尾。`session/forceExit` 和 `daemon/forceExit` 是紧急出口，只杀能验证身份的进程目标，验证的标准是启动令牌与进程组归属吻合，验证不了的目标如实记录为未确认，不做任何动作。这里有一个诚实的边界，如果进程组领导已死而组内还有残余进程，这个组无法安全归因，会被归类为不可验证而不会收到信号，残余进程可能存活下来。强退后 daemon 不会自动复活，plist 没有 KeepAlive，这是设计。daemon 的优雅退出是 drain 机制，收到 SIGTERM 后拒绝新工作、等在手事务收尾。异常退出（断电、崩溃）后下次打开会话走恢复流程，未回答的工具调用按规则补 Interrupted 结果或拒绝打开，撕裂的事件尾被隔离，恢复事实写进事件流。做梦的中断 run 按 wiki 链对账，前文已述。

**权限边界**。worker 进程就是普通用户进程，各家自己的权限模式生效（Claude 的 permissionMode、Codex 的 mode、Antigravity 的可选跳过权限旗标），ruagent 转发它们的提问到客户端。主线工具全是只读加委派，主 agent 连写文件的能力都没有，最危险的实体操作都在 worker 侧，这也是为什么要认真写任务简报。GenericAgent 操作的是用户真实浏览器的登录态，扩展装哪个浏览器配置是用户本人的决定，它的能力和风险都来自这份登录态。远程访问面，手机能做什么被协议方法表严格限制，配对与授权全部要 Mac 本机手动确认。

**模型与用户验收**。模型会犯错，交付会夸大，这是所有 agent 系统的通病。ruagent 对此给出的机制是证据链，Grok 任务有候选快照记录真实文件改动，各后端的事件日志可按编号回查，worker 交付里的每个声明都能核对。提示词禁止主 agent 编造验证结果，但提示词只是指导，关键验收最终是人的事。README 里作者把人工审方案称为全流程最重要的一步，这个判断值得认真对待。

**版本与迁移**。这里有两套容易混淆的版本号。RPC 协议版本（当前 v8）是客户端与 daemon 的线协议，握手时核对，不匹配的客户端需要更新。磁盘数据的 schema 是另一套，会话元数据有 schema 版本（普通 v1、隔离 v2），任务记录、上下文日志也各有版本，二进制只服务自己认识的 schema。`src/session/migrate.rs` 是 CLI 命令 `ruagent migrate --from <old-path>`（另有交互式的 `--auto`）背后的实现，管的是项目目录搬家后把会话从旧项目身份迁到新身份，它不是 RPC 方法，也不是版本升级工具。升降级的实操规则写在 INSTALL 里，升级后先重启 daemon 再建新隔离会话，降级前必须先删除隔离会话（schema v2 的记录旧二进制读不了）。

**平台与验证状态**。代码静态可证实的机制和真实平台验收是两回事。当前唯一已验证平台是 macOS（Apple Silicon），桌面端仅支持 arm64。Linux 有部分代码分支但未验收，Windows 不支持（依赖 flock 与 Unix socket）。各 worker 后端在 macOS 上验证过，其他平台未验收。daemon 的开机自启是 macOS launchd 专有。本文撰写这一轮只做了源码核对，没有执行构建、真机或网络测试，引用 INSTALL 与 mobile/README 中的平台前提时以那些文档自己的表述为准。

**其他已知边界**。Grok 自动更新可能破坏私有格式解析。Codex 的 computer use 在 macOS 上因系统权限不可用。Claude 的 plan 模式被显式拒绝（适配器上游问题）。隔离会话不能用 Grok。

本章涉及的主要源码有 [src/session/lock.rs](../src/session/lock.rs)、[src/worker/stop.rs](../src/worker/stop.rs)、[src/host/force_exit.rs](../src/host/force_exit.rs)、[src/stop_gate.rs](../src/stop_gate.rs)、[src/daemon/serve.rs](../src/daemon/serve.rs)、[src/session.rs](../src/session.rs)（schema 常量）、[src/session/migrate.rs](../src/session/migrate.rs)。

## 12. 源码导航、测试与扩展入口

### 12.1 关键目录职责

- `src/agent.rs` 与 `src/agent/` 主 agent 循环、工具分组并发、停止语义
- `src/host/` 会话宿主，bootstrap 组装运行时，hub 事件中枢，undo/force_exit
- `src/context/` 上下文子系统，journal 存储、压缩事务、投影、预算、查询、工作状态、记忆前缀
- `src/tool/` 十三个工具的实现
- `src/worker/` worker 层，ACP 传输、六个后端、任务存储、候选快照、目录占用、停止验证
- `src/memory.rs` 与 `src/memory/` 记忆服务与做梦
- `src/app_server/` daemon 的 RPC 服务，方法分发、做梦调度器
- `src/daemon/` daemon 生命周期、LaunchAgent、受管安装
- `src/protocol/` 协议 v8 的线类型，导出 TypeScript 给桌面端用
- `src/session/` 会话锁、分叉、隔离检出、迁移、删除
- `src/model/` 两个协议的 HTTP 客户端，responses 与 anthropic_messages
- `src/prompt/` 全部提示词模块
- `src/notify/` Mac 横幅与 APNs
- `src/tui/`、`desktop/`、`mobile/` 三个客户端
- `integrations/` 各 worker 的适配器、补丁与版本锁定

### 12.2 追一次请求的源码路线

想完整追一遍请求生命周期，推荐这条路线。入口在 `src/app.rs` 的 `run`（CLI 路径）或 `src/app_server/server.rs`（daemon 路径）。会话组装看 `src/host/bootstrap.rs` 的 `open_session_runtime`。回合看 `src/host/session.rs` 的 `claim_turn` 与 `src/host/turn.rs`。循环看 `src/agent.rs` 的 `run_agent`。请求组装看 `src/context/runtime.rs` 的运行时材料与 `src/context/project.rs` 的投影。协议序列化看 `src/model/responses.rs` 与 `src/model/anthropic.rs`。工具执行回到 `src/agent/tool_group.rs` 和 `src/tool/`。worker 派发从 `src/tool/work_agent.rs` 进 `src/worker/backend/` 对应后端。事件流看 `src/host/hub.rs` 与 `src/event.rs`。

### 12.3 测试

仓库的测试主要是 Rust 单元测试与集成测试，直接嵌在各模块里（大量 `*_tests.rs`），外加 `tests/` 下的两个集成测试。常用命令如下。

```sh
cargo test                 # 全部单元与集成测试
cargo test --test daemon   # daemon 集成测试（UDS、远程 WS 认证、生命周期）
```

桌面端有 Node 侧测试与浏览器驱动验收（`desktop/tests/`、`desktop/scripts/`），移动端用 SwiftPM（`cd mobile && swift test`，驱动程序 `swift run ruagent-driver`）。pi-acp 适配器有自己的构建期测试（`npm --prefix integrations/pi-acp run build:adapter` 内含 typecheck 与适配器测试）。本文写作只核实这些命令的存在与用途，没有在本轮执行构建或测试。

### 12.4 扩展入口

想加一个新的 worker 后端，需要动的面是这些。`src/config/workers.rs` 的 profile 枚举、`src/worker/backend/` 新后端实现（参照现有六个，`Backend` 枚举与任务记录的 backend 状态槽）、`src/prompt/` 的后端说明模块、`src/tool/work_agent.rs` 的派发分流、协议线类型。想加主 agent 工具，在 `src/tool/` 实现 `Tool` trait 并在 `build_tools` 注册，注意并发分组与停止分类的选择会影响循环行为，工具 schema 对两个协议共用一套严格 JSON schema。想加客户端，实现协议 v8 的方法子集，从 `initialize` 握手开始，参考 `src/protocol/methods.rs` 的资格表和 `desktop/src-tauri/` 或 `mobile/Sources/` 的现有客户端。

改持久化格式要特别小心。这个项目的兼容性纪律很严，旧文件要么有迁移路径要么明确拒绝，写新格式前先读 `src/session.rs` 的 schema 处理和 `src/context/journal.rs` 里既有的处理方式。
