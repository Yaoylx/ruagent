//! Immutable received content. Hashes locate candidates; equality is confirmed
//! byte-for-byte before sharing. No source text is discarded for preview limits.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct ContentStore {
    pub objects: BTreeMap<String, String>,
    pub bindings: BTreeMap<String, String>,
}
impl ContentStore {
    pub(crate) fn intern(&mut self, binding: String, text: &str) -> Result<String, String> {
        let hash = crate::persist::sha256_hex(text.as_bytes());
        if let Some(old) = self.objects.get(&hash) {
            if old.as_bytes() != text.as_bytes() {
                return Err("content digest collision; unequal bytes are never shared".into());
            }
        } else {
            self.objects.insert(hash.clone(), text.into());
        }
        if let Some(old) = self.bindings.get(&binding)
            && old != &hash
        {
            return Err("immutable content binding changed".into());
        }
        self.bindings.insert(binding, hash.clone());
        Ok(hash)
    }
    pub(crate) fn capture_json(&mut self, reference: &str, value: &Value) -> Result<(), String> {
        fn visit(
            store: &mut ContentStore,
            reference: &str,
            pointer: String,
            value: &Value,
        ) -> Result<(), String> {
            match value {
                Value::String(text) => {
                    store.intern(format!("{reference}#{pointer}"), text)?;
                }
                Value::Array(items) => {
                    for (index, item) in items.iter().enumerate() {
                        visit(store, reference, format!("{pointer}/{index}"), item)?;
                    }
                }
                Value::Object(fields) => {
                    for (key, value) in fields {
                        visit(
                            store,
                            reference,
                            format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1")),
                            value,
                        )?;
                    }
                }
                _ => {}
            }
            Ok(())
        }
        visit(self, reference, String::new(), value)
    }
    pub(crate) fn project_persisted_messages(
        &self,
        envelope: &mut Value,
        restore: bool,
    ) -> Result<(), String> {
        let messages = envelope
            .get_mut("messages")
            .and_then(Value::as_array_mut)
            .ok_or("context messages missing")?;
        for message in messages {
            // IDs themselves are integer canonical identities, never content refs.
            let id = message["id"].as_u64().ok_or("context message id missing")?;
            let prefix = format!("m{id:05}#");
            for (binding, hash) in self.bindings.range(prefix.clone()..) {
                let Some(pointer) = binding.strip_prefix(&prefix) else {
                    break;
                };
                let text = self.objects.get(hash).ok_or("dangling content object")?;
                if text.len() < 128 {
                    continue;
                }
                let value = message
                    .pointer_mut(pointer)
                    .ok_or("content binding pointer is unavailable")?;
                if restore {
                    if value == &serde_json::json!({"$ruagent_content_ref":hash}) {
                        *value = Value::String(text.clone());
                    } else if value.as_str() != Some(text.as_str()) {
                        return Err("invalid context content reference".into());
                    }
                } else {
                    if value.as_str() != Some(text.as_str()) {
                        return Err("content binding does not match original bytes".into());
                    }
                    *value = serde_json::json!({"$ruagent_content_ref":hash});
                }
            }
        }
        Ok(())
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        self.validate_digests()?;
        self.validate_refs()
    }

    /// Every object is stored under the hash of its bytes.
    pub(crate) fn validate_digests(&self) -> Result<(), String> {
        for (hash, text) in &self.objects {
            if &crate::persist::sha256_hex(text.as_bytes()) != hash {
                return Err("invalid content object digest".into());
            }
        }
        Ok(())
    }

    /// Every binding names a stored object.
    pub(crate) fn validate_refs(&self) -> Result<(), String> {
        for hash in self.bindings.values() {
            if !self.objects.contains_key(hash) {
                return Err("dangling content object reference".into());
            }
        }
        Ok(())
    }
}
