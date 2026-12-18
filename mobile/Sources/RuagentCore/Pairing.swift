import Foundation

/// The pairing string the desktop "设备与访问" page prints is
/// `<inviteId>:<secret>`; the daemon's `suggestedHost` goes with it. A QR
/// may carry the same string, optionally
/// `ruagent://pair?host=<host>&code=<inviteId>:<secret>` — 手输格式不变.
public struct PairingString: Sendable, Equatable {
    public var host: String?
    public var inviteId: String
    public var secret: String

    public init?(_ raw: String) {
        var host: String? = nil
        var code = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if code.lowercased().hasPrefix("ruagent://pair"),
           let url = URLComponents(string: code) {
            host = url.queryItems?.first(where: { $0.name == "host" })?.value
            guard let item = url.queryItems?.first(where: { $0.name == "code" })?.value
            else { return nil }
            code = item
        }
        guard let colon = code.firstIndex(of: ":") else { return nil }
        let inviteId = String(code[..<colon])
        let secret = String(code[code.index(after: colon)...])
        guard !inviteId.isEmpty, !secret.isEmpty else { return nil }
        self.host = host
        self.inviteId = inviteId
        self.secret = secret
    }

    /// `wss://` URL for the daemon's remote path; `nil` for input that
    /// cannot be a host (user typing is never unwrapped blindly).
    /// A `host:port` input keeps the port (loopback testing of the
    /// daemon's WS listener without Tailscale needs `scheme:"ws"`).
    public static func wsURL(host: String, scheme: String = "wss") -> URL? {
        var components = URLComponents()
        components.scheme = scheme
        if let colon = host.lastIndex(of: ":"),
           let port = Int(host[host.index(after: colon)...]),
           (0...65535).contains(port) {
            components.host = String(host[..<colon])
            components.port = port
        } else {
            components.host = host
        }
        components.path = "/ruagent"
        return components.url
    }
}

/// Where secrets live. The iOS app uses the Keychain implementation;
/// tests and previews use the in-memory one. The wire never logs a token.
public protocol SecretStore: Sendable {
    func save(_ key: String, value: String) throws
    func read(_ key: String) throws -> String?
    func delete(_ key: String) throws
}

public enum SecretStoreError: Error, Equatable {
    case osStatus(Int)
}

public final class MemorySecretStore: SecretStore, @unchecked Sendable {
    private var values: [String: String] = [:]
    private let lock = NSLock()
    public init() {}
    public func save(_ key: String, value: String) throws {
        lock.lock(); defer { lock.unlock() }
        values[key] = value
    }
    public func read(_ key: String) throws -> String? {
        lock.lock(); defer { lock.unlock() }
        return values[key]
    }
    public func delete(_ key: String) throws {
        lock.lock(); defer { lock.unlock() }
        values.removeValue(forKey: key)
    }
}

#if canImport(Security) && !os(macOS)
import Security

/// Real Keychain backing on iOS.
/// `kSecAttrAccessibleWhenUnlockedThisDeviceOnly` keeps tokens off
/// backups and off other devices. Never exercised in this session —
/// the plan forbids touching the real Keychain headless.
public final class KeychainSecretStore: SecretStore, @unchecked Sendable {
    private let service = "ruagent.mobile"

    public init() {}

    public func save(_ key: String, value: String) throws {
        let data = Data(value.utf8)
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: key,
        ]
        let attributes: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrAccessible as String: kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
        ]
        let status = SecItemUpdate(query as CFDictionary, attributes as CFDictionary)
        if status == errSecItemNotFound {
            var insert = query
            insert.merge(attributes) { _, new in new }
            let add = SecItemAdd(insert as CFDictionary, nil)
            guard add == errSecSuccess else { throw SecretStoreError.osStatus(Int(add)) }
        } else {
            guard status == errSecSuccess else {
                throw SecretStoreError.osStatus(Int(status))
            }
        }
    }

    public func read(_ key: String) throws -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: key,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        if status == errSecItemNotFound { return nil }
        guard status == errSecSuccess, let data = item as? Data else {
            throw SecretStoreError.osStatus(Int(status))
        }
        return String(data: data, encoding: .utf8)
    }

    public func delete(_ key: String) throws {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: key,
        ]
        let status = SecItemDelete(query as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw SecretStoreError.osStatus(Int(status))
        }
    }
}
#else
/// On macOS (tests/previews) alias to memory so `swift test` never
/// touches the real Keychain.
public typealias KeychainSecretStore = MemorySecretStore
#endif

/// A redeemed device. `deviceToken` is stored under
/// `token.<serverHost>.<deviceId>` in the SecretStore; revocation clears
/// it plus every draft of that (host, device) scope (§4.3).
public struct DeviceIdentity: Sendable, Equatable {
    public var deviceId: String
    public var deviceToken: String
    public init(deviceId: String, deviceToken: String) {
        self.deviceId = deviceId
        self.deviceToken = deviceToken
    }
}

public enum Pairer {
    /// Redeem an invite. Server semantics (P2): the `initialize` reply is
    /// DEFERRED — the daemon parks it on a pending entry until a Local
    /// `pair/approve` (success reply carrying `deviceId`+`deviceToken`)
    /// or `pair/deny`/timeout (error reply). So this call simply awaits:
    /// the caller's UI should show "等待桌面批准" while it is in flight.
    /// A dropped socket rejects it `.disconnected` (the pending entry is
    /// cancelled server-side by EOF — re-scan/re-enter the invite).
    public static func redeem(
        client: any ServerConnection,
        pairing: PairingString,
        clientInfo: Wire.ClientInfo
    ) async throws -> DeviceIdentity {
        let result = try await client.connect(
            clientInfo: clientInfo,
            deviceToken: nil,
            redeem: .init(inviteId: pairing.inviteId, secret: pairing.secret)
        )
        guard let deviceId = result.auth.deviceId,
              let token = result.auth.deviceToken else {
            // A successful initialize without device identity only makes
            // sense for Local scope — unreachable over this transport,
            // but don't pretend a device was issued.
            throw KernelError.invalidResponse
        }
        return DeviceIdentity(deviceId: deviceId, deviceToken: token)
    }
}
