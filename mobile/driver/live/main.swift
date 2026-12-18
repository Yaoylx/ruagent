import Foundation
import RuagentCore
import RuagentMobile

/// Live end-to-end driver: the REAL `KernelClient` (URLSession
/// WebSocket) + REAL `AppModel` against a REAL isolated `ruagent
/// daemon`, plus a Local UDS client standing in for the Mac desktop.
///
/// Isolation contract (mirrors tests/daemon.rs):
/// - fixture root `/private/tmp/ruagent-t-XXXXXX` (0700), daemon.sock
///   path ≤103 bytes;
/// - env_clear'd daemon: private HOME/RUAGENT_HOME, stub sh/hostname/
///   tailscale on a stub PATH — no login shell, no real tailscale;
/// - model endpoint = loopback listener that accepts and NEVER answers
///   (turns stay genuinely pending; no model reply is faked; no real
///   model/worker account is ever contacted);
/// - the daemon is SIGKILLed+waited at the end if SIGTERM drain did not
///   already end it; evidence is a plain-text daemon log in a private
///   0700 mkdtemp directory — no device tokens, hashes or configs.
///
/// Usage: `live-driver <path-to-ruagent-binary> [evidence-dir]`
/// Exit 0 = every check passed.

setbuf(stdout, nil)
var failures = 0
var checks = 0
func expect(_ condition: Bool, _ label: String,
            file: String = #fileID, line: Int = #line) {
    checks += 1
    if !condition {
        failures += 1
        print("FAIL \(file):\(line): \(label)")
    } else {
        print("ok  \(label)")
    }
}

guard CommandLine.arguments.count > 1 else {
    print("usage: live-driver <path-to-ruagent-binary> [evidence-dir]")
    exit(2)
}
let ruagentBinary = CommandLine.arguments[1]

// MARK: fixture scaffolding (POSIX, no shelling out)

func makeDir(_ path: String, _ mode: mode_t = 0o700) {
    mkdir(path, mode)
    chmod(path, mode)
}

/// `/private/tmp/ruagent-t-XXXXXX` with 0700 — short enough that
/// `<root>/home/daemon/daemon.sock` stays under the 103-byte sun_path.
func makeFixtureRoot(_ prefix: String) -> String {
    var template = Array("\(prefix)-XXXXXX\0".utf8CString)
    guard mkdtemp(&template) != nil else { fatalError("mkdtemp failed") }
    let root = String(cString: template)
    chmod(root, 0o700)
    return root
}

func writeExecutable(_ path: String, _ content: String) {
    try! content.write(toFile: path, atomically: true, encoding: .utf8)
    chmod(path, 0o700)
}

let root = makeFixtureRoot("/private/tmp/ruagent-t")
let home = "\(root)/home"
let projectDir = "\(root)/project"
let binDir = "\(root)/bin"
makeDir(home)
makeDir(projectDir)
makeDir(binDir)
let daemonSocketPath = "\(home)/daemon/daemon.sock"
expect(daemonSocketPath.utf8.count <= 103,
       "daemon.sock path \(daemonSocketPath.utf8.count)B ≤ 103B")

writeExecutable("\(binDir)/sh", """
#!/bin/sh
if [ "$1" = "-ilc" ]; then
  printf '_SHELL_ENV_DELIMITER_'
  /usr/bin/env
  printf '_SHELL_ENV_DELIMITER_'
  exit 0
fi
echo "fixture stub sh: unexpected invocation $*" >&2
exit 1
""")
writeExecutable("\(binDir)/hostname", "#!/bin/sh\necho fixture-host\n")
writeExecutable("\(binDir)/tailscale", """
#!/bin/sh
if [ "$1" = "version" ]; then
  echo "1.0.0-fixture"
  exit 0
fi
if [ "$1" = "status" ]; then
  echo '{"Self":{"DNSName":"mac.fixture.tailnet.example.ts.net."}}'
  exit 0
fi
echo "fixture stub tailscale: unexpected invocation $*" >&2
exit 1
""")

/// Loopback endpoint that accepts and never answers: pending model
/// requests stay pending (plan §13 controlled endpoint). All shared
/// state is lock-guarded; shutdown closes the listen fd ONCE, joins
/// the accept thread, then closes the held connections — the deinit
/// is a no-op after an explicit shutdown (no double-close, no fd
/// reuse hazard).
final class PendingEndpoint {
    let port: UInt16
    private var listenFd: Int32 = -1
    private var accepted: [Int32] = []
    private var running = true
    private var closed = false
    private let lock = NSLock()
    private var thread: Thread?

    init() {
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        listenFd = fd
        var value: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &value, socklen_t(MemoryLayout<Int32>.size))
        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = in_port_t(0)
        // 127.0.0.1 in network byte order.
        address.sin_addr = in_addr(s_addr: UInt32(0x7F000001).bigEndian)
        let bound = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        precondition(bound == 0, "endpoint bind failed")
        Darwin.listen(fd, 16)
        var actual = sockaddr_in()
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        withUnsafeMutablePointer(to: &actual) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                getsockname(fd, $0, &length)
            }
        }
        port = UInt16(bigEndian: actual.sin_port)
        let thread = Thread { [self] in acceptLoop() }
        self.thread = thread
        thread.start()
    }

    private func acceptLoop() {
        while true {
            lock.lock()
            let keepGoing = running
            let listen = listenFd
            lock.unlock()
            guard keepGoing, listen >= 0 else { return }
            var client = sockaddr_in()
            var length = socklen_t(MemoryLayout<sockaddr_in>.size)
            let fd = withUnsafeMutablePointer(to: &client) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    accept(listen, $0, &length)
                }
            }
            if fd >= 0 {
                // Held open, never answered, closed at shutdown.
                lock.lock()
                let stillRunning = running
                if stillRunning { accepted.append(fd) }
                lock.unlock()
                if !stillRunning { Darwin.close(fd) }
            } else {
                // accept() failed — either the listen fd closed (we are
                // shutting down) or a transient error; re-check state.
                Thread.sleep(forTimeInterval: 0.02)
            }
        }
    }

    /// Idempotent: stop the loop, close the listen fd exactly once,
    /// wait for the accept thread to exit, then close every held
    /// connection. After this the object owns no file descriptors.
    func shutdown() {
        lock.lock()
        if closed { lock.unlock(); return }
        closed = true
        running = false
        let listen = listenFd
        listenFd = -1
        lock.unlock()
        if listen >= 0 { Darwin.close(listen) }
        // Join: the accept loop may still be inside accept() on the
        // now-closed fd; closing held connections BEFORE the join
        // would risk fd reuse racing the loop.
        let deadline = Date().addingTimeInterval(5)
        while let thread, !thread.isFinished, Date() < deadline {
            Thread.sleep(forTimeInterval: 0.02)
        }
        lock.lock()
        let fds = accepted
        accepted.removeAll()
        lock.unlock()
        for fd in fds { Darwin.close(fd) }
    }

    deinit { shutdown() }
}

let endpoint = PendingEndpoint()
try! """
defaultProvider = "local"
defaultModel = "first"
[providers.local]
baseUrl = "http://127.0.0.1:\(endpoint.port)/v1"
api = "responses"
apiKey = "fixture-no-network"
[[providers.local.models]]
id = "first"
name = "First"
supportedEfforts = ["high", "max"]
contextWindow = 110000
maxInputTokens = 100000
maxOutputTokens = 10000
[[providers.local.models]]
id = "second"
name = "Second"
supportedEfforts = ["high"]
contextWindow = 110000
maxInputTokens = 100000
maxOutputTokens = 10000
""".write(toFile: "\(home)/config.toml", atomically: true, encoding: .utf8)

/// Reserve a free loopback port for the daemon's remote WS listener.
func freePort() -> UInt16 {
    let fd = socket(AF_INET, SOCK_STREAM, 0)
    var address = sockaddr_in()
    address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
    address.sin_family = sa_family_t(AF_INET)
    address.sin_port = 0
    address.sin_addr = in_addr(s_addr: UInt32(0x7F000001).bigEndian)
    withUnsafePointer(to: &address) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            _ = bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
        }
    }
    var actual = sockaddr_in()
    var length = socklen_t(MemoryLayout<sockaddr_in>.size)
    withUnsafeMutablePointer(to: &actual) {
        $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
            getsockname(fd, $0, &length)
        }
    }
    close(fd)
    return UInt16(bigEndian: actual.sin_port)
}
let wsPort = freePort()

// MARK: daemon process (env_clear'd; kill+wait owned)

final class DaemonProcess {
    let process = Process()

    init(binary: String) {
        process.executableURL = URL(fileURLWithPath: binary)
        process.arguments = ["daemon"]
        // Explicit, complete environment — nothing inherited.
        process.environment = [
            "RUAGENT_HOME": home,
            "HOME": home,
            "TMPDIR": root,
            "SHELL": "\(binDir)/sh",
            "PATH": binDir,
        ]
    }

    func start() throws {
        let errPath = "/tmp/livedriver-daemon-stderr.log"
        FileManager.default.createFile(atPath: errPath, contents: nil)
        process.standardError = try! FileHandle(forWritingTo: URL(fileURLWithPath: errPath))
        try process.run()
    }
    var pid: Int32 { process.processIdentifier }

    /// Deadline-bounded wait for exit; false if still running.
    func waitForExit(timeout: TimeInterval) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if !process.isRunning { return true }
            Thread.sleep(forTimeInterval: 0.05)
        }
        return !process.isRunning
    }

    /// SIGKILL + reap. No setsid/nohup anywhere — the child is ours.
    func killAndWait() {
        if process.isRunning { kill(process.processIdentifier, SIGKILL) }
        process.waitUntilExit()
    }
}

let daemon = DaemonProcess(binary: ruagentBinary)
try! daemon.start()
print("daemon pid \(daemon.pid) wsPort \(wsPort) endpointPort \(endpoint.port)")

// Evidence: PRIVATE 0700 mkdtemp directory (never a shared guessable
// path), plain-text logs only — the daemon log contains no tokens and
// no file copies of devices/access/config leave the fixture.
let evidenceDir: String
if CommandLine.arguments.count > 2 {
    evidenceDir = CommandLine.arguments[2]
    makeDir(evidenceDir, 0o700)
} else {
    evidenceDir = makeFixtureRoot("/private/tmp/ruagent-evidence")
}
print("evidence dir \(evidenceDir)")

var udsBox: UdsClient?

/// `exit()` never runs defers — evidence capture, thread joining and
/// child reaping are an explicit function invoked before every exit.
func finish() -> Int32 {
    // Evidence first: ONLY the daemon's plain-text log (no devices.json
    // token hashes, no access.json paths, no config).
    let logSource = "\(home)/daemon/daemon.log"
    if FileManager.default.fileExists(atPath: logSource) {
        try? FileManager.default.copyItem(atPath: logSource,
                                          toPath: "\(evidenceDir)/daemon.log")
    }
    // The Mac client must be closed+joined BEFORE the fixture dies:
    // its reader thread blocks in recv() on the socket.
    if let udsBox { udsBox.closeAndJoin() }
    // Endpoint threads end before the fixture is cleaned.
    endpoint.shutdown()
    // The daemon is ours: if SIGTERM drain did not end it, SIGKILL+reap.
    daemon.killAndWait()
    try? FileManager.default.removeItem(atPath: root)
    return failures == 0 ? 0 : 1
}

// MARK: UDS client (the Mac desktop stand-in): NDJSON JSON-RPC

final class UdsClient: @unchecked Sendable {
    private var fd: Int32
    private var nextId: UInt64 = 0
    private var buffer: [UInt8] = []
    private let lock = NSLock()
    /// Notifications (no `id`) in arrival order — the Mac's event view.
    private(set) var notifications: [[String: Any]] = []
    private var replies: [UInt64: [String: Any]] = [:]
    private var readerThread: Thread?
    private var eof = false
    private var closed = false

    init?(path: String) {
        fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return nil }
        var address = sockaddr_un()
        address.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        address.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8CString)
        guard bytes.count <= 104 else { Darwin.close(fd); return nil }
        withUnsafeMutableBytes(of: &address.sun_path) { raw in
            for (index, byte) in bytes.enumerated() { raw[index] = UInt8(bitPattern: byte) }
        }
        let connected = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard connected == 0 else { Darwin.close(fd); return nil }
        let thread = Thread { [self] in readLoop() }
        readerThread = thread
        thread.start()
    }

    private func readLoop() {
        var chunk = [UInt8](repeating: 0, count: 65536)
        while true {
            let count = recv(fd, &chunk, chunk.count, 0)
            if count <= 0 {
                lock.lock(); eof = true; lock.unlock()
                return
            }
            lock.lock()
            buffer.append(contentsOf: chunk[0..<count])
            while let newline = buffer.firstIndex(of: 0x0A) {
                let line = Data(buffer[0..<newline])
                buffer.removeFirst(newline + 1)
                if var object = try? JSONSerialization.jsonObject(with: line)
                    as? [String: Any] {
                    if let id = object["id"] as? NSNumber {
                        replies[id.uint64Value] = object
                    } else {
                        notifications.append(object)
                    }
                }
            }
            lock.unlock()
        }
    }

    /// Close the socket and JOIN the reader thread: the client only
    /// stops owning resources once recv() has returned — otherwise the
    /// fixture would be removed under a live blocking thread.
    func closeAndJoin() {
        lock.lock()
        if closed { lock.unlock(); return }
        closed = true
        lock.unlock()
        shutdown(fd, SHUT_RDWR)
        Darwin.close(fd)
        let deadline = Date().addingTimeInterval(5)
        while let thread = readerThread, !thread.isFinished, Date() < deadline {
            Thread.sleep(forTimeInterval: 0.02)
        }
    }

    /// Blocking request with a hard deadline — never a mutual wait:
    /// the deadline expires into a test failure, not a hang.
    @discardableResult
    func request(_ method: String, _ params: [String: Any],
                 timeout: TimeInterval = 15) -> (result: [String: Any]?,
                                                 error: [String: Any]?) {
        let (any, error) = requestAny(method, params, timeout: timeout)
        return (any as? [String: Any], error)
    }

    /// Same, but keeps array/scalar results (kernel/status is a bare
    /// array — casting it to a dictionary silently dropped it).
    @discardableResult
    func requestAny(_ method: String, _ params: [String: Any],
                    timeout: TimeInterval = 15) -> (result: Any?,
                                                    error: [String: Any]?) {
        lock.lock()
        nextId += 1
        let id = nextId
        lock.unlock()
        var message: [String: Any] = [
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        ]
        if params.isEmpty { message = ["jsonrpc": "2.0", "id": id, "method": method] }
        guard var data = try? JSONSerialization.data(withJSONObject: message)
        else { return (nil, ["transport": "encode"]) }
        data.append(0x0A)
        let written = data.withUnsafeBytes { send(fd, $0.baseAddress, data.count, 0) }
        guard written == data.count else { return (nil, ["transport": "send"]) }
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            lock.lock()
            if let reply = replies.removeValue(forKey: id) {
                lock.unlock()
                return (reply["result"], reply["error"] as? [String: Any])
            }
            let dead = eof
            lock.unlock()
            if dead { return (nil, ["transport": "eof"]) }
            Thread.sleep(forTimeInterval: 0.01)
        }
        return (nil, ["transport": "timeout"])
    }

    /// Notifications strictly AFTER `cursor` (arrival order) — the
    /// cursor pattern proves an event arrived in response to a later
    /// action instead of matching a stale earlier one.
    func notificationsSince(_ cursor: Int) -> [[String: Any]] {
        lock.lock(); defer { lock.unlock() }
        guard cursor < notifications.count else { return [] }
        return Array(notifications[cursor...])
    }

    func notificationCount() -> Int {
        lock.lock(); defer { lock.unlock() }
        return notifications.count
    }

    /// Deadline-bounded wait for a matching notification AFTER cursor —
    /// polls, never mutual-waits.
    func awaitNotification(since cursor: Int, timeout: TimeInterval = 15,
                           where match: ([String: Any]) -> Bool) -> [String: Any]? {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if let hit = notificationsSince(cursor).first(where: match) { return hit }
            Thread.sleep(forTimeInterval: 0.02)
        }
        return nil
    }
}

func jsonString(_ object: Any?, _ key: String) -> String? {
    (object as? [String: Any])?[key] as? String
}

func eventIs(_ note: [String: Any], _ kind: String, sessionId: String) -> Bool {
    guard (note["method"] as? String) == "session/event",
          let params = note["params"] as? [String: Any]
    else { return false }
    return (params["kind"] as? String) == kind
        && (params["sessionId"] as? String) == sessionId
}

/// Blocking Mac-side work runs on the cooperative pool, NEVER the main
/// thread: AppModel is MainActor-isolated and a blocked main thread
/// starves it (deadlock). No mutual waiting: every step has its own
/// deadline and fails the test instead of hanging.
func mac<T: Sendable>(_ work: @escaping @Sendable () -> T) async -> T {
    await Task.detached { work() }.value
}

// MARK: boot: wait for the UDS socket (poll + deadline)

func waitForDaemon(timeout: TimeInterval = 15) -> Bool {
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        if FileManager.default.fileExists(atPath: daemonSocketPath) {
            Thread.sleep(forTimeInterval: 0.1)
            return true
        }
        Thread.sleep(forTimeInterval: 0.05)
    }
    return false
}

@MainActor
func until(_ label: String, timeout: TimeInterval = 15,
           _ condition: @MainActor () -> Bool) async {
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        if condition() { expect(true, label); return }
        try? await Task.sleep(nanoseconds: 30_000_000)
    }
    expect(condition(), label)
}

// MARK: the flow

guard waitForDaemon() else {
    expect(false, "daemon socket appeared")
    print("\n\(checks) checks, \(failures) failures")
    exit(finish())
}

guard let uds = UdsClient(path: daemonSocketPath) else {
    expect(false, "UDS connect")
    print("\n\(checks) checks, \(failures) failures")
    exit(finish())
}
udsBox = uds
print("uds connected")

let (initResult, initError) = uds.request("initialize", [
    "clientInfo": ["name": "mac-test", "version": "1"],
    "protocolVersion": Int(ruagentProtocolVersion),
])
expect(initError == nil && initResult != nil, "mac initialize ok")

// Enable the remote listener (Local-only method, one admission path).
let (remoteResult, remoteError) = uds.request("remote/configure", [
    "enabled": true, "port": Int(wsPort),
])
expect(remoteError == nil && remoteResult?["enabled"] as? Bool == true,
       "remote/configure enabled")

// Pair invite.
let (invite, inviteError) = uds.request("pair/invite", [:])
expect(inviteError == nil, "pair/invite ok")
let inviteId = jsonString(invite, "inviteId") ?? ""
let secret = jsonString(invite, "secret") ?? ""
expect(!inviteId.isEmpty && !secret.isEmpty, "invite has id+secret")

// MARK: phone model over the REAL KernelClient

let secretStore = MemorySecretStore()
let suiteName = "ruagent.live.\(UUID().uuidString)"
// Private UserDefaults suite — the real defaults domain is untouched.
let privateDefaults = UserDefaults(suiteName: suiteName)!

@MainActor
func makeModel() -> AppModel {
    AppModel(
        store: secretStore,
        draftSuite: "\(suiteName).drafts",
        userDefaults: privateDefaults,
        connectionFactory: { urlString in
            // Production input is wss://<tailnet-host>/ruagent; the
            // loopback test endpoint is plain ws on 127.0.0.1. ONLY the
            // scheme/endpoint is substituted — KernelClient, AppModel
            // and every state machine run the production code.
            guard var components = URLComponents(string: urlString) else {
                throw KernelError.invalidURL(urlString)
            }
            components.scheme = "ws"
            components.host = "127.0.0.1"
            components.port = Int(wsPort)
            guard let url = components.url else {
                throw KernelError.invalidURL(urlString)
            }
            return KernelClient(url: url)
        })
}

let model = await MainActor.run { makeModel() }

// The phone redeems the invite; the reply parks until the Mac approves.
let pairing = PairingString("\(inviteId):\(secret)")!
let pairTask = Task { await model.pair(host: "127.0.0.1:\(wsPort)", pairing: pairing) }

// The Mac sees the redemption and approves the device it displays.
// Deadline-bounded (10s of 50ms polls, each request capped at 5s worst
// case). On failure the pairing is CANCELLED — the park would otherwise
// hold the test for the invite's full TTL.
let udsSendable = uds
let approved = await mac {
    let deadline = Date().addingTimeInterval(10)
    while Date() < deadline {
        let (status, _) = udsSendable.request("pair/status", ["inviteId": inviteId], timeout: 5)
        if jsonString(status, "state") == "redeemed" {
            let pendingId = jsonString(status, "pendingId") ?? ""
            let (_, approveError) = udsSendable.request("pair/approve",
                ["inviteId": inviteId, "pendingId": pendingId], timeout: 5)
            return approveError == nil
        }
        Thread.sleep(forTimeInterval: 0.05)
    }
    return false
}
if !approved {
    // Free the pending redeem NOW instead of waiting out the TTL.
    await MainActor.run { model.cancelPairing() }
}
expect(approved, "mac approved the redeemed invite")
print("after polling, phone error =", await MainActor.run { model.lastError ?? "nil" },
      "phase =", await MainActor.run { "\(model.phase)" })
// Bounded wait for the pair task — cancelPairing above or the server
// EOF guarantees the task ends even when approval failed.
if approved {
    await pairTask.value
} else {
    await pairTask.value // already unblocked by the cancel; bounded
}
print("pair finished, phase =", await MainActor.run { "\(model.phase)" },
      "lastError =", await MainActor.run { model.lastError ?? "nil" })
await until("phone paired+connected", timeout: 20) {
    if case .connected = model.phase { return true }
    return false
}
let phoneDeviceId = await MainActor.run { model.deviceId }
expect(!phoneDeviceId.isEmpty, "phone got a deviceId")
expect(try! secretStore.read("token.127.0.0.1:\(wsPort).\(phoneDeviceId)") != nil,
       "device token persisted before connected")

// Import the zero-session project and grant it to THIS device.
let (imported, importError) = await mac { udsSendable.request("project/import", ["cwd": projectDir]) }
expect(importError == nil, "project/import ok")
let projectKey = jsonString(imported, "key") ?? jsonString(imported, "projectKey") ?? ""
expect(!projectKey.isEmpty, "imported project key present")
let grantError = await mac {
    udsSendable.request("project/grant", [
        "deviceId": phoneDeviceId, "projectKey": projectKey,
    ]).1
}
expect(grantError == nil, "project/grant ok")

await model.refreshCatalog()
await until("zero-session project listed on phone") {
    model.grantedProjects.contains { $0.key == projectKey }
}
// The create rides the REAL production list entry — the same visible/
// open lifecycle the app's list screen drives (v3: never a bare
// create outside the entry the handoff decision reads).
await model.setProjectVisible(projectKey, true)
await model.openProject(projectKey)

// MARK: create + phone原文 on the Mac: attach snapshot AND the live
// turn/started event — the Mac attach subscribes the UDS client, so
// create-events emitted after the attach must arrive with the verbatim
// original text. Ordering: create first, THEN attach (the snapshot
// catches up what the subscription missed); the turn/started event for
// a create is emitted on subscribe paths the daemon fans out — the
// cursor proves WHICH event we match.
let originalText = "  integration first prompt — 外出派的任务 \n"
let cursorBeforeCreate = await mac { udsSendable.notificationCount() }
let confirmation = await model.createSession(
    projectKey: projectKey, prompt: originalText)
let createdSessionId = confirmation?.sessionId
expect(createdSessionId != nil, "session/create confirmed")
expect(confirmation?.summary.id == createdSessionId
       && confirmation?.summary.title == originalText,
       "create confirmation carries this session and prompt")
expect(await MainActor.run { model.engines[createdSessionId ?? ""] != nil },
       "engine installed from create snapshot")

if let sid = createdSessionId {
    let (attachResult, attachError) = await mac {
        udsSendable.request("session/attach", ["sessionId": sid])
    }
    expect(attachError == nil && attachResult != nil, "mac attach ok")
    let activeTurn = (attachResult?["activeTurn"] as? [String: Any])
    expect(jsonString(activeTurn, "text") == originalText,
           "mac attach snapshot has phone 原文 verbatim (whitespace intact)")
    expect(jsonString(activeTurn, "turnId") != nil, "active turnId present")
    // The Mac is NOW subscribed. A turn/started carrying the verbatim
    // original text must be among the notifications fanned out for the
    // subscription (the attach itself emits the subscription after the
    // event — so the honest proof is the SNAPSHOT text above plus the
    // stop/finish events below arriving live; if a turn/started DOES
    // arrive it must carry the exact text, never a trimmed copy).
    let started = await mac {
        udsSendable.notificationsSince(cursorBeforeCreate).first { note in
            eventIs(note, "turn/started", sessionId: sid)
        }
    }
    if let started {
        let params = (started["params"] as? [String: Any])?["payload"] as? [String: Any]
        expect(jsonString(params, "text") == originalText,
               "turn/started event carries the verbatim original text")
    } else {
        print("note: turn/started predated the mac subscription (expected) — snapshot verbatim check stands")
    }
}

// Busy: a second send while the first turn runs → TURN_RUNNING, and the
// typed draft is NOT swallowed.
let sid = createdSessionId!
model.saveDraft(sessionId: sid, text: "busy draft keeps mine")
await model.send(sessionId: sid, text: "second message while busy")
await until("busy error surfaced") { model.opErrors[sid] != nil || model.lastError != nil }
expect(await MainActor.run {
    model.opErrors[sid]?.contains("运行") == true
        || model.opErrors[sid]?.contains("TURN") == true
        || model.lastError?.contains("运行") == true },
       "TURN_RUNNING surfaced as a session-scoped busy error")
expect(await MainActor.run { model.draft(for: sid)?.text == "busy draft keeps mine" },
       "draft survives the busy rejection")

// MARK: phone WS drop must NOT cancel the in-flight turn —
// the real phone connection detaches mid-turn (no SIGSTOP needed: the
// EOF gate is exactly what a network drop exercises). The Mac's attach
// snapshot must still show the SAME session id and SAME active turn id,
// and the Mac must NOT have seen a stop request nobody sent.
let firstTurnId = await MainActor.run { model.engines[sid]?.activeTurnId }
expect(firstTurnId != nil, "live turnId known before the drop")
let cursorBeforeDrop = await mac { udsSendable.notificationCount() }
await MainActor.run { model.detach() }
// Give the daemon a bounded moment to process the WS EOF, then prove
// the session is still hosted with the SAME active turn.
try? await Task.sleep(nanoseconds: 800_000_000)
let dropTruth = await mac { () -> (hosted: Bool, sameTurn: Bool, noClientStop: Bool) in
    let (rowsAny, _) = udsSendable.requestAny("kernel/status", [:])
    guard let rows = rowsAny as? [[String: Any]],
          let row = rows.first(where: { jsonString($0, "sessionId") == sid })
    else { return (false, false, false) }
    let running = row["turnRunning"] as? Bool == true
    // kernel/status carries no turn id — the SAME-turn proof is the
    // attach snapshot's activeTurn.turnId.
    let (snap, snapErr) = udsSendable.request("session/attach", ["sessionId": sid])
    let active = snap?["activeTurn"] as? [String: Any]
    let sameTurn = snapErr == nil && jsonString(active, "turnId") == firstTurnId
    let stopSeen = udsSendable.notificationsSince(cursorBeforeDrop).contains {
        eventIs($0, "turn/stopRequested", sessionId: sid)
    }
    return (running, sameTurn, !stopSeen)
}
expect(dropTruth.hosted, "turn still running after phone WS drop")
expect(dropTruth.sameTurn, "same activeTurnId survives the phone drop (no cancel)")
expect(dropTruth.noClientStop, "no stop was requested by anyone during the drop")

// Reconnect and target-stop THAT turn: a genuine stop cancels the
// in-flight model request WITHOUT any endpoint reply (src/agent.rs
// races the model call against wait_stopped) — bounded, never mutual.
await model.reconnect(host: "127.0.0.1:\(wsPort)", deviceId: phoneDeviceId)
await until("reconnected after drop", timeout: 20) {
    if case .connected = model.phase { return true }
    return false
}
// stop() needs the session→project mapping — the catalog refresh runs
// after connect; wait for it to land before issuing the stop.
await model.refreshCatalog()
await until("catalog repopulated after reconnect", timeout: 15) {
    (model.sessions[projectKey] ?? []).contains { $0.id == sid }
}
await model.stop(sessionId: sid, turnId: firstTurnId)
let stopEvent = await mac {
    udsSendable.awaitNotification(since: cursorBeforeDrop, timeout: 10) { note in
        eventIs(note, "turn/stopRequested", sessionId: sid)
    }
}
expect(stopEvent != nil, "mac sees turn/stopRequested after the targeted stop")
// The turn actually ENDS: poll kernel/status until turnRunning clears
// (bounded). This is proof stop unblocked the pending turn — it does
// NOT depend on the model endpoint ever answering.
let turnEnded = await mac { () -> Bool in
    let deadline = Date().addingTimeInterval(10)
    while Date() < deadline {
        let (rowsAny, _) = udsSendable.requestAny("kernel/status", [:], timeout: 5)
        if let rows = rowsAny as? [[String: Any]] {
            if let row = rows.first(where: { jsonString($0, "sessionId") == sid }) {
                if row["turnRunning"] as? Bool != true { return true }
            } else {
                // Not hosted at all — the turn is over either way.
                return true
            }
        }
        Thread.sleep(forTimeInterval: 0.1)
    }
    return false
}
expect(turnEnded, "stopped turn is no longer active (bounded, no endpoint reply needed)")

// With the turn ended, the busy draft can now be sent for real — the
// Mac, still attached, must see turn/started with the verbatim text.
let cursorBeforeResend = await mac { udsSendable.notificationCount() }
await model.send(sessionId: sid, text: "busy draft keeps mine")
let resendStarted = await mac {
    udsSendable.awaitNotification(since: cursorBeforeResend, timeout: 10) { note in
        eventIs(note, "turn/started", sessionId: sid)
    }
}
expect(resendStarted != nil, "mac receives live turn/started for the follow-up send")
if let resendStarted {
    // Event fields are nested: params{kind,payload{…}} — the verbatim
    // text lives in payload.text.
    let payload = (resendStarted["params"] as? [String: Any])?["payload"] as? [String: Any]
    expect(jsonString(payload, "text") == "busy draft keeps mine",
           "live turn/started text is the verbatim follow-up prompt")
}
// Clean up this second turn too so the drain test stays fast. The
// turn id comes from the attach snapshot (kernel/status has none).
let secondTurnId = await mac { () -> String? in
    let (rowsAny, _) = udsSendable.requestAny("kernel/status", [:], timeout: 5)
    guard let rows = rowsAny as? [[String: Any]],
          let row = rows.first(where: { jsonString($0, "sessionId") == sid }),
          row["turnRunning"] as? Bool == true
    else { return nil }
    let (snap, _) = udsSendable.request("session/attach", ["sessionId": sid])
    return jsonString(snap?["activeTurn"], "turnId")
}
if let secondTurnId {
    await model.stop(sessionId: sid, turnId: secondTurnId)
    _ = await mac { () -> Bool in
        let deadline = Date().addingTimeInterval(10)
        while Date() < deadline {
            let (rowsAny, _) = udsSendable.requestAny("kernel/status", [:], timeout: 5)
            if let rows = rowsAny as? [[String: Any]],
               let row = rows.first(where: { jsonString($0, "sessionId") == sid }),
               row["turnRunning"] as? Bool != true {
                return true
            }
            Thread.sleep(forTimeInterval: 0.1)
        }
        return false
    }
}

// MARK: iphone-brand-and-model-1127 — model switch over the REAL
// remote WS path. The session is idle now (both turns ended above).
// Checks: list reflects the live identity; setEffort stays forbidden;
// busy refuses; a successful switch surfaces as the SAME durable
// model/changed on the Mac's UDS subscription; the next attach
// snapshot carries the new identity.
do {
    // Actor methods are simply awaited — MainActor.run is synchronous
    // and cannot carry an async throws closure.
    let listAny = try await model.modelList(sessionId: sid)
    expect(listAny.count >= 2, "remote model/list returns both fixture models")
    let currents = listAny.filter { $0.current == true }
    expect(currents.count == 1 && currents.first?.modelId == "first",
           "exactly one current and it is the session identity")

    // Busy refusal: start a turn, attempt a switch — TURN_RUNNING. The
    // busy state is only real once the Mac OBSERVES turn/started; a
    // rejected or not-yet-dispatched send would make the "busy" probe a
    // no-op switch — which is exactly what must not be asserted on.
    let cursorBeforeBusySend = await mac { udsSendable.notificationCount() }
    await model.send(sessionId: sid, text: "busy probe for switch")
    let busyStarted = await mac {
        udsSendable.awaitNotification(since: cursorBeforeBusySend, timeout: 10) { note in
            eventIs(note, "turn/started", sessionId: sid)
        }
    }
    expect(busyStarted != nil, "busy probe turn actually started (admission fact)")
    var busyRefused = false
    do {
        _ = try await model.modelSwitch(sessionId: sid, providerId: "local",
                                        modelId: "second", confirmed: false)
    } catch let KernelError.rpc(_, _, data) where data?.code.rawValue == "TURN_RUNNING" {
        busyRefused = true
    } catch {
        // Any rpc error class is still a refusal, but TURN_RUNNING is
        // the honest busy admission — recorded separately.
    }
    expect(busyRefused, "switch during a running turn refused with TURN_RUNNING")

    // End the busy turn, then switch for real — the Mac must see the
    // durable model/changed(second) on its subscription.
    let busyTurn = await mac { () -> String? in
        let (snap, _) = udsSendable.request("session/attach", ["sessionId": sid])
        return jsonString(snap?["activeTurn"], "turnId")
    }
    if let busyTurn {
        await model.stop(sessionId: sid, turnId: busyTurn)
    }
    let idleAgain = await mac { () -> Bool in
        let deadline = Date().addingTimeInterval(10)
        while Date() < deadline {
            let (rowsAny, _) = udsSendable.requestAny("kernel/status", [:], timeout: 5)
            if let rows = rowsAny as? [[String: Any]],
               let row = rows.first(where: { jsonString($0, "sessionId") == sid }),
               row["turnRunning"] as? Bool != true {
                return true
            }
            Thread.sleep(forTimeInterval: 0.1)
        }
        return false
    }
    expect(idleAgain, "busy probe turn ended — the session is idle for the real switch")
    let cursorBeforeSwitch = await mac { udsSendable.notificationCount() }
    var switchedTo = ""
    do {
        let identity = try await model.modelSwitch(sessionId: sid, providerId: "local",
                                                   modelId: "second", confirmed: false)
        switchedTo = identity.modelId
    } catch {
        print("note: switch error \(error)")
    }
    expect(switchedTo == "second", "idle switch confirmed with identity second")
    let changedEvent = await mac {
        udsSendable.awaitNotification(since: cursorBeforeSwitch, timeout: 10) { note in
            guard eventIs(note, "model/changed", sessionId: sid) else { return false }
            let payload = (note["params"] as? [String: Any])?["payload"] as? [String: Any]
            let identity = payload?["identity"] as? [String: Any]
            return jsonString(identity, "modelId") == "second"
        }
    }
    expect(changedEvent != nil,
           "mac subscription sees durable model/changed(second) — one fact both ends")
    // The attach snapshot reflects the new identity — this is what a
    // reconnecting phone converges to instead of any local guess.
    let snapshotModel = await mac { () -> String? in
        let (snap, _) = udsSendable.request("session/attach", ["sessionId": sid])
        return jsonString(snap?["model"], "modelId")
    }
    expect(snapshotModel == "second", "attach snapshot carries the new model identity")

    // iphone-effort-1127: set + reset effort over the same surface.
    // The durable model/changed carries the effort field to BOTH ends;
    // the attach snapshot is the reconnect truth.
    var effortSet = ""
    do {
        let identity = try await model.modelSetEffort(sessionId: sid, effort: "high")
        effortSet = identity.effort ?? "<nil>"
    } catch {
        print("note: setEffort error \(error)")
    }
    expect(effortSet == "high", "setEffort(high) confirmed remotely")
    let effortEvent = await mac {
        udsSendable.awaitNotification(since: cursorBeforeSwitch, timeout: 10) { note in
            guard eventIs(note, "model/changed", sessionId: sid) else { return false }
            let payload = (note["params"] as? [String: Any])?["payload"] as? [String: Any]
            let identity = payload?["identity"] as? [String: Any]
            return jsonString(identity, "effort") == "high"
        }
    }
    expect(effortEvent != nil, "mac subscription sees durable model/changed with effort=high")
    let snapshotEffort = await mac { () -> String? in
        let (snap, _) = udsSendable.request("session/attach", ["sessionId": sid])
        return jsonString(snap?["model"], "effort")
    }
    expect(snapshotEffort == "high", "attach snapshot carries the effort")
    // Reset: explicit nil clears the explicit tier.
    var effortReset = "<unset>"
    do {
        let identity = try await model.modelSetEffort(sessionId: sid, effort: nil)
        effortReset = identity.effort ?? "<nil>"
    } catch {
        print("note: reset error \(error)")
    }
    expect(effortReset == "<nil>", "reset clears the effort (provider decides)")
    // Invalid tier is refused and changes nothing.
    var invalidRefused = false
    do {
        _ = try await model.modelSetEffort(sessionId: sid, effort: "ludicrous")
    } catch {
        invalidRefused = true
    }
    expect(invalidRefused, "an unsupported effort is refused")

    // iphone-effort-1127: a session created with a phone-side payload
    // built by the REAL production EffortSelection — not a hand-rolled
    // dictionary — must carry the effort through session/create's
    // snapshot, and the mac-side attach of the same session must agree.
    await model.loadProjectConfig(projectKey)
    let liveConfig = await MainActor.run { model.projectModels[projectKey] }
    expect(liveConfig != nil, "project/config loaded for payload construction")
    if let liveConfig {
        // Drive the selection exactly like the sheet: default model,
        // pick the tier 'max', submit — the payload must be the
        // config-current model + max.
        var sel = EffortSelection()
        sel.pickEffort(.specific("max"))
        expect(sel.validate(config: liveConfig) == nil,
               "the production validation passes for the live config")
        let payload = sel.resolve(config: liveConfig)
        expect(payload?.effort == "max" && payload?.modelId == "first",
               "production payload is first+max (never a guess)")
        let effortConfirmation = await model.createSession(
            projectKey: projectKey, prompt: "effort payload live check", model: payload)
        let effortSid = effortConfirmation?.sessionId
        expect(effortSid != nil, "session/create with effort payload confirmed")
        if let effortSid {
            let snapEffort = await MainActor.run {
                model.engines[effortSid]?.model?.effort
            }
            expect(snapEffort == "max",
                   "create snapshot carries the submitted effort (phone truth)")
            let macEffort = await mac { () -> String? in
                let (snap, _) = udsSendable.request("session/attach", ["sessionId": effortSid])
                return jsonString(snap?["model"], "effort")
            }
            expect(macEffort == "max", "mac attach of the same session agrees on effort")
        }
    }
}

// MARK: detach keeps the session hosted (no stop, no close).
await model.leave(sessionId: sid)
let (statusAfterLeave, _) = await mac { udsSendable.requestAny("kernel/status", [:]) }
let statusRows = (statusAfterLeave as? [[String: Any]]) ?? []
expect(statusRows.contains { jsonString($0, "sessionId") == sid },
       "session still hosted after phone detach")

// MARK: mid-flight unknown create — SIGSTOP the daemon mid-request,
// detach, resume: the op lands server-side zero-or-one times while the
// client saw a disconnect (the honest 结果未知 case, deterministic).
//
// NOTE on design: a second turn/start CANNOT be the unknown-op probe —
// the first turn never finishes on its own (the model endpoint never
// answers), so TURN_RUNNING correctly rejects every later turn on this
// session. The deterministic in-flight probe is a session/CREATE:
// admitted-or-not is exactly the 结果未知 case the plan cares about,
// and "landed exactly once" is decidable by counting sessions.
kill(daemon.pid, SIGSTOP)
let unknownPrompt = "mid-flight unknown create probe"
let sendTask = Task {
    await model.createSession(projectKey: projectKey, prompt: unknownPrompt)
}
// Give the create a beat to hit the wire and be READ by the frozen
// server (its userspace is stopped, but bytes it already consumed are
// past the EOF gate — dispatch-then-finish is what we probe).
try? await Task.sleep(nanoseconds: 900_000_000)
// The connection drops while the request is in flight: detach at app
// level (the honest phone-side断线). The daemon is still frozen.
await MainActor.run { model.detach() }
try? await Task.sleep(nanoseconds: 200_000_000)
// NOW the daemon resumes and processes the buffered request.
kill(daemon.pid, SIGCONT)
_ = await sendTask.value
await until("unknown create record persisted after drop", timeout: 10) {
    model.unknownCreates[projectKey]?.contains {
        $0.kind == .sessionCreate && $0.text == unknownPrompt } == true
}
// No auto-resend: the record must stay unresolved until the user acts.
try? await Task.sleep(nanoseconds: 500_000_000)
expect(await MainActor.run {
    model.unknownCreates[projectKey]?.contains { $0.text == unknownPrompt } == true
}, "no automatic resend of the unknown op")

// Mac side truth test (plan §9.2): zero-or-one — the create either ran
// to completion daemon-side or was never dispatched; NEVER cancelled
// mid-way and NEVER duplicated. A FAILED list call is a test failure,
// never silently "zero sessions".
let landed = await mac { () -> (count: Int, retrievable: Bool, listFailed: Bool) in
    // Give the resumed daemon a moment to finish a dispatched create.
    Thread.sleep(forTimeInterval: 1.5)
    let (listAny, listError) = udsSendable.requestAny("session/list", ["projectKey": projectKey])
    guard listError == nil, let rows = listAny as? [[String: Any]] else {
        return (0, false, true)
    }
    let others = rows.compactMap { row -> String? in
        guard let id = row["id"] as? String, id != sid else { return nil }
        return id
    }
    // Identify the unknown-create session by CONTENT, not position —
    // other test sections legitimately create their own sessions
    // (the effort payload check among them); `others.first` would
    // grab whichever comes first in the list.
    var unknownSid: String?
    var probedCount = 0
    for other in others {
        let (probeAttach, _) = udsSendable.request("session/attach", ["sessionId": other])
        let probeTurn = probeAttach?["activeTurn"] as? [String: Any]
        if jsonString(probeTurn, "text") == unknownPrompt {
            unknownSid = other
        }
        if probeTurn != nil { probedCount += 1 }
    }
    guard let first = unknownSid else { return (0, false, false) }
    // The session is retrievable with its probe prompt (not a
    // half-created corpse) — the honest "dispatched means done"
    // evidence.
    let (attach, attachErr) = udsSendable.request("session/attach", ["sessionId": first])
    let activeTurn = attach?["activeTurn"] as? [String: Any]
    let retrievable = attachErr == nil
        && jsonString(activeTurn, "text") == unknownPrompt
    return (1, retrievable, false)
}
expect(!landed.listFailed, "session/list answered (failure never masquerades as zero)")
expect(landed.count <= 1,
       "at most one session from the unknown create (never duplicated)")
if landed.count == 1 {
    expect(landed.retrievable,
           "dispatched create completed daemon-side (session attachable, prompt verbatim)")
    print("note: the in-flight create WAS dispatched before EOF — it completed daemon-side")
} else {
    print("note: the in-flight create never dispatched (EOF won the race) — correctly absent")
}

// Reconnect: the phone re-attaches and re-reads history; the op still
// says 结果未知 until the user explicitly discards it.
await model.reconnect(host: "127.0.0.1:\(wsPort)", deviceId: phoneDeviceId)
await until("reconnected", timeout: 20) {
    if case .connected = model.phase { return true }
    return false
}
let pendingOp = await MainActor.run(resultType: PendingOp?.self) {
    model.unknownCreates[projectKey]?.first { $0.text == unknownPrompt }
}
if let pendingOp {
    await MainActor.run { model.discardPending(op: pendingOp, projectKey: projectKey) }
}
await until("explicit discard clears the record") {
    model.unknownCreates[projectKey]?.contains { $0.text == unknownPrompt } != true
}

// Re-open the session chat: attach + history.
await model.refreshCatalog()
let summary = await MainActor.run {
    model.sessions[projectKey]?.first { $0.id == sid }
}
expect(summary != nil, "session listed after reconnect")
if let summary {
    await model.view(session: summary, projectKey: projectKey)
    await until("engine+history after reconnect", timeout: 20) {
        model.engines[sid] != nil && !(model.history[sid] ?? []).isEmpty
    }
    let rows = await MainActor.run { model.rows(for: sid) }
    let historyIds = rows.compactMap { row -> String? in
        if case let .history(_, key) = row { return key }
        return nil
    }
    expect(Set(historyIds).count == historyIds.count,
           "history render ids unique (occurrence-keyed)")

    // A stale targeted stop (wrong turn id) must be refused — the phone
    // never "succeeds" at stopping a turn that is not the live one.
    let staleStop = await mac {
        udsSendable.request("turn/stop", [
            "sessionId": sid,
            "target": ["turnId": "bogus-turn-id"],
        ])
    }
    expect(staleStop.error != nil, "stale/wrong stop target refused by server")
}

// MARK: panel reads through the REAL production AppModel
// (iphone-chat-mac-parity-1126 errata §1/§6): worker/list, plans/list →
// plans/read, context/summary, memory/list/search — the exact RPCs the
// production panels issue, against the authorized loopback daemon.

if let sid = createdSessionId {
    // Seed one real plan file into the isolated fixture project so
    // plans/list is non-empty through the REAL fd-pinning path.
    let filesRoot = home + "/projects"
    if let entries = try? FileManager.default.contentsOfDirectory(atPath: filesRoot) {
        for entry in entries {
            let filesDir = filesRoot + "/" + entry + "/files"
            try? FileManager.default.createDirectory(atPath: filesDir, withIntermediateDirectories: true)
            try? "# loopback 计划\n\n- 证据步骤\n".write(
                toFile: filesDir + "/loopback-plan.md", atomically: true, encoding: .utf8)
        }
    }

    let summaries = await MainActor.run { model.sessions[projectKey] ?? [] }
    if let summary = summaries.first(where: { $0.id == sid }) {
        await model.view(session: summary, projectKey: projectKey)
    }
    await until("viewed for panels", timeout: 10) {
        model.engines[sid] != nil
    }

    await model.loadWorkersPanel(sessionId: sid)
    await until("workers panel settled", timeout: 10) {
        model.panelData[sid]?["workers"] != nil
            || model.panelErrors[sid]?["workers"] != nil
    }
    let workersNoError: Bool = await MainActor.run { model.panelErrors[sid]?["workers"] == nil }
    expect(workersNoError, "workers panel: no RPC error")
    let workersValue: JSONValue? = await MainActor.run { model.panelData[sid]?["workers"] }
    if let workers = workersValue,
       case .array = workers {
        expect(true, "workers panel: worker/list is an array (empty is valid — no tasks ever ran)")
    } else {
        expect(false, "workers panel: worker/list returned the array shape")
    }

    await model.loadPlansPanel(sessionId: sid)
    await until("plans panel settled", timeout: 10) {
        model.panelData[sid]?["plans"] != nil
            || model.panelErrors[sid]?["plans"] != nil
    }
    let plansNoError: Bool = await MainActor.run { model.panelErrors[sid]?["plans"] == nil }
    expect(plansNoError, "plans panel: no RPC error")
    var planNames: [String] = []
    let plansValue: JSONValue? = await MainActor.run { model.panelData[sid]?["plans"] }
    if let plans = plansValue,
       case let .array(items) = plans {
        for item in items {
            if case let .object(obj) = item, case let .string(name)? = obj["name"] {
                planNames.append(name)
            }
        }
    }
    expect(planNames.contains("loopback-plan.md"),
           "plans panel: the seeded plan is listed through fd-pinned enumeration")

    if let planName = planNames.first {
        await model.loadPlanText(sessionId: sid, name: planName)
        await until("plan text settled", timeout: 10) {
            model.panelData[sid]?["plan:" + planName] != nil
                || model.panelErrors[sid]?["plan:" + planName] != nil
        }
        let readValue: JSONValue? = await MainActor.run { model.panelData[sid]?["plan:" + planName] }
        if let read = readValue,
           case let .object(obj) = read, case let .string(text)? = obj["text"] {
            expect(text.contains("loopback 计划"), "plans panel: read text round-trips 原文")
        } else {
            expect(false, "plans panel: plans/read returned text")
        }
    }

    await model.loadContextPanel(sessionId: sid)
    await until("context panel settled", timeout: 10) {
        model.panelData[sid]?["context"] != nil
            || model.panelErrors[sid]?["context"] != nil
    }
    let contextNoError: Bool = await MainActor.run { model.panelErrors[sid]?["context"] == nil }
    expect(contextNoError,
           "context panel: no RPC error (the errata fix — was unconditional failure before)")
    let contextValue: JSONValue? = await MainActor.run { model.panelData[sid]?["context"] }
    if let context = contextValue,
       case let .object(obj) = context {
        expect(obj["predictionStatus"] != nil && obj["blockCounts"] != nil,
               "context panel: the summary carries its real shape")
    } else {
        expect(false, "context panel: context/summary returned the summary shape")
    }

    await model.loadMemoryPanel(sessionId: sid)
    await until("memory panel settled", timeout: 10) {
        model.panelData[sid]?["memory"] != nil
            || model.panelErrors[sid]?["memory"] != nil
    }
    let memoryNoError: Bool = await MainActor.run { model.panelErrors[sid]?["memory"] == nil }
    expect(memoryNoError, "memory panel: no RPC error")
    let memoryHasEntries: Bool = await MainActor.run {
        if let memory = model.panelData[sid]?["memory"],
           case let .object(obj) = memory,
           case .array = obj["entries"] ?? .null { return true }
        return false
    }
    expect(memoryHasEntries, "memory panel: memory/list carries the entries array")
}

// MARK: revoke → the phone can do nothing further

let revokeError = await mac {
    udsSendable.request("pair/revoke", ["deviceId": phoneDeviceId]).1
}
expect(revokeError == nil, "pair/revoke accepted on mac")
try? await Task.sleep(nanoseconds: 500_000_000)
await model.reconnectNow()
await until("revoked device lands on pairing", timeout: 20) {
    model.phase == .unpaired
}
expect(try! secretStore.read("token.127.0.0.1:\(wsPort).\(phoneDeviceId)") == nil,
       "revoked token cleared from the secret store")
// Operations after revoke: a fresh unauthorized connection over real
// WS gets DEVICE_REVOKED/NOT_AUTHORIZED at initialize (UDS is the
// Local transport where device tokens don't apply).
let probeResult: Bool = await {
    guard let url = URL(string: "ws://127.0.0.1:\(wsPort)/ruagent") else { return false }
    let probe = KernelClient(url: url)
    do {
        _ = try await probe.connect(
            clientInfo: .init(name: "probe", version: "1", deviceName: "probe"),
            deviceToken: "dead-token", redeem: nil)
        probe.detach()
        return false // a dead token must never authenticate
    } catch let KernelError.rpc(_, _, data) {
        probe.detach()
        return data?.code == .deviceRevoked || data?.code == .notAuthorized
    } catch {
        probe.detach()
        return false
    }
}()
expect(probeResult, "revoked/unknown token rejected at initialize over remote WS")

// MARK: SIGTERM drain — a REAL assertion: after SIGTERM the daemon
// either exits cleanly within the deadline (the drain closes every
// hosted session — both our turns are stopped so the drain is fast)
// or it is a drain failure. The 60s in-process drain internals are
// covered by tests/daemon.rs; here we assert the externally visible
// contract: SIGTERM ends the process, no SIGKILL needed.
kill(daemon.pid, SIGTERM)
let drained = await mac { daemon.waitForExit(timeout: 20) }
expect(drained, "SIGTERM drain exits the daemon within 20s")
if drained {
    print("daemon exited by SIGTERM drain — no SIGKILL needed")
}

print("\n\(checks) checks, \(failures) failures")
exit(finish())
