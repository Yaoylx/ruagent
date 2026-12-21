# ruagent 安装手册

> 本文档面向两类读者。一是受用户委托、在用户机器上执行安装的 AI coding agent
> （必须严格遵守第 1 章的工作规则），二是想手动安装的用户本人。
> 全文以仓库当前源码与文档为准，命令、字段名、默认值均可核对，不抄录任何
> 个人路径或密钥。文中 `<repo>` 表示本仓库在磁盘上的绝对路径，
> `<构建ID>` 等尖括号内容一律需要替换为实际值。
>
> 项目以 MIT 协议开源。ruagent 目前的已验证平台是 macOS（Apple Silicon），
> 其它平台的支持现状见第 2 章矩阵，不要假设未验证平台可以直接使用。

## 0. 推荐路线（macOS Apple Silicon）

在已验证平台上，推荐安装路线是**桌面版 + 包内受管 daemon**。
桌面应用内置内核并自己管理后台服务，不需要单独构建 CLI、也不需要手工安装 LaunchAgent。
按顺序执行即可：

1. 与用户确认模块选择、路径决策和扫描授权（第 1 章的 D1、D2 和第 6.1 节）。
2. 克隆仓库（第 3 章），编写主模型配置 `$RUAGENT_HOME/config.toml`（第 4.3 节）。
3. 构建并安装桌面应用（第 7 章），首次启动时在应用内完成受管后台服务登记。
4. 打开工作项目前先做 Git 检查（第 6.2 节）。
5. 按用户选择逐个接入 worker 后端（第 6 章其余各节）。
6. 需要 iPhone 远端时继续第 8 章，最后按第 9 章模板汇报。

终端路径（独立 CLI/TUI、standalone、手工 LaunchAgent）保留给用户主动选择，
见第 4 章和第 5 章。本手册按仓库现有脚本说明源码构建流程。

---

## 1. 给执行安装的 Agent 的工作规则

如果你是被用户指派来安装 ruagent 的 AI agent，先完整读完本节再动手。

### 1.1 总体原则

1. **分模块、按需安装。** ruagent 由桌面端、后台服务（daemon）、终端 CLI/TUI、
   六个可选 worker 后端、iPhone 远端组成。只安装用户选择的模块与后端，
   用户选择全部时可按依赖顺序完整安装。安装顺序优先遵循第 0 节的推荐路线，
   桌面用户不要按模块字母顺序把终端路径也走一遍。
2. **每一步都有验收命令。** 只有验收通过才进入下一步。验收失败停下来如实汇报，
   不要把失败粉饰成成功，也不要跳过验收。
3. **不要修改仓库源码来“让安装通过”。** 补丁、版本锁、哈希校验都是有意设计。
   构建或校验失败说明环境或版本不符，如实报告原因，由用户决定怎么办。
4. **不要编造。** 命令、字段、路径以本文档为准，本文档没写的不要凭经验猜。
   例如不要假设存在 `--help`、`--version` 之类的旗标，ruagent 没有它们。
5. **已获授权的常规后续操作不要反复请示。** 用户已经在某个决策点批准过的
   事（例如同意做小额冒烟验证），按计划执行并在汇报里给结果，不要每一步
   都再问一次。只有超出原授权范围的新动作才需要重新确认。

### 1.2 必须停下来请用户决策或亲自操作的节点

遇到下列任一情况，停下来向用户说明影响和选项，等用户决定或亲自完成。

| # | 节点 | 说明 |
|---|------|------|
| D1 | **模块选择、扫描授权与后端接入** | 开始前确认要安装哪些模块。询问是否同意对机器做一次有限只读扫描，了解已有的 worker 后端（范围与规则见 6.1 节）。获准后执行扫描并报告结果，再问用户想接入哪些后端、默认用哪个 profile（`[workers]` 的 `defaultProfile`），只安装和配置用户选中的部分。用户拒绝扫描时尊重选择，可改由用户手工提供路径或直接指定后端，也可以暂不接入任何 worker，其余安装照常进行。 |
| D2 | **路径决策** | 仓库克隆到哪里。是否使用默认 `$RUAGENT_HOME`（默认 `~/.ruagent`）或自定义路径。走终端路径时还要决定 `ruagent` 二进制放到哪个稳定路径（手工 LaunchAgent plist 会固化这个路径，事后移动二进制会导致后台服务失效）。 |
| D3 | **安装系统工具/全局包** | 安装或升级 Rust、Node、Python、Xcode、Tailscale 或各 worker 的官方 CLI（pi/claude/codex/agy/grok）之前，先征得用户同意，并说明用哪种方式装（官方脚本、Homebrew、npm 全局包等）。 |
| D4 | **凭据与登录** | 主模型 API Key、各 worker 的登录（`claude` 登录、`codex login`、`agy acp --login`、pi/grok 各自的认证、GenericAgent 的 `configure_mykey.py`）、Apple APNs 密钥。你只提供配置模板和操作指引，密钥由用户本人输入，登录由用户本人在终端交互完成。替用户生成假密钥或跳过登录都是错误。 |
| D5 | **系统后台服务** | 写入 `~/Library/LaunchAgents/`、执行 `launchctl bootstrap/kickstart/bootout`、Desktop 受管后台服务，都会让进程在用户登录后常驻。执行前解释清楚，由用户确认，相关命令可以让用户自己复制执行。 |
| D6 | **网络暴露** | `tailscale serve` 会把 daemon 的远程端口暴露到整个 tailnet（私有网络内所有设备）。虽然不开 Funnel 就不到公网，也必须先解释再由用户执行。 |
| D7 | **系统权限与浏览器扩展** | macOS 通知授权、iPhone 签名与信任、GenericAgent 的浏览器扩展安装（装入用户真实使用的浏览器配置，能操作其登录态），全部由用户亲自操作。 |
| D8 | **失败与不兼容** | 平台不符、版本过低、命令失败、哈希/版本校验不通过。停下来如实汇报事实，不绕过校验、不改源码、不换用“差不多”的版本。 |

### 1.3 安全红线

- **禁止使用 `pkill`、`killall`、`kill -9` 等命令对付 ruagent 自己的进程**
  （daemon、桌面、worker、各 agent CLI）。强行查杀会破坏会话收尾数据、留下
  占用锁，还可能误杀同名进程。daemon 的正确停止方式是 `launchctl bootout`
  （手工安装）或桌面“设置 → 后台服务”里的停止按钮（受管安装），
  紧急情况有专门设计的 `daemon/forceExit`。
- **未获用户明确同意前，不扫描用户电脑，不运行机器上已有的任何 worker CLI。**
  扫描只按 6.1 节的获准范围做只读发现，绝不读取 `auth.json`、API key、钥匙串、
  浏览器 Cookie、历史记录或登录数据，绝不把任何凭据写进报告。
- 不要动 `$RUAGENT_HOME` 里任何正在使用的数据文件（会话、任务记录、锁文件）。
- 不要开启 Tailscale Funnel（公网暴露），不要改动 plist 增加 `KeepAlive`
  （设计明确要求强退后不自动复活）。
- 不要替用户执行 `git init`、`git add`、`git commit`，也不要改动全局 Git 配置。
  项目仓库的初始化属于用户自己的决定（见 6.2 节）。
- 用户机器上已有的 `~/.claude`、`~/.codex`、浏览器配置等只属于用户。安装 agent
  不在未经授权时读取或修改它们，但用户明确选择复用其中的登录与配置时，这是
  用户的正当决定，照用户选择配置即可。

---

## 2. 环境要求与平台支持矩阵

### 2.1 平台支持现状

| 模块 | macOS arm64 | macOS x86_64 | Linux | Windows |
|------|------------|--------------|-------|---------|
| 核心 CLI/TUI + daemon | ✅ 主验证平台 | ⚠️ 未验证（应可编译） | ⚠️ 部分代码有 Linux 分支，但未验收 | ❌ 不支持（依赖 flock/Unix socket） |
| Desktop（Tauri） | ✅ 仅支持 arm64 | ❌ | ❌ | ❌ |
| iPhone 远端 | —（iOS 17+，需 Xcode 构建） | — | — | — |
| pi worker | ✅ 已验收（Pi 1.4.0） | ⚠️ 未验收 | ⚠️ 未验收 | ⚠️ 未验收 |
| claude worker | ✅ 已验收 | ⚠️ 未验收 | ⚠️ 未验收 | ⚠️ 未验收 |
| codex worker | ✅ 已验收 | ⚠️ 未验收 | ⚠️ 未验收 | ⚠️ 未验收 |
| generic_agent worker | ✅ 已验收 | ⚠️ 未验收 | ⚠️ 未验收 | ❌ |
| antigravity worker | ✅ 已验收（agy 1.5.15） | ⚠️ 未验收 | ⚠️ 未验收 | ⚠️ 未验收 |
| grok worker | ✅ 验证过（Grok 1.0.92） | ⚠️ 未验收 | ⚠️ 未验收 | ⚠️ 未验收 |

“未验证”的意思是代码层面大多没有平台硬限制，但项目方从未在该平台验收过，
安装后出问题请按 D8 如实报告。daemon 的开机自启依赖 launchd，是 macOS 专有。
Linux 上只能前台手动跑 `ruagent daemon`，同样未经验收。

### 2.2 工具链最低版本

| 工具 | 要求 | 用于 | 依据 |
|------|------|------|------|
| Rust / Cargo | **≥ 1.85**（edition 2024 的最低版本） | 构建内核与 Desktop | `Cargo.toml` `edition = "2024"` |
| Git | **≥ 2.36** 支持检出功能，**≥ 2.40** 支持合入指引 | 隔离会话（git worktree）、`session-merge.md` | `README.md` 发布说明 |
| Node.js | pi-acp 构建 **≥ 22.19**，claude/codex 适配器 **≥ 22**，Desktop 前端 **^20.19 或 ≥ 22.12**（Vite 8）。统一装 **Node ≥ 22.19** 即可全部满足 | worker 适配器、Desktop 构建 | 各 `package.json`/`README.md` |
| Python | **3.10 – 3.13** | GenericAgent | `integrations/generic-agent/README.md` |
| Xcode | 完整 Xcode（非仅 CLT） | iPhone 客户端构建（SwiftUI 宏插件需要） | `mobile/README.md` |
| Tailscale | 任意现行版本，Mac 与 iPhone 登录同一 tailnet | iPhone 远端 | `mobile/README.md` |

---

## 3. 安装前准备与路径决策（对应决策点 D2）

与用户确认以下事实并记录下来，后续所有步骤引用。

1. **仓库位置** `<repo>`。`git clone <仓库地址>` 到用户同意的目录。
   建议避开 macOS 受隐私保护的目录（如 `~/Desktop`、`~/Documents`、`~/Downloads`），
   以免系统文件夹权限弹窗干扰部分 worker 生态的进程间通信。
   放在 `~/dev`、`~/src` 之类普通目录即可。
2. **`$RUAGENT_HOME`**。所有运行时数据（配置、会话、任务、设备配对、日志）的根目录。
   默认 `~/.ruagent`，设了环境变量 `RUAGENT_HOME` 则用它的值（必须是绝对路径，
   见 `src/project.rs`）。本手册后续统一写 `$RUAGENT_HOME`，默认安装下即 `~/.ruagent`。
   注意以下几点。
   - `$RUAGENT_HOME` 不能用云同步（iCloud/Dropbox 等）同步或在多机共享。会话锁是
     单机语义，这些用法不受支持（`README.md` 有明确警告）。
   - 自定义 `$RUAGENT_HOME` 时，凡是启动 ruagent 的地方（终端、plist、Desktop）
     都要带同一个值。手工版 plist 会把 `RUAGENT_HOME` 写进
     `EnvironmentVariables`（生成时自动完成），桌面端用
     `open -n --env RUAGENT_HOME=...`（见 7.3 节）。
   - `$RUAGENT_HOME` 不能位于项目目录内部（GenericAgent 会拒绝派发）。
3. **（仅终端路径）二进制安装路径**。`cargo build` 的产物在 `<repo>/target/release/ruagent`。
   手工 LaunchAgent plist 会固化为生成 plist 时的二进制绝对路径，所以走终端路径时
   要先决定二进制最终放哪、把它复制过去，之后在最终路径上执行
   `ruagent daemon --install-agent`。常见选择 `~/.local/bin/ruagent`。
   桌面路线的内核构建由桌面脚本独立完成（见第 7 章），不需要这份 CLI 二进制。

---

## 4. 模块 A：主模型配置与终端 CLI

本章分两部分。主模型配置（4.3）**对所有路线都是必需的**，包括桌面路线。
终端 CLI 的构建（4.2）只有选择终端路径的用户才需要，桌面路线可以跳过。

### 4.1 前置条件

- Rust/Cargo ≥ 1.85（`rustc --version` 确认，没有则按 D3 征得同意后安装 rustup）。
- Git（任意现行版本，用到检出功能时再核对 ≥ 2.36/2.40）。

### 4.2 （仅终端路径）构建 CLI

```sh
cd <repo>
cargo build --release
```

产物是 `<repo>/target/release/ruagent`（`cargo build` 则出 debug 版，
编译快、运行慢，在 `target/debug/ruagent`）。桌面构建脚本使用独立的
`target/desktop-kernel`、`target/desktop-shell` 目录，两份构建互不干扰。

按第 3 章的决定复制到最终路径：

```sh
mkdir -p ~/.local/bin
cp <repo>/target/release/ruagent ~/.local/bin/ruagent
```

### 4.3 编写 `$RUAGENT_HOME/config.toml`（所有路线必做）

```sh
mkdir -p ~/.ruagent        # 或用户选择的自定义 $RUAGENT_HOME
```

参考仓库根目录的 `config.example.toml`。**注意，该文件里的模型 ID
（`gpt-6-astra`、`claude-fable-5` 等）是占位示例，不是真实存在的模型，
必须替换成用户自己的服务商真实可用的模型 ID**。`config.example.toml` 本身只是示例，
运行时永远不会被加载。

`anthropic_messages` 协议的最小配置（写入 `$RUAGENT_HOME/config.toml`）：

```toml
defaultProvider = "anthropic"
defaultModel = "<你的模型ID>"

# 以下三项是可调超时/步数，不写则用默认值：
# modelRequestTimeoutSecs = 600    # 单次模型请求超时，默认 600，范围 1–86400
# workerRunTimeoutSecs = 21600     # worker 任务上限，默认 21600（6h），范围 1–604800
# maxAgentSteps = 999              # 单回合最大步数，默认 999

[providers.anthropic]               # provider id 自取，defaultProvider 引用它
baseUrl = "https://api.anthropic.com"
api = "anthropic_messages"
apiKey = "<用户本人的密钥>"          # 【D4：让用户本人填入】
# usageCalibration = true           # 默认 true，用量统计不可信的网关设 false

[[providers.anthropic.models]]
id = "<真实模型ID>"                 # defaultModel 引用它
name = "显示名"
contextWindow = 1000000
maxInputTokens = 900000             # 不得超过 contextWindow
maxOutputTokens = 100000            # 必须小于 contextWindow
# thinkingBudgetTokens = 65536      # 仅 anthropic_messages 可用，responses 禁止
supportedEfforts = ["low", "medium", "high", "xhigh", "max"]
defaultEffort = "high"              # 必须是 supportedEfforts 之一
# thinkingMode = "enabled"          # adaptive/enabled/disabled，enabled 要求 thinkingBudgetTokens
```

`responses` 协议（OpenAI Responses API 或兼容网关）的对应示例：

```toml
defaultProvider = "openai"
defaultModel = "<你的模型ID>"

[providers.openai]
baseUrl = "https://api.openai.com/v1"
api = "responses"
apiKey = "<用户本人的密钥>"          # 【D4：让用户本人填入】

[[providers.openai.models]]
id = "<真实模型ID>"
name = "显示名"
contextWindow = 1000000
maxInputTokens = 900000
maxOutputTokens = 128000
supportedEfforts = ["low", "medium", "high", "xhigh", "max"]
defaultEffort = "high"
# responses 模型不得配置 thinkingMode / thinkingBudgetTokens
```

要点（全部来自 `src/config.rs` 的校验逻辑，写错会拒绝启动）：

- `api` 只有两种取值，`responses` 与 `anthropic_messages`。
- **`baseUrl` 的拼接规则**。`responses` 会在 `baseUrl` 路径后拼 `responses`，
  例如 `https://api.openai.com/v1` 变成 `https://api.openai.com/v1/responses`。
  `anthropic_messages` 拼 `v1/messages`，但若 `baseUrl` 路径已以 `/v1` 结尾则只拼
  `messages`（`https://api.anthropic.com` 与 `https://api.anthropic.com/v1`
  都得到 `https://api.anthropic.com/v1/messages`）。
  `baseUrl` 必须是 http/https URL，不得带用户名、密码、查询串或 fragment。
- `supportedEfforts` 在 `responses` 下允许 `none/minimal/low/medium/high/xhigh/max`，
  在 `anthropic_messages` 下允许 `low/medium/high/xhigh/max`，`defaultEffort` 必须属于其中。
  `responses` 模型不得配置 `thinkingMode`/`thinkingBudgetTokens`。
- 配置文件**严格校验**。根级只认 `defaultProvider / defaultModel / providers / model /
  modelRequestTimeoutSecs / workerRunTimeoutSecs / maxAgentSteps / traceFilePath / workers /
  tui`，其余一律按未知键报错。例外是用户级 `$RUAGENT_HOME/config.toml` **允许 `[apns]`**，
  它在配置合并前被剥离，由 daemon 的通知通道单独读取（见第 8.6 节）。
  项目级 `<项目>/.ruagent/config.toml` 里写 `[apns]` 会被当作未知键直接拒绝。
- 配置合并顺序是内建默认值 → `$RUAGENT_HOME/config.toml`（用户级）→
  `<项目>/.ruagent/config.toml`（项目级）→ 命令行旗标，后者覆盖前者。
- CLI 旗标有 `--model <provider/model>`、`--max-steps`、`--request-timeout`、
  `--worker-timeout`、`--trace-file`、`--standalone`。
- **TOML 不会自动展开 `~` 或 `$HOME`**。本手册中所有要求绝对路径的配置项
  （`codexHome`、`keyFile`、`command`、`buildManifest`、`piCommand`、`launchDirectory`、
  `PI_CODING_AGENT_DIR`、`PI_ACP_DATA_DIR`、`CLAUDE_CONFIG_DIR` 等）都必须填写
  展开后的真实绝对路径，例如 `/Users/alice/.ruagent/codex-home` 而不是
  `~/.ruagent/codex-home`。
- 可选 `[tui]` 段。`theme = "auto"|"light"|"dark"|"terminal"`（默认 auto），
  `mouse = true|false`（默认 true）。
- **密钥处理【D4】**。把模板写好后让用户自己编辑填入 `apiKey`，建议
  `chmod 600 $RUAGENT_HOME/config.toml`。

### 4.4 验收

- **桌面路线**：配置错误会在桌面应用新建会话时明确报出。先完成第 7 章的构建，
  用第一条会话消息验证（见 7.4 节）。
- **终端路径**：在任意 git 项目目录执行

  ```sh
  cd <任意 git 项目目录>          # ruagent 按 cwd 所在 git 根识别项目，非 git 目录也可运行（功能受限）
  ~/.local/bin/ruagent config
  ```

  成功判据是输出 `Effective configuration sources`（含你的 config.toml 路径）、
  `Selected model: <provider>/<model>`、`Default worker: none configured`（尚未配置 worker 时）、
  三个超时/步数数值。失败判据是 `[application configuration] ...` 报错，按报错信息修正
  TOML（报错只给行号不给行内容，这是防泄密的故意设计）。

冒烟测试（可选，消耗少量真实 API 额度，先经用户同意）：

```sh
cd <任意 git 项目目录>
~/.local/bin/ruagent --standalone new "用一句话介绍你自己"
```

成功判据是无 daemon 的独立模式下 TUI 启动并完成一轮对话。
不带 `--standalone` 时，若 daemon 不可达会自动退回本地模式，效果一致，
`--standalone` 只是显式跳过 daemon。

### 4.5 注意点

- ruagent 没有 `--help`/`--version`。未知参数会被当作首轮提示词或会话参数，
  拼错子命令不会得到帮助文本。
- 主模型与 worker 是两套独立配置。主模型走 `apiKey` 直连服务商，
  worker 走各后端 CLI 自己的登录，互不影响。
- `ruagent` 在非 TTY 环境（管道/脚本）退化为逐行文本 REPL，不是错误。

---

## 5. 模块 B：终端路径的后台服务（daemon）

本章面向**主动选择终端路径**的用户。桌面路线的后台服务由桌面应用自己登记管理，
见第 7 章，桌面用户不要执行本章的手工安装。

daemon 是会话托管中心。TUI（默认 client 模式）、Desktop、iPhone 都连它，
断连不取消任务。它的三种运行方式如下。

| 模式 | 启动方式 | 适用 | 注意 |
|------|---------|------|------|
| ① standalone（无 daemon） | `ruagent --standalone` | 一次性验证、调试 | 功能一致但无托管/断连续跑，独立 TUI 不产生系统通知 |
| ② CLI 手动安装的 LaunchAgent | `ruagent daemon --install-agent` 生成 plist，用户自行 `launchctl bootstrap` | 只用终端、不装桌面端 | daemon 二进制是 plist 固化路径上的那个 |
| ③ Desktop 受管 LaunchAgent | 桌面应用内自动登记/启动（`daemon --managed`） | 桌面路线（推荐） | Mac 通知横幅只有这种模式才有 |

**互斥警告【务必向用户讲清】**

- 三种模式共用同一个 `$RUAGENT_HOME`，同一时刻只能有一个 daemon 实例
  （`daemon.lock` 单实例锁）。
- 方式 ② 和 ③ 的 LaunchAgent **标签同为 `ru.agent.daemon`**，同时装两份 plist
  会冲突。装了桌面端就用 ③，不要再装 ②。已装 ② 再装桌面端时，
  按 5.3 节的顺序迁移。

### 5.1 模式 ①：standalone

无需任何安装动作。验证：

```sh
cd <git 项目目录> && ~/.local/bin/ruagent --standalone new "hello"
```

### 5.2 模式 ②：CLI 手动安装 LaunchAgent（macOS）【D5】

前置是二进制已在最终稳定路径（见 4.2）。在最终路径上执行：

```sh
~/.local/bin/ruagent daemon --install-agent
```

它会**打印** plist 内容和安装指引（它自己什么都不安装）。按打印的指引，
由用户确认后执行（可让用户复制执行）：

```sh
# 1. 把打印的 plist 存为 ~/Library/LaunchAgents/ru.agent.daemon.plist
# 2. 建日志目录并装载（路径以实际打印为准）：
mkdir -p '<打印出的日志目录，默认 ~/.ruagent/daemon>'
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/ru.agent.daemon.plist
```

plist 的事实（`src/daemon/serve.rs`）：标签 `ru.agent.daemon`，`RunAtLoad` 且
**没有 KeepAlive**（daemon 被强退不会自动复活，这是设计），日志在
`$RUAGENT_HOME/daemon/daemon.log`，`RUAGENT_HOME` 非默认时会写入
`EnvironmentVariables`。生成后若移动了二进制，必须重新生成并重新装载 plist。

验收：

```sh
launchctl print gui/$(id -u)/ru.agent.daemon | head -5   # 能看到 state 等字段即已注册
ls $RUAGENT_HOME/daemon/                                  # 应出现 daemon.sock / daemon.lock / daemon.log
tail -5 $RUAGENT_HOME/daemon/daemon.log                   # 应有 "unix listener ready on ..."
```

随后在一个 git 项目目录里运行 `ruagent`（不带 `--standalone`）。此时走 client 模式，
由 daemon 托管会话，UI 与 standalone 一致。验收命令：

```sh
cd <git 项目目录> && ~/.local/bin/ruagent new "hello"
```

停止/卸载（需要时，**不要用 pkill**）：

```sh
launchctl bootout gui/$(id -u)/ru.agent.daemon            # 停止并注销（daemon 收到信号后优雅收尾）
rm ~/Library/LaunchAgents/ru.agent.daemon.plist           # 彻底卸载
# 停止后再次启动（plist 仍在时）：
launchctl kickstart -k gui/$(id -u)/ru.agent.daemon
```

### 5.3 从模式 ② 迁移到模式 ③（Desktop 受管后台服务）

已装 CLI 手动 LaunchAgent 的用户改装桌面端时，**必须按以下顺序迁移**，
不能直接用桌面端接管：

1. 停止并注销旧后台：

   ```sh
   launchctl bootout gui/$(id -u)/ru.agent.daemon
   ```

2. 删除手动安装的 plist：

   ```sh
   rm ~/Library/LaunchAgents/ru.agent.daemon.plist
   ```

3. 确认旧 daemon 已不在运行。`launchctl print gui/$(id -u)/ru.agent.daemon`
   应报“找不到服务”。（若此前曾脱离 launchd 手工启动过 `ruagent daemon`，
   等它自行退出即可，**不要**用 `pkill` 之类的命令查杀，见 1.3。）
4. 启动 `ruagent.app`，在“设置 → 后台服务”完成受管后台服务的登记与启动
   （见 7.3 节）。

### 5.4 升级注意（引用 README 发布说明）

- 升级二进制后，**先重启后台服务**（bootout 后重新 bootstrap，或桌面“正常重启”），
  再建新的隔离会话。
- 降级前必须先删除隔离会话（v2 schema 旧二进制读不了）。
- 检出功能要求 Git ≥ 2.36，合入指引（`$RUAGENT_HOME/session-merge.md`）要求 Git ≥ 2.40。

---

## 6. 模块 C：Worker 后端按需安装

通用规则（`src/config/workers.rs`）：

- worker 配置在 `$RUAGENT_HOME/config.toml`（或项目级 `.ruagent/config.toml`）的
  `[workers]` 段。不配 `[workers]` 则没有 worker 可用，主 agent 会如实告知。
- 一旦配置了任何 profile，**`defaultProfile` 必填**，且必须指向已配置的 profile。
- profile 名（`[workers.profiles.<id>]` 的 `<id>`）只能是 1–64 个
  ASCII 字母、数字、`-`、`_`。
- 本章所有路径字段都是绝对路径，且 TOML 不展开 `~`/`$HOME`（见 4.3）。
- worker 冒烟会消耗各后端的模型额度。在开始接入前与用户一次性商定，
  后续小节不再逐条重复。
- 本章各节的 `ruagent worker run` 冒烟命令是**终端路线**的示例。
  未独立安装 CLI 的桌面用户，在新建会话中明确指定所选 profile，
  派发相同的小任务即可达到同样的验证目的。

### 6.1 扫描授权、发现与后端选择（先做这步）

在装任何 worker 之前，按下面的顺序操作。

**第一步，询问扫描授权。** 向用户说明扫描的精确范围并征得同意：

- 只查询 PATH 上 `pi`、`claude`、`codex`、`agy`、`grok` 这几个命令的位置，
  用 shell 内建的 `command -v <名字>`，**不运行这些命令本身**。
  尤其不要不加核实就执行各 CLI 的 `--version`，有的命令（如 codex）
  不带专用环境运行时可能写配置目录。
- 只在用户明确指定的安装目录里，检查适配器或 GenericAgent 的非敏感版本元数据
  （`package.json`、`build.json`、`upstream.json`）或可执行文件是否存在。
- 想扩展到其他目录时，先把精确范围报给用户再次确认。不做全盘递归搜索。
- 不读取 `auth.json`、API key、钥匙串、浏览器 Cookie/历史/登录数据，
  不把任何凭据写进报告。

**第二步，获准后执行只读发现并报告。** 报告里逐项区分以下状态，措辞要精确：

- 已发现（路径是什么）。
- 未在获准范围内发现，这不等于机器没装，只是获准范围内没看到。
- 版本待核实，命令位置存在不等于已登录，更不等于与 ruagent 适配器要求的
  版本兼容，兼容版本按本章各小节的规则后续核实。
- 需要安装适配器或打补丁（pi、claude、codex、generic_agent 都有适配器层）。
- 登录状态未核实。扫描不读凭据，无法据此判断登录与否，报告里默认写这一档。
  只有当用户自己说明、或获准的正常验证给出认证错误时，才写“尚待用户登录”。
  已有有效登录一律复用，不要求重新登录。

**第三步，问用户接入哪些后端、默认 profile 用哪个。** 只安装和配置用户选中的后端。
机器上已有的合适安装直接复用，没被选中的一律不新装、不配置。`defaultProfile`
必须指向某个已配置的 profile（`src/config/workers.rs` 的硬性校验），
问用户时一并确认。

**用户拒绝扫描时**，尊重选择。改请用户手工提供路径，或由用户直接指定要装的
后端，也可以暂不接入任何 worker。拒绝扫描不阻塞桌面安装和其余任何部分。

### 6.2 项目文件夹的 Git 检查（打开项目或派发 worker 之前）

ruagent 把工作目录识别为“项目”，worker 派发对项目是否为 Git 仓库有硬性要求
（`src/project.rs`、`src/tool/work_agent.rs`）：

- **Pi、Claude Code、Codex、Antigravity、Grok 都要求 Git 项目**，
  非 Git 目录下派发直接失败。GenericAgent 浏览器 worker 可以在普通目录使用，
  主模型的普通会话在非 Git 目录也能用，只是这些 worker 派不出去。
- 所以打开工作项目或做 worker 冒烟之前，先检查**用户准备打开的项目文件夹**
  （不是刚克隆的 ruagent 源码仓库）。用只读命令，路径带引号：

  ```sh
  git -C "/absolute/path/to/project" rev-parse --is-inside-work-tree
  git -C "/absolute/path/to/project" rev-parse --show-toplevel
  ```

  第一条输出 `true`、第二条打印出顶层路径，说明该目录属于某个 Git 工作树，
  无需任何处理。注意**不要只检查目录下有没有 `.git` 文件夹**，git worktree
  的 `.git` 可以是文件，子目录也可能属于上级仓库。
  还要注意，**非零退出码不都等于“未初始化”**。Git 未安装、目录不存在、
  访问受限等探测错误会以不同的报错失败（例如目录不存在时 git 报
  cannot change to，而不是“不是 Git 仓库”），先把这类环境问题排查清楚，
  再下“需要初始化”的结论。

- 确实不属于任何 Git 工作树时，停下来告诉用户，**由用户本人**在确认的项目
  路径执行初始化：

  ```sh
  cd "/absolute/path/to/project"
  git init
  ```

  安装 agent 不能擅自替用户执行 `git init`，也不要自动 `git add`/`git commit`，
  不要改动全局 Git 配置。已有仓库的目录不要再初始化，更不要在仓库子目录里
  嵌套 `git init`。

- **已有提交的要求**。刚 `git init` 的仓库还没有任何提交，这不影响主模型会话
  和 Pi/Claude/Codex/Antigravity 的派发，但有两处确实需要已有提交，
  核实自 `src/worker/candidate.rs` 与 `src/app_server/handlers/sessions.rs`：
  - Grok 为每个任务从基线提交自建 worktree，基线取自 `HEAD^{commit}`，
    没有提交时任务失败；
  - 隔离会话从主目录 HEAD 提交创建 worktree，没有提交时创建被拒绝。
  遇到这两类需求时提醒用户先自己做好初始提交，不要把“有提交”说成所有
  worker 的强制前置。

- **已经用普通目录打开过的项目**。项目身份（`src/project.rs` 的 `ProjectIdentity`）
  按“Git 根哈希”或“非 Git 目录哈希”计算，二者不同。一个目录被作为非 Git 项目
  使用后又执行 `git init`，它会被识别为一个**新项目**，旧身份下的会话仍保留在
  原处。正确做法是初始化后重新通过桌面打开/导入该项目，让程序按 Git 项目识别，
  之后在新身份下新建会话使用。旧会话不会自动变成 Git 项目的会话，
  也不要去删除旧会话或任何数据。

### 6.3 pi（带补丁的 pi-acp 适配器）

**事实**：ruagent 通过打过补丁的 `svkozak/pi-acp` 调用用户独立安装的 Pi。
固定版本组合（`integrations/pi-acp/upstream.json`）是 pi-acp 0.0.34
（commit `04d0a15d…`）、**Pi 1.4.0**、ACP SDK 0.26.0。运行时逐项校验适配器产物哈希
和 `pi --version` 的精确匹配，**版本不符直接拒绝**。

前置【D3/D4】：

- 用户自行安装并配置好 Pi CLI（安装方式以 Pi 官方文档为准，本仓库不规定），
  `pi --version` 必须输出 `1.4.0`。Pi 的认证、默认模型、技能等都在 Pi 自己的
  配置里完成，ruagent 不管。
- Node ≥ 22.19、npm、Git。

构建适配器（在仓库根目录执行）：

```sh
npm --prefix integrations/pi-acp run build:adapter
```

脚本会克隆 `upstream.json` 锁定的 commit、应用 `patches/0001-reliability.patch`、
按上游 lockfile `npm ci`、typecheck 并跑适配器测试，产出
`<repo>/target/pi-acp/<构建ID>/build.json`（含适配器与所有权 preload 的路径和哈希）。
已有本地上游克隆时可用 `node integrations/pi-acp/build.mjs --source /absolute/path/to/pi-acp`
（未提交改动不会被复制）。

配置（`$RUAGENT_HOME/config.toml`）：

```toml
[workers]
defaultProfile = "pi"

[workers.profiles.pi]
backend = "pi"
buildManifest = "/absolute/path/to/target/pi-acp/<构建ID>/build.json"   # 绝对路径，必填
piCommand = "/absolute/path/to/pi"                                      # pi 可执行文件的绝对路径，必填
cancelGraceSecs = 5                                                      # 可选，1–60，默认 5

# [workers.profiles.pi.env]                                    # 可选，两个键都必须是绝对路径
# PI_CODING_AGENT_DIR = "/absolute/path/to/.pi/agent"          # Pi 原生配置/会话目录，默认 ~/.pi/agent
# PI_ACP_DATA_DIR = "/absolute/path/to/adapter-data"           # 默认 $RUAGENT_HOME/pi-acp
```

验收（项目须已通过 6.2 的 Git 检查）：

```sh
cd <git 项目目录>
ruagent worker run pi t1 "在项目里创建一个名为 hello.txt 的文件并写入 ok"
```

成功判据是任务正常派发、结束并给出终止状态。
注意，构建产物被手工改动后哈希校验会失败，重建适配器，不要改 manifest。

### 6.4 claude（claude-agent-acp）

**事实**：固定适配器 `@agentclientprotocol/claude-agent-acp` **0.117.1**
（捆绑 Claude Agent SDK 0.3.341、Claude Code 2.1.341）。ruagent 启动时校验版本，
非 0.117.1 拒绝。要求 Node ≥ 22。

安装：

```sh
cd <repo>/integrations/claude-agent-acp
npm ci          # 必须 npm ci，不要 npm install / npm update（会破坏版本锁定）
```

登录与凭据【D4】。ruagent 不管理登录，使用机器上 Claude Code 自己的配置：

- 订阅/Console 登录由用户本人在终端跑 `claude` 完成（凭据在 `~/.claude` 与钥匙串）。
- relay 或 API key 写在 `~/.claude/settings.json` 的 `env` 段
  （`ANTHROPIC_BASE_URL`、`ANTHROPIC_AUTH_TOKEN`、`ANTHROPIC_MODEL` 等），由用户本人操作。
- 代理必须用 `http://`。`socks5://` 不被读取，会话起不来。

配置：

```toml
[workers.profiles.claude]
backend = "claude_code"
command = "/absolute/path/to/integrations/claude-agent-acp/node_modules/.bin/claude-agent-acp"   # 绝对路径
# permissionMode = "bypassPermissions"   # 默认，可选 "default" / "acceptEdits" / "auto"，不支持 plan
# [workers.profiles.claude.env]          # 可选附加环境，禁止 CLAUDE_CODE_EXECUTABLE，
                                         # CLAUDE_CONFIG_DIR 如用必须是绝对路径
```

验收：`ruagent worker run claude c1 "创建 hello.txt 写入 ok"`。
无 TUI 前端时若遇到权限提问会 `needs_input` 结束，属预期，可在 TUI 里用
`/worker select` 回答。细节见 `integrations/claude-agent-acp/README.md`。

### 6.5 codex（codex-acp）

**事实**：固定适配器 `@agentclientprotocol/codex-acp` **2.14.1**（解析到
`@openai/codex` 0.177.4）。ruagent 校验适配器名与版本，不符拒绝。Node ≥ 22。

安装：

```sh
cd <repo>/integrations/codex-acp
npm ci
```

**选择 codexHome（向用户解释区别后由用户决定）**。`codexHome` 决定 worker 的
Codex 读写哪个 `CODEX_HOME`，两种方案均可由用户选择。

- **复用用户现有的 Codex home**。通常是展开后的 `~/.codex`，也可以是用户实际
  使用的自定义 home。该目录已有的配置与有效登录直接复用，不需要复制凭据、
  重新登录或另建目录。要如实告诉用户两点。第一，home 里 Codex 会读取的设置、
  MCP 服务器、hooks 与规则对 worker 同样生效。第二，worker 的任务会话与线程
  记录写进同一个目录，Codex 应用或 CLI 可能看到这些会话。worker 的审批与
  权限行为仍由配置的 `mode` 决定，与选择哪个 home 无关。
- **使用专用 codexHome**。配置、登录与会话数据独立于日常 Codex 使用，适合想
  分开管理 ruagent worker 的用户。代价是要在该目录准备可用的 provider 配置
  或登录（把 `model_provider`、`model`、`[model_providers.<name>]` 段写进
  `<专用目录>/config.toml`，或 `CODEX_HOME=<专用目录> codex login` 交互登录，
  都由用户本人完成）。没有 provider 或登录时任务以“Codex requires
  authentication”失败。

两种选法的 `codexHome` 都是配置里显式写出的、已存在的绝对路径，TOML 不展开
`~`/`$HOME`。配置示例只需替换这一行：

```toml
codexHome = "/absolute/path/to/codex-home"    # 专用目录
# 复用现有 home 时改为（二选一，不要两行同时生效）：
# codexHome = "/absolute/path/to/.codex"
```

另外注意以下事实：

- 设置了 `CODEX_HOME` 的 Codex 按所选目录正常读写自己的会话数据，这是授权接入
  后的原生行为，与安装扫描的“只读、未经同意不读凭据”是两回事。安装 agent 不
  直接查看或抄录 `auth.json`、API key、钥匙串，Codex 在执行授权任务时按自己的
  原生机制读取登录信息。
- 共享 home 不等于两个客户端能同时续接同一会话。Codex 对已有活跃写入者的
  thread 拒绝继续（`thread_active_writer`），ruagent 的 resume 绑定也保持不变。
- 更换 `codexHome` 后，旧绑定与新 home 不匹配，不能直接 resume，新会话正常
  可用。不迁移也不删除任何旧记录。
- 对专用 home 手工执行 `codex` 命令（包括 `codex --version`）都要带
  `CODEX_HOME=<专用目录>`，否则会写进 `~/.codex`。

配置：

```toml
[workers.profiles.codex]
backend = "codex"
command = "/absolute/path/to/integrations/codex-acp/node_modules/.bin/codex-acp"   # 绝对路径
codexHome = "/absolute/path/to/codex-home"   # 绝对路径，必须已存在。复用现有 home 还是专用目录见本节上文
# mode = "agent-full-access"     # 默认，可选 "read-only" / "workspace-write" / "agent"
# description = "..."            # 可选，主 agent 选择 worker 时展示
# [workers.profiles.codex.env]   # 可选，禁止 CODEX_HOME / CODEX_CONFIG / CODEX_PATH / INITIAL_AGENT_MODE
```

验收：`ruagent worker run codex x1 "创建 hello.txt 写入 ok"`。
已知边界是 computer use 在 macOS 上因系统权限问题目前不可用，需要专门授权步骤，
细节见 `integrations/codex-acp/README.md` 末节，普通编码任务不受影响。

### 6.6 generic_agent（真实浏览器 worker）

**事实**：需要**兼容版** GenericAgent ACP 前端 + TMWD 扩展 2.2.0
（上游原版没有必须的 native outcome/input/cleanup 契约，会被拒绝）。
兼容源 = 上游 `lsdefine/GenericAgent` commit `eaa2e6f14…` +
`integrations/generic-agent/patches/0001-native-acp-browser.patch`。
要求 Python 3.10–3.13。**已验证平台仅 macOS**。

前置【D7，全部用户亲自完成】：

- 用户真实使用的 Chrome/Chromium 浏览器。把兼容包内 `assets/tmwd_cdp_bridge/`
  以“解压的扩展”形式装入实际使用的浏览器配置（扩展能操作该配置的登录态，
  必须用户本人决定并操作）。
- GA 的模型凭据由用户本人运行 `configure_mykey.py` 输入。

获取兼容源（两条路，与维护方式有关，安装前向用户说明）：

1. 若拿到了已构建的兼容发行包（`genericagent-ruagent-0.2.0-<build>.tar.gz`），
   核对 `.sha256` 边车后解包到安装目录。
2. 自行从上游构建（需要上游仓库克隆）：

   ```sh
   python3 <repo>/integrations/generic-agent/package_compat.py \
     --ga-root /path/to/upstream/GenericAgent --out <repo>/target/generic-agent-release
   ```

   构建器自动 `git archive` 锁定 commit、套用补丁、剔除凭据与本地产物，
   生成带 SHA-256 边车的压缩包，解包后使用。

安装（在解包目录，下称 `<GA>`）：

```sh
cd <GA>
python3 -m venv .venv
.venv/bin/python -m pip install -e .
.venv/bin/python assets/configure_mykey.py     # 【D4】用户本人输入模型凭据
```

启动共享浏览器驱动（独立于 worker 任务进程，需长期运行）：

```sh
<GA>/.venv/bin/python TMWebDriver.py
```

更新后要重启该驱动并 reload 浏览器扩展。服务与扩展必须报告 `errorOutcome`，
否则任务以 `incompatible_browser_service` 被拒绝。

配置：

```toml
[workers.profiles.generic]
backend = "generic_agent"
command = "<GA>/.venv/bin/python"
args = ["-u", "<GA>/frontends/genericagent_acp_bridge.py"]
launchDirectory = "/absolute/path/to/GenericAgent"                          # 绝对路径，必填
description = "真实浏览器访问、渲染页面、交互与已有登录会话"
browserResource = "tmwebdriver:127.0.0.1:18766"                              # 默认即此值，改动需与前端一致
```

特点与验收：

- **唯一能在非 git 目录运行的 worker**。不占项目目录、不传 `cwd`，产物在它自己的
  任务目录（结果里的 `generic.artifact_directory`）。
- 任务间不保留会话，`resume_work_agent` 对 GA 任务会拒绝。延续工作靠新任务引用
  旧任务的 notes 文件。
- 验收。确认 `TMWebDriver.py` 在跑、扩展已加载后，
  `ruagent worker run generic g1 "打开 example.com 并报告标题"`。

### 6.7 antigravity（agy acp）

**事实**：直接运行官方 `agy` CLI 的 `agy acp` 子命令（ACP 协议 v1），
复用用户已有登录与设置。已在 agy 1.5.15（Darwin arm64）上验证握手、权限、取消、
续接。ruagent 不暴露 `--login`、`--gemini-dir` 等额外参数，只追加
`--log-file` 与可选的两个旗标。

前置【D3/D4】。用户自行安装官方 `agy` 并**亲自登录一次**，
`agy acp --login`（或交互式 `agy` 流程）。ruagent 从不代跑认证。

配置：

```toml
[workers.profiles.antigravity]
backend = "antigravity"
command = "/absolute/path/to/agy"          # 必填，绝对路径
# description = "可选描述"
# sandbox = false                          # true 则每次启动追加 --sandbox
# dangerouslySkipPermissions = false       # true 则每次启动追加 --dangerously-skip-permissions，
                                           # 工具自动批准完全交给 agy，仅覆盖工具批准，
                                           # 只对完全信任的任务开启
# [workers.profiles.antigravity.env]       # 仅非机密覆盖（如代理变量），不放凭据
```

验收：`ruagent worker run antigravity a1 "创建 hello.txt 写入 ok"`。
未开 `dangerouslySkipPermissions` 且无 TUI 时遇权限提问会 `needs_input`，属预期。

### 6.8 grok

**事实**：ruagent 以 `grok agent --no-leader --always-approve stdio` 启动 grok CLI
（ACP 协议）。配置只有一个字段：

```toml
[workers.profiles.grok]
backend = "grok"
command = "/absolute/path/to/grok"
```

前提与边界（与其它后端差异很大，务必告知用户）：

- grok CLI 由用户自行安装与认证【D3/D4】，验证时用的是 Grok 1.0.92。
  **Grok 会自动更新**，而 ruagent 严格核对其私有字段格式。更新后格式变化会让
  任务直接失败（报错含原始回包与 agent 版本），届时只能等 ruagent 适配。
- Grok 为每个任务**自建 git worktree**（从基线提交创建），返回候选提交，
  不自动合入。合入由项目目录会话按 `$RUAGENT_HOME/grok-merge.md` 指引执行。
- 只在 git 项目可用，且 `cwd` 必须是项目根。**隔离会话中 Grok 被拒绝**
  （它自己的 worktree 与隔离检出冲突）。
- 需要 Git ≥ 2.36，且项目已有至少一个提交（见 6.2 的“已有提交的要求”）。

验收：`ruagent worker run grok k1 "创建 hello.txt 写入 ok"`。

### 6.9 模块 C 总验收

- 终端路径：`cd <git 项目目录> && ruagent config`，成功判据是 `Default worker:`
  显示 `defaultProfile` 指定的 profile 名。
- 桌面路线：在桌面新建会话，明确指定用户实际选定的 profile 派发相同的小任务。
  需要验证多个 profile 时逐一指定，不要只验证默认那一个。
- 配置了多个 profile 时，按此前与用户商定的范围逐个做小额冒烟。

---

## 7. 模块 D：macOS 桌面端（Tauri，推荐路线）

### 7.1 前置

- **macOS arm64（Apple Silicon）**，硬限制。Intel Mac / 其它平台不要尝试【D8】。
- Rust ≥ 1.85。Node `^20.19` 或 `≥ 22.12`（建议 ≥ 22.19，与模块 C 统一）。
- 主模型配置已完成（4.3）。桌面端与终端使用同一份 `$RUAGENT_HOME` 数据。

### 7.2 构建

```sh
cd <repo>
bash desktop/scripts/build.sh
```

脚本做的事（`desktop/scripts/build.sh`）：release 构建内核
（`CARGO_TARGET_DIR=target/desktop-kernel`，目标 `aarch64-apple-darwin`）→ 复制为
`src-tauri/binaries/ruagent-aarch64-apple-darwin` sidecar → `npm ci` + `npm run build`
（前端）→ `tauri build`（`CARGO_TARGET_DIR=target/desktop-shell`）→ 校验 shell 与
sidecar 两个二进制共享同一随机 `buildId` 才报告成功。加 `--bundles app` 可只出 .app。
**桌面包自带内核并自己管理 daemon，走这条路不需要再执行 4.2 或第 5 章的手工安装。**

产物：

- `<repo>/target/desktop-shell/aarch64-apple-darwin/release/bundle/macos/ruagent.app`
- `<repo>/target/desktop-shell/aarch64-apple-darwin/release/bundle/dmg/ruagent_0.1.0_aarch64.dmg`

### 7.3 安装与首次启动【D5/D7，多处需要用户亲自确认】

1. 把 `ruagent.app` 复制到 `/Applications`（或用户选择的位置）。
2. **签名事实**。ad-hoc 签名、未公证，`spctl -a` 会拒绝。首次打开需要在
   系统设置 → 隐私与安全性 里允许（用户本人操作）。
3. 启动。`open -n /Applications/ruagent.app`（或 Finder 双击）。单实例，
   重复启动会交给已运行的实例处理。
4. **受管后台服务**。首次打开时应用会在“设置 → 后台服务”自动登记并启动 daemon
   （`daemon --managed`，plist 在 app bundle 内）。若 macOS 要求批准登录项，
   界面给出引导，由用户批准。**已按模式 ② 装过手工 plist 的用户，先按 5.3 节
   完成迁移再启动桌面端**，两份 plist 标签同为 `ru.agent.daemon`，并存会冲突。
   - 停止/正常重启只走“设置 → 后台服务”里的按钮（带原生确认框）。
   - 登录自启开关在同一页面。
5. 自定义 `$RUAGENT_HOME` 时的启动方式（需在没有任何实例运行时执行）：

   ```sh
   open -n --env RUAGENT_HOME=/path/to/home /Applications/ruagent.app
   ```

### 7.4 打开项目与会话验证

1. 打开工作项目前，先按 **6.2 节**完成项目文件夹的 Git 检查。
   非 Git 目录虽然也能建立普通会话，但 Pi/Claude/Codex/Antigravity/Grok
   都会派发失败，先处理好再导入。
2. 在桌面新建会话发一条消息（消耗主模型额度），同时终端 `ruagent sessions`
   （若装了 CLI）或桌面侧栏能看到同一会话，证明配置生效、daemon 托管正常。
   配置写错时错误会在新建会话时明确报出。

### 7.5 Mac 通知横幅

- **前提**。daemon 必须是受管桌面包内的那份（模式 ③）。裸 CLI 安装无通知身份，
  设置页会如实显示不可用。
- 开启【D7】。用户在 设置 → 系统通知 点“开启系统通知”，系统授权框此时才弹出
  （ruagent 从不自动弹窗）。
- 行为与边界（内容只有通用模板，不含标题/输入/路径，未登录的 Mac 不保证送达等）
  见仓库根 `NOTIFICATIONS.md`。

---

## 8. 模块 E：iPhone 远端、Tailscale 与推送通知

### 8.1 组成与前提

- Mac 端。daemon 已运行（桌面受管或手工安装），桌面端已安装。配对、授权等操作在桌面
  “设备与访问”页完成，这些 API 是 daemon 本地 socket 上的本地专用方法，
  没有现成 CLI 入口，**实际上必须有桌面端**，安装前先告知用户这一事实。
- iPhone。iOS 17+。Mac 上装有**完整 Xcode**（仅 Command Line Tools 不够，
  SwiftUI 宏插件不可用）。
- Tailscale。Mac 与 iPhone 登录**同一 tailnet**【D3/D6】。
- 推送（可选）。Apple Developer 账号签发 APNs 认证密钥（.p8）【D4】。

### 8.2 打开 daemon 远程监听器

远程监听只绑 `127.0.0.1:<port>` 的 `/ruagent` WebSocket，默认关闭。
**启用路径**是桌面“设备与访问”设置页启用并记下端口（用户操作）。
LAN/公网都到不了这个端口，对外唯一入口是 Tailscale Serve 的 tailnet-only 反代。

### 8.3 Tailscale Serve 反代【D6，用户确认后执行】

```sh
tailscale serve --bg --https=443 http://127.0.0.1:<port>
```

之后 `wss://<mac>.<tailnet>.ts.net/ruagent` 就是手机入口。**不要开 Funnel**
（公网暴露），serve 本身只在 tailnet 内可达。官方文档
`https://tailscale.com/kb/1312/serve`。

### 8.4 构建与安装 iPhone 客户端【D7】

1. 打开 `mobile/RuagentMobile.xcodeproj`，选择 scheme：
   - `RuagentMobileApp`（普通版）。无 entitlements，**免费签名即可安装**，
     功能完整但无 APNs 推送；
   - `RuagentMobileApp-Push`（Push 版）。使用
     `mobile/app/RuagentMobile.push-dev.entitlements`（development）/
     `RuagentMobile.push-prod.entitlements`（production），需要含推送能力的
     provisioning profile。
2. 首次运行前在 `mobile/Signing.local.xcconfig`（被 git 忽略）写一行
   `DEVELOPMENT_TEAM = <自己的团队编号>`（个人开发者账号即可）【用户本人操作】。
   也可以在 Xcode 的 Signing & Capabilities 里选团队，但 Xcode 会把编号写进
   `project.pbxproj`，这处改动不要提交。iPhone 数据线连接并在手机上信任该 Mac。
3. 无头编译验证（不签名、不部署）：

   ```sh
   cd <repo>/mobile && xcodebuild -project RuagentMobile.xcodeproj \
     -scheme RuagentMobileApp -destination 'generic/platform=iOS' build CODE_SIGNING_ALLOWED=NO
   ```

   注意 scheme 名是 `RuagentMobileApp`（`-scheme RuagentMobile` 会错误解析为库目标）。

### 8.5 配对与授权（全部在 Mac 本机确认）

1. 桌面“设备与访问”页生成配对邀请（一次性、约 10 分钟有效）。
2. iPhone App 配对页输入主机名 `<mac>.<tailnet>.ts.net` 与配对串
   `inviteId:secret`，或扫码（二维码内容 `ruagent://pair?host=…&code=…`）。
3. 手机显示“等待桌面批准”。回 Mac 在“设备与访问”页核对设备名后批准。
   批准后设备凭据存入 iPhone Keychain（`ThisDeviceOnly`，不进备份）。
4. 在 Mac 上导入项目（`project/import`，零会话的空文件夹也可以）并对该设备授权
   （`project/grant`）。未授权项目对手机完全不可见。导入前同样先过 6.2 的 Git 检查。
5. 撤销。`pair/revoke`（整台设备立即断开、凭据作废、需重新配对）与
   `project/revoke`（只撤单个项目，设备保持配对）是两种不同操作。

### 8.6 APNs 推送配置（可选）【D4】

在 Mac 的 `$RUAGENT_HOME/config.toml` 增加（只读用户级配置，项目级写 `[apns]`
会被当未知键拒绝，见 4.3）：

```toml
[apns]
keyFile = "/absolute/path/to/AuthKey_XXXXXXXXXX.p8"
keyId = "XXXXXXXXXX"
teamId = "TEAMID0000"
topic = "ru.agent.mobile"     # iOS app 的 bundle id
sandbox = false               # 开发签名（aps-environment development）用 true
```

事实与边界（`NOTIFICATIONS.md` 与 `src/notify/apns.rs`）：

- `keyFile` 是用户本人在 Apple Developer 后台签发的 APNs 认证密钥（.p8），
  权限必须 0600 或 0400 且属主为当前用户，否则拒绝使用。
- 密钥懒加载、只读不复制、日志永不出现密钥与设备 token。
- 密钥损坏后，修好文件，**按原启动方式重启 daemon**（受管安装是设置 → 后台服务 →
  正常重启）才生效。
- 端点固定为苹果两个 host，由 `sandbox` 布尔选择，没有自定义 endpoint。
- 不配 `[apns]` 时 App 照常安装使用，打开期间有前台本地提醒，后台无推送。
- 注册是自动的（配对/重连后推送能力就绪时自动注册一次）。系统权限弹窗只在用户
  手动点 App 内“开启通知”时出现。
- 推送内容只有通用模板与不透明 id，不含标题/输入/输出/路径。苹果 200 只代表
  APNs 接受，不代表送达。

### 8.7 验收

- iPhone 项目列表只显示已授权项目，新建会话首条消息直达。
  Mac 桌面/TUI 实时看到手机发出的原文与回复（两端同会话）。
- 断开手机网络后任务在 Mac 上继续，重连自动补齐。
- 推送（如配置）。关闭 App 后让一个长任务跑完，锁屏收到横幅，点击精确进入会话。
- 已知未验证项（项目方声明）。真机 APNs 送达、真横幅点击的端到端系统行为、
  签名/授权弹窗的真实系统交互，首次真机使用时现场确认。

---

## 9. 安装完成后的验收汇报模板

安装 agent 在结束时**必须**按下面的清单向用户汇报，逐项给真实结果，不许概括成“一切正常”。
汇报中不得出现任何凭据、API key、登录态内容。

```
## ruagent 安装汇报

### 安装路线与已安装模块
- 路线：桌面版（推荐） / 终端路径 ___
- [ ] 主模型配置：`config` 或首条会话消息的验证结果摘录 ___
- [ ] daemon：模式（桌面受管 / 手工 LaunchAgent / standalone）___，状态证据 ___
- [ ] 桌面端：app 路径 ___，后台服务页状态 ___
- [ ] iPhone（如安装）：构建变体（普通/Push）___，配对状态 ___，Tailscale serve 状态 ___

### Worker 扫描与接入
- 扫描授权：用户同意/拒绝 ___；获准的扫描范围（逐条列出实际执行了什么）___
- 发现结果（逐项，措辞按 6.1：已发现 / 未在获准范围内发现 / 版本待核实 / 需装适配器 / 尚待登录）___
- 用户选择接入的后端与 defaultProfile ___
- 实际接入与冒烟结果（每个后端一行，任务 ID 与终止状态，或“未做”）___
- 尚待完成项（登录、扩展安装、版本不符待处理等）___

### 项目 Git 检查
- 目标项目路径 ___，是否 Git 工作树 ___，如何处理（无需处理 / 用户自行 git init 后重开）___

### 留给用户手动完成的事项
- API Key / 登录（逐项列出哪些已做、哪些待做）___
- 系统权限（通知、登录项、浏览器扩展、iPhone 信任）___
- APNs 密钥与 [apns] 配置 ___

### 未通过/跳过项与原因
- ___（如实写，没有就写“无”）

### 数据与配置位置
- $RUAGENT_HOME = ___，config.toml 路径 ___，daemon 日志 ___
```

---

## 10. 附录：关键事实速查

| 事实 | 值 | 出处 |
|------|-----|------|
| `$RUAGENT_HOME` 默认 | `~/.ruagent`（`RUAGENT_HOME` 环境变量覆盖，必须绝对路径） | `src/project.rs` |
| 用户级配置 | `$RUAGENT_HOME/config.toml`，项目级 `<项目>/.ruagent/config.toml` | `src/app.rs` |
| `[apns]` 归属 | 仅用户级配置允许（合并前剥离），项目级写 `[apns]` 按未知键拒绝 | `src/config.rs` |
| 项目身份 | Git 项目按 git 根哈希，非 Git 目录按 `directory:` 前缀哈希，`git init` 后身份改变 | `src/project.rs` |
| worker Git 门槛 | Pi/Claude/Codex/Antigravity/Grok 要求 Git 项目，generic_agent 除外 | `src/tool/work_agent.rs` |
| 已有提交的要求 | Grok 基线与隔离会话 worktree 都需要 `HEAD^{commit}` | `src/worker/candidate.rs`、`src/app_server/handlers/sessions.rs` |
| daemon socket | `$RUAGENT_HOME/daemon/daemon.sock`（0600，目录 0700） | `src/daemon/state.rs` |
| daemon 日志 | `$RUAGENT_HOME/daemon/daemon.log` | 同上 |
| LaunchAgent 标签 | `ru.agent.daemon`（手工版与桌面受管版同名互斥） | `src/daemon/serve.rs`、`desktop/src-tauri/launchagents/` |
| 桌面受管 prefs | `~/Library/Application Support/dev.ruagent.desktop/daemon-prefs.json` | `src/daemon/managed.rs` |
| 协议版本 | v8（`initialize` 不匹配即拒绝） | `src/protocol.rs` |
| 通知开关状态 | `~/.ruagent/notify-state.json`（0600，损坏则投递整体停用） | `src/notify/state.rs` |
| Git 版本门槛 | 检出 ≥ 2.36，合入指引 ≥ 2.40 | `README.md` |
| workerRunTimeoutSecs 默认 | 21600 秒（6 小时） | `src/config.rs` |
| pi-acp 固定组合 | pi-acp 0.0.34 / Pi 1.4.0 / ACP SDK 0.26.0 | `integrations/pi-acp/upstream.json` |
| claude 适配器固定 | 0.117.1（SDK 0.3.341 / Claude Code 2.1.341） | `integrations/claude-agent-acp/package.json` |
| codex 适配器固定 | 2.14.1（@openai/codex 0.177.4） | `integrations/codex-acp/package.json` |
| GA 兼容版本 | compatibility 0.2.0 / 扩展 2.2.0 | `integrations/generic-agent/upstream.json` |
| iOS 最低版本 | iOS 17（IPHONEOS_DEPLOYMENT_TARGET = 17.0） | `mobile/RuagentMobile.xcodeproj` |
| 常用维护文件 | `$RUAGENT_HOME/session-merge.md`、`grok-merge.md`（配置了 grok 时自动生成） | `src/prompt.rs` |
