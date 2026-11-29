//! org.faceidnim.Fingerprint1 -- the app's fingerprint management API.
//!
//! The settings app must NOT drive fprintd directly: a random local
//! process could otherwise claim the reader, enroll its own print, or
//! delete the user's prints without any polkit decision. Every mutating
//! method here goes through the same polkit actions enrollment already
//! uses, and the caller's uid is resolved from the bus -- never trusted
//! from an argument.
//!
//! This is display/management only. Unlock still goes through the
//! privileged Engine and its DynFprint client; nothing here can make an
//! authentication decision.

use crate::authz;
use crate::fingerprint::{
    is_known_finger, DynFprint, EnrollOutcome, EnrollProgress, FprintError, Verdict,
};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot, Mutex};
use zbus::{interface, object_server::SignalContext, Connection};

const ENROLL_WINDOW: std::time::Duration = std::time::Duration::from_secs(30);
const VERIFY_WINDOW: std::time::Duration = std::time::Duration::from_secs(10);

pub struct Fingerprint1 {
    fprint: Arc<dyn DynFprint>,
    conn: Connection,
    counter: Mutex<u64>,
}

impl Fingerprint1 {
    pub fn new(fprint: Arc<dyn DynFprint>, conn: Connection) -> Self {
        Self {
            fprint,
            conn,
            counter: Mutex::new(0),
        }
    }

    async fn caller_uid(&self, hdr: &zbus::message::Header<'_>) -> zbus::fdo::Result<u32> {
        let sender = hdr
            .sender()
            .ok_or_else(|| zbus::fdo::Error::AccessDenied("no sender".into()))?;
        let proxy = zbus::fdo::DBusProxy::new(&self.conn)
            .await
            .map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        proxy.get_connection_unix_user(sender.clone().into()).await
    }

    async fn next_session(&self) -> String {
        let mut c = self.counter.lock().await;
        *c += 1;
        format!("fp{}", *c)
    }

    fn enroll_label(outcome: &EnrollOutcome) -> (&'static str, String) {
        match outcome {
            EnrollOutcome::Completed => ("completed", String::new()),
            EnrollOutcome::Duplicate => ("duplicate", "Already enrolled".into()),
            EnrollOutcome::DataFull => ("data_full", "Reader storage is full".into()),
            EnrollOutcome::Failed(s) => ("failed", s.clone()),
            EnrollOutcome::Unavailable(e) => ("unavailable", e.to_string()),
            EnrollOutcome::Timeout => ("timeout", "Reader timed out".into()),
            EnrollOutcome::Cancelled => ("cancelled", "Cancelled".into()),
            EnrollOutcome::Error(s) => ("error", s.clone()),
        }
    }

    fn verdict_label(v: &Verdict) -> (&'static str, String) {
        match v {
            Verdict::Match(f) => ("match", f.clone()),
            Verdict::NoMatch => ("no_match", String::new()),
            Verdict::Unavailable(e) => ("unavailable", e.to_string()),
            Verdict::Timeout => ("timeout", String::new()),
            Verdict::Cancelled => ("cancelled", String::new()),
            Verdict::Error(s) => ("error", s.clone()),
        }
    }
}

#[interface(name = "org.faceidnim.Fingerprint1")]
impl Fingerprint1 {
    /// Reader presence, enrolled fingers and stage count for the calling
    /// user. Gated on ACTION_TEST: the local active session may read its
    /// own biometric metadata without a password, remote sessions may not.
    async fn get_state(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        authz::require_polkit(&self.conn, &hdr, authz::ACTION_TEST).await?;
        let uid = self.caller_uid(&hdr).await?;
        let Ok(Some(user)) = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid)) else {
            return Err(zbus::fdo::Error::Failed("cannot resolve caller".into()));
        };
        let reader = self.fprint.reader_present().await;
        let enrolled = self
            .fprint
            .enrolled_probe(&user.name)
            .await
            .unwrap_or_default();
        Ok(serde_json::json!({
            "reader": reader,
            "enrolled": enrolled,
            "stages": 5,
        })
        .to_string())
    }

    /// Enroll one finger, relaying stage progress on EnrollProgress.
    /// ACTION_ENROLL is auth_self: someone at an already-unlocked laptop
    /// cannot add their own print to your account without your password.
    async fn enroll_finger(
        &self,
        finger: String,
        #[zbus(signal_context)] ctxt: SignalContext<'_>,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        if !is_known_finger(&finger) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "unknown finger name: {finger}"
            )));
        }
        authz::require_polkit(&self.conn, &hdr, authz::ACTION_ENROLL).await?;
        let uid = self.caller_uid(&hdr).await?;
        let Ok(Some(user)) = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid)) else {
            return Err(zbus::fdo::Error::Failed("cannot resolve caller".into()));
        };

        let session = self.next_session().await;
        let (ptx, mut prx) = mpsc::channel::<EnrollProgress>(8);
        let ctxt_owned = ctxt.to_owned();
        let sess = session.clone();
        let fng = finger.clone();
        let pump = tokio::spawn(async move {
            while let Some(p) = prx.recv().await {
                let _ = Self::enroll_progress(
                    &ctxt_owned,
                    &sess,
                    &fng,
                    p.stage,
                    p.stages,
                    &p.last_result,
                )
                .await;
            }
        });

        let (_cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        drop(_cancel_tx); // no UI withdrawal; the 30 s window is the bound
        let outcome = self
            .fprint
            .enroll_boxed(
                &user.name,
                &finger,
                ENROLL_WINDOW,
                &mut cancel_rx,
                Some(&ptx),
            )
            .await;
        drop(ptx);
        pump.await.ok();
        let (result, message) = Self::enroll_label(&outcome);
        Ok(serde_json::json!({ "result": result, "message": message }).to_string())
    }

    /// Delete one of the caller's enrolled prints. ACTION_DELETE is
    /// auth_self -- wiping your own biometric data needs your password.
    async fn delete_finger(
        &self,
        finger: String,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<bool> {
        if !is_known_finger(&finger) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "unknown finger name: {finger}"
            )));
        }
        authz::require_polkit(&self.conn, &hdr, authz::ACTION_DELETE).await?;
        let uid = self.caller_uid(&hdr).await?;
        let Ok(Some(user)) = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid)) else {
            return Err(zbus::fdo::Error::Failed("cannot resolve caller".into()));
        };
        match self.fprint.delete_finger_boxed(&user.name, &finger).await {
            Ok(()) => Ok(true),
            Err(FprintError::NoDevice | FprintError::NoService) => Ok(false),
            Err(e) => Err(zbus::fdo::Error::Failed(e.to_string())),
        }
    }

    /// One-shot verify for the "Test" button. ACTION_TEST is promptless
    /// for the active local session and denied for remote/inactive ones:
    /// it opens the reader but changes no authentication state.
    async fn verify_finger(
        &self,
        finger: String,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<String> {
        if !is_known_finger(&finger) {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "unknown finger name: {finger}"
            )));
        }
        authz::require_polkit(&self.conn, &hdr, authz::ACTION_TEST).await?;
        let uid = self.caller_uid(&hdr).await?;
        let Ok(Some(user)) = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid)) else {
            return Err(zbus::fdo::Error::Failed("cannot resolve caller".into()));
        };
        let fingers = vec![finger];
        let (_cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        drop(_cancel_tx);
        let verdict = self
            .fprint
            .verify_boxed(&user.name, &fingers, VERIFY_WINDOW, &mut cancel_rx)
            .await;
        let (result, detail) = Self::verdict_label(&verdict);
        Ok(serde_json::json!({ "result": result, "detail": detail }).to_string())
    }

    #[zbus(signal)]
    pub async fn enroll_progress(
        ctxt: &SignalContext<'_>,
        session: &str,
        finger: &str,
        stage: u32,
        stages: u32,
        last_result: &str,
    ) -> zbus::Result<()>;
}
