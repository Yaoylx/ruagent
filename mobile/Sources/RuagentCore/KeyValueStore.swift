import Foundation

/// The smallest synchronous key-value surface the app model and the
/// draft store need: the last-server hints and small draft records.
/// Production is backed by `UserDefaults` (which conforms trivially);
/// tests inject an in-memory implementation so no suite file or system
/// preferences service is ever involved. The interface is deliberately
/// this small — anything beyond these five members belongs elsewhere.
public protocol KeyValueStore: AnyObject {
    func data(forKey key: String) -> Data?
    func string(forKey key: String) -> String?
    func set(_ value: Any?, forKey key: String)
    func removeObject(forKey key: String)
    func dictionaryRepresentation() -> [String: Any]
}

extension UserDefaults: KeyValueStore {}
