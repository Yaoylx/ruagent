//! `~/.ruagent/notify-state.json` (0600, atomic): the macOS banner switch
//! and the per-device APNs registrations. This is the ONLY persisted
//! notification state — there is no inbox or watermark. A corrupt file
//! disables delivery honestly (the error is reported, nothing is silently
//! reset) instead of blocking the daemon.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DevicePush {
    /// The current carrier token, normalized lowercase hex. `None` means
    /// the device has no push carrier right now — either never
    /// registered, explicitly unregistered, or its token died. This is
    /// deliberately separate from `enabled` (the user's preference):
    /// losing a token never erases the preference, and the preference
    /// never requires a token to exist (errata round 5).
    #[serde(default)]
    pub(crate) token: Option<String>,
    /// Monotonic per-device registration generation: EVERY registration
    /// — same token or rotated — advances it. Death responses are only
    /// ever compared against the generation they were elicited by, so
    /// a re-registration (even of the SAME token string, even in the
    /// same millisecond) provably survives a stale rejection.
    #[serde(default)]
    pub(crate) token_generation: u64,
    #[serde(default = "default_true")]
    pub(crate) enabled: bool,
    /// Whether this device's CURRENT install can receive pushes at all
    /// (protocol v7 errata): a plain build without the push entitlement
    /// registers this false. Distinct from `enabled` — the user's own
    /// preference — so the daemon routes differently: disabled means
    /// silence everywhere, incapable means the live foreground channel
    /// is legitimate. Tokens of incapable registrations are never even
    /// attempted (they cannot be valid carriers).
    #[serde(default = "default_true")]
    pub(crate) push_capable: bool,
    pub(crate) updated_at_ms: u64,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NotifyStateData {
    #[serde(default = "default_true")]
    pub(crate) mac_banner_enabled: bool,
    #[serde(default)]
    pub(crate) devices: HashMap<String, DevicePush>,
}

impl Default for NotifyStateData {
    fn default() -> Self {
        // derive(Default) would start banners DISABLED for a fresh
        // install (bool::default() is false) — the product default is
        // on, and only an explicit user choice ever turns it off.
        Self {
            mac_banner_enabled: true,
            devices: HashMap::new(),
        }
    }
}

struct Inner {
    path: PathBuf,
    data: NotifyStateData,
    /// Set when the file was corrupt at load or a persist failed: the
    /// error text (never secrets) for honest status reporting.
    error: Option<String>,
}

#[derive(Clone)]
pub(crate) struct NotifyState {
    inner: Arc<Mutex<Inner>>,
}

pub(crate) enum NotifyStateLoad {
    Ready(NotifyState),
    /// The file existed but could not be parsed. Delivery is disabled;
    /// the error is surfaced via `access/status`. Nothing is overwritten —
    /// the user's file stays as evidence.
    Corrupt {
        path: PathBuf,
        error: String,
    },
}

impl NotifyState {
    pub(crate) fn load(dir: &Path) -> NotifyStateLoad {
        let path = dir.join("notify-state.json");
        match std::fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<NotifyStateData>(&text) {
                Ok(data) => NotifyStateLoad::Ready(Self {
                    inner: Arc::new(Mutex::new(Inner {
                        path,
                        data,
                        error: None,
                    })),
                }),
                Err(error) => NotifyStateLoad::Corrupt {
                    path,
                    error: error.to_string(),
                },
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                NotifyStateLoad::Ready(Self {
                    inner: Arc::new(Mutex::new(Inner {
                        path,
                        data: NotifyStateData::default(),
                        error: None,
                    })),
                })
            }
            Err(error) => NotifyStateLoad::Corrupt {
                path,
                error: error.to_string(),
            },
        }
    }

    /// An in-memory store for tests: every mutation "persists" to a
    /// private temp path.
    #[cfg(test)]
    pub(crate) fn test(dir: &Path) -> Self {
        match Self::load(dir) {
            NotifyStateLoad::Ready(state) => state,
            NotifyStateLoad::Corrupt { error, .. } => panic!("test store corrupt: {error}"),
        }
    }

    fn read<R>(&self, f: impl FnOnce(&NotifyStateData) -> R) -> R {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(&inner.data)
    }

    pub(crate) fn mac_banner_enabled(&self) -> bool {
        self.read(|data| data.mac_banner_enabled)
    }

    pub(crate) fn device(&self, device_id: &str) -> Option<DevicePush> {
        self.read(|data| data.devices.get(device_id).cloned())
    }

    /// Every registered device id and its record; delivery filters by
    /// live project grants per send.
    pub(crate) fn devices(&self) -> Vec<(String, DevicePush)> {
        self.read(|data| {
            data.devices
                .iter()
                .map(|(id, push)| (id.clone(), push.clone()))
                .collect()
        })
    }

    /// Mutates and persists. A persist failure is reported AND the memory
    /// state keeps the mutation only when the commit already happened
    /// (the same honesty rule devices.json follows, daemon/state.rs).
    /// The mutation transaction is fallible (M2 K7): a closure that
    /// fails — the one fallible operation inside is the clock — drops
    /// the candidate wholesale, writes nothing, leaves memory state
    /// and error slots untouched, and returns the closure's error
    /// unchanged. Success behaves exactly as before.
    fn mutate(
        &self,
        mutate: impl FnOnce(&mut NotifyStateData) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut candidate = inner.data.clone();
        mutate(&mut candidate)?;
        let text = serde_json::to_string_pretty(&candidate)
            .map_err(|error| format!("cannot encode notify state: {error}"))?;
        match crate::persist::atomic_write_private_commit(&inner.path, &text) {
            Ok(()) => {
                inner.data = candidate;
                inner.error = None;
                Ok(())
            }
            Err(commit) => {
                let committed = commit.committed;
                let error = format!("cannot persist notify state: {}", commit.error);
                inner.error = Some(error.clone());
                if committed {
                    // The rename already happened: memory must match disk.
                    inner.data = candidate;
                }
                Err(error)
            }
        }
    }

    pub(crate) fn set_mac_banner(&self, enabled: bool) -> Result<(), String> {
        self.mutate(|data| {
            data.mac_banner_enabled = enabled;
            Ok(())
        })
    }

    /// Registers or rotates a device's APNs token. Idempotent per
    /// (device, token): re-uploading the same token only refreshes the
    /// switch state, the timestamp does not regress.
    /// Capability-only refresh: no carrier is written or invented —
    /// the facts of the install (`push_capable`) update on the existing
    /// row. A device with no row at all gains a tokenless one carrying
    /// exactly these facts; `enabled` defaults true for it (the user
    /// never said otherwise — their preference surface appears when a
    /// carrier exists).
    pub(crate) fn refresh_capability(
        &self,
        device_id: &str,
        push_capable: bool,
    ) -> Result<(), String> {
        self.mutate(|data| {
            // Both branches write a timestamp, so the clock is read
            // once here (M2 K7) — inside the lock, inside the
            // transaction: a failed clock fails the whole write with
            // no partial state.
            let now_ms =
                crate::notify::notify_clock().map_err(|error| format!("system clock: {error}"))?;
            data.devices
                .entry(device_id.to_owned())
                .and_modify(|entry| {
                    entry.push_capable = push_capable;
                    entry.updated_at_ms = now_ms;
                })
                .or_insert_with(|| DevicePush {
                    token: None,
                    token_generation: 0,
                    enabled: true,
                    push_capable,
                    updated_at_ms: now_ms,
                });
            Ok(())
        })
    }

    pub(crate) fn register_device(
        &self,
        device_id: &str,
        token: &str,
        enabled: bool,
        push_capable: bool,
        now_ms: u64,
    ) -> Result<(), String> {
        // Token normalization happens ONCE, here: lowercase hex, no
        // whitespace. Routing, dedupe and permit comparisons compare
        // stored normalized tokens, so a casing/whitespace variant can
        // never double-send or evade a permit.
        let token = token.trim().to_lowercase();
        self.mutate(|data| {
            let is_new = !data.devices.contains_key(device_id);
            let entry = data
                .devices
                .entry(device_id.to_owned())
                .or_insert_with(|| DevicePush {
                    token: None,
                    token_generation: 0,
                    enabled,
                    push_capable,
                    updated_at_ms: now_ms,
                });
            entry.token = Some(token.clone());
            // EVERY registration is a new generation — even the same
            // token string re-registered. This, not wall-clock
            // milliseconds, is the staleness arbiter for death responses
            // (millisecond collisions are unprovable; generations are
            // not).
            entry.token_generation = entry.token_generation.saturating_add(1);
            entry.updated_at_ms = now_ms;
            // The install capability refreshes unconditionally: it is a
            // fact of the current binary, not a preference.
            entry.push_capable = push_capable;
            // The switch travels with registration so a freshly paired
            // device starts honest; a RE-registration of an already
            // registered device (token refresh/rotation callbacks fire
            // on their own schedule, not the user's) must never flip a
            // deliberate off back on.
            if is_new {
                entry.enabled = enabled;
            }
            Ok(())
        })
    }

    /// The user's own switch. It UPSERTS: disabling before the first
    /// token ever arrives is a real preference (the device must stay
    /// silent even when registration lands later), so a missing row is
    /// created tokenless instead of the write silently evaporating
    /// (errata round 5). Token/carrier facts are never invented here.
    pub(crate) fn set_device_enabled(&self, device_id: &str, enabled: bool) -> Result<(), String> {
        self.mutate(|data| {
            // An existing row only flips `enabled` — no timestamp, no
            // clock (M2 K7). Only the created row needs one, so only
            // then is the clock read; a failed clock with an existing
            // row changes nothing about the write.
            if let Some(entry) = data.devices.get_mut(device_id) {
                entry.enabled = enabled;
                return Ok(());
            }
            let now_ms =
                crate::notify::notify_clock().map_err(|error| format!("system clock: {error}"))?;
            data.devices.insert(
                device_id.to_owned(),
                DevicePush {
                    token: None,
                    token_generation: 0,
                    enabled,
                    push_capable: true,
                    updated_at_ms: now_ms,
                },
            );
            Ok(())
        })
    }

    /// Whole-row deletion. Reserved for REVOCATION — the device identity
    /// itself is gone, so nothing about it may persist. Unregistering
    /// push delivery is NOT this: it clears the carrier but keeps the
    /// user's preference (`unregister_device`).
    pub(crate) fn remove_device(&self, device_id: &str) -> Result<(), String> {
        self.mutate(|data| {
            data.devices.remove(device_id);
            Ok(())
        })
    }

    /// The explicit end of push delivery for a device whose identity
    /// survives: the carrier token is cleared (a new generation is
    /// consumed so in-flight sends of the old carrier can never match
    /// again) but `enabled` — the user's preference — is preserved. A
    /// later re-registration starts a fresh carrier on the same
    /// preference.
    pub(crate) fn unregister_device(&self, device_id: &str) -> Result<(), String> {
        self.mutate(|data| {
            if !data.devices.contains_key(device_id) {
                // A successful no-op — no row, no timestamp, no clock
                // (M2 K7).
                return Ok(());
            }
            let now_ms =
                crate::notify::notify_clock().map_err(|error| format!("system clock: {error}"))?;
            if let Some(entry) = data.devices.get_mut(device_id) {
                entry.token = None;
                entry.token_generation = entry.token_generation.saturating_add(1);
                entry.updated_at_ms = now_ms;
            }
            Ok(())
        })
    }

    /// Removes the registration ONLY when its `updated_at_ms` is at or
    /// before `evidence_ms`: a 410/BadDeviceToken proves the token was
    /// dead at some past point, so a NEWER registration (rotation,
    /// re-register) must survive the stale response (plan decision 3).
    /// Returns whether a removal happened.
    /// Removes the registration ONLY if the stored token is still the
    /// exact token that was definitively rejected. Apple answers
    /// `400 BadDeviceToken` without a timestamp — no evidence about WHEN
    /// the token died — but the rejection is still certain for THAT
    /// token string. The token comparison is the rotation guard: a
    /// re-registration carrying a newer token survives; keeping a dead
    /// token would suppress the live channel forever while APNs can
    /// never carry anything (Codex errata round 4).
    /// Retires the carrier ONLY when the stored registration is the
    /// exact generation the rejection was elicited by: same token string
    /// AND same generation. A rejection is certain for the registration
    /// it answered — never for a re-registration of even the same token
    /// (errata round 5; token-equality alone condemned same-token
    /// re-registrations). Removal clears the carrier, never the row:
    /// a dead token is not a user preference.
    pub(crate) fn retire_carrier_if_same_generation(
        &self,
        device_id: &str,
        rejected_token: &str,
        generation: u64,
    ) -> Result<bool, String> {
        let rejected_token = rejected_token.trim().to_lowercase();
        let mut removed = false;
        self.mutate(|data| {
            if let Some(entry) = data.devices.get_mut(device_id)
                && entry.token.as_deref() == Some(rejected_token.as_str())
                && entry.token_generation == generation
            {
                entry.token = None;
                removed = true;
            }
            Ok(())
        })?;
        Ok(removed)
    }

    pub(crate) fn remove_device_if_stale(
        &self,
        device_id: &str,
        token: &str,
        generation: u64,
        evidence_ms: u64,
    ) -> Result<bool, String> {
        let mut removed = false;
        self.mutate(|data| {
            // The generation is the first arbiter: a rejection elicited
            // by an OLDER registration can never condemn a newer one —
            // rotations and same-token re-registrations survive without
            // relying on millisecond resolution at all. Only when the
            // registration IS the one that sent the request does
            // Apple's timestamp evidence apply, with the same strict
            // inequality as before (simultaneous evidence proves
            // nothing about ordering within one millisecond).
            if let Some(entry) = data.devices.get_mut(device_id)
                && entry.token.as_deref() == Some(token)
                && entry.token_generation == generation
                && entry.updated_at_ms < evidence_ms
            {
                entry.token = None;
                removed = true;
            }
            Ok(())
        })?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tempdir() -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ruagent-notifystate-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    // ----- M2 K7: the fallible clock inside the write transaction -----

    fn file_text(dir: &std::path::Path) -> String {
        std::fs::read_to_string(dir.join("notify-state.json")).unwrap_or_default()
    }

    /// K7 state (1): an existing device's set_device_enabled succeeds
    /// even with a broken clock — the write touches no timestamp.
    #[test]
    fn clock_failure_existing_device_enabled_write_needs_no_clock() {
        let dir = tempdir();
        let state = NotifyState::test(&dir);
        state
            .register_device("dev-1", "ab".repeat(32).as_str(), true, true, 1000)
            .unwrap();
        let before = state.device("dev-1").unwrap().updated_at_ms;
        {
            let _fail = crate::notify::test_clock::fail();
            state.set_device_enabled("dev-1", false).unwrap();
        }
        let device = state.device("dev-1").unwrap();
        assert!(!device.enabled, "the preference write landed");
        assert_eq!(
            device.updated_at_ms, before,
            "an enabled-only write never moves the timestamp — no clock needed"
        );
        // And the file carries exactly that.
        let reloaded = match NotifyState::load(&dir) {
            NotifyStateLoad::Ready(state) => state,
            NotifyStateLoad::Corrupt { error, .. } => panic!("{error}"),
        };
        assert!(!reloaded.device("dev-1").unwrap().enabled);
        assert_eq!(reloaded.device("dev-1").unwrap().updated_at_ms, before);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// K7 state (2): creating a row DOES need the clock — with it
    /// broken the write fails with the clock error, no row appears,
    /// and the file is byte-identical.
    #[test]
    fn clock_failure_new_device_enabled_row_is_rejected_wholesale() {
        let dir = tempdir();
        let state = NotifyState::test(&dir);
        state.set_mac_banner(false).unwrap();
        let before = file_text(&dir);
        {
            let _fail = crate::notify::test_clock::fail();
            let error = state
                .set_device_enabled("dev-new", false)
                .expect_err("a new row needs a timestamp the failed clock cannot give");
            assert!(
                error.starts_with("system clock: "),
                "honest clock failure, not a write: {error}"
            );
        }
        assert!(
            state.device("dev-new").is_none(),
            "no partial row in memory"
        );
        assert_eq!(file_text(&dir), before, "no partial write on disk");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// K7 state (3): unregistering a device that has no row is a
    /// successful no-op even with a broken clock — nothing is written.
    #[test]
    fn clock_failure_unregister_missing_device_is_a_noop() {
        let dir = tempdir();
        let state = NotifyState::test(&dir);
        {
            let _fail = crate::notify::test_clock::fail();
            state.unregister_device("dev-gone").unwrap();
        }
        assert!(state.device("dev-gone").is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// K7 state (4): unregistering an existing device under a broken
    /// clock fails the whole transaction — token, generation and the
    /// file all stand unchanged.
    #[test]
    fn clock_failure_unregister_existing_device_changes_nothing() {
        let dir = tempdir();
        let state = NotifyState::test(&dir);
        let token = "ab".repeat(32);
        state
            .register_device("dev-1", &token, true, true, 1000)
            .unwrap();
        let generation = state.device("dev-1").unwrap().token_generation;
        let before = file_text(&dir);
        {
            let _fail = crate::notify::test_clock::fail();
            let error = state
                .unregister_device("dev-1")
                .expect_err("touching the row needs a timestamp");
            assert!(error.starts_with("system clock: "), "{error}");
        }
        let device = state.device("dev-1").unwrap();
        assert_eq!(device.token.as_deref(), Some(token.as_str()));
        assert_eq!(device.token_generation, generation);
        assert_eq!(file_text(&dir), before);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// K7 state (5): refresh_capability writes a timestamp in both
    /// branches, so a broken clock fails it entirely — memory and disk
    /// unchanged.
    #[test]
    fn clock_failure_refresh_capability_changes_nothing() {
        let dir = tempdir();
        let state = NotifyState::test(&dir);
        state
            .register_device("dev-1", "ab".repeat(32).as_str(), true, true, 1000)
            .unwrap();
        let before = file_text(&dir);
        {
            let _fail = crate::notify::test_clock::fail();
            let error = state
                .refresh_capability("dev-1", false)
                .expect_err("every refresh writes a timestamp");
            assert!(error.starts_with("system clock: "), "{error}");
        }
        assert!(
            state.device("dev-1").unwrap().push_capable,
            "the capability fact is unchanged"
        );
        assert_eq!(file_text(&dir), before);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// K7 state (6): with a healthy clock every one of these writes is
    /// exactly the baseline behavior — the characterization half.
    #[test]
    fn healthy_clock_writes_match_the_baseline_shape() {
        let dir = tempdir();
        let state = NotifyState::test(&dir);
        state.set_device_enabled("dev-new", false).unwrap();
        let created = state.device("dev-new").unwrap();
        assert!(!created.enabled);
        assert!(created.token.is_none());
        assert!(created.updated_at_ms > 0, "a real timestamp, never zero");
        state
            .register_device("dev-1", "ab".repeat(32).as_str(), true, true, 1000)
            .unwrap();
        state.unregister_device("dev-1").unwrap();
        let device = state.device("dev-1").unwrap();
        assert!(device.token.is_none());
        assert_eq!(device.token_generation, 2);
        assert!(device.enabled, "the user preference survives unregistering");
        state.refresh_capability("dev-1", false).unwrap();
        assert!(!state.device("dev-1").unwrap().push_capable);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn corrupt_state_is_honest_and_never_overwritten() {
        let dir = tempdir();
        let path = dir.join("notify-state.json");
        std::fs::write(&path, "{ not json").unwrap();
        match NotifyState::load(&dir) {
            NotifyStateLoad::Corrupt { error, .. } => assert!(!error.is_empty()),
            _ => panic!("corrupt file must be reported corrupt"),
        }
        // The corrupt bytes are untouched — no silent reset.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn roundtrip_persists_and_file_is_private() {
        let dir = tempdir();
        let path = dir.join("notify-state.json");
        let state = NotifyState::test(&dir);
        state
            .register_device("dev-1", "ab".repeat(32).as_str(), true, true, 1000)
            .unwrap();
        state.set_mac_banner(false).unwrap();
        // Reload from disk: the facts survived.
        let reloaded = match NotifyState::load(&dir) {
            NotifyStateLoad::Ready(state) => state,
            NotifyStateLoad::Corrupt { error, .. } => panic!("{error}"),
        };
        assert!(!reloaded.mac_banner_enabled());
        let device = reloaded.device("dev-1").expect("device persisted");
        assert_eq!(device.token.as_deref(), Some("ab".repeat(32).as_str()));
        assert!(device.enabled);
        assert_eq!(device.updated_at_ms, 1000);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "state file must be owner-only, got {mode:o}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn re_register_same_token_only_refreshes_and_counts_once() {
        let dir = tempdir();
        let path = dir.join("notify-state.json");
        let state = NotifyState::test(&dir);
        let token = "cd".repeat(32);
        state
            .register_device("dev-1", &token, true, true, 1000)
            .unwrap();
        // A re-registration must NOT flip a deliberate off back on even
        // when the refresh carries enabled=true (Codex review: 关闭偏好
        // 不能被 refresh 覆盖) — but the timestamp still advances.
        state.set_device_enabled("dev-1", false).unwrap();
        state
            .register_device("dev-1", &token, true, true, 2000)
            .unwrap();
        assert_eq!(state.devices().len(), 1);
        let device = state.device("dev-1").unwrap();
        assert!(
            !device.enabled,
            "a token refresh must not overwrite the user's off"
        );
        assert_eq!(device.updated_at_ms, 2000);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dead_token_removal_respects_rotation_evidence() {
        let dir = tempdir();
        let path = dir.join("notify-state.json");
        let state = NotifyState::test(&dir);
        let old = "aa".repeat(32);
        let new = "bb".repeat(32);
        state
            .register_device("dev-1", &old, true, true, 1000)
            .unwrap();
        // Evidence NEWER than the registration retires the CARRIER —
        // the row (and the user's preference) survives; only the dead
        // token is gone.
        assert!(
            state
                .remove_device_if_stale("dev-1", &old, 1, 2000)
                .unwrap()
        );
        assert!(
            state
                .device("dev-1")
                .is_some_and(|push| push.token.is_none())
        );
        // Re-register (rotation): generation 2 now. A stale response
        // elicited by generation 1 must not touch it — the generation
        // guard fires before any clock comparison.
        state
            .register_device("dev-1", &new, true, true, 3000)
            .unwrap();
        assert!(
            !state
                .remove_device_if_stale("dev-1", &old, 1, 2000)
                .unwrap()
        );
        assert!(
            !state
                .remove_device_if_stale("dev-1", &new, 1, 4000)
                .unwrap(),
            "a response about the OLD generation never condemns the current one"
        );
        assert_eq!(
            state.device("dev-1").unwrap().token.as_deref(),
            Some(new.as_str())
        );
        // A response about the CURRENT generation but with evidence
        // OLDER than the re-registration (clock-skewed or slow evidence)
        // must not delete it either — strict clock inequality.
        assert!(
            !state
                .remove_device_if_stale("dev-1", &new, 2, 2000)
                .unwrap()
        );
        assert!(state.device("dev-1").unwrap().token.is_some());
        // Evidence strictly AFTER the current registration retires it.
        assert!(
            state
                .remove_device_if_stale("dev-1", &new, 2, 4000)
                .unwrap()
        );
        assert!(state.device("dev-1").unwrap().token.is_none());
    }

    #[test]
    fn same_millisecond_reregistration_survives_dead_evidence() {
        // Codex review: 同 token 同毫秒也测 — evidence simultaneous with
        // the registration proves nothing about ordering, so it must
        // never delete (strict inequality in the guard).
        let dir = tempdir();
        let path = dir.join("notify-state.json");
        let state = NotifyState::test(&dir);
        let token = "ee".repeat(32);
        state
            .register_device("dev-1", &token, true, true, 5000)
            .unwrap();
        assert!(
            !state
                .remove_device_if_stale("dev-1", &token, 1, 5000)
                .unwrap(),
            "simultaneous evidence must not delete the registration"
        );
        assert!(state.device("dev-1").is_some());
        assert!(
            state
                .remove_device_if_stale("dev-1", &token, 1, 5001)
                .unwrap()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn fresh_state_defaults_banners_on() {
        let dir = tempdir();
        let state = NotifyState::test(&dir);
        assert!(
            state.mac_banner_enabled(),
            "fresh install must default to banners on"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn device_switch_persists_per_device() {
        let dir = tempdir();
        let path = dir.join("notify-state.json");
        let state = NotifyState::test(&dir);
        state
            .register_device("dev-1", "dev-1", true, true, 1)
            .unwrap();
        state
            .register_device("dev-2", "dev-2", true, true, 1)
            .unwrap();
        state.set_device_enabled("dev-1", false).unwrap();
        assert!(!state.device("dev-1").unwrap().enabled);
        assert!(state.device("dev-2").unwrap().enabled);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn disable_before_first_token_survives_registration() {
        // The user disables BEFORE any token exists: the upserted row is
        // real, and the later registration must not flip it on — the
        // device stays silent even though a carrier now exists.
        let dir = tempdir();
        let state = NotifyState::test(&dir);
        state.set_device_enabled("dev-1", false).unwrap();
        assert!(
            state
                .device("dev-1")
                .is_some_and(|push| push.token.is_none() && !push.enabled)
        );
        state
            .register_device("dev-1", &"ab".repeat(32), true, true, 1000)
            .unwrap();
        assert!(
            !state.device("dev-1").unwrap().enabled,
            "registration must not overwrite the earlier off"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unregister_clears_carrier_but_keeps_preference() {
        // pushUnregister ends delivery: the carrier is gone, the enabled
        // preference survives, and a LATER re-registration inherits the
        // preference instead of inventing a new one. In-flight sends of
        // the old carrier can never match again (generation consumed).
        let dir = tempdir();
        let state = NotifyState::test(&dir);
        state
            .register_device("dev-1", &"ab".repeat(32), true, true, 1000)
            .unwrap();
        let generation_before = state.device("dev-1").unwrap().token_generation;
        state.unregister_device("dev-1").unwrap();
        let device = state.device("dev-1").unwrap();
        assert!(device.token.is_none());
        assert!(device.enabled, "the preference is not the carrier");
        assert!(device.token_generation > generation_before);
        state
            .register_device("dev-1", &"cd".repeat(32), true, true, 2000)
            .unwrap();
        let device = state.device("dev-1").unwrap();
        assert!(device.token.is_some());
        assert!(
            device.enabled,
            "re-registration inherits the surviving preference"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn same_token_same_millisecond_reregistration_survives_rejection() {
        // Generation, not the clock: a rejection elicited by generation N
        // can never condemn generation N+1 even when BOTH registrations
        // carry the same token string AND the same millisecond.
        let dir = tempdir();
        let state = NotifyState::test(&dir);
        let token = "ef".repeat(32);
        state
            .register_device("dev-1", &token, true, true, 7000)
            .unwrap();
        state
            .register_device("dev-1", &token, true, true, 7000)
            .unwrap();
        assert_eq!(state.device("dev-1").unwrap().token_generation, 2);
        // The stale rejection of generation 1 (no timestamp path).
        assert!(
            !state
                .retire_carrier_if_same_generation("dev-1", &token, 1)
                .unwrap()
        );
        assert!(state.device("dev-1").unwrap().token.is_some());
        // And even with clock evidence simultaneous to the registration.
        assert!(
            !state
                .remove_device_if_stale("dev-1", &token, 1, 8000)
                .unwrap()
        );
        assert!(state.device("dev-1").unwrap().token.is_some());
        // The rejection of the CURRENT generation retires the carrier.
        assert!(
            state
                .retire_carrier_if_same_generation("dev-1", &token, 2)
                .unwrap()
        );
        assert!(state.device("dev-1").unwrap().token.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
