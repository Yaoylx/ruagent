//! The shell's bilingual layer: Chinese source strings as keys, English
//! translations with {{vN}} positional placeholders — the same contract as
//! the frontend table (desktop/src/l10n/en.table.ts). Scope is deliberate
//! and matches the archive/l10n-v1 boundary: the native MENU, the TRUSTED
//! dialogs (memory decide, session delete — whose text the WebView must
//! never supply), and the service confirmation dialogs. Operational
//! diagnostics of the daemon plumbing stay in the product development
//! language; they are shell evidence, not interface copy.
//!
//! `tr_args` re-reads the preference on every call — the language picker
//! applies to the next dialog/menu build with no restart and no caching
//! staleness, at the cost of one tiny file read per dialog composition.

use crate::ui_prefs::{self, Language};

/// key (Chinese source) → English translation. {{v0}}..{{vN}} are the
/// positional substitution tokens, in the order the call sites pass them.
static EN: &[(&str, &str)] = &[
    // —— memory dialog (trusted; archive/l10n-v1 en-US wording)
    ("记忆范围：{{v0}}", "Scope: {{v0}}"),
    ("记忆种类：{{v0}}", "Kind: {{v0}}"),
    ("记忆条目：{{v0}}", "Entry: {{v0}}"),
    ("记忆引用：{{v0}}", "Reference: {{v0}}"),
    ("全局", "global"),
    ("项目", "project"),
    ("接受", "Accept"),
    ("拒绝", "Reject"),
    ("撤销规则", "Revoke"),
    ("取消", "Cancel"),
    ("接受这条经验提案？", "Accept this experience proposal?"),
    ("拒绝这条经验提案？", "Reject this experience proposal?"),
    ("撤销这条长期规则？", "Revoke this long-term rule?"),
    ("接受后它成为长期经验，之后的回合会用到。", "Once accepted it becomes long-term experience and later turns use it."),
    ("拒绝后提案失效，不会成为经验。", "Once rejected the proposal lapses and never becomes experience."),
    ("撤销后这条规则不再生效。", "Once revoked this rule stops applying."),
    // —— session delete dialog (trusted)
    ("删除", "Delete"),
    ("丢弃并删除", "Discard and delete"),
    ("只删目录和会话，保留分支", "Delete only the directory and session; keep the branch"),
    ("连分支一起彻底删掉", "Delete everything including the branch"),
    ("会话：{{v0}}", "Session: {{v0}}"),
    ("检出：{{v0}}，分支 {{v1}}", "Checkout: {{v0}}, branch {{v1}}"),
    ("存在", "present"),
    ("已不存在", "no longer exists"),
    ("分支 tip {{v0}}；{{v1}}", "branch tip {{v0}}; {{v1}}"),
    ("分支 tip {{v0}}；主目录没有合入目标", "branch tip {{v0}}; the main directory has no merge target"),
    ("分支已不存在", "The branch no longer exists"),
    ("分支已证明合入主目录", "The branch is proven merged into the main directory"),
    ("未证明合入：{{v0}}", "Merge not proven: {{v0}}"),
    ("未提交/未跟踪内容（共 {{v0}} 项）：", "Uncommitted/untracked content ({{v0}} total):"),
    ("被忽略的内容（共 {{v0}} 项，删除时一并丢失）：", "Ignored content ({{v0}} total, lost with the deletion):"),
    ("确认丢弃覆盖该目录下所有未提交、已暂存和被忽略的文件，包括确认之后才出现的，永久删除，没有隐藏备份。", "Confirming discards every uncommitted, staged, and ignored file under that directory — including any that appear after the confirmation — permanently, with no hidden backup."),
    ("彻底删掉后无法再通过分支找回这些提交。", "After a full deletion these commits can no longer be recovered through the branch."),
    ("确认按当前的状态清单生效：同一个脏文件再编辑一次不改变确认。", "The confirmation binds the current status list: editing the same dirty file again does not change it."),
    ("会话内容永久删除，没有隐藏备份。", "The session content is permanently deleted, with no hidden backup."),
    ("删除会话《{{v0}}》——分支未证明已合入", "Delete session \"{{v0}}\" — branch not proven merged"),
    ("删除会话《{{v0}}》？", "Delete session \"{{v0}}\"?"),
    ("主目录 {{v0}} 在 {{v1}}{{v2}}", "main directory {{v0}} at {{v1}}{{v2}}"),
    ("，领先 {{v0}} 个提交", ", {{v0}} commits ahead"),
    ("未命名会话", "Untitled session"),
    // —— native menu
    ("关于 ruagent", "About ruagent"),
    ("隐藏 ruagent", "Hide ruagent"),
    ("隐藏其他", "Hide Others"),
    ("全部显示", "Show All"),
    ("退出 ruagent", "Quit ruagent"),
    ("文件", "File"),
    ("新会话", "New Session"),
    ("关闭窗口", "Close Window"),
    ("编辑", "Edit"),
    ("撤销", "Undo"),
    ("重做", "Redo"),
    ("剪切", "Cut"),
    ("拷贝", "Copy"),
    ("粘贴", "Paste"),
    ("全选", "Select All"),
    ("窗口", "Window"),
    ("最小化", "Minimize"),
    ("缩放", "Zoom"),
    // —— service confirmation dialogs
    ("仍然重启", "Restart anyway"),
    ("仍然停止", "Stop anyway"),
    ("还有 {{v0}} 个会话有任务在运行", "{{v0}} sessions still have tasks running"),
    ("有 {{v0}} 个会话正在创建中", "{{v0}} sessions are being created"),
    ("停止后台", "Stop daemon"),
    ("确认时点有 {{v0}} 个会话存在真实活动：\n", "At confirmation time {{v0}} sessions had real activity:\n"),
    ("确认时点没有会话在运行任务。\n", "At confirmation time no session was running a task.\n"),
    ("另有 {{v0}} 个会话正在创建中（创建中的会话单独计数，不算在上面 {{v1}} 个内）。\n", "Another {{v0}} sessions are being created (creating sessions count separately, not inside the {{v1}} above).\n"),
    ("当前有 {{v0}} 台设备连接。\n", "{{v0}} devices are currently connected.\n"),
    ("停止期间，已连接的 iPhone 将暂时断开，重连后恢复；也会停止确认期间新开始的任务。", "During the stop, connected iPhones disconnect temporarily and recover on reconnect; tasks started during the confirmation are stopped too."),
    ("无法确认是否有任务在运行", "Cannot confirm whether tasks are running"),
    ("后台连接正常，但活动普查应答不可用。计数未知——这不是零。{{v0}}将正常关闭后台（取消 worker 并等待收尾），手机将暂时断开。", "The daemon connection is fine, but the activity survey answer is unavailable. Counts unknown — that is not zero. {{v0}} will shut the daemon down normally (cancelling workers and waiting for the drain); phones disconnect temporarily."),
    ("修复后台服务配置", "Repair daemon service configuration"),
    ("配置文件已损坏。修复将重置为默认配置（丢失登记记录；不影响后台数据目录本身）。继续吗？", "The configuration file is corrupt. Repairing resets it to defaults (losing the registration record; the daemon data directory itself is unaffected). Continue?"),
    ("修复", "Repair"),
    ("更新会重新登记并启动当前应用内的后台，手机将暂时断开，空闲会话将关闭。确认后会再次检查活动。旧后台没有原子空闲关闭能力，最后一次检查后新启动的并发任务仍有中断风险。\n", "Updating re-registers and starts the daemon inside this app; phones disconnect temporarily and idle sessions close. Activity is checked again after confirmation. The old daemon cannot close atomically when idle, so tasks started after the final check still risk interruption.\n"),
    ("后台 {{v0}} / 构建 {{v1}} / 协议 {{v2}} / pid {{v3}}\n桌面构建 {{v4}} / 协议 {{v5}}\n", "daemon {{v0}} / build {{v1}} / protocol {{v2}} / pid {{v3}}\ndesktop build {{v4}} / protocol {{v5}}\n"),
    ("已确认后台无服务、实例锁空闲且 launchd 无 pid。将修复登记并启动。\n", "Confirmed: no service answers, the instance lock is free, and launchd has no pid. Registration will be repaired and the daemon started.\n"),
    ("数据目录 {{v0}}", "data directory {{v0}}"),
    ("未知", "unknown"),
    ("更新并启动后台", "Update and start daemon"),
    ("更新并启动", "Update and start"),
    ("已取消", "Cancelled"),
    ("确认框没有返回结果", "The confirmation dialog returned no result"),
    // —— control.rs activity lines inside the confirmation dialogs
    ("回合进行中", "turn running"),
    ("管理操作进行中", "management operation running"),
    ("{{v0}} 个 worker", "{{v0}} workers"),
    ("{{v0}} 个待答问题", "{{v0}} pending questions"),
    ("会话 {{v0}} {{v1}}", "session {{v0}}: {{v1}}"),
    ("后台连接失败 {{v0}}", "cannot connect to the background service: {{v0}}"),
    ("后台 RPC 失败 {{v0}}", "background RPC failed: {{v0}}"),
    ("无法核实本机 daemon 身份 {{v0}}", "cannot verify the local daemon identity: {{v0}}"),
    ("initialize 缺少 protocolVersion", "initialize lacks protocolVersion"),
    ("initialize 协议无效 {{v0}}", "invalid initialize protocol: {{v0}}"),
    ("后台协议 {{v0}}，桌面协议 {{v1}}，需要更新后台", "daemon protocol {{v0}}, desktop protocol {{v1}} — the daemon needs an update"),
    ("发布包缺少构建标识，请重新打包", "the release build lacks a build identifier; rebuild the package"),
    ("后台需要更新。后台 {{v0}} / 协议 {{v1}}，桌面 {{v2}} / 协议 {{v3}}", "the daemon needs an update. Daemon {{v0}} / protocol {{v1}}, desktop {{v2}} / protocol {{v3}}"),
    ("无构建标识", "no build identifier"),
    ("后台协议 {{v0}}，桌面协议 {{v1}}。此协议尚无经过验证的管理兼容路径，不能更新该实例", "daemon protocol {{v0}}, desktop protocol {{v1}}. No verified management-compatibility path exists for this protocol; the instance cannot be updated"),
    ("后台 initialize 协议与本次握手协议 {{v0}} 不一致 {{v1}}", "the daemon's initialize protocol disagrees with this handshake's protocol {{v0}}: {{v1}}"),
    ("后台没有按本机 daemon 身份应答 {{v0}}", "the peer did not answer as the local daemon: {{v0}}"),
    ("后台身份应答不一致 {{v0}} / {{v1}}", "inconsistent daemon identity answers: {{v0}} / {{v1}}"),
    ("后台 status 无法核实 {{v0}}", "cannot verify the daemon status: {{v0}}"),
    ("管理连接不允许 {{v0}}", "the management connection does not allow {{v0}}"),
    ("管理请求超时", "management request timed out"),
    ("后台关闭了连接", "the daemon closed the connection"),
    ("后台 JSON 无法解析 {{v0}}", "cannot parse the daemon's JSON: {{v0}}"),
    ("后台回复缺少 result", "the daemon's reply lacks a result"),
    ("后台实例身份发生变化，已中止", "the daemon instance identity changed; aborted"),
    ("服务端协议字段无效 {{v0}}", "invalid server protocol field: {{v0}}"),
    ("后台协议不一致，服务端协议无法确认 {{v0}}", "protocol mismatch; the server protocol cannot be determined: {{v0}}"),
    ("后台仍有 {{v0}} 个活动会话、{{v1}} 个创建中会话，未执行更新。{{v2}}", "the daemon still has {{v0}} active sessions and {{v1}} starting sessions; the update was not performed. {{v2}}"),
    ("，", ", "),
    ("、", ", "),
    ("无法确认后台活动 {{v0}}", "cannot determine daemon activity: {{v0}}"),
    ("后台活动统计不一致，未执行更新", "inconsistent daemon activity counts; the update was not performed"),
    ("后台服务配置损坏，拒绝连接任何 home；请在「设置 → 后台」中修复。{{v0}}", "the daemon configuration is corrupt; refusing to connect to any home. Repair it in Settings → Background. {{v0}}"),
    ("还没有连接后台", "not connected to the daemon yet"),
    ("initialize 失败", "initialize failed"),
    ("连接已关闭，后台会话可能仍在运行", "the connection is closed; daemon sessions may still be running"),
    ("后台尚未满足业务连接条件", "the daemon does not yet meet the conditions for a business connection"),
    ("连不上后台 {{v0}}：{{v1}}。在「设置 → 后台」中查看状态并启动。", "cannot reach the daemon at {{v0}}: {{v1}}. Check its state and start it in Settings → Background."),
    ("不能复制后台连接：{{v0}}", "cannot duplicate the daemon connection: {{v0}}"),
    ("后台构建验证尚未完成，暂不发送业务请求", "the daemon build verification has not finished; business requests are held"),
    ("应用正在退出，后台不再接受请求", "the app is quitting; the daemon no longer accepts requests"),
    ("后台不可用：{{v0}}", "the daemon is unavailable: {{v0}}"),
    ("与后台的连接已断开：{{v0}}", "the connection to the daemon dropped: {{v0}}"),
    ("与后台的连接已关闭", "the connection to the daemon is closed"),
    ("后台尚未就绪，请检查后台服务状态", "the daemon is not ready yet; check the background service state"),
    ("后台在回复之前断开了连接", "the daemon disconnected before replying"),
    ("窗口还没有订阅后台", "the window has not subscribed to the daemon yet"),
    ("后台握手超时", "the daemon handshake timed out"),
    ("验证期间连接已变化", "the connection changed during verification"),
    ("读取后台输出失败：{{v0}}", "cannot read the daemon's output: {{v0}}"),
    ("后台输出了一行不是 JSON 的内容（{{v0}}）：{{v1}}", "the daemon output a line that is not JSON ({{v0}}): {{v1}}"),
    ("后台发来了请求 {{v0}}；协议里没有服务器到客户端的请求", "the daemon sent a request {{v0}}; the protocol has no server-to-client requests"),
    ("后台的回复对应不上任何请求：{{v0}}", "the daemon's reply matches no pending request: {{v0}}"),
    ("后台断开了连接", "the daemon disconnected"),
    ("initialize 由壳在订阅时发送", "initialize is sent by the shell when subscribing"),
    ("{{v0}} 只能经过壳的原生确认框（memory_decide_confirmed）", "{{v0}} must go through the shell's native confirmation dialog (memory_decide_confirmed)"),
    ("session/delete 只能经过壳的原生确认框（session_delete_confirmed）", "session/delete must go through the shell's native confirmation dialog (session_delete_confirmed)"),
    ("daemon/shutdown 只能经过壳的原生确认流程（service_request_stop）", "daemon/shutdown must go through the shell's native confirmation flow (service_request_stop)"),
    ("{{v0}} 只能经过壳的原生流程", "{{v0}} must go through the shell's native flow"),
    ("PATH 没有修复成功，请修复登录 shell 配置后重新打开应用", "PATH could not be repaired; fix your login shell configuration and reopen the app"),
    ("首次启动仍在进行，请稍后重试", "the first startup is still in progress; try again shortly"),
    ("memory/show 的结果没有 ref：{{v0}}", "the memory/show result has no ref: {{v0}}"),
    ("session/delete 报告的 kind 无法识别：{{v0}}", "unrecognized kind in the session/delete report: {{v0}}"),
    ("session/delete inspect 没有报告", "session/delete inspect returned no report"),
    ("隔离会话的删除报告缺少 digest", "the isolated session's delete report lacks a digest"),
    ("未知语言偏好 {{v0}}；接受 system/zh/en", "unknown language preference {{v0}}; expected system/zh/en"),
    ("保存语言偏好失败：{{v0}}", "cannot save the language preference: {{v0}}"),
    ("未知外观偏好 {{v0}}；接受 system/light/dark", "unknown appearance preference {{v0}}; expected system/light/dark"),
    ("保存外观偏好失败：{{v0}}", "cannot save the appearance preference: {{v0}}"),
    ("服务操作线程失败：{{v0}}", "the service operation thread failed: {{v0}}"),
    ("内部错误：控制连接丢失", "internal error: the control connection was lost"),
    ("不能从登录 shell 读取 PATH（fix-path-env）：{{v0}}。内核没有启动。", "cannot read PATH from the login shell (fix-path-env): {{v0}}. The kernel was not started."),
    ("路径为空", "the path is empty"),
    ("路径包含 NUL 字符", "the path contains a NUL character"),
    ("只接受以 / 开头的绝对路径：{{v0}}", "only absolute paths starting with / are accepted: {{v0}}"),
    ("无法访问路径 {{v0}}：{{v1}}", "cannot access the path {{v0}}: {{v1}}"),
    ("文件不存在：{{v0}}", "the file does not exist: {{v0}}"),
    ("无法解析路径 {{v0}}：{{v1}}", "cannot resolve the path {{v0}}: {{v1}}"),
    ("无法读取路径 {{v0}} 的类型：{{v1}}", "cannot read the type of {{v0}}: {{v1}}"),
    ("打不开 {{v0}}：{{v1}}", "cannot open {{v0}}: {{v1}}"),
    ("无法在 Finder 中显示 {{v0}}：{{v1}}", "cannot show {{v0}} in Finder: {{v1}}"),
    ("open_local_path 任务失败：{{v0}}", "the open_local_path task failed: {{v0}}"),
    ("HOME 未设置", "HOME is not set"),
    ("无法定位 prefs：{{v0}}", "cannot locate the prefs: {{v0}}"),
    ("无法读取 {{v0}}：{{v1}}", "cannot read {{v0}}: {{v1}}"),
    ("prefs 损坏（{{v0}}）：{{v1}}", "prefs corrupt ({{v0}}): {{v1}}"),
    ("未知 version {{v0}}", "unknown version {{v0}}"),
    ("homeOverride 不是绝对路径", "homeOverride is not an absolute path"),
    ("prefs 序列化失败：{{v0}}", "cannot serialize the prefs: {{v0}}"),
    ("无法执行 launchctl：{{v0}}", "cannot run launchctl: {{v0}}"),
    ("读取 launchctl 输出失败：{{v0}}", "cannot read launchctl output: {{v0}}"),
    ("launchctl {{v0}} 超过 {{v1}} 秒无响应，按未知处理", "launchctl {{v0}} did not respond within {{v1}} seconds; treated as unknown"),
    ("等待 launchctl 失败：{{v0}}", "waiting for launchctl failed: {{v0}}"),
    ("launchctl print 退出码 {{v0}}：{{v1}}", "launchctl print exited with {{v0}}: {{v1}}"),
    ("print 输出不含本服务标识，无法确认是本 job 的信息", "the print output lacks this service's identifier; cannot confirm it is this job's info"),
    ("print 存在多余闭合块", "print output has an extra closing block"),
    ("print 根块之后还有内容", "print output has content after the root block"),
    ("print 重复 managed_by", "print output repeats managed_by"),
    ("print 重复 parent bundle identifier", "print output repeats the parent bundle identifier"),
    ("print 重复 program identifier", "print output repeats the program identifier"),
    ("print 的 pid 行无法解析：{{v0}}", "cannot parse the pid line of print output: {{v0}}"),
    ("print 重复 state", "print output repeats state"),
    ("print 重复 last exit reason", "print output repeats the last exit reason"),
    ("print 重复 path", "print output repeats path"),
    ("print 输出未完整闭合", "print output is not fully closed"),
    ("print 同时报告 pid 和未运行状态", "print output reports both a pid and a not-running state"),
    ("print 输出既无 pid 也无明确未运行状态，无法证明进程状态", "print output has neither a pid nor a definite not-running state; the process state cannot be proven"),
    ("RUAGENT_HOME（{{v0}}）不是绝对路径；拒绝一切", "RUAGENT_HOME ({{v0}}) is not an absolute path; refusing everything"),
    ("环境变量 RUAGENT_HOME（{{v0}}）与已绑定的受管 home（{{v1}}）不一致；不会启动、迁移或新建任何数据目录", "the environment variable RUAGENT_HOME ({{v0}}) disagrees with the bound managed home ({{v1}}); nothing will be started, migrated, or created"),
    ("{{v0}} 已存在且不是目录", "{{v0}} exists and is not a directory"),
    ("register 异常返回 {{v0}}{{v1}}", "register returned abnormally: {{v0}}{{v1}}"),
    ("：{{v0}}", ": {{v0}}"),
    ("unregister 异常返回 {{v0}}{{v1}}", "unregister returned abnormally: {{v0}}{{v1}}"),
    ("非 macOS 平台", "not a macOS platform"),
    ("status 返回异常码 {{v0}}", "status returned an abnormal code {{v0}}"),
    ("后台应答缺少 pid/sockPath，无法确认实例", "the daemon's answer lacks pid/sockPath; the instance cannot be confirmed"),
    ("launchctl print 失败：{{v0}}", "launchctl print failed: {{v0}}"),
    ("job 由 SMAppService 提交，但无法读取本应用的 bundle 标识来核对归属", "the job was submitted by SMAppService, but this app's bundle identifier cannot be read to verify ownership"),
    ("print 未提供来源路径，无法归属该 job", "print provided no source path; the job cannot be attributed"),
    ("launchd 中已存在同名 job，来源不是本应用（{{v0}}）；拒绝操作", "launchd already has a job of the same name whose source is not this app ({{v0}}); refusing to operate"),
    ("无法确认 launchd 中同名 job 的归属（{{v0}}）；拒绝操作", "cannot confirm the ownership of the same-named job in launchd ({{v0}}); refusing to operate"),
    ("后台已在运行但不是任何受管 job（可能是手工 CLI 启动）；仅连接使用，不登记不重启", "a daemon is answering but is no managed job (possibly a manually started CLI instance); connect-only — it will not be registered or restarted"),
    ("实例锁被持有但无法核实对应运行实例（可能有 CLI/容器后台正在启动）；拒绝登记", "the instance lock is held but no corresponding running instance can be verified (a CLI/container daemon may be starting); registration refused"),
    ("实例锁状态未知（{{v0}}）；拒绝登记", "the instance lock state is unknown ({{v0}}); registration refused"),
    ("launchd pid {{v0}} 与应答后台 pid {{v1}} 不一致，不能管理该实例", "the launchd pid {{v0}} disagrees with the answering daemon's pid {{v1}}; the instance cannot be managed"),
    ("应答后台未由本应用托管", "the answering daemon is not managed by this app"),
    ("launchd 归属无法确认为本应用 {{v0}}", "the launchd ownership cannot be confirmed as this app: {{v0}}"),
    ("无法确定本应用的 sidecar 路径", "cannot determine this app's sidecar path"),
    ("应答后台的程序路径不是本应用的 sidecar，不能管理该实例", "the answering daemon's executable path is not this app's sidecar; the instance cannot be managed"),
    ("业务验证后后台实例已变化，未记录连接完成，请重新连接", "the daemon instance changed after business verification; the connection completion was not recorded — reconnect"),
    ("home 冲突未解决（{{v0}}）；拒绝登记", "the home conflict is unresolved ({{v0}}); registration refused"),
    ("后台协议不兼容（{{v0}}），无法安全管理该实例；拒绝登记", "the daemon protocol is incompatible ({{v0}}); the instance cannot be managed safely — registration refused"),
    ("后台 socket 不可达（{{v0}}）——无法证明实例状态；拒绝登记", "the daemon socket is unreachable ({{v0}}) — the instance state cannot be proven; registration refused"),
    ("后台尚未应答，无法核实托管实例", "the daemon has not answered yet; the managed instance cannot be verified"),
    ("无法确认 launchd 归属 {{v0}}", "cannot confirm the launchd ownership: {{v0}}"),
    ("同名服务来自其他位置 {{v0}}，不能由本应用管理", "the same-named service comes from another location {{v0}} and cannot be managed by this app"),
    ("系统注销尚未完成，请等待完成后重新检查", "the system unregistration is not complete; re-check after it finishes"),
    ("prefs 损坏，不执行任何服务动作；请先在设置中修复。{{v0}}", "the prefs are corrupt; no service action is performed. Repair them in Settings first. {{v0}}"),
    ("保存登记 home 和尝试状态失败 {{v0}}", "cannot save the registered home and attempt state: {{v0}}"),
    ("登记状态已变化，请重新检查后继续", "the registration state changed; re-check before continuing"),
    ("register 后状态未就绪 {{v0}}", "the state is not ready after register: {{v0}}"),
    ("{{v0}}，保存失败原因时出错 {{v1}}", "{{v0}}; additionally, saving the failure reason failed: {{v1}}"),
    ("保存首次连接完成状态失败 {{v0}}", "cannot save the first-connection completion state: {{v0}}"),
    ("后台正在收尾，请稍后重新连接", "the daemon is wrapping up; reconnect shortly"),
    ("launchd 报告后台启动失败，请使用「更新并启动后台」修复登记", "launchd reports the daemon failed to start; use “Update and start the daemon” to repair the registration"),
    ("需要先在系统设置中批准 ruagent 的后台服务；批准前不能启动", "ruagent's background service must be approved in System Settings first; it cannot start before approval"),
    ("系统登记与 launchd 状态不一致，请使用「更新并启动后台」", "the system registration disagrees with the launchd state; use “Update and start the daemon”"),
    ("登记状态为 {{v0}}，不能启动", "the registration state is {{v0}}; cannot start"),
    ("平台不支持", "platform not supported"),
    ("登记状态为 {{v0}}，不能启动（不是明确的已批准登记）", "the registration state is {{v0}}; cannot start (not a definite approved registration)"),
    ("无法确认 launchd job 归属（{{v0}}），拒绝启动", "cannot confirm the launchd job ownership ({{v0}}); start refused"),
    ("launchd 中的同名 job 不属于本应用（{{v0}}），拒绝启动", "the same-named job in launchd does not belong to this app ({{v0}}); start refused"),
    ("无法读取 launchd 状态，拒绝启动", "cannot read the launchd state; start refused"),
    ("有后台在应答但 launchd 中没有受管 job（可能是手工 CLI 实例）；仅连接使用，不启动不接管", "a daemon is answering but launchd has no managed job (possibly a manually started CLI instance); connect-only — it will not be started or taken over"),
    ("home 冲突未解决；拒绝启动", "the home conflict is unresolved; start refused"),
    ("后台正在收尾，不能启动", "the daemon is wrapping up; cannot start"),
    ("后台状态无法确认，未启动", "the daemon state cannot be confirmed; not started"),
    ("kickstart 失败 {{v0}} {{v1}}", "kickstart failed: {{v0}} {{v1}}"),
    ("register 后启动失败 {{v0}} {{v1}}", "start after register failed: {{v0}} {{v1}}"),
    ("后台在 15 秒内未就绪。{{v0}}", "the daemon was not ready within 15 seconds. {{v0}}"),
    ("后台正在收尾", "the daemon is wrapping up"),
    ("后台已停止；但服务现在需要系统设置批准，未自动重启——请在系统设置批准后手动启动", "the daemon stopped; the service now requires approval in System Settings and was not restarted automatically — start it manually after approving"),
    ("后台已停止；但 launchd job 归属无法确认属于本应用，未自动重启——请检查设置页", "the daemon stopped; the launchd job ownership cannot be confirmed as this app and it was not restarted automatically — check the settings page"),
    ("120 秒内未能确认后台完全退出（可能仍有会话在收尾）；设置页会显示真实状态，可稍后重试停止", "the daemon's full exit could not be confirmed within 120 seconds (sessions may still be wrapping up); the settings page shows the real state — retry the stop later"),
    ("写入登录自启设置失败：{{v0}}", "cannot write the launch-at-login setting: {{v0}}"),
    ("prefs 未损坏，无需修复", "the prefs are not corrupt; nothing to repair"),
    ("修复写入失败：{{v0}}", "the repair write failed: {{v0}}"),
    ("开发环境不支持服务登记", "service registration is not supported in the development environment"),
    ("登记状态需要批准或无法确认，请先检查系统设置", "the registration state needs approval or cannot be confirmed; check System Settings first"),
    ("无法确认服务属于本应用 {{v0}}", "cannot confirm the service belongs to this app: {{v0}}"),
    ("无法确认后台活动，未执行更新", "cannot confirm daemon activity; the update was not performed"),
    ("后台状态无法确认，未执行更新 {{v0}}", "the daemon state cannot be confirmed; the update was not performed: {{v0}}"),
    ("批准或登记状态发生变化，未执行更新", "the approval or registration state changed; the update was not performed"),
    ("服务归属无法确认 {{v0}}", "the service ownership cannot be confirmed: {{v0}}"),
    ("确认后后台实例或状态已变化，请重新检查并确认", "the daemon instance or state changed after the confirmation; re-check and confirm again"),
    ("批准状态发生变化，未注销", "the approval state changed; not unregistered"),
    ("注销未确认完成，未重新登记", "the unregistration was not confirmed complete; not re-registered"),
    ("批准状态发生变化，未重新登记", "the approval state changed; not re-registered"),
    ("批准状态发生变化，未停止后台", "the approval state changed; the daemon was not stopped"),
    ("daemon/shutdown 返回异常：{{v0}}", "daemon/shutdown returned abnormally: {{v0}}"),
    ("（无 daemon.log）", "(no daemon.log)"),
    ("daemon.log 为空。", "daemon.log is empty."),
    ("daemon.log 末尾：\n{{v0}}", "end of daemon.log:\n{{v0}}"),
    ("无法打开启动锁 {{v0}}：{{v1}}", "cannot open the start lock {{v0}}: {{v1}}"),
    ("另一个启动操作正在进行中", "another start operation is in progress"),
    ("启动锁加锁失败：{{v0}}", "cannot lock the start lock: {{v0}}"),
    ("锁文件目录不可读：{{v0}}", "the lock file directory is unreadable: {{v0}}"),
    ("锁文件无法打开：{{v0}}", "cannot open the lock file: {{v0}}"),
    ("实例锁检查失败 {{v0}}", "the instance lock check failed: {{v0}}"),
    ("尚未确认 socket 无服务、实例锁空闲和 launchd 无 pid {{v0}}", "not yet confirmed: no service on the socket, the instance lock free, and no pid in launchd: {{v0}}"),
    ("无法定位 ui-prefs：{{v0}}", "cannot locate the ui-prefs: {{v0}}"),
    ("ui-prefs 损坏：未知 version {{v0}}", "ui-prefs corrupt: unknown version {{v0}}"),
    ("ui-prefs 损坏（{{v0}}）：{{v1}}", "ui-prefs corrupt ({{v0}}): {{v1}}"),
    ("ui-prefs 序列化失败：{{v0}}", "cannot serialize the ui-prefs: {{v0}}"),
];

/// Translate one Chinese source string into the effective language.
/// zh returns the key itself (it IS the source); en looks the table up
/// and falls back to the key with a loud stderr note — a missing entry
/// is a development error, never a blank dialog.
pub fn tr(key: &str) -> String {
    tr_args(key, &[])
}

pub fn tr_args(key: &str, args: &[&str]) -> String {
    tr_in(ui_prefs::effective_language(), key, args)
}

pub fn tr_in(language: Language, key: &str, args: &[&str]) -> String {
    if language == Language::Zh {
        return substitute(key, args);
    }
    let translated = EN.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
    match translated {
        Some(text) => substitute(text, args),
        None => {
            eprintln!("ruagent-desktop: l10n missing shell key: {key}");
            substitute(key, args)
        }
    }
}

fn substitute(text: &str, args: &[&str]) -> String {
    // Single-pass over the template: values are data, never re-scanned —
    // a session title or branch literally containing "{{v0}}" must not be
    // substituted a second time.
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find("{{v") {
        out.push_str(&rest[..open]);
        let after = &rest[open + 3..];
        let digit_count = after.bytes().take_while(u8::is_ascii_digit).count();
        if digit_count > 0 && after[digit_count..].starts_with("}}") {
            let index: usize = after[..digit_count].parse().unwrap_or(usize::MAX);
            match args.get(index) {
                Some(value) => out.push_str(value),
                // Unknown index: the raw token stays visible, never blank —
                // and the pre-token text was already emitted above.
                None => {
                    out.push_str("{{v");
                    out.push_str(&after[..digit_count + 2]);
                }
            }
            rest = &after[digit_count + 2..];
        } else {
            // Not a token: emit the opening verbatim and continue after it.
            out.push_str("{{v");
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scans one source file for `tr`/`tr_args`/`tr_in` call sites and
    /// extracts their literal keys. Keys are single-line literals
    /// throughout the crate (no concatenation, no multiline), so this
    /// small extractor is exact; any other shape is a scan error, never
    /// silently skipped — a refactor introducing one fails the build.
    fn extract_keys(source: &str) -> (Vec<String>, Vec<String>) {
        let mut keys = Vec::new();
        let mut errors = Vec::new();
        let bytes = source.as_bytes();
        let mut at = 0;
        while let Some(found) = source.get(at..).and_then(|rest| rest.find("tr").map(|i| i + at)) {
            at = found + 2;
            // word boundary: an identifier char before `tr` means a longer name
            if found > 0 && (bytes[found - 1].is_ascii_alphanumeric() || bytes[found - 1] == b'_') {
                continue;
            }
            let rest = &source[found + 2..];
            let (tr_in_call, skip) = if rest.starts_with("_args(") {
                (false, "_args(".len())
            } else if rest.starts_with("_in(") {
                (true, "_in(".len())
            } else if rest.starts_with('(') {
                (false, 1)
            } else {
                continue;
            };
            let mut cursor = found + 2 + skip;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if tr_in_call {
                // skip the leading language argument up to its comma
                let Some(comma) = source[cursor..].find(',').map(|i| i + cursor) else {
                    errors.push(format!("byte {found}: tr_in without a language argument"));
                    continue;
                };
                cursor = comma + 1;
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
            }
            if cursor >= bytes.len() || bytes[cursor] != b'"' {
                // Not a plain literal. The crate's deliberate non-literal
                // shapes, each resolved exactly:
                //  1. `tr_in(language, key, &[])` — the `tr` closure
                //     definition of the compose modules: `key` is the
                //     parameter, validated at the closure's literal use
                //     sites. Exact shape only.
                //  2. `tr(CONSTANT)` — a same-file `const NAME: &str`
                //     key (the compose/decide shared-source constants).
                //  3. `tr(if … { "a" } else { "b" })` — literals inside
                //     a small expression; every Han literal in the
                //     balanced argument list is a candidate key.
                // Anything else errors — a genuinely dynamic key must
                // never pass silently.
                let mut depth = 1usize;
                let mut scan = cursor;
                let mut found_literal = false;
                let mut arg_text = String::new();
                while scan < bytes.len() && depth > 0 {
                    match bytes[scan] {
                        b'(' | b'[' | b'{' => depth += 1,
                        b')' | b']' | b'}' => depth -= 1,
                        b'"' => {
                            let mut end = scan + 1;
                            while end < bytes.len() {
                                match bytes[end] {
                                    b'\\' => end += 2,
                                    b'"' => break,
                                    _ => end += 1,
                                }
                            }
                            if end >= bytes.len() {
                                errors.push(format!("byte {found}: unterminated literal"));
                                break;
                            }
                            let raw = &source[scan + 1..end];
                            if raw.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c)) {
                                found_literal = true;
                                keys.push(unescape(raw));
                            }
                            scan = end;
                        }
                        _ => {}
                    }
                    scan += 1;
                }
                if depth == 0 {
                    arg_text = source[cursor..scan - 1].trim().to_owned();
                }
                if !found_literal {
                    // shape 1: the tr-closure definition body
                    let is_closure_body = tr_in_call
                        && source[found - 40..found].contains("key: &str|")
                        && arg_text == "key, &[]";
                    // shape 2: a bare CONSTANT resolved in the same file
                    let constant_key = if !is_closure_body
                        && !arg_text.is_empty()
                        && arg_text.chars().all(|c| c.is_ascii_uppercase() || c == '_')
                        && arg_text.chars().any(|c| c.is_ascii_uppercase())
                    {
                        let needle = format!("const {arg_text}: &str = \"");
                        source.find(&needle).and_then(|at| {
                            let rest = &source[at + needle.len()..];
                            rest.find('"').map(|end| unescape(&rest[..end]))
                        })
                    } else {
                        None
                    };
                    if is_closure_body {
                        // validated at the closure's literal use sites
                    } else if let Some(key) = constant_key {
                        keys.push(key);
                    } else {
                        errors.push(format!("byte {found}: key is neither a literal nor a known constant/expression"));
                    }
                }
                continue;
            }
            // scan the literal on bytes; backslash escapes consume two
            let mut end = cursor + 1;
            let mut closed = false;
            while end < bytes.len() {
                match bytes[end] {
                    b'\\' => end += 2,
                    b'"' => {
                        closed = true;
                        break;
                    }
                    _ => end += 1,
                }
            }
            if !closed {
                errors.push(format!("byte {found}: unterminated literal"));
                continue;
            }
            keys.push(unescape(&source[cursor + 1..end]));
        }
        (keys, errors)
    }

    /// Unescapes exactly the sequences the table comparison needs.
    fn unescape(raw: &str) -> String {
        let mut key = String::with_capacity(raw.len());
        let mut chars = raw.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('n') => key.push('\n'),
                    Some('t') => key.push('\t'),
                    Some('"') => key.push('"'),
                    Some('\\') => key.push('\\'),
                    other => {
                        key.push('\\');
                        if let Some(o) = other {
                            key.push(o);
                        }
                    }
                }
            } else {
                key.push(c);
            }
        }
        key
    }

    /// Every `tr`/`tr_args`/`tr_in` literal key in the crate must have an
    /// EN table entry — otherwise English mode silently renders Chinese
    /// inside native dialogs.
    #[test]
    fn every_tr_key_has_an_en_entry() {
        let mut missing = Vec::new();
        let mut errors = Vec::new();
        let mut count = 0usize;
        // Resolve THIS file's directory instead of assuming `src`:
        // file!() is relative to the compiling crate root, so this lands
        // on desktop/src-tauri/src both in the desktop crate and in the
        // root crate's tests/daemon.rs, which includes lang.rs by path.
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(file!())
            .parent()
            .expect("lang.rs parent dir")
            .to_path_buf();
        for entry in std::fs::read_dir(&src_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") || path.ends_with("lang.rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            let (keys, scan_errors) = extract_keys(&source);
            errors.extend(scan_errors.iter().map(|e| format!("{}: {e}", path.display())));
            for key in keys {
                count += 1;
                if !EN.iter().any(|(table_key, _)| *table_key == key) {
                    missing.push(format!(
                        "{} :: {}",
                        path.display(),
                        key.chars().take(50).collect::<String>()
                    ));
                }
            }
        }
        assert!(errors.is_empty(), "unparseable tr call sites: {errors:?}");
        assert!(missing.is_empty(), "tr keys missing from the EN table ({count} keys scanned): {missing:?}");
        assert!(count > 80, "expected the crate's full key surface, only scanned {count}");
    }

    #[test]
    fn extractor_handles_the_key_shapes() {
        let (keys, errors) = extract_keys(
            r##"
            crate::lang::tr("纯 key");
            tr_args("带 {{v0}} 参数\n", &[&x]);
            tr_in(crate::lang::Language::En, "显式 \"引号\"", &args);
            let other = extract_keys; // not a tr call
        "##,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(keys, ["纯 key", "带 {{v0}} 参数\n", "显式 \"引号\""]);
    }

    #[test]
    fn substitution_is_positional_and_order_free() {
        assert_eq!(
            substitute("{{v1}} then {{v0}}", &["a", "b"]),
            "b then a"
        );
    }

    #[test]
    fn values_are_never_rescanned_for_tokens() {
        // User data that literally contains a token passes through
        // byte-exact — it is data, not a template.
        assert_eq!(
            substitute("{{v0}} / {{v1}}", &["{{v1}}", "x"]),
            "{{v1}} / x"
        );
        // Unknown indices keep the raw token visible, never blank — and
        // the text before them is emitted exactly once (the empty-prefix
        // case above cannot see a duplicated prefix).
        assert_eq!(substitute("{{v2}}", &["a"]), "{{v2}}");
        assert_eq!(substitute("pre {{v2}} post", &["a"]), "pre {{v2}} post");
        // Tokens malformed at the edges stay verbatim.
        assert_eq!(substitute("{{vx}} {{v}}", &["a"]), "{{vx}} {{v}}");
    }

    #[test]
    fn table_entries_have_balanced_tokens() {
        // Every {{vN}} token of the key must appear in the translation —
        // a dropped token leaks the raw placeholder into the dialog.
        let token = |text: &str, n: usize| text.contains(&format!("{{{{v{n}}}}}"));
        for (key, en) in EN {
            for n in 0..6 {
                if token(key, n) {
                    assert!(token(en, n), "key {key:?} token v{n} missing in {en:?}");
                }
            }
        }
    }

    #[test]
    fn no_duplicate_keys() {
        for (i, (key, _)) in EN.iter().enumerate() {
            assert!(
                !EN[..i].iter().any(|(k, _)| k == key),
                "duplicate key: {key:?}"
            );
        }
    }
}
