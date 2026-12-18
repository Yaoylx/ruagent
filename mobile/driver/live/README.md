# live-driver — 真实隔离 daemon 端到端驱动

对**真实的隔离 `ruagent` 二进制**（私有 0700 HOME、stub PATH、仅 loopback）
跑真 `KernelClient` + 真 `AppModel` 的端到端检查，另有一个 UDS 客户端扮演 Mac。

## 二进制：使用项目隔离目录，不碰共享 target/debug

先构建（若尚未构建）：

```
cd /Users/cx/Desktop/agent_rust
bash target/context-refactor/check.sh build
```

**绝不要**对 `target/debug` 或 `target/release` 重新 `cargo build`，也不要
写/删/替换任何已有二进制。`check.sh` 把构建隔离在
`target/context-refactor/`（CARGO_TARGET_DIR 指向该目录）。

## 运行（复制粘贴）

```
cd /Users/cx/Desktop/agent_rust/mobile
RUSWIFT=$(cat /tmp/ruswift-dir.txt 2>/dev/null)   # 或任何编译输出目录
# 编译（swiftc，无需 Xcode 工程签名）：
swiftc -emit-module -parse-as-library -module-name RuagentMobile -I "$RUSWIFT" \
  Sources/RuagentMobile/AppModel.swift Sources/RuagentMobile/Namespace.swift \
  -emit-module-path "$RUSWIFT/RuagentMobile.swiftmodule" \
  -emit-library -o "$RUSWIFT/libRuagentMobile.dylib" -L "$RUSWIFT" -lRuagentCore
swiftc driver/live/main.swift -I "$RUSWIFT" -L "$RUSWIFT" \
  -lRuagentCore -lRuagentMobile -o "$RUSWIFT/live-driver"
# 跑（参数顺序：二进制路径 [证据目录]）：
EV=$(mktemp -d /private/tmp/ruagent-live-evidence-XXXXXX) && chmod 700 "$EV"
DYLD_LIBRARY_PATH="$RUSWIFT" "$RUSWIFT/live-driver" \
  /Users/cx/Desktop/agent_rust/target/context-refactor/debug/ruagent "$EV"
```

退出码 0 = 全部检查通过。证据目录为私有 0700，只含纯文本 daemon 日志，
不含设备 token/哈希/配置。

## swift test 的 harness 同理

`mobile/Tests/TestSupport/DaemonHarness.swift` 用同一隔离约定：

- 设了 `RUAGENT_BINARY` 就必须存在（不存在即报错，绝不静默换二进制）；
- 未设时只用项目隔离的 `target/context-refactor/debug/ruagent`，
  缺失时报错并提示先 `bash target/context-refactor/check.sh build`；

```
cd /Users/cx/Desktop/agent_rust/mobile
swift test            # 默认用项目隔离二进制
RUAGENT_BINARY=/absolute/path/to/ruagent swift test   # 明确指定时
```
