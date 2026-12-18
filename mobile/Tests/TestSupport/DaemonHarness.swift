import Foundation
import RuagentCore

/// Isolated real-daemon harness for tests: the genuine `ruagent` binary
/// running with a private 0700 HOME/RUAGENT_HOME and a stub PATH
/// (sh/hostname/tailscale fakes) — the SAME isolation contract as
/// `mobile/driver/live`. Used for pairing, ping/pong and UDS facts
/// only; there is deliberately NO model provider and no notification
/// waiter machinery (nothing here needs either).
///
/// Binary resolution is explicit, never a silent fallback:
/// - `RUAGENT_BINARY` set → must exist (a typo must not quietly test a
///   different binary);
/// - otherwise the project-isolated `target/context-refactor/debug/
///   ruagent`, with an explicit build instruction when missing.
public enum DaemonHarnessError: Error, CustomStringConvertible {
    case binaryMissing(String)
    case envBinaryMissing(String)
    case socketTimeout
    case udsConnectFailed

    public var description: String {
        switch self {
        case let .binaryMissing(path):
            return "isolated daemon binary missing at \(path) — build it first: bash target/context-refactor/check.sh build"
        case let .envBinaryMissing(path):
            return "RUAGENT_BINARY is set to \(path) but no such file exists"
        case .socketTimeout: return "daemon socket never appeared"
        case .udsConnectFailed: return "UDS connect failed"
        }
    }
}

public struct DaemonHarness {
    public let root: String
    public let home: String
    public let wsPort: UInt16
    public let uds: UdsClient
    private let daemon: DaemonProcess

    /// The path resolution is a pure function of the environment —
    /// the error message IS the build instruction.
    public static func binaryPath() throws -> String {
        if let env = ProcessInfo.processInfo.environment["RUAGENT_BINARY"],
           !env.isEmpty {
            guard FileManager.default.fileExists(atPath: env) else {
                throw DaemonHarnessError.envBinaryMissing(env)
            }
            return env
        }
        // Tests/TestSupport/DaemonHarness.swift → mobile/ → repo root.
        let repo = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
        let candidate = repo.appendingPathComponent(
            "target/context-refactor/debug/ruagent").path
        guard FileManager.default.fileExists(atPath: candidate) else {
            throw DaemonHarnessError.binaryMissing(candidate)
        }
        return candidate
    }

    public init() throws {
        let root = Self.makeFixtureRoot("/private/tmp/ruagent-t")
        self.root = root
        home = "\(root)/home"
        let binDir = "\(root)/bin"
        Self.makeDir(home)
        Self.makeDir(binDir)

        Self.writeExecutable("\(binDir)/sh", """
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
        Self.writeExecutable("\(binDir)/hostname", "#!/bin/sh\necho fixture-host\n")
        Self.writeExecutable("\(binDir)/tailscale", """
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

        wsPort = Self.freePort()
        let binary = try Self.binaryPath()
        // Local first: init-failure cleanup must not reference self
        // before every stored property is initialized.
        let daemonProcess = DaemonProcess(binary: binary, home: home, root: root, binDir: binDir)
        daemon = daemonProcess
        do {
            try daemonProcess.start()
        } catch {
            try? FileManager.default.removeItem(atPath: root)
            throw error
        }

        // Every failure past this point must reap the daemon — never
        // leave a fixture daemon running after a failed init.
        func abortInit() {
            daemonProcess.killAndWait()
            try? FileManager.default.removeItem(atPath: root)
        }
        let socketPath = "\(home)/daemon/daemon.sock"
        guard Self.waitForSocket(socketPath, timeout: 15) else {
            abortInit()
            throw DaemonHarnessError.socketTimeout
        }
        guard let client = UdsClient(path: socketPath) else {
            abortInit()
            throw DaemonHarnessError.udsConnectFailed
        }
        uds = client

        let (_, initError) = client.request("initialize", [
            "clientInfo": ["name": "mac-test", "version": "1"],
            "protocolVersion": Int(ruagentProtocolVersion),
        ])
        guard initError == nil else {
            client.closeAndJoin()
            abortInit()
            throw DaemonHarnessError.udsConnectFailed
        }

        let (remoteResult, remoteError) = client.request("remote/configure", [
            "enabled": true, "port": Int(wsPort),
        ])
        guard remoteError == nil, remoteResult?["enabled"] as? Bool == true else {
            client.closeAndJoin()
            abortInit()
            throw DaemonHarnessError.udsConnectFailed
        }
    }

    /// SIGKILL+reap the daemon (it is ours — never detached), close the
    /// UDS client, remove the fixture. Idempotent.
    public func teardown() {
        uds.closeAndJoin()
        daemon.killAndWait()
        try? FileManager.default.removeItem(atPath: root)
    }

    // MARK: scaffolding (POSIX, no shelling out)

    static func makeDir(_ path: String, _ mode: mode_t = 0o700) {
        mkdir(path, mode)
        chmod(path, mode)
    }

    static func makeFixtureRoot(_ prefix: String) -> String {
        var template = Array("\(prefix)-XXXXXX\0".utf8CString)
        guard mkdtemp(&template) != nil else { fatalError("mkdtemp failed") }
        let root = String(cString: template)
        chmod(root, 0o700)
        return root
    }

    static func writeExecutable(_ path: String, _ content: String) {
        try! content.write(toFile: path, atomically: true, encoding: .utf8)
        chmod(path, 0o700)
    }

    static func freePort() -> UInt16 {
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

    static func waitForSocket(_ path: String, timeout: TimeInterval) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if FileManager.default.fileExists(atPath: path) {
                Thread.sleep(forTimeInterval: 0.1)
                return true
            }
            Thread.sleep(forTimeInterval: 0.05)
        }
        return false
    }
}

/// Daemon child process: env_clear'd, SIGKILLed+reaped on teardown,
/// and — as a last resort against a crashed test process leaving it
/// behind — registered with atexit the moment it starts.
final class DaemonProcess {
    let process = Process()

    init(binary: String, home: String, root: String, binDir: String) {
        process.executableURL = URL(fileURLWithPath: binary)
        process.arguments = ["daemon"]
        process.environment = [
            "RUAGENT_HOME": home,
            "HOME": home,
            "TMPDIR": root,
            "SHELL": "\(binDir)/sh",
            "PATH": binDir,
        ]
    }

    func start() throws {
        // stderr goes INSIDE the private 0700 fixture — never a shared
        // guessable path.
        let errPath = "\(process.environment?["TMPDIR"] ?? NSTemporaryDirectory())/daemon-stderr.log"
        FileManager.default.createFile(atPath: errPath, contents: nil)
        process.standardError = try! FileHandle(forWritingTo: URL(fileURLWithPath: errPath))
        try process.run()
        // Last-resort reap for a crashed test process: atexit cannot
        // capture context, so pids go into a global registry.
        daemonPidsLock.lock()
        daemonPids.append(process.processIdentifier)
        daemonPidsLock.unlock()
        daemonAtexitRegisteredLock.lock()
        if !daemonAtexitRegistered {
            daemonAtexitRegistered = true
            atexit {
                daemonPidsLock.lock()
                let pids = daemonPids
                daemonPidsLock.unlock()
                for pid in pids { kill(pid, SIGKILL) }
            }
        }
        daemonAtexitRegisteredLock.unlock()
    }

    func killAndWait() {
        if process.isRunning { kill(process.processIdentifier, SIGKILL) }
        process.waitUntilExit()
    }
}

/// UDS JSON-RPC client (the Mac desktop stand-in): NDJSON, one reader
/// thread, deadline-bounded requests. Pairing/ping tests need nothing
/// more — no notification waiters.
public final class UdsClient: @unchecked Sendable {
    private var fd: Int32
    private var nextId: UInt64 = 0
    private var buffer: [UInt8] = []
    private let lock = NSLock()
    private var replies: [UInt64: [String: Any]] = [:]
    private var readerThread: Thread?
    private var eof = false
    private var closed = false

    public init?(path: String) {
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
                lock.lock()
                eof = true
                lock.unlock()
                return
            }
            lock.lock()
            buffer.append(contentsOf: chunk[0..<count])
            while let newline = buffer.firstIndex(of: 0x0A) {
                let line = Data(buffer[0..<newline])
                buffer.removeFirst(newline + 1)
                if let object = try? JSONSerialization.jsonObject(with: line)
                    as? [String: Any],
                   let id = object["id"] as? NSNumber {
                    replies[id.uint64Value] = object
                }
            }
            lock.unlock()
        }
    }

    public func closeAndJoin() {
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

    /// Blocking request with a hard deadline — never a mutual wait.
    @discardableResult
    public func request(_ method: String, _ params: [String: Any],
                        timeout: TimeInterval = 15) -> (result: [String: Any]?,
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
                return (reply["result"] as? [String: Any], reply["error"] as? [String: Any])
            }
            let dead = eof
            lock.unlock()
            if dead { return (nil, ["transport": "eof"]) }
            Thread.sleep(forTimeInterval: 0.01)
        }
        return (nil, ["transport": "timeout"])
    }
}

private var daemonPids: [Int32] = []
private let daemonPidsLock = NSLock()
private var daemonAtexitRegistered = false
private let daemonAtexitRegisteredLock = NSLock()

private extension NSLock {
    func withLock<T>(_ body: () throws -> T) rethrows -> T {
        self.lock()
        defer { self.unlock() }
        return try body()
    }
}
