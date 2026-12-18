# ruagent desktop

A Tauri 2 shell (`src-tauri/`) and a React frontend (`src/`) around the ruagent
user-level daemon (`ruagent daemon` on a Unix socket). macOS arm64 only.

## 界面语言（中/英双语）

The UI is bilingual: Simplified Chinese source strings are the translation
keys (`t("设置")` reads as the development language at every call site) and
`src/l10n/en.table.ts` is the one English table. 设置 → 语言 offers
跟随系统 / 中文 / English; the choice persists in the shell-owned
`~/Library/Application Support/dev.ruagent.desktop/ui-prefs.json` (atomic
writes) so the native menu, the trusted memory/session-delete dialogs and
the service confirmation dialogs follow the same choice — `system` is
resolved in the shell against the machine's preferred languages, never
re-implemented in the WebView. Switching applies live: components
subscribe through `useT()`, hook-free positions use `t()` which answers in
the language current at call time (already-rendered timeline notices keep
the language they were written in — they are history, not chrome).
`node scripts/verify-l10n.mjs` checks key coverage, untranslated residue
and module-level freeze positions. Operational shell diagnostics (service
plumbing errors) stay in the development language deliberately — same
boundary as the archive/l10n-v1 iteration.

## 外观（跟随系统 / 浅色 / 深色）

设置 → 语言与外观 → 外观 offers 跟随系统 / 浅色 / 深色, mirroring the
language row. The choice persists in the same shell-owned
`ui-prefs.json` as the `appearance` field. Files written before the
picker have no field and read as `system`. Either picker's write
preserves the other field, and the choice applies live. The WebView's
own `prefers-color-scheme` media query tracks the macOS appearance, so
the shell stores the preference without resolving `system` itself.
`src/appearance.ts` applies the effective appearance as the `dark` or
`light` class on `<html>`. Until the saved choice arrives the store
follows the media query, and the media-query branch in `tokens.css`
covers rendering before any JavaScript runs. Tokens, the `dark:`
variant and streamdown's shiki classes ride that cascade, and the
shark canvas resolves through `useEffectiveDark()`. The native menu
and the native dialogs follow the macOS system appearance regardless
of this choice. Real app restarts and the WKWebView system linkage are
not yet verified end to end. tests/theme_css.test.ts pins the two dark
blocks identical, tests/appearance.test.ts covers the store, and the
browser harness drives the picker in Chromium with an in-memory
fixture against emulated system flips.

## 后台服务（受管 LaunchAgent）

The app manages the daemon itself — no manual `launchctl` copying (plan
`nov29-mac-service`). In **设置 → 后台服务** you can:

- 第一次打开自动登记和启动。若需要系统批准，界面展示批准引导，批准后点击
  “继续启动”。首次失败或中断可以显式重试。用户主动停止后，重开、激活和轮询
  都不会复活后台。等待批准和旧构建诊断也显示在主界面。
- 看状态：运行/登记/审批/归属/活动，全部只读采集，断线时此页照样可达。
- 启动：显式 `launchctl kickstart`（不带 `-k`），壳持有 `managed-start.lock`
  flock 作为授权证据；launchd 是唯一启动者，应用从不 spawn 后台。
- 停止/正常重启：必经原生确认框，框里列真实活动计数（turn/admin/worker/
  待答问题、创建中会话单独计数、连接的设备数）；计数读不到就明说"未知"，
  绝不显示为零。确认后同一根控制连接复核实例身份才发 `daemon/shutdown`；
  停止接收新任务，取消 worker 并收尾，空闲会话也会关闭。期间 iPhone 暂时断开，
  重连后恢复。回复丢失（EOF）不影响收尾本身。
- 登录自启开关：只改偏好，绝不顺手启停正在运行的后台。
- 更新并启动后台必经原生确认。确认前后活动必须完整可知且为空，包括 turn、
  admin、worker、待答问题和创建中会话。最后一次检查后仍可能有新任务开始，
  确认框明确告知这类并发任务存在中断风险。确认绑定同一实例和控制连接。
  停止后核实 socket 无服务、实例锁空闲、归属明确且 launchd 无 pid，等待
  unregister 完成才 register。`spawn failed` 与 `OS_REASON_CODESIGNING` 会保留
  诊断并允许这条修复路径，SM 与 launchd 状态不一致时也重新核实全部证据。

边界：关窗/退出 GUI 不影响后台；远程（手机）连接永远到不了
`daemon/shutdown`/`forceExit` 等生命周期方法；窗口激活/重开/轮询永不改变
运行状态；prefs 损坏 fail-closed，只有显式修复才重置。已停用或需批准、非托管、
归属不明或活动不可确认时，检查操作不会接管、停止或注销后台。

首次连接验证完成前，窗口焦点、重开、⌘N 和侧栏业务入口不会读取项目或发送业务请求。
主界面的恢复入口位于工具栏下方，可滚动查看诊断。正常工作时不挂载服务观察，
仅受阻或打开设置时采集服务状态。目录恢复失败可直接点击“重试恢复目录”，
复用已验证的连接，不停止或重启后台。批准后的继续操作复用普通启动路径，
系统已自动启动正确后台时只连接。停止确认取消不保留错误。

发布包的 shell 和 sidecar 在一次打包中共享随机 `buildId`。本机 initialize 和
daemon/status 的字段可缺省，业务协议仍严格为生成的当前版本 8。桌面发布包只在
协议和完整构建 ID 一致、真实业务 initialize 再次验证成功后放行业务与通知。
相同 0.1.0、不同构建或旧版缺字段都会在主界面展示双方简短构建标识和协议，
由用户选择更新，检查本身不切换后台。开发 shell、CLI 和手机沿用严格协议判断。

管理连接只允许 initialize、daemon/status、daemon/activity、daemon/shutdown。
它可在同一未初始化连接上对已核实历史协议 5、6、7 重试一次握手。未知协议显示
明确不兼容，禁止猜测协商。以后升级协议时需审查历史四个管理方法及握手格式，
更新管理兼容范围和回归测试。可选构建字段不构成业务降级或手机握手的变化。

## Context budget display and compatibility

“上下文占用” is (input prediction + estimation-error margin) / effective input
capacity (context window minus max output, capped by max input). It is a
prediction, not measured occupancy. 80% warns; above 90% the runtime reminds the model to compress converged ranges; only a request that can no longer fit is replaced by a compression-only request. The
tool-result reserve only enters the send check. The inspector separates the previous request's
actual input (cache included, output excluded) from the next input prediction.
“上次缓存读取” always describes the historical request, including after model changes.
Prediction failure clears the current budget and shows an error; it does not undo a
successful model change or suppress independent working-state/memory notifications.

Old snapshots without the new prediction/calibration fields remain readable and
show unknown provenance, not zero or an inferred calibration setting. This is
**snapshot compatibility**, not support for mixing a new frontend with an old
kernel: `context/report` now accepts `retryFailed`, which older kernels with strict
parameter validation reject. Use the corresponding frontend and kernel together.

## Build

```sh
bash desktop/scripts/build.sh
```

The script builds the kernel in release mode (`CARGO_TARGET_DIR=target/desktop-kernel`)
and copies it to `src-tauri/binaries/ruagent-aarch64-apple-darwin`. It then runs
`npm ci` and `npm run build`, and finally `tauri build` (`CARGO_TARGET_DIR=target/desktop-shell`).
The script verifies both executable build IDs before reporting success. Pass
`--bundles app` to produce only the application bundle. Outputs include

- `target/desktop-shell/aarch64-apple-darwin/release/bundle/macos/ruagent.app`
- `target/desktop-shell/aarch64-apple-darwin/release/bundle/dmg/ruagent_0.1.0_aarch64.dmg`

The bundle is signed ad-hoc and not notarized, so `spctl -a` rejects both the .app and
the .dmg. A copy you download carries the quarantine attribute. To open it the first
time, allow it in System Settings → Privacy & Security.

## Launch the packaged app

Open `ruagent.app` from Finder, or from a shell:

```sh
open -n path/to/ruagent.app
```

The app reads `PATH` from your login shell (fix-path-env) before preparing its daemon connection,
so workers such as `grok` and `pi` are found even when it is launched from Finder.
It uses the same data as the terminal: `RUAGENT_HOME` or `~/.ruagent`. To use a
different home, quit the app first, then pass the variable at launch:

```sh
open -n --env RUAGENT_HOME=/path/to/home path/to/ruagent.app
```

Only one instance runs at a time. A second launch hands over to the running instance
and exits, so the variable takes effect only when no instance is running.

## Use your own kernel (development)

The development shell connects to an already running daemon at the selected
`RUAGENT_HOME` Unix socket. Service registration and automatic launch are disabled
outside the bundle. Start the development daemon separately with the same home.

Run from the repository root:

```sh
bash target/context-refactor/check.sh build   # kernel: target/context-refactor/debug/ruagent
npm --prefix desktop run build                # frontend: desktop/dist
TAURI_CONFIG='{"bundle":{"externalBin":null}}' CARGO_TARGET_DIR="$PWD/target/desktop-shell" \
  cargo build --manifest-path desktop/src-tauri/Cargo.toml   # shell: target/desktop-shell/debug/ruagent-desktop
target/context-refactor/debug/ruagent daemon  # separate terminal, chosen RUAGENT_HOME
target/desktop-shell/debug/ruagent-desktop
```

There is no dev server. The shell embeds `desktop/dist` when it is built, so rebuild the
shell after `npm run build`. `TAURI_CONFIG` drops the bundled sidecar from the debug build.
