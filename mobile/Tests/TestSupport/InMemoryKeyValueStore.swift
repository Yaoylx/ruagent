import Foundation
import RuagentCore

/// In-memory key-value store: the only dictionary-backed implementation
/// of `KeyValueStore` in the test targets. One instance per harness —
/// settings hints and draft records of one test never reach a suite
/// file, cfprefsd, or another harness. It is a plain lock-guarded
/// dictionary behind the same synchronous surface `UserDefaults`
/// exposes; cross-instance sharing is impossible because nothing exists
/// outside the instance.
public final class InMemoryKeyValueStore: KeyValueStore, @unchecked Sendable {
    private let lock = NSLock()
    private var storage: [String: Any] = [:]

    public init() {}

    public func data(forKey key: String) -> Data? {
        lock.lock()
        defer { lock.unlock() }
        return storage[key] as? Data
    }

    public func string(forKey key: String) -> String? {
        lock.lock()
        defer { lock.unlock() }
        return storage[key] as? String
    }

    /// Mirrors UserDefaults: setting nil removes the key.
    public func set(_ value: Any?, forKey key: String) {
        lock.lock()
        storage[key] = value
        lock.unlock()
    }

    public func removeObject(forKey key: String) {
        lock.lock()
        storage[key] = nil
        lock.unlock()
    }

    public func dictionaryRepresentation() -> [String: Any] {
        lock.lock()
        defer { lock.unlock() }
        return storage
    }
}
