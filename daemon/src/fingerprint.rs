//! fprintd D-Bus client: fingerprint verification through fprintd.
//!
//! The whole fingerprint engine stays inside fprintd/libfprint. This
//! module exposes only claims, verdicts and enrollment progress over
//! the system bus (`net.reactivated.Fprint`, API generation 1.94.x;
//! signatures taken from the FreeDesktop fprintd reference and
//! verified against the installed Ubuntu 24.04 fprintd 1.94.3). It
//! never sees minutiae or images, stores nothing, and knows nothing
//! about lockout policy: the result model is exactly the evidence the
//! session chain is allowed to consume.
//!
//! Claim lifecycle (the invariant of this file): every attempt runs
//! claim -> start -> await -> stop+release, and cleanup runs to
//! completion on every exit path before the verdict is handed back. A
//! leaked claim wedges the sensor; async D-Bus cleanup cannot live in
//! a Drop, so the cleanup helpers below are explicit and awaited on
//! all paths (match / no-match / timeout / cancel / disconnect /
//! start error). fprintd itself drops the claim when the client
//! disconnects, but that backstop is never relied on. Cleanup failure
//! never rewrites the operation verdict: a Match stays a Match and a
//! NoMatch stays a NoMatch, the failure is only logged.

#![allow(dead_code)] // the whole client is wired into session.rs; enrollment
                     // UI + delete paths (stage 5) reuse the same client.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use zbus::zvariant::OwnedObjectPath;

const SERVICE: &str = "net.reactivated.Fprint";
const MANAGER_PATH: &str = "/net/reactivated/Fprint/Manager";
const MANAGER_IFACE: &str = "net.reactivated.Fprint.Manager";
const DEVICE_IFACE: &str = "net.reactivated.Fprint.Device";
const VERIFY_STATUS: &str = "VerifyStatus";
const ENROLL_STATUS: &str = "EnrollStatus";

// The 1.94.x verify/enroll status vocabulary, kept as constants so
// classification stays exhaustively reviewable against the reference.
// V_MATCH/V_NO_MATCH are crate-visible: session-layer tests script
// legs with them instead of restating the wire words.
pub(crate) const V_MATCH: &str = "verify-match";
pub(crate) const V_NO_MATCH: &str = "verify-no-match";

/// The fprintd 1.94.x finger-name vocabulary, verified against the
/// INSTALLED fprintd 1.94.3 (Ubuntu 24.04) binary strings and its
/// `fprintd-enroll`/`fprintd-verify` manual: these are the names
/// ListEnrolledFingers returns and VerifyStart accepts. Note the
/// thumbs: they have no `-finger` suffix. "any" is deliberately NOT in
/// this list -- it is the device's press argument spelled differently,
/// represented by an EMPTY configured list, never by a config entry.
/// Config entries are validated at load and SetSettings time
/// (config.rs validate()); a name outside this list is a hard
/// configuration error, not a silently ignored entry.
pub(crate) const FINGER_NAMES: [&str; 10] = [
    "left-thumb",
    "left-index-finger",
    "left-middle-finger",
    "left-ring-finger",
    "left-little-finger",
    "right-thumb",
    "right-index-finger",
    "right-middle-finger",
    "right-ring-finger",
    "right-little-finger",
];

/// Vocabulary membership, used by config validation. Public within the
/// crate so config.rs can share the same pinned list (a private copy
/// would drift from the wire vocabulary silently).
#[allow(dead_code)] // consumed by config.rs validation in the same crate
pub fn is_known_finger(name: &str) -> bool {
    FINGER_NAMES.contains(&name)
}
const V_RETRIES: [&str; 5] = [
    "verify-retry-scan",
    "verify-swipe-too-short",
    "verify-finger-not-centered",
    "verify-remove-and-retry",
    "verify-too-fast",
];
const E_COMPLETED: &str = "enroll-completed";
const E_FAILED: &str = "enroll-failed";
const E_STAGE: &str = "enroll-stage-passed";
const E_RETRIES: [&str; 5] = [
    "enroll-retry-scan",
    "enroll-swipe-too-short",
    "enroll-finger-not-centered",
    "enroll-remove-and-retry",
    "enroll-too-fast",
];
const E_FULL: &str = "enroll-data-full";
const E_DUP: &str = "enroll-duplicate";

// ---- typed errors ---------------------------------------------------

/// Everything that can go wrong between here and fprintd, mapped from
/// D-Bus error NAMES (never parsed out of message text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FprintError {
    /// fprintd itself could not be reached.
    NoService,
    /// No fingerprint reader on this machine.
    NoDevice,
    /// Another client (GNOME Settings, pam_fprintd) holds the claim.
    AlreadyInUse,
    /// fprintd polkit refused the operation.
    PermissionDenied,
    /// No print enrolled for the requested finger/user.
    NoPrints,
    /// The reader vanished mid-operation (USB unplug).
    DeviceGone,
    /// The device was not in the claimed state an operation requires.
    NotClaimed,
    /// Other D-Bus failure; the error name is carried verbatim.
    Dbus(String),
    /// Unexpected reply or body shape: a protocol violation, never an
    /// authentication decision.
    Internal(String),
}

impl fmt::Display for FprintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoService => write!(f, "fprintd service unreachable"),
            Self::NoDevice => write!(f, "no fingerprint device"),
            Self::AlreadyInUse => write!(f, "fingerprint device already claimed"),
            Self::PermissionDenied => write!(f, "fingerprint permission denied"),
            Self::NoPrints => write!(f, "no fingerprints enrolled"),
            Self::DeviceGone => write!(f, "fingerprint device disconnected"),
            Self::NotClaimed => write!(f, "device not claimed"),
            Self::Dbus(d) => write!(f, "fprintd: {d}"),
            Self::Internal(d) => write!(f, "fprintd protocol error: {d}"),
        }
    }
}

impl std::error::Error for FprintError {}

impl FprintError {
    /// Map a zbus error by its D-Bus error name; message text stays
    /// diagnostic.
    fn from_zbus(e: zbus::Error) -> Self {
        match e {
            zbus::Error::MethodError(name, _detail, _msg) => match name.as_str() {
                "net.reactivated.Fprint.Error.AlreadyInUse" => Self::AlreadyInUse,
                "net.reactivated.Fprint.Error.PermissionDenied" => Self::PermissionDenied,
                "net.reactivated.Fprint.Error.NoEnrolledPrints" => Self::NoPrints,
                "net.reactivated.Fprint.Error.ClaimDevice" => Self::NotClaimed,
                "net.reactivated.Fprint.Error.NoActionInProgress" => Self::NotClaimed,
                other => Self::Dbus(other.to_string()),
            },
            other => Self::Dbus(other.to_string()),
        }
    }
}

impl From<zbus::Error> for FprintError {
    fn from(e: zbus::Error) -> Self {
        Self::from_zbus(e)
    }
}

// ---- result model ---------------------------------------------------

/// What the sensor said, separated from what the infrastructure did.
/// `Unavailable`/`Timeout`/`Cancelled` are NOT authentication
/// decisions; only `Match` and `NoMatch` are.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Verified; carries the finger argument fprintd started with.
    Match(String),
    /// Explicit judged non-match.
    NoMatch,
    /// No biometric decision possible (no device, busy, fprintd down).
    Unavailable(FprintError),
    /// Window elapsed with no result. Not a failure.
    Timeout,
    /// The caller withdrew the request. Not a failure.
    Cancelled,
    /// Something unexpected happened; never a Match.
    Error(String),
}

impl Verdict {
    /// True only for the two outcomes that represent a judged attempt.
    pub fn is_judged(&self) -> bool {
        matches!(self, Self::Match(_) | Self::NoMatch)
    }
}

/// Enrollment terminal state.
#[derive(Debug, Clone, PartialEq)]
pub enum EnrollOutcome {
    Completed,
    /// The finger (or an equivalent) is already enrolled.
    Duplicate,
    /// Device storage full; other prints must be deleted first.
    DataFull,
    /// Enrollment refused (quality) with the last status word.
    Failed(String),
    Unavailable(FprintError),
    Timeout,
    Cancelled,
    Error(String),
}

/// Enrollment stage progress, for UIs. No biometric data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrollProgress {
    pub stage: u32,
    pub stages: u32,
    /// The raw fprintd status word of the last event (e.g.
    /// "enroll-stage-passed"); the UI maps it to copy.
    pub last_result: String,
}

// ---- status subscription -------------------------------------------

/// Raw fprintd status lines, relayed from the status signals.
#[derive(Debug, Clone, PartialEq)]
pub enum StatusEvent {
    Verify { result: String, done: bool },
    Enroll { result: String, done: bool },
}

pub struct Subscription {
    rx: mpsc::Receiver<StatusEvent>,
}

impl Subscription {
    pub async fn recv(&mut self) -> Option<StatusEvent> {
        self.rx.recv().await
    }
}

// ---- classification ---------------------------------------------------

/// One 1.94.x VerifyStatus word -> what to do with it. Unknown words
/// fail closed.
pub(crate) fn classify_verify(result: &str, done: bool) -> VerifyClass {
    match result {
        V_MATCH => VerifyClass::Match,
        V_NO_MATCH => VerifyClass::NoMatch,
        "verify-disconnected" | "verify-unknown-error" => VerifyClass::Error,
        r if V_RETRIES.contains(&r) => {
            if done {
                // Retry words normally arrive with done=false. A retry
                // marked done is inconsistent with the reference;
                // fail it rather than wait for a completion that can
                // never come.
                VerifyClass::Error
            } else {
                VerifyClass::Retry
            }
        }
        _ => VerifyClass::Error,
    }
}

pub(crate) enum VerifyClass {
    Match,
    NoMatch,
    Retry,
    /// Terminal and not a match (disconnected/unknown/inconsistent).
    Error,
}

/// One 1.94.x EnrollStatus word -> what to do with it.
pub(crate) fn classify_enroll(result: &str, done: bool) -> EnrollClass {
    match result {
        E_COMPLETED => EnrollClass::Completed,
        E_FAILED => EnrollClass::Failed,
        E_FULL => EnrollClass::DataFull,
        E_DUP => EnrollClass::Duplicate,
        E_STAGE => {
            if done {
                EnrollClass::Error
            } else {
                EnrollClass::Stage
            }
        }
        r if E_RETRIES.contains(&r) => {
            if done {
                EnrollClass::Error
            } else {
                EnrollClass::Stage
            }
        }
        "enroll-disconnected" | "enroll-unknown-error" => EnrollClass::Error,
        _ => EnrollClass::Error,
    }
}

pub(crate) enum EnrollClass {
    /// Progress (stage passed or retry request).
    Stage,
    Completed,
    Duplicate,
    DataFull,
    Failed,
    /// Terminal and not a completed enrollment.
    Error,
}

/// Parse a relayed status message body ("sb") defensively.
pub(crate) fn parse_status(m: &zbus::message::Message) -> Option<StatusEvent> {
    let member = m.header().member()?.as_str().to_owned();
    let (result, done) = m.body().deserialize::<(String, bool)>().ok()?;
    match member.as_str() {
        VERIFY_STATUS => Some(StatusEvent::Verify { result, done }),
        ENROLL_STATUS => Some(StatusEvent::Enroll { result, done }),
        _ => None, // unrelated signal on the device object: ignored
    }
}

// ---- backend seam ---------------------------------------------------

/// The D-Bus seam: one method per fprintd operation. The claim
/// lifecycle lives in the Client, above the seam, so the real
/// implementation and hardware-less test doubles exercise exactly the
/// same lifecycle code.
#[allow(async_fn_in_trait)]
pub trait Backend {
    /// Object paths of fingerprint readers, fprintd's order.
    async fn discover(&self) -> Result<Vec<String>, FprintError>;
    /// Device metadata for diagnostics. `enroll_stages` is only valid
    /// after Claim (fprintd yields -1 otherwise); the caller knows.
    async fn info(&self, device: &str) -> Result<DeviceInfo, FprintError>;
    /// Names of fingers enrolled for `user` on `device`.
    async fn enrolled(&self, device: &str, user: &str) -> Result<Vec<String>, FprintError>;
    /// Start relaying VerifyStatus/EnrollStatus. MUST be called
    /// before VerifyStart/EnrollStart so a fast result cannot be
    /// missed while the match rule was still propagating.
    async fn subscribe(&self, device: &str) -> Result<Subscription, FprintError>;
    async fn claim(&self, device: &str, user: &str) -> Result<(), FprintError>;
    async fn release(&self, device: &str) -> Result<(), FprintError>;
    async fn verify_start(&self, device: &str, finger: &str) -> Result<(), FprintError>;
    async fn verify_stop(&self, device: &str) -> Result<(), FprintError>;
    /// Returns the enrollment stage count (best effort; 0 unknown).
    /// "any" is not legal here per the reference.
    async fn enroll_start(&self, device: &str, finger: &str) -> Result<u32, FprintError>;
    async fn enroll_stop(&self, device: &str) -> Result<(), FprintError>;
    async fn delete_finger(&self, device: &str, finger: &str) -> Result<(), FprintError>;
    /// Delete every print of the CLAIMED user (DeleteEnrolledFingers2).
    async fn delete_all(&self, device: &str) -> Result<(), FprintError>;
}

/// Object-safe seam for the session layer. `Backend` uses native
/// async fns and is therefore not dyn-compatible; the session engine
/// holds a boxed `DynFprint` instead of being generic over `B`, so
/// `Engine` stays a plain type for main.rs and every test.
pub trait DynFprint: Send + Sync {
    /// Enrollment probe (ListEnrolledFingers, unclaimed). Error-aware,
    /// because "empty" and "could not ask" mean different refusals:
    /// empty skips the leg without cost, an error falls through to the
    /// password rather than guessing.
    fn enrolled_probe<'a>(
        &'a self,
        user: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, FprintError>> + Send + 'a>>;
    /// One verification leg; parameters and verdict exactly like
    /// `Client::verify`.
    fn verify_boxed<'a>(
        &'a self,
        user: &'a str,
        fingers: &'a [String],
        window: Duration,
        cancel: &'a mut oneshot::Receiver<()>,
    ) -> Pin<Box<dyn Future<Output = Verdict> + Send + 'a>>;
    /// Whether a reader is present, for the settings UI and
    /// diagnostics only. False covers "no hardware" and "fprintd
    /// unreachable" alike; it is never an authentication input.
    fn reader_present<'a>(&'a self) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>>;
    /// Enroll one finger, relaying stage progress on `progress`. Same
    /// lifecycle as `Client::enroll`; boxed so Engine stays a plain type.
    fn enroll_boxed<'a>(
        &'a self,
        user: &'a str,
        finger: &'a str,
        window: Duration,
        cancel: &'a mut oneshot::Receiver<()>,
        progress: Option<&'a mpsc::Sender<EnrollProgress>>,
    ) -> Pin<Box<dyn Future<Output = EnrollOutcome> + Send + 'a>>;
    /// Delete one enrolled print. The claim lifecycle lives here, so
    /// callers cannot forget to release the device afterwards.
    fn delete_finger_boxed<'a>(
        &'a self,
        user: &'a str,
        finger: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), FprintError>> + Send + 'a>>;
}

impl DynFprint for Client<Fprintd> {
    fn enrolled_probe<'a>(
        &'a self,
        user: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, FprintError>> + Send + 'a>> {
        Box::pin(async move {
            let Some(device) = self.device().await else {
                return Err(FprintError::NoDevice);
            };
            self.backend.enrolled(&device, user).await
        })
    }

    fn verify_boxed<'a>(
        &'a self,
        user: &'a str,
        fingers: &'a [String],
        window: Duration,
        cancel: &'a mut oneshot::Receiver<()>,
    ) -> Pin<Box<dyn Future<Output = Verdict> + Send + 'a>> {
        Box::pin(self.verify(user, fingers, window, cancel))
    }

    fn reader_present<'a>(&'a self) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move { matches!(self.backend.discover().await, Ok(d) if !d.is_empty()) })
    }

    fn enroll_boxed<'a>(
        &'a self,
        user: &'a str,
        finger: &'a str,
        window: Duration,
        cancel: &'a mut oneshot::Receiver<()>,
        progress: Option<&'a mpsc::Sender<EnrollProgress>>,
    ) -> Pin<Box<dyn Future<Output = EnrollOutcome> + Send + 'a>> {
        Box::pin(self.enroll(user, finger, window, cancel, progress))
    }

    fn delete_finger_boxed<'a>(
        &'a self,
        user: &'a str,
        finger: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), FprintError>> + Send + 'a>> {
        Box::pin(self.delete_finger(user, finger))
    }
}

impl DynFprint for Client<UnavailableBackend> {
    fn enrolled_probe<'a>(
        &'a self,
        _user: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, FprintError>> + Send + 'a>> {
        Box::pin(async { Err(FprintError::NoService) })
    }

    fn verify_boxed<'a>(
        &'a self,
        _user: &'a str,
        _fingers: &'a [String],
        _window: Duration,
        _cancel: &'a mut oneshot::Receiver<()>,
    ) -> Pin<Box<dyn Future<Output = Verdict> + Send + 'a>> {
        Box::pin(async { Verdict::Unavailable(FprintError::NoService) })
    }

    fn reader_present<'a>(&'a self) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async { false })
    }

    fn enroll_boxed<'a>(
        &'a self,
        _user: &'a str,
        _finger: &'a str,
        _window: Duration,
        _cancel: &'a mut oneshot::Receiver<()>,
        _progress: Option<&'a mpsc::Sender<EnrollProgress>>,
    ) -> Pin<Box<dyn Future<Output = EnrollOutcome> + Send + 'a>> {
        Box::pin(async { EnrollOutcome::Unavailable(FprintError::NoService) })
    }

    fn delete_finger_boxed<'a>(
        &'a self,
        _user: &'a str,
        _finger: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<(), FprintError>> + Send + 'a>> {
        Box::pin(async { Err(FprintError::NoService) })
    }
}

/// A backend that never reaches a reader: used when the daemon could
/// not get a system-bus connection at startup. Every op answers
/// NoService so the fingerprint leg reads Unavailable -- never a
/// judgment -- and the password stays reachable.
#[derive(Clone, Copy, Default)]
pub struct UnavailableBackend;

impl Backend for UnavailableBackend {
    async fn discover(&self) -> Result<Vec<String>, FprintError> {
        Err(FprintError::NoService)
    }
    async fn info(&self, _device: &str) -> Result<DeviceInfo, FprintError> {
        Err(FprintError::NoService)
    }
    async fn enrolled(&self, _device: &str, _user: &str) -> Result<Vec<String>, FprintError> {
        Err(FprintError::NoService)
    }
    async fn subscribe(&self, _device: &str) -> Result<Subscription, FprintError> {
        Err(FprintError::NoService)
    }
    async fn claim(&self, _device: &str, _user: &str) -> Result<(), FprintError> {
        Err(FprintError::NoService)
    }
    async fn release(&self, _device: &str) -> Result<(), FprintError> {
        Err(FprintError::NoService)
    }
    async fn verify_start(&self, _device: &str, _finger: &str) -> Result<(), FprintError> {
        Err(FprintError::NoService)
    }
    async fn verify_stop(&self, _device: &str) -> Result<(), FprintError> {
        Err(FprintError::NoService)
    }
    async fn enroll_start(&self, _device: &str, _finger: &str) -> Result<u32, FprintError> {
        Err(FprintError::NoService)
    }
    async fn enroll_stop(&self, _device: &str) -> Result<(), FprintError> {
        Err(FprintError::NoService)
    }
    async fn delete_finger(&self, _device: &str, _finger: &str) -> Result<(), FprintError> {
        Err(FprintError::NoService)
    }
    async fn delete_all(&self, _device: &str) -> Result<(), FprintError> {
        Err(FprintError::NoService)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub name: String,
    pub scan_type: String,
    /// Valid after Claim; -1 otherwise (fprintd convention).
    pub enroll_stages: i32,
}

// ---- the client ------------------------------------------------------

pub struct Client<B: Backend> {
    backend: B,
}

impl<B: Backend> Client<B> {
    pub fn new(backend: B) -> Self {
        Self { backend }
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    async fn device(&self) -> Option<String> {
        match self.backend.discover().await {
            Ok(devices) if !devices.is_empty() => {
                Some(devices.into_iter().next().expect("checked non-empty"))
            }
            _ => None,
        }
    }

    /// Diagnostics: what hardware fprintd could drive, if any. Never
    /// an authentication input.
    pub async fn device_info(&self) -> Option<DeviceInfo> {
        let device = self.device().await?;
        self.backend.info(&device).await.ok()
    }

    /// Finger names enrolled for `user`; empty on plumbing errors
    /// (diagnostic surface, not a security decision).
    pub async fn enrolled_fingers(&self, user: &str) -> Vec<String> {
        let Some(device) = self.device().await else {
            return Vec::new();
        };
        self.backend
            .enrolled(&device, user)
            .await
            .unwrap_or_default()
    }

    /// Delete one enrolled print, claiming the device for the user and
    /// always releasing it. fprintd requires a claim for this call; a
    /// bare Backend::delete_finger would fail with NotClaimed.
    pub async fn delete_finger(&self, user: &str, finger: &str) -> Result<(), FprintError> {
        let devices = match self.backend.discover().await {
            Ok(d) if !d.is_empty() => d,
            Ok(_) => return Err(FprintError::NoDevice),
            Err(e) => return Err(e),
        };
        let device = devices.into_iter().next().expect("checked non-empty");
        self.backend.claim(&device, user).await?;
        let result = self.backend.delete_finger(&device, finger).await;
        if let Err(e) = self.backend.release(&device).await {
            tracing::warn!("fingerprint delete release failed: {e}");
        }
        result
    }

    /// Finger list -> the verify plan. Empty slice means "any" --
    /// fprintd's press-device default, where the DEVICE decides
    /// against every enrolled print. A non-empty list verifies each
    /// configured finger in order within the same window: judged
    /// no-match stops that finger's session and moves to the next, a
    /// match on any of them wins. This is what makes multiple
    /// configured entries *supported* rather than silently truncated
    /// to the first one.
    fn verify_plan(fingers: &[String]) -> Vec<String> {
        if fingers.is_empty() {
            vec!["any".to_string()]
        } else {
            fingers.to_vec()
        }
    }

    /// Verify `user`'s fingerprint. Claims, starts, waits, then
    /// always stops+releases, whatever happened; the verdict returns
    /// only after cleanup has run. With several configured fingers the
    /// claim is kept across them (fprintd's claim is device-wide, the
    /// finger is chosen per VerifyStart): each judged no-match stops
    /// that finger and tries the next still inside the SAME window --
    /// the window never resets, the total can never exceed it. A
    /// request-level NoMatch after trying every configured finger is
    /// ONE judged failure for lockout accounting, however many
    /// sessions it took.
    pub async fn verify(
        &self,
        user: &str,
        fingers: &[String],
        window: Duration,
        cancel: &mut oneshot::Receiver<()>,
    ) -> Verdict {
        let devices = match self.backend.discover().await {
            Ok(d) if !d.is_empty() => d,
            Ok(_) => return Verdict::Unavailable(FprintError::NoDevice),
            Err(e) => return Verdict::Unavailable(e),
        };
        let device = devices.into_iter().next().expect("checked non-empty");

        // Subscribe BEFORE claim+start: a fast match must not be
        // missed while the match rule was still propagating.
        let mut sub = match self.backend.subscribe(&device).await {
            Ok(s) => s,
            Err(e) => return Verdict::Unavailable(e),
        };

        // Claim failed: no session happened, no stop must be sent.
        if let Err(e) = self.backend.claim(&device, user).await {
            return Verdict::Unavailable(e);
        }

        let finger_plan = Self::verify_plan(fingers);
        let deadline = Instant::now() + window;
        // Cancellation happens ONLY when the peer sends; a dropped
        // sender means "cancellation is no longer possible", so the
        // arm is retired (guard verifies once, first Err) instead of
        // busy-firing forever. The guard spans the whole plan: once
        // the sender is gone, no later finger can be cancelled either.
        let mut can_cancel = true;
        for finger in &finger_plan {
            if let Err(e) = self.backend.verify_start(&device, finger).await {
                // The reference lets VerifyStop answer
                // NoActionInProgress when no session began; attempt
                // it anyway so the claim lifecycle stays uniform (the
                // mock records the attempt, the real backend
                // tolerates the error). A configured finger with no
                // print lands here as NoPrints -> Unavailable: the
                // mismatch fails closed, never into a match.
                return self
                    .finish_verify(device.as_str(), Verdict::Unavailable(e))
                    .await;
            }
            loop {
                tokio::select! {
                    ev = sub.recv() => match ev {
                        Some(StatusEvent::Verify { result, done }) => {
                            match classify_verify(&result, done) {
                                VerifyClass::Match => {
                                    return self
                                        .finish_verify(
                                            device.as_str(),
                                            Verdict::Match(finger.clone()),
                                        )
                                        .await;
                                }
                                VerifyClass::NoMatch => {
                                    // Judged against THIS finger.
                                    // Stop its session and move to
                                    // the next configured finger; if
                                    // this was the last one the
                                    // request-level verdict below is
                                    // the single judged NoMatch.
                                    if let Err(e) =
                                        self.backend.verify_stop(&device).await
                                    {
                                        tracing::warn!(
                                            "fingerprint VerifyStop between fingers failed: {e}"
                                        );
                                    }
                                    break; // next finger in the plan
                                }
                                VerifyClass::Error => {
                                    return self
                                        .finish_verify(
                                            device.as_str(),
                                            Verdict::Error(result),
                                        )
                                        .await;
                                }
                                VerifyClass::Retry => continue, // keep waiting
                            }
                        }
                        Some(StatusEvent::Enroll { .. }) => continue, // not on this leg
                        None => {
                            // The relay ended around us: fprintd
                            // service restart or connection loss. A
                            // stream closed without a judgment is
                            // infrastructure, not a verdict.
                            return self
                                .finish_verify(
                                    device.as_str(),
                                    Verdict::Error("fprintd stream closed".into()),
                                )
                                .await;
                        }
                    },
                    res = &mut *cancel, if can_cancel => match res {
                        Ok(()) => {
                            return self
                                .finish_verify(device.as_str(), Verdict::Cancelled)
                                .await;
                        }
                        Err(_) => can_cancel = false, // dropped sender: no cancel possible
                    },
                    // The SAME absolute deadline spans every finger of
                    // the plan: trying all configured fingers can
                    // never extend the window.
                    _ = tokio::time::sleep_until(deadline) => {
                        return self
                            .finish_verify(device.as_str(), Verdict::Timeout)
                            .await;
                    }
                }
            }
        }
        // Every configured finger was judged no-match (or the plan was
        // a single "any"): one judged request-level failure. Cleanup:
        // Release, with at most a redundant VerifyStop that fprintd
        // tolerates.
        self.finish_verify(device.as_str(), Verdict::NoMatch).await
    }

    /// Enroll a finger. Stage progress goes out on the optional
    /// channel (stage/stages/last word); only a terminal state
    /// returns.
    pub async fn enroll(
        &self,
        user: &str,
        finger: &str,
        window: Duration,
        cancel: &mut oneshot::Receiver<()>,
        progress: Option<&mpsc::Sender<EnrollProgress>>,
    ) -> EnrollOutcome {
        let devices = match self.backend.discover().await {
            Ok(d) if !d.is_empty() => d,
            Ok(_) => return EnrollOutcome::Unavailable(FprintError::NoDevice),
            Err(e) => return EnrollOutcome::Unavailable(e),
        };
        let device = devices.into_iter().next().expect("checked non-empty");

        let mut sub = match self.backend.subscribe(&device).await {
            Ok(s) => s,
            Err(e) => return EnrollOutcome::Unavailable(e),
        };
        if let Err(e) = self.backend.claim(&device, user).await {
            return EnrollOutcome::Unavailable(e);
        }

        let stages_total = match self.backend.enroll_start(&device, finger).await {
            Ok(stages) => stages,
            Err(e) => {
                return self
                    .finish_enroll(device.as_str(), EnrollOutcome::Unavailable(e))
                    .await;
            }
        };

        let deadline = Instant::now() + window;
        let mut stage = 0u32;
        let mut can_cancel = true;
        loop {
            tokio::select! {
                ev = sub.recv() => match ev {
                    Some(StatusEvent::Enroll { result, done }) => {
                        match classify_enroll(&result, done) {
                            EnrollClass::Stage => {
                                stage += 1;
                                if let Some(p) = progress {
                                    let _ = p
                                        .send(EnrollProgress {
                                            stage,
                                            stages: stages_total,
                                            last_result: result,
                                        })
                                        .await;
                                }
                                continue;
                            }
                            EnrollClass::Completed => {
                                return self
                                    .finish_enroll(device.as_str(), EnrollOutcome::Completed)
                                    .await;
                            }
                            EnrollClass::Duplicate => {
                                return self
                                    .finish_enroll(device.as_str(), EnrollOutcome::Duplicate)
                                    .await;
                            }
                            EnrollClass::DataFull => {
                                return self
                                    .finish_enroll(device.as_str(), EnrollOutcome::DataFull)
                                    .await;
                            }
                            EnrollClass::Failed => {
                                return self
                                    .finish_enroll(device.as_str(), EnrollOutcome::Failed(result))
                                    .await;
                            }
                            EnrollClass::Error => {
                                return self
                                    .finish_enroll(device.as_str(), EnrollOutcome::Error(result))
                                    .await;
                            }
                        }
                    }
                    Some(StatusEvent::Verify { .. }) => continue, // not on this leg
                    None => {
                        return self
                            .finish_enroll(
                                device.as_str(),
                                EnrollOutcome::Error("fprintd stream closed".into()),
                            )
                            .await;
                    }
                },
                res = &mut *cancel, if can_cancel => match res {
                    Ok(()) => {
                        return self
                            .finish_enroll(device.as_str(), EnrollOutcome::Cancelled)
                            .await;
                    }
                    Err(_) => can_cancel = false, // dropped sender: no cancel possible
                },
                _ = tokio::time::sleep_until(deadline) => {
                    return self
                        .finish_enroll(device.as_str(), EnrollOutcome::Timeout)
                        .await;
                }
            }
        }
    }

    /// Delete one finger (or all of the claimed user's prints) for
    /// `user` on the first reader. Claim, operation, release; the
    /// operation error wins over any release failure.
    pub async fn delete(&self, user: &str, finger: Option<&str>) -> Result<(), FprintError> {
        let device = self.device().await.ok_or(FprintError::NoDevice)?;
        self.backend.claim(&device, user).await?;
        let op = match finger {
            Some(f) => self.backend.delete_finger(&device, f).await,
            None => self.backend.delete_all(&device).await,
        };
        if let Err(e) = self.backend.release(&device).await {
            tracing::warn!("fingerprint delete release failed: {e}");
        }
        op
    }

    /// Stop + release with no early `?` between them. The verdict is
    /// decided before this call and is NEVER rewritten by cleanup
    /// errors: they are logged and swallowed, always. Every exit path
    /// of `verify` converges here before its verdict returns, which
    /// is what makes the regression tests below fail the moment
    /// someone removes a cleanup call.
    async fn finish_verify(&self, device: &str, verdict: Verdict) -> Verdict {
        if let Err(e) = self.backend.verify_stop(device).await {
            tracing::warn!("fingerprint VerifyStop after attempt failed: {e}");
        }
        if let Err(e) = self.backend.release(device).await {
            tracing::warn!("fingerprint Release after attempt failed: {e}");
        }
        verdict
    }

    /// Same discipline for the enrollment leg (EnrollStop instead of
    /// VerifyStop, per the 1.94.x reference).
    async fn finish_enroll(&self, device: &str, outcome: EnrollOutcome) -> EnrollOutcome {
        if let Err(e) = self.backend.enroll_stop(device).await {
            tracing::warn!("fingerprint EnrollStop after attempt failed: {e}");
        }
        if let Err(e) = self.backend.release(device).await {
            tracing::warn!("fingerprint Release after attempt failed: {e}");
        }
        outcome
    }
}

// ---- real backend: fprintd over the system bus ----------------------

/// A zbus-backed Backend talking to `net.reactivated.Fprint` on the
/// system bus. Every op opens a fresh Proxy (they are cheap, one
/// Clone of the bus connection each).
pub struct Fprintd {
    conn: zbus::Connection,
}

impl Fprintd {
    pub fn new(conn: zbus::Connection) -> Self {
        Self { conn }
    }

    async fn manager_proxy(&self) -> zbus::Result<zbus::Proxy<'static>> {
        zbus::Proxy::new(
            &self.conn,
            SERVICE.to_string(),
            MANAGER_PATH.to_string(),
            MANAGER_IFACE.to_string(),
        )
        .await
    }

    async fn device_proxy(&self, device: &str) -> zbus::Result<zbus::Proxy<'static>> {
        zbus::Proxy::new(
            &self.conn,
            SERVICE.to_string(),
            device.to_string(),
            DEVICE_IFACE.to_string(),
        )
        .await
    }
}

impl Backend for Fprintd {
    async fn discover(&self) -> Result<Vec<String>, FprintError> {
        let proxy = self
            .manager_proxy()
            .await
            .map_err(|e| FprintError::Dbus(e.to_string()))?;
        let mut paths: Vec<OwnedObjectPath> = proxy
            .call("GetDevices", &())
            .await
            .map_err(FprintError::from_zbus)?;
        // GetDevices is authoritative, but GetDefaultDevice can name
        // a device that enumeration skipped; accepted as fallback,
        // never duplicated.
        if paths.is_empty() {
            if let Ok(dev) = proxy.call("GetDefaultDevice", &()).await {
                paths.push(dev);
            }
        }
        Ok(paths.iter().map(|p| p.as_str().to_string()).collect())
    }

    async fn info(&self, device: &str) -> Result<DeviceInfo, FprintError> {
        let proxy = self
            .device_proxy(device)
            .await
            .map_err(FprintError::from_zbus)?;
        Ok(DeviceInfo {
            name: proxy.get_property::<String>("name").await?,
            scan_type: proxy.get_property::<String>("scan-type").await?,
            // -1 when unclaimed, per the reference; reported as-is.
            enroll_stages: proxy.get_property::<i32>("num-enroll-stages").await?,
        })
        .map_err(FprintError::from_zbus)
    }

    async fn enrolled(&self, device: &str, user: &str) -> Result<Vec<String>, FprintError> {
        let proxy = self
            .device_proxy(device)
            .await
            .map_err(FprintError::from_zbus)?;
        match proxy.call("ListEnrolledFingers", &(user,)).await {
            Ok(fingers) => Ok(fingers),
            Err(zbus::Error::MethodError(name, _, _))
                if name.as_str() == "net.reactivated.Fprint.Error.NoEnrolledPrints" =>
            {
                // "none enrolled" is an answer, not an error.
                Ok(Vec::new())
            }
            Err(e) => Err(FprintError::from_zbus(e)),
        }
    }

    async fn subscribe(&self, device: &str) -> Result<Subscription, FprintError> {
        let (tx, rx) = mpsc::channel::<StatusEvent>(32);
        for signal_name in [VERIFY_STATUS, ENROLL_STATUS] {
            // One proxy per signal; each proxy keeps the bus
            // connection alive, so the two relays are spawnable and
            // independent.
            let proxy = self
                .device_proxy(device)
                .await
                .map_err(FprintError::from_zbus)?;
            let mut stream = proxy
                .receive_signal(signal_name)
                .await
                .map_err(FprintError::from_zbus)?;
            let tx = tx.clone();
            tokio::spawn(async move {
                use zbus::export::futures_util::stream::StreamExt;
                while let Some(m) = stream.next().await {
                    let Some(ev) = parse_status(&m) else { continue };
                    if tx.send(ev).await.is_err() {
                        break; // Subscription dropped: relay stops
                    }
                }
            });
        }
        drop(tx); // exactly the two spawned tasks remain as senders
        Ok(Subscription { rx })
    }

    async fn claim(&self, device: &str, user: &str) -> Result<(), FprintError> {
        self.device_proxy(device)
            .await
            .map_err(FprintError::from_zbus)?
            .call_noreply("Claim", &(user,))
            .await
            .map_err(FprintError::from_zbus)
    }

    async fn release(&self, device: &str) -> Result<(), FprintError> {
        self.device_proxy(device)
            .await
            .map_err(FprintError::from_zbus)?
            .call_noreply("Release", &())
            .await
            .map_err(FprintError::from_zbus)
    }

    async fn verify_start(&self, device: &str, finger: &str) -> Result<(), FprintError> {
        self.device_proxy(device)
            .await
            .map_err(FprintError::from_zbus)?
            .call_noreply("VerifyStart", &(finger,))
            .await
            .map_err(FprintError::from_zbus)
    }

    async fn verify_stop(&self, device: &str) -> Result<(), FprintError> {
        self.device_proxy(device)
            .await
            .map_err(FprintError::from_zbus)?
            .call_noreply("VerifyStop", &())
            .await
            .map_err(FprintError::from_zbus)
    }

    async fn enroll_start(&self, device: &str, finger: &str) -> Result<u32, FprintError> {
        let proxy = self
            .device_proxy(device)
            .await
            .map_err(FprintError::from_zbus)?;
        proxy
            .call_noreply("EnrollStart", &(finger,))
            .await
            .map_err(FprintError::from_zbus)?;
        // The stage count is a property valid only after the claim; a
        // failed read is best effort (0 means "unknown") and never a
        // security decision.
        Ok(proxy
            .get_property::<i32>("num-enroll-stages")
            .await
            .unwrap_or(-1)
            .max(0) as u32)
    }

    async fn enroll_stop(&self, device: &str) -> Result<(), FprintError> {
        self.device_proxy(device)
            .await
            .map_err(FprintError::from_zbus)?
            .call_noreply("EnrollStop", &())
            .await
            .map_err(FprintError::from_zbus)
    }

    async fn delete_finger(&self, device: &str, finger: &str) -> Result<(), FprintError> {
        self.device_proxy(device)
            .await
            .map_err(FprintError::from_zbus)?
            .call_noreply("DeleteEnrolledFinger", &(finger,))
            .await
            .map_err(FprintError::from_zbus)
    }

    async fn delete_all(&self, device: &str) -> Result<(), FprintError> {
        self.device_proxy(device)
            .await
            .map_err(FprintError::from_zbus)?
            .call_noreply("DeleteEnrolledFingers2", &())
            .await
            .map_err(FprintError::from_zbus)
    }
}

/// Crate-visible no-hardware test double. Calls are recorded in order
/// so tests pin the whole claim lifecycle, not just verdicts. Lives
/// outside the tests module because session-layer tests build Engine
/// structs that must carry a `DynFprint` implementation too.
#[cfg(test)]
pub(crate) mod mock {
    use super::*;

    pub const DEVICE: &str = "/net/reactivated/Fprint/Device/0";

    #[derive(Clone)]
    pub struct MockBackend {
        /// Ok(empty) behaves like a machine with no reader.
        pub devices: Result<Vec<String>, FprintError>,
        pub enrolled_prints: Result<Vec<String>, FprintError>,
        pub claim: Result<(), FprintError>,
        pub verify_start: Result<(), FprintError>,
        pub enroll_start_stages: Result<u32, FprintError>,
        /// Status events relayed after subscribe; a `None` entry
        /// means "drop the sender silently" (fprintd stream loss),
        /// with the configured delay applied first.
        pub statuses: Vec<Option<(&'static str, bool)>>,
        pub status_delay: Duration,
        /// Failures injected into the cleanup path. The lifecycle
        /// must keep its shape regardless.
        pub stop_err: Option<FprintError>,
        pub release_err: Option<FprintError>,
        /// Shared across clones on purpose: the session-layer Engine
        /// holds its own clone of the client's backend, and the test
        /// fixture reads the transcript the ENGINE produced.
        pub calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl MockBackend {
        /// Recorded call names, in order. The authentication decision
        /// table is asserted on this transcript: "liveness rejected
        /// therefore no fingerprint leg ran" has no other observable.
        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Default for MockBackend {
        fn default() -> Self {
            Self {
                devices: Ok(vec![DEVICE.to_string()]),
                enrolled_prints: Ok(vec!["right-index-finger".into()]),
                claim: Ok(()),
                verify_start: Ok(()),
                enroll_start_stages: Ok(5),
                statuses: Vec::new(),
                status_delay: Duration::from_millis(0),
                stop_err: None,
                release_err: None,
                calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }
    }

    fn rec(b: &MockBackend, s: String) {
        b.calls.lock().unwrap().push(s);
    }

    impl Backend for MockBackend {
        async fn discover(&self) -> Result<Vec<String>, FprintError> {
            rec(self, "discover".into());
            match self.devices.clone() {
                Ok(devices) if !devices.is_empty() => Ok(devices),
                Ok(_) => Err(FprintError::NoDevice),
                Err(e) => Err(e),
            }
        }

        async fn info(&self, device: &str) -> Result<DeviceInfo, FprintError> {
            rec(self, format!("info({device})"));
            Ok(DeviceInfo {
                name: "Fake Sensor".into(),
                scan_type: "press".into(),
                enroll_stages: -1,
            })
        }

        async fn enrolled(&self, device: &str, user: &str) -> Result<Vec<String>, FprintError> {
            rec(self, format!("enrolled({device},{user})"));
            self.enrolled_prints.clone()
        }

        async fn subscribe(&self, _device: &str) -> Result<Subscription, FprintError> {
            rec(self, "subscribe".into());
            let (tx, rx) = mpsc::channel::<StatusEvent>(8);
            let statuses = self.statuses.clone();
            let delay = self.status_delay;
            tokio::spawn(async move {
                for st in statuses {
                    tokio::time::sleep(delay).await;
                    let Some((result, done)) = st else {
                        // fprintd stream loss with a live sender: the
                        // sender just goes away, rx yields None.
                        drop(tx);
                        return;
                    };
                    let ev = if result.starts_with("enroll-") {
                        StatusEvent::Enroll {
                            result: result.to_string(),
                            done,
                        }
                    } else {
                        StatusEvent::Verify {
                            result: result.to_string(),
                            done,
                        }
                    };
                    if tx.send(ev).await.is_err() {
                        break;
                    }
                }
                // All scripted events delivered; keep the channel
                // open (the caller's wait loop still ends on its own
                // terminal state before any timeout would).
            });
            Ok(Subscription { rx })
        }

        async fn claim(&self, device: &str, user: &str) -> Result<(), FprintError> {
            rec(self, format!("claim({device},{user})"));
            self.claim.clone()
        }

        async fn release(&self, device: &str) -> Result<(), FprintError> {
            rec(self, format!("release({device})"));
            self.release_err.clone().map_or(Ok(()), Err)
        }

        async fn verify_start(&self, device: &str, finger: &str) -> Result<(), FprintError> {
            rec(self, format!("verify_start({device},{finger})"));
            self.verify_start.clone()
        }

        async fn verify_stop(&self, device: &str) -> Result<(), FprintError> {
            rec(self, format!("verify_stop({device})"));
            self.stop_err.clone().map_or(Ok(()), Err)
        }

        async fn enroll_start(&self, device: &str, finger: &str) -> Result<u32, FprintError> {
            rec(self, format!("enroll_start({device},{finger})"));
            self.enroll_start_stages.clone()
        }

        async fn enroll_stop(&self, device: &str) -> Result<(), FprintError> {
            rec(self, format!("enroll_stop({device})"));
            self.stop_err.clone().map_or(Ok(()), Err)
        }

        async fn delete_finger(&self, device: &str, finger: &str) -> Result<(), FprintError> {
            rec(self, format!("delete_finger({device},{finger})"));
            Ok(())
        }

        async fn delete_all(&self, device: &str) -> Result<(), FprintError> {
            rec(self, format!("delete_all({device})"));
            Ok(())
        }
    }

    impl DynFprint for Client<MockBackend> {
        fn enrolled_probe<'a>(
            &'a self,
            user: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<String>, FprintError>> + Send + 'a>> {
            Box::pin(async move {
                let Some(device) = self.device().await else {
                    return Err(FprintError::NoDevice);
                };
                self.backend.enrolled(&device, user).await
            })
        }

        fn verify_boxed<'a>(
            &'a self,
            user: &'a str,
            fingers: &'a [String],
            window: Duration,
            cancel: &'a mut oneshot::Receiver<()>,
        ) -> Pin<Box<dyn Future<Output = Verdict> + Send + 'a>> {
            Box::pin(self.verify(user, fingers, window, cancel))
        }

        fn reader_present<'a>(&'a self) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
            Box::pin(async move { matches!(self.backend.discover().await, Ok(d) if !d.is_empty()) })
        }

        fn enroll_boxed<'a>(
            &'a self,
            user: &'a str,
            finger: &'a str,
            window: Duration,
            cancel: &'a mut oneshot::Receiver<()>,
            progress: Option<&'a mpsc::Sender<EnrollProgress>>,
        ) -> Pin<Box<dyn Future<Output = EnrollOutcome> + Send + 'a>> {
            Box::pin(self.enroll(user, finger, window, cancel, progress))
        }

        fn delete_finger_boxed<'a>(
            &'a self,
            user: &'a str,
            finger: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<(), FprintError>> + Send + 'a>> {
            Box::pin(self.delete_finger(user, finger))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mock::{MockBackend, DEVICE};
    use super::*;
    use zbus::zvariant::ObjectPath;

    async fn verify_now(c: &Client<MockBackend>) -> Verdict {
        let (_cancel_tx, mut cancel_rx) = oneshot::channel();
        // The sender is dropped by construction above; per the
        // wait_cancel contract that means "no cancellation", so the
        // scripted statuses decide the outcome.
        drop(_cancel_tx);
        c.verify("zang", &[], Duration::from_millis(300), &mut cancel_rx)
            .await
    }

    fn calls_of(c: &Client<MockBackend>) -> Vec<String> {
        c.backend().calls.lock().unwrap().clone()
    }

    fn assert_cleanup_attempted(calls: &[String]) {
        assert!(
            calls.iter().any(|s| s.starts_with("verify_stop")),
            "successful claim must attempt VerifyStop: {calls:?}"
        );
        assert!(
            calls.iter().any(|s| s.starts_with("release")),
            "successful claim must attempt Release: {calls:?}"
        );
    }

    /// THE regression the stage plan demands: across every terminal
    /// outcome of a successful claim, both VerifyStop and Release
    /// must be ATTEMPTED, and cleanup errors must never rewrite the
    /// verdict. Adding an exit path that forgets cleanup fails this
    /// loudly.
    #[tokio::test]
    async fn successful_claim_always_attempts_verify_stop_and_release() {
        // (case name, backend patch, expected verdict)
        let cases: Vec<(&str, MockBackend, Verdict)> = vec![
            (
                "match",
                MockBackend {
                    statuses: vec![Some((V_MATCH, true))],
                    ..Default::default()
                },
                Verdict::Match("any".into()),
            ),
            (
                "no-match",
                MockBackend {
                    statuses: vec![Some((V_NO_MATCH, true))],
                    ..Default::default()
                },
                Verdict::NoMatch,
            ),
            (
                "timeout",
                MockBackend {
                    statuses: vec![None],
                    status_delay: Duration::from_secs(10),
                    ..Default::default()
                },
                Verdict::Timeout,
            ),
            (
                "disconnected",
                MockBackend {
                    statuses: vec![Some(("verify-disconnected", true))],
                    ..Default::default()
                },
                Verdict::Error("verify-disconnected".into()),
            ),
            (
                "start-error",
                MockBackend {
                    claim: Ok(()),
                    verify_start: Err(FprintError::AlreadyInUse),
                    ..Default::default()
                },
                Verdict::Unavailable(FprintError::AlreadyInUse),
            ),
            (
                "stop-error-must-not-flip",
                MockBackend {
                    statuses: vec![Some((V_MATCH, true))],
                    stop_err: Some(FprintError::NotClaimed),
                    ..Default::default()
                },
                Verdict::Match("any".into()),
            ),
            (
                "release-error-must-not-flip",
                MockBackend {
                    statuses: vec![Some((V_NO_MATCH, true))],
                    release_err: Some(FprintError::Dbus("fake link failure".into())),
                    ..Default::default()
                },
                Verdict::NoMatch,
            ),
            (
                "both-cleanup-errors-must-not-flip",
                MockBackend {
                    statuses: vec![Some((V_NO_MATCH, true))],
                    stop_err: Some(FprintError::NotClaimed),
                    release_err: Some(FprintError::Dbus("fake link failure".into())),
                    ..Default::default()
                },
                Verdict::NoMatch,
            ),
            (
                "stream-closed-mid-verify",
                MockBackend {
                    statuses: vec![None], // sender drops: relay ends
                    status_delay: Duration::from_millis(50),
                    ..Default::default()
                },
                Verdict::Error("fprintd stream closed".into()),
            ),
        ];

        for (name, backend, expected) in cases {
            let c = Client::new(backend);
            let out = verify_now(&c).await;
            assert_eq!(out, expected, "case {name}: wrong verdict");
            assert_cleanup_attempted(&calls_of(&c));
        }
    }

    /// Multiple configured entries are all supported, not silently
    /// truncated to the first: a judged no-match stops the first
    /// finger's session and moves to the next, and a match on a later
    /// finger wins with the finger's name as the verdict source. All
    /// of this happens with ONE claim and one shared window.
    #[tokio::test]
    async fn multiple_configured_fingers_rotate_within_one_plan() {
        let c = Client::new(MockBackend {
            statuses: vec![Some((V_NO_MATCH, true)), Some((V_MATCH, true))],
            ..Default::default()
        });
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        drop(cancel_tx);
        let fingers: Vec<String> = ["left-thumb", "right-index-finger", "right-thumb"]
            .iter()
            .map(|f| f.to_string())
            .collect();
        let v = c
            .verify("zang", &fingers, Duration::from_secs(5), &mut cancel_rx)
            .await;
        assert_eq!(
            v,
            Verdict::Match("right-index-finger".into()),
            "the SECOND configured finger must decide the match"
        );
        let calls = calls_of(&c);
        let starts: Vec<(usize, &String)> = calls
            .iter()
            .enumerate()
            .filter(|(_, s)| s.starts_with("verify_start"))
            .collect();
        assert_eq!(
            starts.len(),
            2,
            "no-match must rotate to the next finger, not loop: {calls:?}"
        );
        assert!(
            calls[starts[0].0].contains("left-thumb"),
            "first configured finger verified: {calls:?}"
        );
        assert!(
            calls[starts[1].0].contains("right-index-finger"),
            "no-match rotates to the next configured finger: {calls:?}"
        );
        // Rotation stops the finished session before starting the
        // next (claim is device-wide, the finger is per VerifyStart).
        let stop = calls
            .iter()
            .position(|s| s.starts_with("verify_stop"))
            .expect("stop");
        assert!(
            stop > starts[0].0 && stop < starts[1].0,
            "rotation must stop the first session before the next start: {calls:?}"
        );
        let claim = calls.iter().position(|s| s.starts_with("claim")).unwrap();
        assert!(
            claim < starts[0].0,
            "one claim spans the whole plan: {calls:?}"
        );
        assert_cleanup_attempted(&calls);
    }

    #[tokio::test]
    async fn match_runs_stop_then_release_in_order() {
        let c = Client::new(MockBackend {
            statuses: vec![Some((V_MATCH, true))],
            ..Default::default()
        });
        assert_eq!(verify_now(&c).await, Verdict::Match("any".into()));
        let calls = calls_of(&c);
        let start = calls
            .iter()
            .position(|s| s.starts_with("verify_start"))
            .unwrap();
        let stop = calls
            .iter()
            .position(|s| s.starts_with("verify_stop"))
            .unwrap();
        let release = calls.iter().position(|s| s.starts_with("release")).unwrap();
        assert!(start < stop && stop < release, "order: {calls:?}");
    }

    #[tokio::test]
    async fn explicit_no_match_is_judged() {
        let c = Client::new(MockBackend {
            statuses: vec![Some((V_NO_MATCH, true))],
            ..Default::default()
        });
        let v = verify_now(&c).await;
        assert_eq!(v, Verdict::NoMatch);
        assert!(v.is_judged());
    }

    #[tokio::test]
    async fn no_device_never_claims_and_never_cleans() {
        let c = Client::new(MockBackend {
            devices: Ok(Vec::new()),
            ..Default::default()
        });
        assert_eq!(
            verify_now(&c).await,
            Verdict::Unavailable(FprintError::NoDevice)
        );
        let calls = calls_of(&c);
        assert!(
            calls.iter().all(|s| !s.starts_with("claim")),
            "no reader must mean no claim: {calls:?}"
        );
        assert!(
            calls.iter().all(|s| !s.starts_with("release")),
            "nothing claimed => nothing released: {calls:?}"
        );
        assert!(
            calls.iter().all(|s| !s.starts_with("verify_stop")),
            "nothing claimed => nothing stopped: {calls:?}"
        );
    }

    #[tokio::test]
    async fn device_busy_is_unavailable_not_judged() {
        let c = Client::new(MockBackend {
            claim: Err(FprintError::AlreadyInUse),
            ..Default::default()
        });
        let v = verify_now(&c).await;
        assert_eq!(v, Verdict::Unavailable(FprintError::AlreadyInUse));
        assert!(!v.is_judged());
        let calls = calls_of(&c);
        assert!(calls.iter().any(|s| s.starts_with("claim")));
        assert!(
            calls.iter().all(|s| !s.starts_with("verify_start")),
            "a lost claim race is no session: {calls:?}"
        );
        assert!(
            calls.iter().all(|s| !s.starts_with("verify_stop")),
            "claim was never ours to stop: {calls:?}"
        );
        assert!(
            calls.iter().all(|s| !s.starts_with("release")),
            "claim was never ours to release: {calls:?}"
        );
    }

    #[tokio::test]
    async fn polkit_refusal_is_unavailable() {
        let c = Client::new(MockBackend {
            claim: Err(FprintError::PermissionDenied),
            ..Default::default()
        });
        assert_eq!(
            verify_now(&c).await,
            Verdict::Unavailable(FprintError::PermissionDenied)
        );
        assert!(calls_of(&c)
            .iter()
            .all(|s| !s.starts_with("release") && !s.starts_with("verify_stop")));
    }

    #[tokio::test]
    async fn timeout_is_not_judged_and_cleans_up() {
        let c = Client::new(MockBackend {
            statuses: vec![None],
            status_delay: Duration::from_secs(10),
            ..Default::default()
        });
        let start = Instant::now();
        let v = verify_now(&c).await;
        assert_eq!(v, Verdict::Timeout);
        assert!(!v.is_judged());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "the 300ms window must end the wait, took {start:?}"
        );
        assert_cleanup_attempted(&calls_of(&c));
    }

    #[tokio::test]
    async fn cancellation_releases_the_claim() {
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        let c = Client::new(MockBackend {
            statuses: vec![None],
            status_delay: Duration::from_secs(10),
            ..Default::default()
        });
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = cancel_tx.send(());
        });
        let v = c
            .verify("zang", &[], Duration::from_secs(10), &mut cancel_rx)
            .await;
        assert_eq!(v, Verdict::Cancelled);
        assert!(!v.is_judged());
        assert_cleanup_attempted(&calls_of(&c));
    }

    #[tokio::test]
    async fn verify_start_failure_still_releases() {
        let c = Client::new(MockBackend {
            claim: Ok(()),
            verify_start: Err(FprintError::AlreadyInUse),
            ..Default::default()
        });
        assert_eq!(
            verify_now(&c).await,
            Verdict::Unavailable(FprintError::AlreadyInUse)
        );
        assert_cleanup_attempted(&calls_of(&c));
    }

    #[tokio::test]
    async fn subscribe_precedes_claim_precedes_start() {
        let c = Client::new(MockBackend {
            statuses: vec![Some((V_MATCH, true))],
            ..Default::default()
        });
        let _ = verify_now(&c).await;
        let calls = calls_of(&c);
        let sub = calls.iter().position(|s| s == "subscribe").unwrap();
        let claim = calls.iter().position(|s| s.starts_with("claim")).unwrap();
        let start = calls
            .iter()
            .position(|s| s.starts_with("verify_start"))
            .unwrap();
        assert!(sub < claim && claim < start, "order: {calls:?}");
    }

    #[tokio::test]
    async fn retry_keeps_waiting_then_matches() {
        let c = Client::new(MockBackend {
            statuses: vec![Some(("verify-retry-scan", false)), Some((V_MATCH, true))],
            ..Default::default()
        });
        assert_eq!(verify_now(&c).await, Verdict::Match("any".into()));
    }

    #[tokio::test]
    async fn enroll_progress_and_completion() {
        let (ptx, mut prx) = mpsc::channel::<EnrollProgress>(8);
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        drop(cancel_tx); // no cancellation: dropped sender = no cancel
        let c = Client::new(MockBackend {
            enroll_start_stages: Ok(3),
            statuses: vec![
                Some(("enroll-retry-scan", false)),
                Some((E_STAGE, false)),
                Some((E_STAGE, false)),
                Some((E_COMPLETED, true)),
            ],
            ..Default::default()
        });
        let out = c
            .enroll(
                "zang",
                "right-index-finger",
                Duration::from_secs(5),
                &mut cancel_rx,
                Some(&ptx),
            )
            .await;
        assert_eq!(out, EnrollOutcome::Completed);
        let mut last_stage = 0;
        while let Ok(p) = prx.try_recv() {
            assert_eq!(p.stages, 3);
            last_stage = p.stage;
        }
        assert_eq!(last_stage, 3, "retry counts as Stage too: 1+2 stages");
        let calls = calls_of(&c);
        assert!(calls.iter().any(|s| s.starts_with("enroll_stop")));
        assert!(calls.iter().any(|s| s.starts_with("release")));
        assert!(
            calls.iter().all(|s| !s.starts_with("verify_stop")),
            "the enroll leg must not call VerifyStop: {calls:?}"
        );
    }

    #[tokio::test]
    async fn enroll_duplicate_is_typed_and_releases() {
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        drop(cancel_tx);
        let c = Client::new(MockBackend {
            statuses: vec![Some((E_DUP, true))],
            ..Default::default()
        });
        let out = c
            .enroll(
                "zang",
                "left-thumb",
                Duration::from_secs(5),
                &mut cancel_rx,
                None,
            )
            .await;
        assert_eq!(out, EnrollOutcome::Duplicate);
        assert!(calls_of(&c).iter().any(|s| s.starts_with("release")));
    }

    #[tokio::test]
    async fn delete_claims_deletes_releases_in_order() {
        let c = Client::new(MockBackend::default());
        c.delete("zang", Some("right-index-finger")).await.unwrap();
        let calls = calls_of(&c);
        let claim = calls.iter().position(|s| s.starts_with("claim")).unwrap();
        let del = calls
            .iter()
            .position(|s| s.starts_with("delete_finger"))
            .unwrap();
        let rel = calls.iter().position(|s| s.starts_with("release")).unwrap();
        assert!(claim < del && del < rel, "order: {calls:?}");
    }

    #[tokio::test]
    async fn delete_all_uses_delete_enrolled_fingers2() {
        let c = Client::new(MockBackend::default());
        c.delete("zang", None).await.unwrap();
        let calls = calls_of(&c);
        assert!(calls.iter().any(|s| s.starts_with("delete_all")));
        assert!(calls.iter().all(|s| !s.starts_with("delete_finger")));
    }

    // ---- pure classification tables --------------------------------

    #[test]
    fn verify_status_table_classifies_like_the_reference() {
        use VerifyClass::*;
        for r in V_RETRIES {
            assert!(matches!(classify_verify(r, false), Retry));
            assert!(matches!(classify_verify(r, true), Error));
        }
        assert!(matches!(classify_verify(V_MATCH, true), Match));
        assert!(matches!(classify_verify(V_NO_MATCH, true), NoMatch));
        assert!(matches!(
            classify_verify("verify-disconnected", true),
            Error
        ));
        assert!(matches!(
            classify_verify("verify-unknown-error", true),
            Error
        ));
        assert!(matches!(classify_verify("bananas", false), Error));
    }

    #[test]
    fn enroll_status_table_classifies_like_the_reference() {
        use EnrollClass::*;
        assert!(matches!(classify_enroll(E_COMPLETED, true), Completed));
        assert!(matches!(classify_enroll(E_FAILED, true), Failed));
        assert!(matches!(classify_enroll(E_FULL, true), DataFull));
        assert!(matches!(classify_enroll(E_DUP, true), Duplicate));
        for r in E_RETRIES {
            assert!(matches!(classify_enroll(r, false), Stage));
            assert!(matches!(classify_enroll(r, true), Error));
        }
        assert!(matches!(classify_enroll(E_STAGE, false), Stage));
        assert!(matches!(
            classify_enroll("enroll-disconnected", true),
            Error
        ));
        assert!(matches!(
            classify_enroll("enroll-unknown-error", true),
            Error
        ));
        assert!(matches!(classify_enroll("bananas", true), Error));
    }

    /// Compile check on the owned object path treatment the real
    /// backend relies on.
    #[test]
    fn object_paths_convert() {
        let p = ObjectPath::try_from(DEVICE).unwrap();
        assert_eq!(p.as_str(), DEVICE);
    }
}
