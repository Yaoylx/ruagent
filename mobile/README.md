# ruagent iPhone 客户端 — 使用与验收指引

iPhone 原生 SwiftUI 客户端，经 Tailscale Serve（tailnet 私网 HTTPS）连回 Mac 上常驻的
`ruagent daemon`，查看/进入/新建 Mac 已授权的文件夹会话并派任务。Mac 桌面（Tauri）与
TUI（client 模式）经本机 Unix socket 连同一 daemon；手机断开不取消任何任务。

本文件**只写指引**：不代为安装/签名/加载 LaunchAgent，不代为配置 Tailscale。

## 构建变体（通知推送）

- 默认 `RuagentMobileApp` scheme / Debug / Release:**普通版**，无
  entitlements，免费签名可安装，原有功能完整；无 APNs 推送（设置页
  如实显示）。
- `RuagentMobileApp-Push` scheme / Debug-Push / Release-Push:**Push
  版**，分别带 development/production aps-environment，需要含推送
  能力的 provisioning；其余完全相同。

## 1. Mac 端一次性准备

### 1.1 安装并启动 daemon（launchd 是唯一启动者）

```sh
ruagent daemon --install-agent
```

按打印出的指引把 plist 存到 `~/Library/LaunchAgents/ru.agent.daemon.plist`，
建好日志目录后自行执行：

```sh
mkdir -p '<打印出的日志目录>'
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/ru.agent.daemon.plist
```

plist 只有 `RunAtLoad`、**没有 KeepAlive**：daemon 被强退后不会自动复活，
要回 Mac 手动 `launchctl kickstart -k gui/$(id -u)/ru.agent.daemon`（设计如此）。
验证存活：`launchctl print gui/$(id -u)/ru.agent.daemon`，日志在
`~/.ruagent/daemon/daemon.log`。桌面/TUI/手机都**不会**替你拉起 daemon。

### 1.2 打开远程监听器（默认关闭，唯一启用路径是桌面"设备与访问"页或 Local 客户端）

远程监听器只绑 `127.0.0.1:<port>` 的 `/ruagent` WebSocket，公网/局域网都不可达；
对外唯一入口是 Tailscale Serve 的 tailnet-only HTTPS 反代。在桌面"设备与访问"
设置页启用并记下端口（或任一 Local 客户端调用 `remote/configure{enabled,port}`）。

### 1.3 Tailscale Serve 反代（自行配置，本仓库不代执行）

按官方文档 `https://tailscale.com/kb/1312/serve`，把 tailnet HTTPS 反代到该端口，例如：

```sh
tailscale serve --bg --https=443 http://127.0.0.1:<port>
```

此后 `wss://<mac>.<tailnet>.ts.net/ruagent` 即手机入口。iPhone 需登录同一 tailnet。
Funnel（公网暴露）**不要开**；serve 本身只在 tailnet 内可达。

## 2. 配对与授权（全部在 Mac 本机确认）

1. 桌面"设备与访问"页生成**配对邀请**（一次性、约 10 分钟有效、高熵配对串）。
2. iPhone 打开 App → 配对页：输入主机名（`<mac>.<tailnet>.ts.net`）与配对串
   `inviteId:secret`，或扫码（二维码内容为 `ruagent://pair?host=…&code=…`）。
3. 手机显示"等待桌面批准"——此时回到 Mac，在"设备与访问"页核对**设备名**后批准
   （也可拒绝）。批准后手机收到设备凭据并存入 Keychain
   （`ThisDeviceOnly`，不进备份）。
4. 在 Mac 上**导入项目**（`project/import`，零 session 的空文件夹也可以成为一个
   项目）并对该设备**授权**（`project/grant`）。授权是按"这台手机↔这个项目"的；
   未授权项目对手机完全不可见。
5. 撤销分两种，行为不同：
   - **撤销整个设备**（`pair/revoke`）：该设备的连接**立即断开**，其设备 token
     作废，手机本地凭据/草稿/缓存清除，回到配对页，需重新配对。
   - **只撤销某个项目授权**（`project/revoke`）：设备本身仍然配对、token 不变、
     其余授权项目不受影响；手机只是看不到这个项目（项目从列表消失）。设备**不必**
     重新配对，也不需要清除设备凭据；要恢复访问在 Mac 上重新授权即可。

## 3. iPhone 端使用

- **项目列表**：只显示被授权的项目（含零 session 的空项目）。下拉刷新。
- **新建会话**：首条消息随创建一起发送（不存在空会话）；可选模型。创建成功后
  直接进入新对话。
- **会话页**：历史 + 实时流 + worker 进度卡（可展开）；worker 提问走右上角
  问题按钮的 sheet（权限选项/自由输入/忽略）。
- **停止**：工具栏"停止"是对**当前回合**的普通停止（`turn/stop{turnId}`）。
  手动停止不产生系统通知（自己的动作不是新闻）；会话内状态反馈照常。
  手机端**没有**关闭会话、强退 worker、强退 daemon 的任何入口——这些只有
  Mac 本机能做。
- **离开会话**（返回列表）只 detach 订阅；**断开网络/杀 App 不取消任务**，
  Mac 上继续跑，重连后自动补齐。
- **草稿**：输入框草稿按（服务器，设备，项目，会话）持久，报忙/断线/重启都不丢。
- **结果未知**：命令在发出后断线的，界面显示"结果未知"并附服务器可证实的提示。
  客户端**永不自动重发**；你可以选择"重发…"（有明确二次确认——若原命令已受理，
  重发会产生第二条消息/第二个会话）或"放弃"。发送中的请求显示"发送中"，不可重发。
  发送正文逐字按原样发送（只做空白判空，不改写内容）。

## 4. Mac 桌面/TUI 的对应行为

- 桌面/TUI(client 模式)/手机看到的是**同一个** session：手机发出的原文、回复、
  worker 进度与问答实时同步到各端。
- 桌面退出默认**只断开**（会话继续在 daemon 运行）；"全部关闭并退出"才会逐项
  确认后关闭。
- daemon 卡死时的紧急出口是 Mac 本机的 `daemon/forceExit`（进程级，打断该后台
  托管的**所有**会话，有二次确认，不自动重启）。手机没有此权限。

## 5. 现场验收清单（真机/现场才能验证的部分）

以下已在本机用真实隔离 daemon + 正式 Swift `KernelClient`/`AppModel` 端到端验证
（见 `target/context-refactor/mobile-live-evidence/` 与 `mobile/driver/live`）：
配对批准全流程、授权零 session 项目可见、`session/create`、Mac 端实时收到手机
原文（含空白逐字）与 turnId、忙时 `TURN_RUNNING` 保草稿、普通 stop、断线后任务
继续且 unknown 不自动重发、重连后 history/快照恢复、撤销立即失效。**未验证**
（需现场）：真机 iOS 构建/签名/部署、Tailscale-on-iPhone 实连、相机扫码、真
Keychain 行为、iOS 后台/前台切换下的实际断连时序。

构建注意：本仓库的标准验证路径是 **SwiftPM**（`swift test`、
`swift run ruagent-driver`）；裸 `swiftc` 配方已废弃。无 Xcode 只有
Command Line Tools 时 SwiftUI 宏插件不可用，UI 视图层（`Views.swift`）
需要装 Xcode 后验证。

**有 Xcode 的开发者**：直接双击打开 `mobile/RuagentMobile.xcodeproj`，选择
`RuagentMobileApp` scheme 与目标设备（你的 iPhone）。首次运行前在
`mobile/Signing.local.xcconfig`（被 git 忽略）写一行
`DEVELOPMENT_TEAM = <你的团队编号>`（个人开发者账号即可）；也可以在 Xcode 的
Signing & Capabilities 里选团队，但 Xcode 会把编号写进 `project.pbxproj`，
这处改动不要提交。iPhone 用数据线连接并在手机上信任该 Mac。`xcodebuild` 验证（不签名，仅编译）：
正式 app scheme 是 **RuagentMobileApp**（`-scheme RuagentMobile` 会错误解析
为 SPM 库目标，构建的不是 app）：
`cd mobile && xcodebuild -project RuagentMobile.xcodeproj -scheme RuagentMobileApp \
  -destination 'generic/platform=iOS' build CODE_SIGNING_ALLOWED=NO`。
该命令只做无头编译：不启动模拟器、不签名、不部署。
本次仓库工作只做了 generic SDK 无头构建（`CODE_SIGNING_ALLOWED=NO`，不启动
模拟器）；真机构建/签名/部署、相机扫码、真 Keychain、Tailscale-on-iPhone
属于需要现场验证的事项。

## 5.5 通知（会话停止推送）

iPhone 的原生推送由 Mac 上的 daemon 直连苹果 APNs 完成。**用户级**
配置（不是项目配置），在 Mac 的 `$RUAGENT_HOME/config.toml` 加 `[apns]`
节（密钥路径/权限/字段含义、行为与边界见仓库根 `NOTIFICATIONS.md`）。
未配置时 App 正常构建安装，仅在打开期间有本地提醒，设置页如实说明。
权限弹窗只在你手动点 App 内「开启通知」按钮时出现，App 不会自动弹。
**注册是自动的**：配对/重连后服务端推送能力转为 ready 时自动驱动一次
系统注册——不需要切一次前台或手动点第二次；系统权限与连接就绪的两种
先后顺序都收敛到恰好一次注册。密钥损坏时设置页说明「修好后需重启
Mac 服务」；新进程会重新读取密钥文件。live 实时通道只在 App 前台
呈现本地提醒，进入后台不呈现、回前台不重放；后台送达只有 APNs。
工程侧：entitlements 文件是 `mobile/app/RuagentMobile.push-dev.entitlements`
与 `mobile/app/RuagentMobile.push-prod.entitlements`（普通版 **没有**
entitlements 文件——这是有意的：免费签名可装），其中
`aps-environment` 需要你的签名 profile 包含推送能力；不含推送能力的
签名下注册失败会在设置页如实显示（推送注册行，与系统权限分行）。
普通版覆盖安装会向服务器做"仅能力"声明（无 token），清除推送能力
事实，不动密钥与用户偏好。

## 6. 开发与验证（本机，无需 iOS SDK）

旧的裸 `swiftc` 配方已废弃。标准路径是 SwiftPM 自带的可执行目标
`OfflineDriver`（源码在 `driver/DriverMain.swift`，`driver/live/` 为交互
联调驱动、不在该目标内）：

```sh
cd mobile
# 编译产物放仓库内私有 scratch（示例为 target/ 下目录，本仓库约定不入库）
swift run --scratch-path ../target/mobile-scratch ruagent-driver fixtures/wire
# 末尾打印 "N checks, 0 failures"；有失败时退出码非零、逐条 FAIL 打行。
```

loopback 联调驱动（非真机，`driver/live/main.swift`）不属于 SwiftPM 目标，
仍需参考其源码注释手动编译；它连本机隔离 daemon，模型端点不回应，
不碰真实模型账号。真机构建/签名/部署、相机扫码、真 Keychain、
Tailscale-on-iPhone 属于需要现场验证的事项（见§5）。
