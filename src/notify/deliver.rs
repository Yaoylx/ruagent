//! The fan-out task: one per daemon, consuming the classifier's queue.
//! Channels: the macOS poster (bundle identity, works while the desktop
//! app is quit) and APNs (per paired device, grants re-checked at every
//! send). Delivery is fire-and-forget with honest logging: an accepted
//! APNs push is logged as ACCEPTED (never "delivered"), failures are
//! logged with the cause but never the key or token material.

use super::apns::{self, ApnsConfig, ApnsSender, PushOutcome};
use super::macos::MacChannel;
use super::state::NotifyState;
use super::{Notice, NotifyWork};
use std::sync::Arc;
use std::time::SystemTime;

/// Everything the fan-out needs from the daemon: device registration
/// state, the live grant truth and the log. All closures, so the fan-out
/// has no daemon lifecycle coupling — a revoked device is filtered by
/// the live grants at send time.
pub(crate) struct FanOut {
    pub(crate) state: NotifyState,
    /// Serial poster queue: post/retract invocations execute one at a
    /// time in enqueue order, so a quick retract can never overtake its
    /// post (parallel one-shot posters have no ordering guarantee).
    /// `None` when the channel is unavailable.
    pub(crate) mac_tx: Option<tokio::sync::mpsc::UnboundedSender<super::macos::PosterCommand>>,
    pub(crate) mac_available: bool,
    pub(crate) apns: Option<Arc<ApnsSender>>,
    /// device_id → currently granted project keys (live, per send).
    /// MUST return empty for revoked/unknown devices: revocation is an
    /// unconditional block, enforced by the daemon's own truth — never
    /// by the registration row alone.
    pub(crate) grants: Box<dyn Fn(&str) -> Vec<String> + Send + Sync>,
    pub(crate) log: std::sync::Arc<dyn Fn(&str) + Send + Sync>,
    /// Live-only push to connected remote devices (the foreground
    /// channel contract). The second argument is the routing decision:
    /// AllExcept carries the device ids that must NOT receive this
    /// notice over the live channel — either because APNs is carrying
    /// it (no double banner, ever) or because the user switched push
    /// off for that device (the off-switch means no notification
    /// surface at all); OnlyDevice is the targeted fallback whitelist.
    /// Devices with no registration — the APNs-unconfigured world —
    /// always receive live. Authorization is enforced per connection
    /// at send time.
    pub(crate) live: Box<dyn Fn(Notice, super::LiveRoute) + Send + Sync>,
    /// In-flight push attempts, for the bounded drain flush. Incremented
    /// before spawn, decremented at task end; the drain waits for zero
    /// with a hard deadline and reports honestly on timeout.
    inflight: Arc<std::sync::atomic::AtomicUsize>,
    idle: Arc<tokio::sync::Notify>,
    /// Serial poster queue progress: the drain counts posts/retractions
    /// still queued or running, not just APNs tasks. None without a
    /// poster channel.
    poster_progress: Option<super::macos::PosterProgress>,
    /// The POST transport: production is `post_with_system_roots`
    /// (system trust, fixed Apple hosts); the loopback regressions
    /// substitute the SAME `apns::post_h2` against a local TLS server.
    /// The seam is a function of the fan-out — there is no endpoint
    /// override anywhere in production callers.
    post: std::sync::Arc<
        dyn Fn(
                String,
                apns::PushRequest,
                Box<dyn Fn() -> bool + Send + Sync>,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<apns::PostResult, String>> + Send>,
            > + Send
            + Sync,
    >,
}

/// Pure routing decision: which registered devices must NOT receive the
/// notice over the live channel. A device is suppressed when its push
/// switch is off (the user opted out of every notification surface) or
/// when APNs is configured — because then APNs is the carrier and a live
/// copy would double the banner. Unregistered devices never appear here:
/// with no registration there is no APNs path at all, so the live
/// channel is their only surface.
fn live_suppression(
    devices: &[(String, crate::notify::state::DevicePush)],
    apns_carrying: bool,
) -> Vec<String> {
    devices
        .iter()
        // Suppressed from live when the user opted out (nothing at all)
        // or when APNs is actually carrying for an enabled, capable
        // registration (never double). An INcapable install or a broken
        // APNs config is not suppression: live is the only surface left.
        .filter(|(_, push)| {
            // Opted out: silence everywhere, token or not. Carried:
            // only when a carrier actually exists — a device whose
            // token is absent (unregistered/dead) or whose install is
            // incapable is NOT the user's opt-out, so live resumes.
            !push.enabled
                || (push.enabled && push.push_capable && push.token.is_some() && apns_carrying)
        })
        .map(|(device_id, _)| device_id.clone())
        .collect()
}

/// The live authorization facts of one send attempt, re-read before
/// EVERY network request (first try and every retry alike — a revocation
/// or registration change mid-retry stops the next attempt).
struct SendPermit {
    token: String,
    /// The registration generation this attempt was admitted under —
    /// death responses are compared against exactly this, never a
    /// bare token string.
    generation: u64,
}

impl FanOut {
    fn log(&self, line: &str) {
        (self.log)(line);
    }

    /// The queue loop's per-item dispatch — the production match, in
    /// exactly one place so its Undeliverable arm is test evidence, not
    /// a copy.
    fn handle(self: &Arc<Self>, work: NotifyWork) {
        match work {
            NotifyWork::Deliver(notice) => self.deliver(notice),
            NotifyWork::Retract(retract) => self.retract(&retract.notice_id),
            // A notice the clock failure made undeliverable
            // (M2 K7): the daemon log is its only honest
            // destination — nothing is delivered, nothing is
            // invented.
            NotifyWork::Undeliverable(line) => self.log(&line),
            // FIFO barrier: every preceding work item has been
            // consumed by this loop. `deliver` itself only
            // enqueues/dispatches — the barrier means the
            // classifier pipeline is empty, not that pushes or
            // posters finished (the flush counts those).
            NotifyWork::Barrier(done) => {
                let _ = done.send(());
            }
        }
    }

    /// Counts one poster command entering the serial queue. Submission
    /// is accounted HERE — not inside the worker — because a command
    /// sitting unconsumed in the channel is still undelivered work the
    /// drain must wait for.
    fn submit_poster(&self) {
        if let Some(progress) = &self.poster_progress {
            progress.submit();
        }
    }

    /// Re-reads the registration truth for this exact send: device still
    /// registered, switch on, token identical to the one the attempt was
    /// started with, project still granted to the device. Token equality
    /// is part of the permit: a rotation mid-retry must not keep pushing
    /// the new notice to the old token under the same entry.
    fn permit(
        &self,
        device_id: &str,
        original_token: &str,
        project_key: &str,
    ) -> Option<SendPermit> {
        let push = self.state.device(device_id)?;
        let token = push.token?;
        if !push.enabled || !push.push_capable || token != original_token {
            return None;
        }
        let granted = (self.grants)(device_id);
        if !granted.iter().any(|key| key == project_key) {
            return None;
        }
        Some(SendPermit {
            token,
            generation: push.token_generation,
        })
    }

    /// One notice to every channel. Blocking work (APNs HTTP) happens in
    /// its own tracked task per device so one slow push never stalls the
    /// queue — and the drain knows exactly what is still in flight.
    pub(crate) fn deliver(self: &Arc<Self>, notice: Notice) {
        // ONE snapshot per notice per device — routing, eligibility and
        // dedupe all read the same registration truth of this instant,
        // so a registration that lands mid-delivery is consistently
        // invisible to this notice (the next notice sees it).
        //   user disabled → silence everywhere (the opt-out is total);
        //   install incapable of push, or APNs not carrying (unconfigured
        //   or proven broken) → the live foreground channel is the
        //   legitimate surface;
        //   otherwise APNs carries, live stays silent — never both.
        let apns_carrying = self
            .apns
            .as_ref()
            .is_some_and(|apns| matches!(apns.carrier_state(), apns::CarrierState::Ready));
        // ONE snapshot per notice: the live suppression list and the
        // push eligibility scan decide from the same instant — a
        // registration flipping mid-delivery is consistently invisible
        // to this notice and fully visible to the next.
        let devices_snapshot = self.state.devices();
        let suppress_live = live_suppression(&devices_snapshot, apns_carrying);
        // No history, no inbox: a notice is sent exactly once, to
        // connections present right now.
        (self.live)(notice.clone(), super::LiveRoute::AllExcept(suppress_live));
        if self.state.mac_banner_enabled()
            && let Some(tx) = &self.mac_tx
        {
            self.submit_poster();
            let _ = tx.send(super::macos::PosterCommand::Post(notice.clone()));
        }
        let Some(apns) = self.apns.clone() else {
            return;
        };
        if !apns_carrying {
            // The daemon provably cannot push (partial/broken config):
            // nothing is attempted, and routing already fell back to
            // live — a device must never be silently surfaceless just
            // because a registration row exists (Codex errata round 4).
            return;
        }
        // Eligibility BEFORE dedupe (Codex reproduction: dedupe-first
        // drops authorized devices that share a token with a revoked or
        // ineligible one). A device is eligible when the user did not
        // opt out, the install can receive pushes, AND the project of
        // this notice is actually granted to it. Dedupe then keeps at
        // most one device per normalized token — never two pushes to
        // the same Apple endpoint identity.
        let mut seen_tokens = std::collections::HashSet::new();
        for (device_id, push) in devices_snapshot {
            // No carrier token (never registered, unregistered, dead):
            // nothing can be pushed — and nothing is deduped either, so
            // a live token elsewhere is never shadowed by a dead row.
            let Some(carrier_token) = push.token.clone() else {
                continue;
            };
            if !push.enabled || !push.push_capable {
                continue;
            }
            let granted = (self.grants)(&device_id);
            if !granted.iter().any(|key| key == &notice.project_key) {
                continue;
            }
            if !seen_tokens.insert(carrier_token.clone()) {
                continue;
            }
            // The permit is re-read before the FIRST send, before every
            // retry, AND — inside post_with_system_roots — one last time
            // after the h2 handshake, at the actual point of submission
            // (revocation/switch-off/rotation mid-handshake vetoes).
            let fanout = Arc::clone(self);
            let apns = Arc::clone(&apns);
            let notice = notice.clone();
            fanout
                .inflight
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            tokio::spawn(async move {
                fanout
                    .send_push(apns, device_id, carrier_token, notice)
                    .await;
                // notify_one on EVERY completion, not just the last: the
                // stored permit closes the race where the pipeline
                // settles between the flush's drain-check and the first
                // poll of its `notified()` future (a lost wakeup here
                // blocked the drain forever in the loopback regression).
                fanout
                    .inflight
                    .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                fanout.idle.notify_one();
            });
        }
    }

    /// The ONLY way a device enters the live fallback: re-verified at
    /// the exact moment of the fallback decision (Codex errata: 回退
    /// 期间再查设备开关及 grant) — the user did not opt out AND the
    /// project is still granted. Anything less would either double the
    /// surface or surface a notification to a device the user silenced.
    fn fallback_to_live(&self, notice: &Notice, device_id: &str) {
        let eligible = self.state.device(device_id).is_some_and(|push| {
            push.enabled
                && push.push_capable
                && (self.grants)(device_id)
                    .iter()
                    .any(|key| key == &notice.project_key)
        });
        if eligible {
            (self.live)(
                notice.clone(),
                super::LiveRoute::OnlyDevice(device_id.to_owned()),
            );
        } else {
            self.log(&format!(
                "[notify] device {device_id} carrier failed but the device is opted out or ungranted: no fallback surface, honest silence"
            ));
        }
    }

    async fn send_push(
        self: &Arc<Self>,
        apns: Arc<ApnsSender>,
        device_id: String,
        token: String,
        notice: Notice,
    ) {
        let host = apns_host(&apns);
        let mut attempt = 0usize;
        loop {
            // The permit is re-read per attempt: revocation mid-flight
            // (device or project), a user switch-off, or a token
            // rotation all stop the next network request.
            let Some(permit) = self.permit(&device_id, &token, &notice.project_key) else {
                self.log(&format!(
                    "[notify] push for device {device_id} abandoned: registration or authorization no longer holds"
                ));
                return;
            };
            let request = match apns.build_request(&notice, &permit.token, SystemTime::now()) {
                Ok(request) => request,
                Err(error) => {
                    // Build errors are configuration-deterministic (key
                    // file unreadable/invalid) — the daemon provably
                    // cannot push until the config is fixed and the
                    // process restarts, so this fact is recorded for
                    // routing and status: no device silently loses its
                    // live fallback because a registration merely exists.
                    apns.note_fatal(&error);
                    self.log(&format!(
                        "[notify] APNs request build failed for device {device_id}: {error}"
                    ));
                    // APNs provably cannot carry this notice: the live
                    // fallback targets THIS device only — re-verified.
                    self.fallback_to_live(&notice, &device_id);
                    return;
                }
            };
            let result = (self.post)(
                host.to_owned(),
                request,
                Box::new({
                    let device_id = device_id.clone();
                    let token = token.clone();
                    let project_key = notice.project_key.clone();
                    let this = Arc::clone(self);
                    move || {
                        // FINAL permit check at the point of submission: the
                        // h2 handshake just completed. Between the first
                        // check and now, a revocation (device or project), a
                        // switch-off, or a token rotation must veto this
                        // exact submission.
                        this.permit(&device_id, &token, &project_key).is_some()
                    }
                }),
            )
            .await;
            let outcome = match result {
                Ok(apns::PostResult::Posted(status, body)) => {
                    apns::interpret_response(status, &body)
                }
                Ok(apns::PostResult::Aborted) => {
                    self.log(&format!(
                        "[notify] push for device {device_id} vetoed at submission: authorization changed mid-handshake"
                    ));
                    // The veto means the device's permit no longer held
                    // — but WHERE it broke matters: a device that is
                    // still registered, enabled and capable merely lost
                    // the grant or rotated; a still-registered, still-
                    // enabled device whose push never went out deserves
                    // the live fallback rather than silence, exactly
                    // like a build failure. Re-read the truth once.
                    self.fallback_to_live(&notice, &device_id);
                    return;
                }
                Err(error) => PushOutcome::Transient(error),
            };
            match outcome {
                PushOutcome::Accepted => {
                    // Apple accepted the push for relaying. Whether the
                    // device ever shows it is not observable — this log
                    // line must never read as "delivered".
                    self.log(&format!(
                        "[notify] APNs accepted notice {} for device {device_id} (acceptance is not delivery)",
                        notice.id
                    ));
                    return;
                }
                PushOutcome::TokenDead { evidence_ms } => {
                    match evidence_ms {
                        Some(evidence_ms) => {
                            match self
                                .state
                                .remove_device_if_stale(&device_id, &permit.token, permit.generation, evidence_ms)
                            {
                                Ok(true) => self.log(&format!(
                                    "[notify] device {device_id} push token is dead (APNs 410/BadDeviceToken); registration removed"
                                )),
                                Ok(false) => self.log(&format!(
                                    "[notify] stale or simultaneous APNs rejection for device {device_id}: the current registration survives"
                                )),
                                // A failed delete does NOT restore trust:
                                // the permit is re-read before every
                                // attempt, so authorization truth — not
                                // the registration row — decides.
                                Err(error) => self.log(&format!(
                                    "[notify] cannot update device {device_id} registration after a dead-token answer: {error}"
                                )),
                            }
                        }
                        // A dead-token answer is CERTAIN for that exact
                        // token string even without a timestamp: keeping
                        // the row would suppress the live channel forever
                        // while APNs can never carry anything (Codex
                        // errata round 4). The removal compares tokens,
                        // never times: a re-registration with a rotated
                        // token is a DIFFERENT token and survives — only
                        // the dead one goes away.
                        None => match self
                            .state
                            .retire_carrier_if_same_generation(&device_id, &permit.token, permit.generation)
                        {
                            Ok(true) => self.log(&format!(
                                "[notify] device {device_id} token definitively rejected without timestamp; dead registration removed, live channel unblocked"
                            )),
                            Ok(false) => self.log(&format!(
                                "[notify] device {device_id} dead-token answer names an already-rotated token; current registration survives"
                            )),
                            Err(error) => self.log(&format!(
                                "[notify] cannot remove the dead registration of device {device_id}: {error}"
                            )),
                        },
                    }
                    return;
                }
                PushOutcome::Transient(error) => {
                    if attempt < apns::RETRY_DELAYS.len() {
                        let delay = apns::RETRY_DELAYS[attempt];
                        attempt += 1;
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    self.log(&format!(
                        "[notify] APNs push for device {device_id} failed after retries: {error}"
                    ));
                    return;
                }
                PushOutcome::Permanent(error) => {
                    self.log(&format!(
                        "[notify] APNs push for device {device_id} rejected permanently: {error}"
                    ));
                    return;
                }
            }
        }
    }

    pub(crate) fn retract(&self, notice_id: &str) {
        // Retractions are unconditional: turning the banner switch off
        // must never strand already-delivered question banners (Codex
        // review), and a disabled channel has nothing delivered to
        // retract anyway.
        if let Some(tx) = &self.mac_tx {
            self.submit_poster();
            let _ = tx.send(super::macos::PosterCommand::Retract(vec![
                notice_id.to_owned(),
            ]));
        }
        // APNs pushes cannot be retracted once accepted; the tap opens
        // the session where the resolved state is visible.
    }

    /// Bounded wait for in-flight pushes during a normal drain: the
    /// daemon does not abandon the last terminal facts on the floor.
    /// Returns false on timeout — the caller logs that honestly. Never
    /// blocks the event producers: this runs only after every session
    /// already closed, inside the drain tail.
    /// Everything the bounded flush counts: in-flight APNs pushes AND
    /// the poster pipeline. Called after the classifier FIFO barrier
    /// resolved, so nothing can still be queued upstream of the fan-out.
    fn pipeline_drained(&self) -> bool {
        let pushes_done = self.inflight.load(std::sync::atomic::Ordering::Acquire) == 0;
        let poster_done = self
            .poster_progress
            .as_ref()
            .is_none_or(super::macos::PosterProgress::drained);
        pushes_done && poster_done
    }

    /// Waits for the delivery pipeline to empty within `timeout`. The
    /// wakeup race (completion firing between the drain-check and the
    /// `notified()` creation) is closed by checking AFTER the future is
    /// created as well as before: either ordering of decrement-vs-
    /// creation is caught, so no completion can ever be lost.
    pub(crate) async fn flush(&self, timeout: std::time::Duration) -> bool {
        if self.pipeline_drained() {
            return true;
        }
        let idle = Arc::clone(&self.idle);
        let poster = self.poster_progress.clone();
        tokio::time::timeout(timeout, async move {
            loop {
                let idle_wait = idle.notified();
                let poster_wait = poster.as_ref().map(|progress| progress.advanced.notified());
                if self.pipeline_drained() {
                    return;
                }
                if let Some(wait) = poster_wait {
                    tokio::select! {
                        () = idle_wait => {}
                        () = wait => {}
                    }
                } else {
                    idle_wait.await;
                }
                if self.pipeline_drained() {
                    return;
                }
            }
        })
        .await
        .is_ok()
    }
}

fn apns_host(sender: &ApnsSender) -> &'static str {
    sender.host()
}

/// The production POST: system-trust-anchored TLS (webpki roots) to one
/// of Apple's two FIXED hosts. The host parameter exists so the same
/// HTTP/2 mechanics can run against a local test server without any
/// endpoint override in the production path — production callers pass
/// only `api.push.apple.com` / `api.sandbox.push.apple.com`.
pub(crate) async fn post_with_system_roots(
    host: &str,
    port: u16,
    server_name: &str,
    request: &apns::PushRequest,
    revalidate: impl Fn() -> bool + Send + Sync,
) -> Result<apns::PostResult, String> {
    let tls = system_tls_config()?;
    apns::post_h2(host, port, server_name, request, tls, &revalidate).await
}

pub(crate) fn system_tls_config() -> Result<tokio_rustls::rustls::ClientConfig, String> {
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let mut config = tokio_rustls::rustls::ClientConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|error| format!("TLS setup failed: {error}"))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    // APNs is HTTP/2-only: offer h2 in ALPN (Apple rejects or stalls
    // connections that don't).
    config.alpn_protocols = vec![b"h2".to_vec()];
    Ok(config)
}

/// The daemon-wide notification facility the server exposes to RPC
/// handlers: the classifier (session hooks), the persisted state, and
/// the channel facts the status method reports honestly.
pub(crate) struct NotifyCenter {
    pub(crate) notifier: super::Notifier,
    /// Bounded drain flush of in-flight pushes; `None` when delivery
    /// never started (corrupt state file).
    pub(crate) fanout: Option<Arc<FanOut>>,
    /// `None` when `notify-state.json` is corrupt: mutations and
    /// delivery are off, the status reports `stateCorrupt`, and nothing
    /// was overwritten.
    pub(crate) state: Option<NotifyState>,
    pub(crate) mac_available: bool,
    pub(crate) apns: Option<Arc<ApnsSender>>,
    /// The state-file corruption message, when corrupt — surfaced in
    /// `access/status.notify` so the settings UI can say exactly what
    /// happened.
    #[allow(dead_code)]
    pub(crate) state_error: Option<String>,
    /// A malformed `[apns]` section or unreadable user config: the
    /// problem class only (already sanitized at the parse site — never
    /// TOML lines, paths or values).
    pub(crate) apns_config_error: Option<String>,
}

/// Starts the daemon-wide notification pipeline: classifier core,
/// fan-out task, macOS detection, APNs configuration. Everything
/// degrades honestly: a missing key, a corrupt state file or a CLI
/// install narrows delivery instead of failing the daemon.
pub(crate) fn start(
    home: &std::path::Path,
    grants: Box<dyn Fn(&str) -> Vec<String> + Send + Sync>,
    live: Box<dyn Fn(Notice, super::LiveRoute) + Send + Sync>,
    log: Box<dyn Fn(&str) + Send + Sync>,
) -> NotifyCenter {
    let (notifier, mut queue) = super::Notifier::new();
    let mut state_error = None;
    let state = match NotifyState::load(home) {
        super::state::NotifyStateLoad::Ready(state) => Some(state),
        super::state::NotifyStateLoad::Corrupt { path, error } => {
            log(&format!(
                "[notify] {} is corrupt ({error}); notifications are disabled until it is repaired — nothing was overwritten",
                path.display()
            ));
            state_error = Some(error);
            None
        }
    };
    let log: std::sync::Arc<dyn Fn(&str) + Send + Sync> = std::sync::Arc::from(log);
    let mac = MacChannel::detect();
    let mac_available = mac.available();
    let poster_progress = super::macos::PosterProgress::default();
    let has_poster = matches!(&mac, MacChannel::Poster { .. });
    let mac_tx = if let MacChannel::Poster { executable } = &mac {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_log = std::sync::Arc::clone(&log);
        super::macos::spawn_poster_worker(
            executable.clone(),
            rx,
            poster_progress.clone(),
            worker_log,
        );
        Some(tx)
    } else {
        None
    };
    let mut apns_config_error = None;
    let apns_config = match ApnsConfig::load_user(&home.join("config.toml")) {
        Ok(config) => config,
        Err(error) => {
            log(&format!(
                "[notify] cannot load [apns] configuration: {error}"
            ));
            apns_config_error = Some(error);
            None
        }
    };
    // Partial configurations are KEPT, not filtered: an incomplete
    // [apns] must report as incomplete (and never route anything onto
    // APNs) — dropping it here would misreport the user's configured
    // intent as merely absent (Codex errata round 4).
    let apns = apns_config.map(|config| Arc::new(ApnsSender::new(config)));
    if let Some(state) = state.clone() {
        let fanout = Arc::new(FanOut {
            state: state.clone(),
            mac_tx,
            mac_available,
            apns: apns.clone(),
            grants,
            log,
            live,
            inflight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            idle: Arc::new(tokio::sync::Notify::new()),
            poster_progress: has_poster.then_some(poster_progress),
            post: std::sync::Arc::new(|host, request, revalidate| {
                Box::pin(async move {
                    post_with_system_roots(&host, 443, &host.clone(), &request, revalidate).await
                })
            }),
        });
        let worker = Arc::clone(&fanout);
        tokio::spawn(async move {
            while let Some(work) = queue.recv().await {
                worker.handle(work);
            }
        });
        NotifyCenter {
            notifier,
            fanout: Some(fanout),
            state: Some(state),
            mac_available,
            apns,
            state_error: None,
            apns_config_error,
        }
    } else {
        // Corrupt state file: the classifier still runs (cheap) but the
        // fan-out never starts — delivery is impossible without the
        // switch/registration truth, and guessing it is worse.
        NotifyCenter {
            notifier,
            fanout: None,
            state: None,
            mac_available,
            apns,
            state_error,
            apns_config_error,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::live_suppression;
    use crate::notify::state::{DevicePush, NotifyState};
    #[allow(unused_imports)]
    use uuid as _uuid;

    fn push(enabled: bool) -> DevicePush {
        DevicePush {
            token: Some("ab".repeat(32)),
            token_generation: 1,
            enabled,
            push_capable: true,
            updated_at_ms: 1,
        }
    }

    #[test]
    fn tokenless_registration_does_not_suppress_live() {
        // A device with NO carrier token (never registered, unregistered
        // or dead) is not the user's opt-out: even with APNs configured,
        // nothing suppresses its live channel. Only `enabled=false` —
        // the preference — silences everything.
        let tokenless = crate::notify::state::DevicePush {
            token: None,
            token_generation: 3,
            enabled: true,
            push_capable: true,
            updated_at_ms: 1,
        };
        let devices = vec![("tokenless".to_owned(), tokenless)];
        assert!(live_suppression(&devices, true).is_empty());
        assert!(live_suppression(&devices, false).is_empty());
    }

    /// K7 (8): an Undeliverable work item goes through the production
    /// dispatch to the log callback — nothing is delivered, nothing
    /// swallowed silently.
    #[test]
    fn undeliverable_is_written_to_the_log() {
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let captured = std::sync::Arc::clone(&lines);
        let fanout = std::sync::Arc::new(super::FanOut {
            state: crate::notify::state::NotifyState::test(
                &std::env::temp_dir()
                    .join(format!("ruagent-undeliverable-{}", uuid::Uuid::new_v4())),
            ),
            mac_tx: None,
            mac_available: false,
            apns: None,
            grants: Box::new(|_| Vec::new()),
            log: std::sync::Arc::new(move |line: &str| {
                captured.lock().unwrap().push(line.to_owned());
            }),
            live: Box::new(|_, _| {}),
            inflight: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            idle: std::sync::Arc::new(tokio::sync::Notify::new()),
            poster_progress: None,
            post: std::sync::Arc::new(|host, request, revalidate| {
                Box::pin(async move {
                    super::post_with_system_roots(&host, 443, &host.clone(), &request, revalidate)
                        .await
                })
            }),
        });
        fanout.handle(crate::notify::NotifyWork::Undeliverable(
            "[notify] TurnCompleted notice for session sess-x dropped: system clock: test"
                .to_owned(),
        ));
        assert_eq!(
            lines.lock().unwrap().as_slice(),
            &[
                "[notify] TurnCompleted notice for session sess-x dropped: system clock: test"
                    .to_owned()
            ]
        );
    }

    #[test]
    fn live_route_only_device_is_a_strict_whitelist() {
        // The r4 scenario the enum makes unrepresentable-by-mistake: a
        // targeted fallback for d1 must NOT reach d2 — even though d2
        // is NOT suppressed in any list (the pre-enum shape had no way
        // to express "silent for everyone but the whitelisted device").
        let route = crate::notify::LiveRoute::OnlyDevice("d1".to_owned());
        assert!(route.allows("d1"));
        assert!(
            !route.allows("d2"),
            "an unsuppressed second device must still not receive a targeted fallback"
        );
        assert!(!route.allows(""), "no device means no delivery");
    }

    #[test]
    fn live_route_all_except_empty_reaches_everyone() {
        // AllExcept([]) is the full broadcast: every device receives —
        // there is no accidental overlap with the whitelist shape.
        let route = crate::notify::LiveRoute::AllExcept(Vec::new());
        assert!(route.allows("d1"));
        assert!(route.allows("d2"));
        let suppressed = crate::notify::LiveRoute::AllExcept(vec!["d2".to_owned()]);
        assert!(suppressed.allows("d1"));
        assert!(!suppressed.allows("d2"));
    }

    #[test]
    fn live_routing_never_doubles_and_off_means_silent() {
        let devices = vec![
            ("on-device".to_owned(), push(true)),
            ("off-device".to_owned(), push(false)),
        ];
        // APNs configured: every registered device is carried by APNs or
        // opted out — nothing may go over the live channel.
        let suppressed = live_suppression(&devices, true);
        assert!(suppressed.iter().any(|id| id == "on-device"));
        assert!(suppressed.iter().any(|id| id == "off-device"));
        // APNs unconfigured: only the opted-out device is suppressed;
        // the enabled device falls back to live.
        let suppressed = live_suppression(&devices, false);
        assert!(!suppressed.iter().any(|id| id == "on-device"));
        assert!(suppressed.iter().any(|id| id == "off-device"));
    }

    #[test]
    fn permit_facts_revocation_and_rotation() {
        // The permit inputs re-read live: a token rotation replaces the
        // stored token, a switch-off flips enabled, and both make the
        // OLD attempt's facts stale. (The grants closure is exercised
        // end-to-end in the daemon integration tests.)
        let dir = std::env::temp_dir().join(format!("ruagent-permit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let state = match NotifyState::load(&dir) {
            crate::notify::state::NotifyStateLoad::Ready(state) => state,
            _ => panic!("fresh state must load"),
        };
        state.register_device("dev", &"ab".repeat(32), true, true, 10);
        let before = state.device("dev").unwrap();
        assert_eq!(before.token.as_deref(), Some("ab".repeat(32).as_str()));
        assert!(before.enabled);
        // Rotation: the stored token changes — an attempt started with
        // the old token no longer matches.
        state.register_device("dev", &"cd".repeat(32), true, true, 20);
        assert_ne!(
            state.device("dev").unwrap().token.as_deref(),
            before.token.as_deref()
        );
        // Switch-off persists across refreshes.
        state.set_device_enabled("dev", false);
        state.register_device("dev", &"cd".repeat(32), true, true, 30);
        assert!(!state.device("dev").unwrap().enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// ---------------------------------------------------------------------------
// Loopback regressions (Codex errata round 4): the PRODUCTION fan-out
// drives the SAME h2 transport against a local TLS server. These are
// not pure-function substitutes — authorization facts mutate inside the
// live handshake window.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod loopback_tests {
    use super::*;
    use crate::notify::apns::{self, ApnsSender};
    use crate::notify::state::NotifyState;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::Mutex as StdMutex;

    fn test_state() -> (NotifyState, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ruagent-loopback-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (NotifyState::test(&dir), dir)
    }

    fn test_sender() -> ApnsSender {
        let dir = std::env::temp_dir().join(format!("ruagent-loopkey-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = p256::ecdsa::SigningKey::random(&mut p256::elliptic_curve::rand_core::OsRng);
        use p256::pkcs8::EncodePrivateKey;
        use std::io::Write;
        let pem = key
            .to_pkcs8_pem(p256::pkcs8::LineEnding::LF)
            .expect("encode test key");
        let path = dir.join("k.p8");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(pem.as_bytes()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        ApnsSender::new(apns::ApnsConfig {
            key_file: Some(path.to_string_lossy().to_string()),
            key_id: Some("KEYID12345".into()),
            team_id: Some("TEAMID1234".into()),
            topic: Some("ru.agent.mobile".into()),
            sandbox: true,
        })
    }

    fn notice_for(project: &str) -> crate::protocol::Notice {
        crate::protocol::Notice {
            id: format!("ntf-test-{}", uuid::Uuid::new_v4()),
            kind: crate::protocol::NoticeKind::TurnCompleted,
            session_id: "sess".into(),
            project_key: project.into(),
            created_at_ms: 1,
        }
    }

    /// A FanOut whose only channel is APNs against the loopback server,
    /// with scripted grants. Returns the fanout, the grant map handle,
    /// and the state.
    fn loopback_fanout(
        server: &apns::loopback::Server,
        live: Box<dyn Fn(crate::protocol::Notice, crate::notify::LiveRoute) + Send + Sync>,
    ) -> (
        Arc<FanOut>,
        Arc<StdMutex<HashMap<String, Vec<String>>>>,
        NotifyState,
    ) {
        let (state, _dir) = test_state();
        let grants = Arc::new(StdMutex::new(HashMap::new()));
        let grants_for_closure = Arc::clone(&grants);
        let tls = server.tls_client_config.clone();
        let port = server.port;
        let fanout = Arc::new(FanOut {
            state: state.clone(),
            mac_tx: None,
            mac_available: false,
            apns: Some(Arc::new(test_sender())),
            grants: Box::new(move |device: &str| {
                grants_for_closure
                    .lock()
                    .unwrap()
                    .get(device)
                    .cloned()
                    .unwrap_or_default()
            }),
            log: std::sync::Arc::new(|_line: &str| {}),
            live,
            inflight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            idle: Arc::new(tokio::sync::Notify::new()),
            poster_progress: None,
            post: std::sync::Arc::new(move |_host, request, revalidate| {
                let tls = tls.clone();
                Box::pin(async move {
                    apns::post_h2("127.0.0.1", port, "localhost", &request, tls, &revalidate).await
                })
            }),
        });
        (fanout, grants, state)
    }

    #[tokio::test]
    async fn revocation_inside_h2_handshake_window_sends_no_request() {
        // DETERMINISTIC: the server stalls the TLS accept — the client's
        // h2 handshake window stays open — while the device grant is
        // revoked. After release, the submission-time permit check must
        // veto: ZERO requests ever reach the server, and then a REAL
        // second terminal notice after re-grant must arrive (the veto
        // is not a permanent wedge).
        let server = apns::loopback::Server::start(200, b"{}");
        let (fanout, grants, state) = loopback_fanout(&server, Box::new(|_, _| {}));
        let token = "ab".repeat(32);
        state
            .register_device("dev-1", &token, true, true, 1000)
            .unwrap();
        grants
            .lock()
            .unwrap()
            .insert("dev-1".to_owned(), vec!["proj".to_owned()]);

        server.stall_handshakes();
        let first = notice_for("proj");
        fanout.deliver(first);
        // Wait until the client's handshake is actually inside the
        // window (deterministic — the server fires when it accepted).
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            server.handshake_started.notified(),
        )
        .await
        .expect("client must reach the handshake window");
        // NOW the revocation lands — mid-handshake.
        grants.lock().unwrap().clear();
        server.release_handshake.notify_waiters();
        assert!(
            fanout.flush(std::time::Duration::from_secs(5)).await,
            "pipeline must settle"
        );
        assert_eq!(
            server.request_count(),
            0,
            "a revocation inside the handshake window must veto the submission entirely"
        );

        // And the recovery proof: re-grant, trigger a REAL new terminal
        // notice — it must go out (the abort was per-submission).
        grants
            .lock()
            .unwrap()
            .insert("dev-1".to_owned(), vec!["proj".to_owned()]);
        server.release_handshake.notify_waiters();
        fanout.deliver(notice_for("proj"));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while server.request_count() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the post-revocation notice must actually be submitted");
        assert!(
            fanout.flush(std::time::Duration::from_secs(5)).await,
            "pipeline settles after the re-granted notice"
        );
    }

    #[tokio::test]
    async fn same_token_two_devices_exactly_one_push_to_eligible() {
        // Two device entries share one Apple token; only ONE has the
        // project grant. Dedupe must happen AFTER eligibility, or the
        // revoked entry can consume the token and the authorized device
        // receives nothing (the reported 2-of-12 loss).
        let server = apns::loopback::Server::start(200, b"{}");
        let (fanout, grants, state) = loopback_fanout(&server, Box::new(|_, _| {}));
        let token = "ab".repeat(32);
        state
            .register_device("dev-revoked", &token, true, true, 1000)
            .unwrap();
        state
            .register_device("dev-granted", &token, true, true, 1000)
            .unwrap();
        grants
            .lock()
            .unwrap()
            .insert("dev-granted".to_owned(), vec!["proj".to_owned()]);
        // dev-revoked has no grants at all (revoked devices yield none).
        for _ in 0..5 {
            fanout.deliver(notice_for("proj"));
        }
        assert!(fanout.flush(std::time::Duration::from_secs(5)).await);
        assert_eq!(
            server.request_count(),
            5,
            "exactly one push per notice to the one eligible device sharing the token"
        );
    }

    #[tokio::test]
    async fn dead_token_removal_unblocks_live_and_new_registration_survives() {
        // Apple rejects the token definitively (400 BadDeviceToken, no
        // timestamp): the DEAD registration is removed (rotation safety
        // is the token comparison), so live is no longer suppressed —
        // and a re-registration with a DIFFERENT token must survive the
        // in-flight removal of the old one.
        let server = apns::loopback::Server::start(400, br#"{"reason":"BadDeviceToken"}"#);
        let live_hits = Arc::new(StdMutex::new(Vec::<Vec<String>>::new()));
        let hits = Arc::clone(&live_hits);
        let (fanout, grants, state) = loopback_fanout(
            &server,
            Box::new(move |_notice, route| {
                if let crate::notify::LiveRoute::AllExcept(suppress) = route {
                    hits.lock().unwrap().push(suppress);
                }
            }),
        );
        let token = "ab".repeat(32);
        state
            .register_device("dev-1", &token, true, true, 1000)
            .unwrap();
        grants
            .lock()
            .unwrap()
            .insert("dev-1".to_owned(), vec!["proj".to_owned()]);

        // The rejection removes the dead registration.
        fanout.deliver(notice_for("proj"));
        assert!(fanout.flush(std::time::Duration::from_secs(5)).await);
        assert_eq!(server.request_count(), 1);
        assert!(
            state
                .device("dev-1")
                .is_none_or(|push| push.token.is_none()),
            "a definitively dead token must not sit in the registry suppressing live forever"
        );
        // The next notice: no registration → nothing suppressed.
        live_hits.lock().unwrap().clear();
        fanout.deliver(notice_for("proj"));
        assert!(fanout.flush(std::time::Duration::from_secs(5)).await);
        {
            let suppress = live_hits.lock().unwrap();
            assert!(
                suppress
                    .last()
                    .is_some_and(|list| !list.contains(&"dev-1".to_owned())),
                "after the dead registration died, live must not stay suppressed: {suppress:?}"
            );
        }
        // A NEW registration (rotated token) must survive: nothing about
        // the old death can reach it.
        let new_token = "cd".repeat(32);
        state
            .register_device("dev-1", &new_token, true, true, 5000)
            .unwrap();
        // The rotated token is ALIVE again (a real device reinstall
        // yields a working token): the server accepts it, so nothing
        // about the old death can reach the new registration.
        server.set_status(200);
        fanout.deliver(notice_for("proj"));
        assert!(fanout.flush(std::time::Duration::from_secs(5)).await);
        assert_eq!(
            state.device("dev-1").unwrap().token.as_deref(),
            Some(new_token.as_str()),
            "the new registration must survive the old token's death"
        );
    }
}
