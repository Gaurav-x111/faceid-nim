//! The scan state machine and the authentication decision.
//!
//! IDLE -> WAKING -> SEARCHING -> VERIFYING -> MATCHED
//!                      |             |------> REJECTED
//!                      |             '------> TIMEOUT
//!                      '--------------------> CAMERA_ERROR
//!
//! One rule governs this whole file: recognition and liveness are
//! evaluated independently, and a deny cue vetoes the unlock no matter
//! how good the match was.

use crate::audit::{Audit, Event};
use crate::config::{Config, Strictness};
use crate::fingerprint::{DynFprint, FprintError, Verdict as FpVerdict};
use crate::matcher::vote;
use crate::policy::{Policy, Verdict};
use crate::store::Store;
use crate::worker::{Progress, Worker};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Mutex, Semaphore};

// Stage messages for the PAM/terminal caller, scoped to ONE auth attempt.
// A task-local keeps overlapping scans from cross-talking: a fallback in
// one attempt must never print into another user's password prompt.
tokio::task_local! {
    pub static INFO_TX: mpsc::UnboundedSender<String>;
}

/// Stage text printed by pam_info on non-GNOME desktops and in terminals.
/// The password escape hatch is stated explicitly because there is no
/// always-visible password box in a terminal prompt.
pub const FACE_SCANNING_INFO: &str = "Scanning face… (or enter password)";
pub const FINGERPRINT_FALLBACK_INFO: &str = "Place finger on reader (or enter password)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanState {
    #[allow(dead_code)]
    Idle,
    Waking,
    Searching,
    Verifying,
    Matched,
    /// The face leg finished without a match; the reader is now up.
    /// The GNOME HUD maps this to "Place finger on reader".
    FingerprintFallback,
    Rejected,
    Timeout,
    CameraError,
}

impl ScanState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Waking => "waking",
            Self::Searching => "searching",
            Self::Verifying => "verifying",
            Self::Matched => "matched",
            Self::FingerprintFallback => "fprint_fallback",
            Self::Rejected => "rejected",
            Self::Timeout => "timeout",
            Self::CameraError => "camera_error",
        }
    }
}

pub struct AuthOutcome {
    pub success: bool,
    /// Safe to show a user. Contains no score and no cue detail.
    pub message: String,
    pub unavailable: bool,
}

impl AuthOutcome {
    fn deny(msg: &str) -> Self {
        Self {
            success: false,
            message: msg.into(),
            unavailable: false,
        }
    }
    fn unavailable(msg: &str) -> Self {
        Self {
            success: false,
            message: msg.into(),
            unavailable: true,
        }
    }
}

/// Default overall budget for one attempt when the caller did not send
/// one. Matches the PAM module's 8 s default; `ipc` overrides it with
/// the module's configured `timeout=`.
pub const DEFAULT_AUTH_BUDGET: Duration = Duration::from_secs(8);

/// How the face leg ended, before any fingerprint fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FaceOutcome {
    /// Liveness denied (or a required confirm was missing): never fall
    /// back to fingerprint.
    LivenessVeto,
    /// A judged recognition failure.
    Mismatch,
    /// Camera/worker infrastructure failure.
    Unavailable,
    /// The scan ran out of time without a judgment.
    Timeout,
}

/// Raw outcome of the fingerprint leg.
enum FpResult {
    Match(String),
    NoMatch,
    Unavailable(String),
    Timeout,
    DeadlineExpired,
    /// Not applicable: no device, no prints, nothing configured, etc.
    /// The caller falls back to the face result.
    Skipped(String),
}

/// Fingerprint leg translated into a final decision (or a skip).
enum FpDecision {
    Decided(AuthOutcome, &'static str, String),
    Skipped(String),
}

pub struct Engine {
    pub cfg: Arc<Mutex<Config>>,
    pub store: Arc<Store>,
    pub worker: Arc<Worker>,
    /// Optional fingerprint leg (fprintd). Always present; the
    /// no-hardware/no-service case is an `UnavailableBackend`, so the
    /// decision code never has to special-case a missing client.
    pub fprint: Arc<dyn DynFprint>,
    pub policy: Arc<Mutex<Policy>>,
    pub audit: Arc<Audit>,
    /// Broadcast of (state, progress, reason) for the shell pill.
    pub state_tx: mpsc::Sender<(ScanState, f32, String)>,
    pub scan_slots: Arc<Semaphore>,
    /// Per-uid serialization of whole attempts (option (a) of the
    /// 2026-10-06 audit: one physical camera per machine, so same-user
    /// attempts gain nothing from running concurrently, while concurrent
    /// check-then-record let N parallel attempts each read a pre-lockout
    /// counter and blow past max_failures). The guard is taken before
    /// the policy check and held through record_success/record_failure,
    /// so check -> scan -> record is atomic per uid. Different uids use
    /// different locks and still run in parallel. Entries are kept
    /// (one per uid ever seen); the map is bounded by the uid space.
    pub auth_locks: Arc<Mutex<HashMap<u32, Arc<Mutex<()>>>>>,
}

impl Engine {
    async fn emit(&self, s: ScanState, p: f32, reason: &str) {
        let _ = self.state_tx.send((s, p, reason.to_string())).await;
    }

    /// Deliver a stage line to the caller's PAM prompt, if this attempt
    /// has one. Never fatal: a TestScan or a unit test has no socket.
    fn emit_info(text: &str) {
        let _ = INFO_TX.try_with(|tx| tx.send(text.to_string()));
    }

    pub async fn authenticate(&self, uid: u32, service: &str) -> AuthOutcome {
        self.authenticate_with_budget(uid, service, Instant::now() + DEFAULT_AUTH_BUDGET)
            .await
    }

    /// Like `authenticate`, but bounded by one absolute deadline shared
    /// by the face and fingerprint legs. `ipc` computes it from the PAM
    /// module's timeout; each leg subtracts from it, so a second leg can
    /// never extend the caller's budget.
    pub async fn authenticate_with_budget(
        &self,
        uid: u32,
        service: &str,
        deadline: Instant,
    ) -> AuthOutcome {
        let cfg = { self.cfg.lock().await.clone() };
        let t0 = Instant::now();
        let no_cues: Vec<String> = Vec::new();

        let note_f32 = |notes: &Option<&serde_json::Map<String, serde_json::Value>>, key: &str| {
            notes
                .and_then(|m| m.get(key))
                .and_then(|v| v.as_f64())
                .map(|v| v as f32)
        };

        // `spectrum` and `luma` are "&str"/Option borrowed from a local,
        // so they are resolved per call below rather than captured here:
        // before a scan runs there is no evidence to report. Empty means
        // "a decision was not reached" and the field is then omitted.
        let log = |result: &str,
                   reason: &str,
                   cues: &[String],
                   strict: &str,
                   notes: Option<&serde_json::Map<String, serde_json::Value>>,
                   valid: u64,
                   spectrum: &str,
                   luma: Option<f32>| {
            self.audit.log(Event {
                spectrum,
                luma,
                ts: 0,
                uid,
                service,
                result,
                reason,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                strictness: strict,
                deny_cues: cues,
                moire_score: note_f32(&notes, "moire"),
                moire_threshold: note_f32(&notes, "moire_threshold"),
                valid_frames: (valid > 0).then_some(valid),
            });
            // Opt-in timeline: lock/unlock only, never sudo/polkit.
            // "success"/"failure" for real attempts, "refused"/"unavailable"
            // pass through so the JSON shows when the machine opened.
            self.audit.timeline(uid, service, result);
        };

        if !cfg.enabled {
            log(
                "refused",
                "disabled",
                &no_cues,
                cfg.strictness.as_str(),
                None,
                0,
                "unknown",
                None,
            );
            return AuthOutcome::unavailable(Verdict::Disabled.user_message());
        }
        if !cfg.service_allowed(service) {
            log(
                "refused",
                "service_not_allowed",
                &no_cues,
                cfg.strictness.as_str(),
                None,
                0,
                "unknown",
                None,
            );
            return AuthOutcome::unavailable(Verdict::ServiceNotAllowed.user_message());
        }
        // Guest / excluded users fall through to password before the
        // camera ever opens. Lookup is best-effort: an unresolvable uid
        // is never excluded (fail open to normal flow, fail closed at
        // match time as usual). The name is also what fprintd verifies
        // against, so resolve it once.
        let user_name = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
            .ok()
            .flatten()
            .map(|u| u.name);
        if !cfg.exclude_users.is_empty()
            && user_name
                .as_deref()
                .is_some_and(|n| cfg.exclude_users.iter().any(|e| e == n))
        {
            log(
                "refused",
                "user_excluded",
                &no_cues,
                cfg.strictness.as_str(),
                None,
                0,
                "unknown",
                None,
            );
            return AuthOutcome::unavailable(Verdict::Disabled.user_message());
        }
        // Per-uid attempt lock (audit BLOCKER 1, option (a)): held
        // from the policy check below through record_success /
        // record_failure at the end of this function, so two
        // concurrent attempts as the same uid cannot both pass check()
        // before either records. Owned guard: 'static, lives until
        // authenticate() returns. The map lock is released before
        // taking the per-uid lock, so lock order is always map-then-uid
        // and no deadlock is possible. Different uids take different
        // locks and still run in parallel.
        let _uid_guard = {
            let uid_lock = {
                let mut locks = self.auth_locks.lock().await;
                locks.entry(uid).or_default().clone()
            };
            uid_lock.lock_owned().await
        };
        {
            let mut pol = self.policy.lock().await;
            if pol.check(uid, cfg.max_failures) == Verdict::LockedOut {
                log(
                    "refused",
                    "locked_out",
                    &no_cues,
                    cfg.strictness.as_str(),
                    None,
                    0,
                    "unknown",
                    None,
                );
                return AuthOutcome::deny(Verdict::LockedOut.user_message());
            }
        }
        // Nothing enrolled (or everything disabled): refuse BEFORE the
        // camera ever opens. A scan with no templates to match can only
        // waste power and confuse ("why is it scanning when I deleted
        // my face?"). Falls through to the password like every other
        // unavailable path, and never touches the failure counter.
        // (Stale-model identities still scan: the running model_id is
        // only known after the worker answers, and that path already
        // refuses post-scan further below.)
        if !self.store.any_enabled(uid) {
            self.emit(ScanState::Rejected, 0.0, "").await;
            log(
                "refused",
                "no_identities",
                &no_cues,
                cfg.strictness.as_str(),
                None,
                0,
                "unknown",
                None,
            );
            return AuthOutcome::unavailable(Verdict::NoIdentities.user_message());
        }
        let _scan_permit = match self.scan_slots.acquire().await {
            Ok(permit) => permit,
            Err(_) => return AuthOutcome::unavailable("Face scan is unavailable"),
        };

        self.emit(ScanState::Waking, 0.0, "").await;

        let (ptx, mut prx) = mpsc::channel::<Progress>(16);
        let state_tx = self.state_tx.clone();
        let pump = tokio::spawn(async move {
            while let Some(ev) = prx.recv().await {
                let msg = match ev {
                    Progress::FaceFound => (ScanState::Verifying, 0.15, String::new()),
                    Progress::Value(p) => (ScanState::Verifying, p, String::new()),
                    Progress::Challenge(p) => (ScanState::Searching, 0.1, p),
                };
                let _ = state_tx.send(msg).await;
            }
        });

        self.emit(ScanState::Searching, 0.05, "").await;
        let sid = format!("{uid}-{}-{}", std::process::id(), t0.elapsed().as_nanos());
        let evidence = self
            .worker
            .scan(
                &sid,
                cfg.mode.as_str(),
                cfg.strictness.as_str(),
                cfg.scan_timeout_ms,
                cfg.strictness == Strictness::Heavy,
                Some(ptx),
                None,
                cfg.ir_camera.clone(),
                None,
                Some(cfg.camera.clone()),
            )
            .await;
        pump.abort();

        // The face leg produces a classified outcome; the fingerprint
        // leg (if enabled and eligible) may then run. Failure accounting
        // is deferred until the final outcome so one attempt records at
        // most one failure, whichever leg judged it.
        let face_outcome;
        let mut face_reason: String;
        let mut face_cues: Vec<String> = no_cues.clone();
        let mut face_notes: Option<serde_json::Map<String, serde_json::Value>> = None;
        let mut face_valid: u64 = 0;
        let mut face_spectrum = "unknown".to_string();
        let mut face_luma: Option<f32> = None;

        match evidence {
            Ok(ev) => {
                // ---- liveness first, and on its own --------------------
                let strict = cfg.strictness;
                let liveness_ok = if strict == Strictness::Off {
                    true
                } else if !ev.liveness.deny.is_empty()
                    || (cfg.require_attention && !ev.liveness.attention_ok)
                {
                    false
                } else {
                    strict != Strictness::Heavy || !ev.liveness.confirm.is_empty()
                };

                // ---- recognition, computed regardless, combined after --
                let identities = self.store.load_enabled(uid, &ev.model_id);
                if identities.is_empty() {
                    self.emit(ScanState::Rejected, 0.0, "").await;
                    log(
                        "refused",
                        "no_identities",
                        &ev.liveness.deny,
                        strict.as_str(),
                        Some(&ev.liveness.notes),
                        ev.usable,
                        ev.spectrum.as_str(),
                        ev.luma,
                    );
                    return AuthOutcome::unavailable(Verdict::NoIdentities.user_message());
                }
                // Templates carry no name, so build a parallel name index
                // that maps the best template back to the identity it
                // enrolled under. Spectrum gate: in auto mode the worker
                // resolved rgb/ir per scan; only same-spectrum templates
                // (plus legacy ANY) vote. Empty query spectrum (legacy
                // worker) matches everything.
                let qtag = crate::store::spectrum_tag(&ev.spectrum);
                let mut templates: Vec<Vec<f32>> = Vec::new();
                let mut names: Vec<String> = Vec::new();
                for ident in &identities {
                    for (ix, t) in ident.templates.iter().enumerate() {
                        let tag = ident.spectrum_at(ix);
                        if qtag != crate::store::SPECTRUM_ANY
                            && tag != crate::store::SPECTRUM_ANY
                            && tag != qtag
                        {
                            continue;
                        }
                        templates.push(t.clone());
                        names.push(ident.name.clone());
                    }
                }
                let m = if templates.is_empty() {
                    // No same-spectrum reference: report as no-match with a
                    // re-enroll flavour downstream (reason carries counts).
                    vote(&ev.embeddings, &[], cfg.tau, cfg.vote_k, cfg.vote_n)
                } else {
                    vote(&ev.embeddings, &templates, cfg.tau, cfg.vote_k, cfg.vote_n)
                };

                if m.accepted && liveness_ok {
                    self.policy.lock().await.record_success(uid);
                    let winner = m
                        .best_index
                        .and_then(|ix| names.get(ix))
                        .map(String::as_str)
                        .unwrap_or("");
                    self.emit(ScanState::Matched, 1.0, winner).await;
                    tracing::debug!(uid, best = m.best, passes = m.passes, "accepted");
                    log(
                        "success",
                        winner,
                        &ev.liveness.deny,
                        strict.as_str(),
                        Some(&ev.liveness.notes),
                        ev.usable,
                        ev.spectrum.as_str(),
                        ev.luma,
                    );
                    return AuthOutcome {
                        success: true,
                        message: String::new(),
                        unavailable: false,
                    };
                }

                face_cues = ev.liveness.deny.clone();
                face_notes = Some(ev.liveness.notes.clone());
                face_valid = ev.usable;
                face_spectrum = ev.spectrum.clone();
                face_luma = ev.luma;
                if !liveness_ok {
                    // A deny cue (or a missing required confirm) vetoes
                    // the unlock outright: the fingerprint leg must never
                    // run for a spoof-looking face.
                    face_outcome = FaceOutcome::LivenessVeto;
                    face_reason = if !ev.liveness.deny.is_empty() {
                        format!("liveness_deny:{}", ev.liveness.deny.join("+"))
                    } else {
                        "liveness_unconfirmed".to_string()
                    };
                } else {
                    face_outcome = FaceOutcome::Mismatch;
                    face_reason = if templates.is_empty() {
                        format!("no_match:no_{}_templates_reenroll_needed", ev.spectrum)
                    } else {
                        format!("no_match:{}of{}", m.passes, m.considered)
                    };
                }
            }
            Err(e) => {
                let reason = e.to_string();
                // A broken camera or a dead worker must fall through to
                // the password, never count as a failed attempt.
                // Case-insensitive: worker sends "camera_unavailable".
                let lower = reason.to_lowercase();
                let unavailable = lower.contains("camera")
                    || lower.contains("connect worker")
                    || lower.contains("closed the connection")
                    || lower.contains("no such file")
                    || lower.contains("connection refused");
                face_outcome = if unavailable {
                    FaceOutcome::Unavailable
                } else {
                    FaceOutcome::Timeout
                };
                face_reason = reason;
            }
        }

        // ---- optional fingerprint leg ---------------------------------
        // Eligible only for a judged mismatch or a face-side
        // infrastructure failure. A liveness veto returns below and can
        // never reach this code.
        if cfg.fingerprint && face_outcome != FaceOutcome::LivenessVeto {
            match user_name.as_deref() {
                Some(user) => match self.fingerprint_fallback(uid, &cfg, deadline, user).await {
                    FpDecision::Decided(out, result, reason) => {
                        log(
                            result,
                            &reason,
                            &face_cues,
                            cfg.strictness.as_str(),
                            face_notes.as_ref(),
                            face_valid,
                            &face_spectrum,
                            face_luma,
                        );
                        return out;
                    }
                    FpDecision::Skipped(why) => {
                        face_reason = format!("{face_reason};fingerprint_skipped:{why}");
                    }
                },
                None => {
                    face_reason = format!("{face_reason};fingerprint_skipped:no_user");
                }
            }
        }

        // ---- face-only finalization (or fingerprint skipped) ----------
        match face_outcome {
            FaceOutcome::LivenessVeto | FaceOutcome::Mismatch => {
                let locked = self.policy.lock().await.record_failure(
                    uid,
                    cfg.max_failures,
                    Duration::from_secs(cfg.lockout_secs),
                );
                self.emit(ScanState::Rejected, 0.0, "").await;
                log(
                    "failure",
                    &face_reason,
                    &face_cues,
                    cfg.strictness.as_str(),
                    face_notes.as_ref(),
                    face_valid,
                    &face_spectrum,
                    face_luma,
                );
                // The user is told it failed, not why. Cue detail goes to
                // the audit log, where the attacker cannot read it during
                // an attempt.
                AuthOutcome::deny(if locked {
                    Verdict::LockedOut.user_message()
                } else {
                    "Face not recognised"
                })
            }
            FaceOutcome::Unavailable => {
                self.emit(ScanState::CameraError, 0.0, "").await;
                log(
                    "unavailable",
                    &face_reason,
                    &face_cues,
                    cfg.strictness.as_str(),
                    face_notes.as_ref(),
                    face_valid,
                    &face_spectrum,
                    face_luma,
                );
                AuthOutcome::unavailable("Camera unavailable")
            }
            FaceOutcome::Timeout => {
                self.emit(ScanState::Timeout, 0.0, "").await;
                log(
                    "timeout",
                    &face_reason,
                    &face_cues,
                    cfg.strictness.as_str(),
                    face_notes.as_ref(),
                    face_valid,
                    &face_spectrum,
                    face_luma,
                );
                AuthOutcome::deny("Face not recognised")
            }
        }
    }

    /// One fingerprint verification leg, bounded by the caller's
    /// absolute deadline and the configured after-face window (whichever
    /// is shorter). Distinguishes "not applicable" (skip, fall back to
    /// the face result) from a real verdict.
    async fn fingerprint_leg(&self, user: &str, cfg: &Config, deadline: Instant) -> FpResult {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return FpResult::DeadlineExpired;
        };
        if remaining.is_zero() {
            return FpResult::DeadlineExpired;
        }
        let window = remaining.min(Duration::from_millis(cfg.fingerprint_after_face_ms));
        if window.is_zero() {
            return FpResult::DeadlineExpired;
        }
        let enrolled = match self.fprint.enrolled_probe(user).await {
            Ok(v) if v.is_empty() => return FpResult::Skipped("no_enrolled_fingers".into()),
            Ok(v) => v,
            Err(FprintError::NoDevice) => return FpResult::Skipped("no_device".into()),
            Err(FprintError::NoService) => return FpResult::Skipped("no_service".into()),
            Err(e) => return FpResult::Unavailable(e.to_string()),
        };
        // Only claim the device for fingers that are actually enrolled;
        // an empty configured list keeps fprintd's "any" semantics.
        let plan: Vec<String> = if cfg.fingers.is_empty() {
            Vec::new()
        } else {
            cfg.fingers
                .iter()
                .filter(|f| enrolled.iter().any(|e| e == *f))
                .cloned()
                .collect()
        };
        if !cfg.fingers.is_empty() && plan.is_empty() {
            return FpResult::Skipped("configured_fingers_not_enrolled".into());
        }
        let (tx, mut cancel) = oneshot::channel::<()>();
        // Dropping the sender retires the cancellation arm: this leg is
        // owned by the request, not a UI that can withdraw it.
        drop(tx);
        let verdict = self
            .fprint
            .verify_boxed(user, &plan, window, &mut cancel)
            .await;
        match verdict {
            // Defence in depth: even if the client returns a match, a
            // verdict that lands at/after the absolute deadline is not
            // an unlock.
            FpVerdict::Match(f) if Instant::now() < deadline => FpResult::Match(f),
            FpVerdict::Match(_) => FpResult::DeadlineExpired,
            FpVerdict::NoMatch => FpResult::NoMatch,
            FpVerdict::Timeout => FpResult::Timeout,
            FpVerdict::Cancelled => FpResult::Skipped("cancelled".into()),
            FpVerdict::Unavailable(e) => FpResult::Unavailable(e.to_string()),
            FpVerdict::Error(e) => FpResult::Unavailable(e),
        }
    }

    /// Run the fingerprint leg and translate its result into a final
    /// decision, including the one-failure-per-attempt accounting.
    async fn fingerprint_fallback(
        &self,
        uid: u32,
        cfg: &Config,
        deadline: Instant,
        user: &str,
    ) -> FpDecision {
        // Drive the lock-screen HUD before touching the reader: the user
        // must know the face leg is over and a finger is now expected.
        // This is display-only state; the verdict is decided below.
        // Print the handoff into the native prompt too. GNOME shows it on
        // the HUD; sudo, polkit and non-GNOME lock screens get it here.
        Self::emit_info(FINGERPRINT_FALLBACK_INFO);
        self.emit(
            ScanState::FingerprintFallback,
            0.0,
            FINGERPRINT_FALLBACK_INFO,
        )
        .await;
        match self.fingerprint_leg(user, cfg, deadline).await {
            FpResult::Match(f) => {
                self.policy.lock().await.record_success(uid);
                self.emit(ScanState::Matched, 1.0, "").await;
                FpDecision::Decided(
                    AuthOutcome {
                        success: true,
                        message: String::new(),
                        unavailable: false,
                    },
                    "success",
                    format!("fingerprint_match:{f}"),
                )
            }
            FpResult::NoMatch => {
                let locked = self.policy.lock().await.record_failure(
                    uid,
                    cfg.max_failures,
                    Duration::from_secs(cfg.lockout_secs),
                );
                self.emit(ScanState::Rejected, 0.0, "").await;
                FpDecision::Decided(
                    AuthOutcome::deny(if locked {
                        Verdict::LockedOut.user_message()
                    } else {
                        "Fingerprint not recognised"
                    }),
                    "failure",
                    "fingerprint_no_match".into(),
                )
            }
            FpResult::DeadlineExpired => FpDecision::Decided(
                AuthOutcome::deny("Authentication timed out"),
                "timeout",
                "fingerprint_deadline_expired".into(),
            ),
            FpResult::Timeout => FpDecision::Decided(
                AuthOutcome::unavailable("Fingerprint reader timed out"),
                "unavailable",
                "fingerprint_timeout".into(),
            ),
            FpResult::Unavailable(r) => FpDecision::Decided(
                AuthOutcome::unavailable("Fingerprint reader unavailable"),
                "unavailable",
                format!("fingerprint_unavailable:{r}"),
            ),
            FpResult::Skipped(r) => FpDecision::Skipped(r),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audit::Audit;
    use crate::config::Config;
    use crate::store::Identity;
    use std::time::Duration as StdDuration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    const TEST_UID: u32 = 424242;
    const TEST_MODEL: &str = "test-model";

    /// Fake vision worker: answers every scan with a non-matching face
    /// after a delay, so concurrent attempts overlap in the scan phase.
    /// Without per-uid serialization every attempt passes the lockout
    /// check before any of them records, and the counter overshoots.
    async fn spawn_denying_worker(sock: std::path::PathBuf, delay: StdDuration) {
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind fake worker");
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (rd, mut wr) = stream.into_split();
                    let mut lines = BufReader::new(rd).lines();
                    // One request per connection; ignore what it says.
                    let _ = lines.next_line().await;
                    tokio::time::sleep(delay).await;
                    let reply = serde_json::json!({
                        "ev": "done",
                        "embeddings": [[0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]],
                        "model_id": TEST_MODEL,
                        "liveness": {"deny": [], "confirm": [],
                                      "attention_ok": true},
                        "spectrum": "",
                    });
                    let _ = wr.write_all(format!("{reply}\n").as_bytes()).await;
                });
            }
        });
    }

    /// Fake vision worker: answers every scan with a PERFECT face match
    /// that carries a liveness veto. The daemon must still refuse: a
    /// match must never override a spoof signal.
    async fn spawn_vetoed_match_worker(sock: std::path::PathBuf) {
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind veto worker");
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (rd, mut wr) = stream.into_split();
                    let mut lines = BufReader::new(rd).lines();
                    let _ = lines.next_line().await;
                    // [1,0,...]: cosine 1.0 against the enrolled
                    // template, far above any tau -- accepted on
                    // recognition, vetoed on liveness.
                    let reply = serde_json::json!({
                        "ev": "done",
                        "embeddings": [[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]],
                        "model_id": TEST_MODEL,
                        "liveness": {"deny": ["moire"], "confirm": [],
                                      "attention_ok": true},
                        "spectrum": "",
                    });
                    let _ = wr.write_all(format!("{reply}\n").as_bytes()).await;
                });
            }
        });
    }

    fn test_engine(sock: std::path::PathBuf, dir: &std::path::Path) -> Arc<Engine> {
        let store = Arc::new(Store::open(&dir.join("store")).expect("open test store"));
        // Enrolled template [1,0,...]: cosine 0.0 against the worker's
        // [0,1,...], far below tau, so every attempt is a clean no-match
        // that must increment the failure counter exactly once.
        let mut t = vec![0.0f32; 8];
        t[0] = 1.0;
        store
            .save(
                TEST_UID,
                &Identity {
                    name: "test".into(),
                    model_id: TEST_MODEL.into(),
                    enabled: true,
                    templates: vec![t],
                    spectra: vec![crate::store::SPECTRUM_ANY],
                },
            )
            .expect("save test identity");
        let cfg = Config {
            enabled: true,
            // Strictness off: liveness always passes, so the only failure
            // path is the recognition no-match that records an attempt.
            strictness: Strictness::Off,
            tau: 0.9,
            max_failures: 3,
            lockout_secs: 60,
            // Tests exercise the sudo path explicitly (H1 opt-in):
            // production defaults no longer include it.
            allowed_services: vec!["sudo".into()],
            ..Config::default()
        };
        let audit = Arc::new(Audit::new(&dir.join("audit.log")));
        let (state_tx, mut state_rx) = mpsc::channel(64);
        // Drain pill broadcasts so a full channel never blocks a scan.
        tokio::spawn(async move { while state_rx.recv().await.is_some() {} });
        Arc::new(Engine {
            cfg: Arc::new(Mutex::new(cfg)),
            store,
            worker: Arc::new(Worker::new(sock)),
            fprint: Arc::new(crate::fingerprint::Client::new(
                crate::fingerprint::UnavailableBackend,
            )),
            policy: Arc::new(Mutex::new(Policy::default())),
            audit,
            state_tx,
            scan_slots: Arc::new(Semaphore::new(2)),
            auth_locks: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    fn test_dir(name: &str) -> std::path::PathBuf {
        let d =
            std::env::temp_dir().join(format!("faceid-lockout-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).expect("test dir");
        d
    }

    /// Audit BLOCKER 1 verification: max_failures + 2 concurrent
    /// same-uid attempts against an always-denying worker must leave
    /// exactly max_failures recorded, with the extras refused as
    /// locked-out without consuming another scan-record.
    #[tokio::test]
    async fn concurrent_same_uid_attempts_lock_out_at_exactly_max_failures() {
        let dir = test_dir("concurrent");
        let sock = dir.join("vision.sock");
        spawn_denying_worker(sock.clone(), StdDuration::from_millis(200)).await;
        let engine = test_engine(sock, &dir);

        let mut handles = Vec::new();
        for _ in 0..5 {
            let e = engine.clone();
            handles.push(tokio::spawn(async move {
                e.authenticate(TEST_UID, "sudo").await
            }));
        }
        let mut locked_out = 0;
        let mut plain_fail = 0;
        for h in handles {
            let out = h.await.expect("attempt panicked");
            assert!(!out.success, "denying worker must never authenticate");
            if out.message == Verdict::LockedOut.user_message() {
                locked_out += 1;
            } else {
                plain_fail += 1;
            }
        }
        // Attempts 1-2 fail plainly, attempt 3 trips the lockout, and
        // attempts 4-5 are refused at the check without recording again.
        assert_eq!(plain_fail, 2, "exactly max_failures-1 plain failures");
        assert_eq!(locked_out, 3, "trip + 2 refusals carry the lockout message");
        assert_eq!(
            engine.policy.lock().await.failures(TEST_UID),
            3,
            "counter must stop at exactly max_failures, not overshoot"
        );
        // The lockout is real: one more attempt is refused immediately.
        let out = engine.authenticate(TEST_UID, "sudo").await;
        assert!(!out.success);
        assert_eq!(out.message, Verdict::LockedOut.user_message());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Same-uid attempts also serialize when run back-to-back: the
    /// counter still trips at exactly max_failures.
    #[tokio::test]
    async fn sequential_attempts_lock_out_at_max_failures() {
        let dir = test_dir("sequential");
        let sock = dir.join("vision.sock");
        spawn_denying_worker(sock.clone(), StdDuration::from_millis(10)).await;
        let engine = test_engine(sock, &dir);

        for _ in 0..3 {
            let out = engine.authenticate(TEST_UID, "sudo").await;
            assert!(!out.success);
        }
        assert_eq!(engine.policy.lock().await.failures(TEST_UID), 3);
        let out = engine.authenticate(TEST_UID, "sudo").await;
        assert_eq!(out.message, Verdict::LockedOut.user_message());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fake worker that dies mid-scan: accepts the connection, reads
    /// the request, then closes without a reply (what SIGKILL looks
    /// like from the daemon side).
    async fn spawn_dying_worker(sock: std::path::PathBuf) {
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).expect("bind dying worker");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let (rd, _wr) = stream.into_split();
                    let mut lines = BufReader::new(rd).lines();
                    let _ = lines.next_line().await;
                    tokio::time::sleep(StdDuration::from_millis(100)).await;
                    // Drop without replying: connection closed mid-scan.
                });
            }
        });
    }

    /// Audit HIGH 2 verification (daemon half): a worker killed
    /// mid-scan must surface as UNAVAILABLE (fall through to
    /// password), never as success, inside the PAM deadline -- and a
    /// dead worker must not consume a lockout attempt.
    #[tokio::test]
    async fn worker_killed_mid_scan_is_unavailable_not_a_failure() {
        let dir = test_dir("dying");
        let sock = dir.join("vision.sock");
        spawn_dying_worker(sock.clone()).await;
        let engine = test_engine(sock, &dir);
        // Short scan so the test does not wait out the 4 s default.
        engine.cfg.lock().await.scan_timeout_ms = 500;

        let start = std::time::Instant::now();
        let out = engine.authenticate(TEST_UID, "sudo").await;
        let elapsed = start.elapsed();

        assert!(!out.success, "a dead worker must never authenticate");
        assert!(
            out.unavailable,
            "worker death must be UNAVAIL (password fall-through), got {:?}",
            out.message,
        );
        assert!(
            elapsed < StdDuration::from_secs(8),
            "fall-through must land inside the 8 s PAM deadline, took {elapsed:?}",
        );
        assert_eq!(
            engine.policy.lock().await.failures(TEST_UID),
            0,
            "a dead worker is not a failed attempt"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// No enrollments: the daemon must refuse WITHOUT opening the
    /// camera ("deleted my face and it still scans"). The worker
    /// socket here is bogus on purpose: any scan attempt would fail
    /// as a camera/worker error, so a clean no_identities refusal
    /// proves no scan was attempted. The failure counter stays at 0.
    #[tokio::test]
    async fn no_enrollments_refuses_without_scanning() {
        let dir = test_dir("empty-store");
        let sock = dir.join("no-worker.sock");
        let store = Arc::new(Store::open(&dir.join("store")).expect("open test store"));
        let cfg = Config {
            enabled: true,
            // H1 opt-in: production defaults exclude sudo; tests that
            // exercise the sudo path allow it explicitly.
            allowed_services: vec!["sudo".into()],
            ..Config::default()
        };
        let audit = Arc::new(Audit::new(&dir.join("audit.log")));
        let (state_tx, mut state_rx) = mpsc::channel(64);
        tokio::spawn(async move { while state_rx.recv().await.is_some() {} });
        let engine = Arc::new(Engine {
            cfg: Arc::new(Mutex::new(cfg)),
            store,
            worker: Arc::new(Worker::new(sock)),
            fprint: Arc::new(crate::fingerprint::Client::new(
                crate::fingerprint::UnavailableBackend,
            )),
            policy: Arc::new(Mutex::new(Policy::default())),
            audit,
            state_tx,
            scan_slots: Arc::new(Semaphore::new(2)),
            auth_locks: Arc::new(Mutex::new(HashMap::new())),
        });

        let out = engine.authenticate(TEST_UID, "sudo").await;
        assert!(!out.success);
        assert!(out.unavailable, "must fall through to password");
        assert_eq!(out.message, Verdict::NoIdentities.user_message());
        assert_eq!(engine.policy.lock().await.failures(TEST_UID), 0);
        let log = std::fs::read_to_string(dir.join("audit.log")).expect("audit written");
        assert!(log.contains("no_identities"), "audit must show {log}");
        assert!(
            !log.to_lowercase().contains("camera") && !log.to_lowercase().contains("worker"),
            "no camera/worker error may appear: {log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A perfect face match carrying a liveness veto must still be
    /// refused -- and it counts as a failed attempt (the face was
    /// judged, not unavailable). This is the core invariant of the
    /// whole daemon; the test pins it against a worker that matches
    /// with cosine 1.0 while reporting a moire spoof cue.
    #[tokio::test]
    async fn perfect_match_with_liveness_veto_is_denied() {
        let dir = test_dir("vetoed-match");
        let sock = dir.join("vision.sock");
        spawn_vetoed_match_worker(sock.clone()).await;
        let store = Arc::new(Store::open(&dir.join("store")).expect("open test store"));
        let mut t = vec![0.0f32; 8];
        t[0] = 1.0;
        store
            .save(
                TEST_UID,
                &Identity {
                    name: "test".into(),
                    model_id: TEST_MODEL.into(),
                    enabled: true,
                    templates: vec![t],
                    spectra: vec![crate::store::SPECTRUM_ANY],
                },
            )
            .expect("save test identity");
        let cfg = Config {
            enabled: true,
            strictness: Strictness::Light,
            tau: 0.9,
            // 1-of-1 voting: the single matching embedding IS accepted
            // on recognition, so liveness is the ONLY thing standing
            // between this scan and an unlock. If the veto ever stops
            // working, this test authenticates -- and fails loudly.
            vote_k: 1,
            vote_n: 1,
            max_failures: 5,
            lockout_secs: 60,
            // H1 opt-in: production defaults exclude sudo.
            allowed_services: vec!["sudo".into()],
            ..Config::default()
        };
        let audit = Arc::new(Audit::new(&dir.join("audit.log")));
        let (state_tx, mut state_rx) = mpsc::channel(64);
        tokio::spawn(async move { while state_rx.recv().await.is_some() {} });
        let engine = Arc::new(Engine {
            cfg: Arc::new(Mutex::new(cfg)),
            store,
            worker: Arc::new(Worker::new(sock)),
            fprint: Arc::new(crate::fingerprint::Client::new(
                crate::fingerprint::UnavailableBackend,
            )),
            policy: Arc::new(Mutex::new(Policy::default())),
            audit,
            state_tx,
            scan_slots: Arc::new(Semaphore::new(2)),
            auth_locks: Arc::new(Mutex::new(HashMap::new())),
        });

        let out = engine.authenticate(TEST_UID, "sudo").await;
        assert!(!out.success, "a vetoed match must never authenticate");
        assert!(!out.unavailable, "a judged face is a denial, not unavail");
        assert_eq!(out.message, "Face not recognised");
        assert_eq!(
            engine.policy.lock().await.failures(TEST_UID),
            1,
            "a vetoed match records exactly one failed attempt"
        );
        let log = std::fs::read_to_string(dir.join("audit.log")).expect("audit written");
        assert!(
            log.contains("liveness_deny:moire"),
            "audit must carry the veto detail: {log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- fingerprint orchestration (Stage 3) ------------------------
    //
    // These exercise the decision table, not fprintd itself: the mock
    // Backend is the same seam the real client drives, so "the leg ran"
    // and "the leg must NOT run" are asserted on its call transcript.

    const FP_UID: u32 = 0;

    fn fingerprint_engine(
        sock: std::path::PathBuf,
        dir: &std::path::Path,
        backend: crate::fingerprint::mock::MockBackend,
        cfg: Config,
    ) -> (Arc<Engine>, crate::fingerprint::mock::MockBackend) {
        let store = Arc::new(Store::open(&dir.join("store")).expect("open test store"));
        let mut t = vec![0.0f32; 8];
        t[0] = 1.0;
        store
            .save(
                FP_UID,
                &Identity {
                    name: "test".into(),
                    model_id: TEST_MODEL.into(),
                    enabled: true,
                    templates: vec![t],
                    spectra: vec![crate::store::SPECTRUM_ANY],
                },
            )
            .expect("save test identity");
        let audit = Arc::new(Audit::new(&dir.join("audit.log")));
        let (state_tx, mut state_rx) = mpsc::channel(64);
        tokio::spawn(async move { while state_rx.recv().await.is_some() {} });
        // Keep a clone so the test can read the transcript the ENGINE
        // produced; the calls Arc is shared across clones.
        let handle = backend.clone();
        let fprint: Arc<dyn crate::fingerprint::DynFprint> =
            Arc::new(crate::fingerprint::Client::new(backend));
        let engine = Arc::new(Engine {
            cfg: Arc::new(Mutex::new(cfg)),
            store,
            worker: Arc::new(Worker::new(sock)),
            fprint,
            policy: Arc::new(Mutex::new(Policy::default())),
            audit,
            state_tx,
            scan_slots: Arc::new(Semaphore::new(2)),
            auth_locks: Arc::new(Mutex::new(HashMap::new())),
        });
        (engine, handle)
    }

    fn fp_cfg() -> Config {
        Config {
            enabled: true,
            strictness: Strictness::Off,
            tau: 0.9,
            max_failures: 5,
            lockout_secs: 60,
            allowed_services: vec!["sudo".into()],
            fingerprint: true,
            fingers: vec!["right-index-finger".into()],
            ..Config::default()
        }
    }

    /// 1. Face mismatch, then a fingerprint match inside the budget:
    /// the attempt succeeds and records success, not a failure.
    #[tokio::test]
    async fn face_mismatch_then_fingerprint_match_succeeds() {
        let dir = test_dir("fp-sequential");
        let sock = dir.join("vision.sock");
        spawn_denying_worker(sock.clone(), StdDuration::from_millis(10)).await;
        let backend = crate::fingerprint::mock::MockBackend {
            statuses: vec![Some((crate::fingerprint::V_MATCH, true))],
            ..Default::default()
        };
        let (engine, fp) = fingerprint_engine(sock, &dir, backend, fp_cfg());

        let out = engine.authenticate(FP_UID, "sudo").await;
        assert!(out.success, "fingerprint match must rescue a face mismatch");
        assert_eq!(
            engine.policy.lock().await.failures(FP_UID),
            0,
            "a successful attempt must not leave a failure behind"
        );
        let calls = fp.calls();
        assert!(
            calls
                .iter()
                .any(|c| c == "claim(/net/reactivated/Fprint/Device/0,root)"),
            "fingerprint device must be claimed: {calls:?}"
        );
        assert!(
            calls.iter().any(|c| c.starts_with("verify_start")),
            "fingerprint leg must run: {calls:?}"
        );
        let log = std::fs::read_to_string(dir.join("audit.log")).expect("audit written");
        assert!(
            log.contains("fingerprint_match:right-index-finger"),
            "audit must name the winning modality: {log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 2. A liveness veto is a hard stop: the fingerprint leg must never
    /// run, even though the face itself matched perfectly.
    #[tokio::test]
    async fn liveness_veto_never_runs_the_fingerprint_leg() {
        let dir = test_dir("fp-veto");
        let sock = dir.join("vision.sock");
        spawn_vetoed_match_worker(sock.clone()).await;
        let backend = crate::fingerprint::mock::MockBackend {
            statuses: vec![Some((crate::fingerprint::V_MATCH, true))],
            ..Default::default()
        };
        let mut cfg = fp_cfg();
        cfg.strictness = Strictness::Light;
        cfg.vote_k = 1;
        cfg.vote_n = 1;
        let (engine, fp) = fingerprint_engine(sock, &dir, backend, cfg);

        let out = engine.authenticate(FP_UID, "sudo").await;
        assert!(!out.success, "a vetoed match must never authenticate");
        assert!(!out.unavailable, "a judged face is a denial, not unavail");
        assert_eq!(engine.policy.lock().await.failures(FP_UID), 1);
        assert!(
            fp.calls().is_empty(),
            "fingerprint must not be touched after a liveness veto: {:?}",
            fp.calls()
        );
        let log = std::fs::read_to_string(dir.join("audit.log")).expect("audit written");
        assert!(log.contains("liveness_deny:moire"), "{log}");
        assert!(
            !log.contains("fingerprint_"),
            "no fingerprint outcome may be logged after a veto: {log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 3. A fingerprint match that lands after the overall PAM deadline
    /// must not unlock. The leg's window is the remaining budget, so a
    /// slow match surfaces as a timeout -- fail closed either way.
    #[tokio::test]
    async fn late_fingerprint_match_is_rejected() {
        let dir = test_dir("fp-late");
        let sock = dir.join("vision.sock");
        spawn_denying_worker(sock.clone(), StdDuration::from_millis(10)).await;
        let backend = crate::fingerprint::mock::MockBackend {
            statuses: vec![Some((crate::fingerprint::V_MATCH, true))],
            status_delay: StdDuration::from_millis(300),
            ..Default::default()
        };
        let (engine, _fp) = fingerprint_engine(sock, &dir, backend, fp_cfg());

        let deadline = Instant::now() + StdDuration::from_millis(120);
        let out = engine
            .authenticate_with_budget(FP_UID, "sudo", deadline)
            .await;
        assert!(
            !out.success,
            "a match after the PAM deadline must never unlock"
        );
        let log = std::fs::read_to_string(dir.join("audit.log")).expect("audit written");
        assert!(
            log.contains("fingerprint_timeout") || log.contains("fingerprint_deadline_expired"),
            "audit must show the deadline outcome: {log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 4. No fingerprint hardware: the leg is skipped without claiming
    /// anything and the face result stands (here, a plain denial).
    #[tokio::test]
    async fn no_fingerprint_device_falls_back_to_face_result() {
        let dir = test_dir("fp-nodevice");
        let sock = dir.join("vision.sock");
        spawn_denying_worker(sock.clone(), StdDuration::from_millis(10)).await;
        let backend = crate::fingerprint::mock::MockBackend {
            devices: Ok(Vec::new()),
            ..Default::default()
        };
        let (engine, fp) = fingerprint_engine(sock, &dir, backend, fp_cfg());

        let out = engine.authenticate(FP_UID, "sudo").await;
        assert!(!out.success);
        assert!(
            !out.unavailable,
            "a face mismatch stays a denial when no reader exists"
        );
        let calls = fp.calls();
        assert!(
            !calls.iter().any(|c| c.starts_with("claim")),
            "must not claim with no device: {calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.starts_with("verify_start")),
            "must not verify with no device: {calls:?}"
        );
        let log = std::fs::read_to_string(dir.join("audit.log")).expect("audit written");
        assert!(
            log.contains("fingerprint_skipped:no_device"),
            "audit must record the graceful skip: {log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The face -> fingerprint handoff must reach a terminal or non-GNOME
    /// lock screen through pam_info, not just the GNOME HUD signal.
    #[tokio::test]
    async fn fallback_sends_the_pam_stage_line() {
        assert_eq!(FACE_SCANNING_INFO, "Scanning face… (or enter password)");
        let dir = test_dir("fp-infostage");
        let sock = dir.join("vision.sock");
        spawn_denying_worker(sock.clone(), StdDuration::from_millis(10)).await;
        let backend = crate::fingerprint::mock::MockBackend {
            devices: Ok(Vec::new()),
            ..Default::default()
        };
        let (engine, _fp) = fingerprint_engine(sock, &dir, backend, fp_cfg());
        let (tx, mut rx) = mpsc::unbounded_channel();
        INFO_TX
            .scope(tx, async {
                let _ = engine.authenticate(FP_UID, "sudo").await;
            })
            .await;
        assert_eq!(
            rx.recv().await.unwrap(),
            "Place finger on reader (or enter password)"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 5. Reader busy (another client holds the claim): fail closed to
    /// the password, never to a match, and never start a verify.
    #[tokio::test]
    async fn busy_fingerprint_device_falls_back_to_password() {
        let dir = test_dir("fp-busy");
        let sock = dir.join("vision.sock");
        spawn_denying_worker(sock.clone(), StdDuration::from_millis(10)).await;
        let backend = crate::fingerprint::mock::MockBackend {
            claim: Err(FprintError::AlreadyInUse),
            statuses: vec![Some((crate::fingerprint::V_MATCH, true))],
            ..Default::default()
        };
        let (engine, fp) = fingerprint_engine(sock, &dir, backend, fp_cfg());

        let out = engine.authenticate(FP_UID, "sudo").await;
        assert!(!out.success);
        assert!(
            out.unavailable,
            "device busy must fall through to password, not deny"
        );
        assert_eq!(out.message, "Fingerprint reader unavailable");
        let calls = fp.calls();
        assert!(
            calls
                .iter()
                .any(|c| c == "claim(/net/reactivated/Fprint/Device/0,root)"),
            "claim was attempted: {calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.starts_with("verify_start")),
            "a failed claim must never reach verify: {calls:?}"
        );
        let log = std::fs::read_to_string(dir.join("audit.log")).expect("audit written");
        assert!(
            log.contains("fingerprint_unavailable"),
            "audit must record the infrastructure failure: {log}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
