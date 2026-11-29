//! Talking to the vision worker, and keeping it alive.
//!
//! The worker owns the camera and runs unprivileged. It returns query
//! embeddings and liveness cues. It never receives templates, and its
//! answer is evidence, not a decision.

use crate::supervisor::Supervisor;
use anyhow::{anyhow, Context, Result};
use base64::Engine as _;
use serde::Deserialize;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration};

#[derive(Debug, Deserialize, Default, Clone)]
pub struct Liveness {
    #[serde(default)]
    pub deny: Vec<String>,
    #[serde(default)]
    pub confirm: Vec<String>,
    #[serde(default)]
    pub attention_ok: bool,
    // The raw similarity figure is deliberately never read here: audit
    // records events, never scores (see audit.rs). Kept because the
    // worker sends it and future tuning may want it.
    #[allow(dead_code)]
    #[serde(default)]
    pub score: f32,
    // Measured liveness diagnostics from the worker, e.g.
    // moire_score / moire_threshold / moire_window for audit. These are
    // *measurements*, never biometric templates: they describe the cue,
    // not the face, so carrying them into the audit is privacy-safe.
    #[serde(default)]
    pub notes: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Deserialize, Default)]
pub struct DoneStats {
    #[serde(default)]
    pub usable: u64,
}

/// What the worker reports it can actually do on this machine.
///
/// Every optional feature carries a `*_reason`. That is the whole point:
/// a liveness backend that failed to load used to be swallowed into a
/// bare `false`, so a build shipped with blink, parallax and the
/// attention check silently inert while every test still passed. The
/// reason travels to `Diagnostics` and from there into the app, so the
/// UI can say "reduced" instead of implying a check that never ran.
#[derive(Debug, Deserialize, Default, Clone)]
pub struct Capabilities {
    #[serde(default)]
    pub mesh: bool,
    /// Which landmark backend is live: "mediapipe_tasks",
    /// "mediapipe_solutions" or "none".
    #[serde(default)]
    pub landmarks: String,
    #[serde(default)]
    pub landmarks_reason: String,
    #[serde(default)]
    pub antispoof: bool,
    #[serde(default)]
    pub antispoof_reason: String,
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub embedding_dim: u32,
    #[serde(default)]
    pub ir: bool,
    #[serde(default)]
    pub accel: AccelInfo,
}

#[derive(Debug, Deserialize, Default, Clone)]
pub struct AccelInfo {
    /// Providers actually in use, read back from the live session rather
    /// than from what was requested.
    #[serde(default)]
    pub providers: Vec<String>,
    #[serde(default)]
    pub cpu_count: u32,
    #[serde(default)]
    pub threads: u32,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub arch: String,
    /// Set when the worker could not prove an accelerator and is
    /// reporting what onnxruntime merely listed.
    #[serde(default)]
    pub unverified: bool,
}

impl AccelInfo {
    /// Human-readable "what am I actually running on" line.
    pub fn summary(&self) -> String {
        let ep = if self.providers.is_empty() {
            "unknown".to_string()
        } else {
            self.providers.join("+")
        };
        if self.cpu_count == 0 {
            return ep;
        }
        format!(
            "{ep} · {} CPU threads, {}/session",
            self.cpu_count, self.threads
        )
    }
}

impl Capabilities {
    /// One-line verdict for `faceid-nim status` and the app.
    pub fn liveness_summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        parts.push(if self.mesh {
            format!("landmarks: {}", non_empty(&self.landmarks, "available"))
        } else {
            format!(
                "landmarks: unavailable ({})",
                first_line(&self.landmarks_reason)
            )
        });
        parts.push(if self.antispoof {
            "ML anti-spoof: active".to_string()
        } else {
            format!(
                "ML anti-spoof: unavailable ({})",
                first_line(&self.antispoof_reason)
            )
        });
        parts.join(" · ")
    }
}

fn non_empty(s: &str, fallback: &str) -> String {
    if s.trim().is_empty() || s == "none" {
        fallback.to_string()
    } else {
        s.to_string()
    }
}

/// Keep a diagnostic to one line: it is shown in a UI list and appended
/// to a single-line log, and a multi-line model traceback would break
/// both.
fn first_line(s: &str) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        "no reason reported".to_string()
    } else {
        line.to_string()
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "ev")]
enum Event {
    #[serde(rename = "face_found")]
    FaceFound,
    #[serde(rename = "progress")]
    Progress { p: f32 },
    #[serde(rename = "challenge")]
    Challenge { prompt: String },
    #[serde(rename = "done")]
    Done {
        embeddings: Vec<Vec<f32>>,
        #[serde(default)]
        model_id: String,
        #[serde(default)]
        liveness: Liveness,
        #[serde(default)]
        stats: Option<DoneStats>,
        /// Recognition spectrum the worker resolved ("rgb"/"ir").
        /// Empty/absent = legacy: match against all templates.
        #[serde(default)]
        spectrum: String,
        /// Measured room light behind an auto-mode decision, 0-255.
        /// Absent for a fixed rgb/ir mode, or when the measurement failed.
        /// Carried into the audit so a miscalibrated brightness gate is
        /// visible after the fact rather than a mystery.
        #[serde(default)]
        luma: Option<f32>,
    },
    #[serde(rename = "error")]
    Error { reason: String },
    #[serde(rename = "capabilities")]
    Capabilities {
        #[allow(dead_code)]
        #[serde(default)]
        model_id: String,
        #[allow(dead_code)]
        #[serde(default)]
        mesh: bool,
    },
    #[serde(rename = "pong")]
    Pong,
    #[serde(rename = "preview")]
    Preview { jpeg: String },
    #[serde(rename = "pose_status")]
    PoseStatus {
        // Pose guidance strings for the enrollment UI. The daemon
        // forwards status + reason verbatim; turning a reason like
        // "face too small" into a copy line ("Move closer") is the
        // app's business.
        #[serde(default)]
        status: String,
        #[serde(default)]
        reason: String,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone)]
pub enum Progress {
    FaceFound,
    Value(f32),
    Challenge(String),
}

pub struct ScanEvidence {
    pub embeddings: Vec<Vec<f32>>,
    pub model_id: String,
    pub liveness: Liveness,
    /// Usable (quality-passing) frames, from the worker's done stats.
    pub usable: u64,
    /// Resolved recognition spectrum ("rgb"/"ir"/""). Empty matches all.
    pub spectrum: String,
    /// Room light behind an auto-mode decision, 0-255, if the worker
    /// measured one. None for a fixed rgb/ir mode, or on a failed
    /// measurement. Goes into the audit so "it picked the wrong sensor"
    /// is answerable after the fact.
    pub luma: Option<f32>,
}

pub struct Worker {
    socket: PathBuf,
    supervisor: Option<Arc<Supervisor>>,
}

impl Worker {
    /// Direct-socket constructor. Production always uses
    /// [`Worker::with_supervisor`]; this remains for tests and for the
    /// legacy dev socket path exercised by unit tests.
    #[cfg(test)]
    pub fn new(socket: PathBuf) -> Self {
        Self {
            socket,
            supervisor: None,
        }
    }

    pub fn with_supervisor(socket: PathBuf, supervisor: Arc<Supervisor>) -> Self {
        Self {
            socket,
            supervisor: Some(supervisor),
        }
    }

    /// Run one scan. Progress events are forwarded to `tx` so the
    /// animation can follow along; the animation never gets more than
    /// a state name and a number. When `preview_tx` is given, the
    /// worker is asked to stream enrollment preview frames, which are
    /// decoded and forwarded as raw JPEG bytes. When `guide_tx` is
    /// given, pose_status lines (status + human reason) are forwarded
    /// so the app can render alignment guidance.
    #[allow(clippy::too_many_arguments)]
    pub async fn scan(
        &self,
        id: &str,
        mode: &str,
        strict: &str,
        timeout_ms: u64,
        challenge: bool,
        tx: Option<mpsc::Sender<Progress>>,
        preview_tx: Option<mpsc::Sender<Vec<u8>>>,
        ir_device: Option<String>,
        guide_tx: Option<mpsc::Sender<(String, String)>>,
        device: Option<String>,
    ) -> Result<ScanEvidence> {
        self.scan_with_deadline(
            id, mode, strict, timeout_ms, challenge, tx, preview_tx, ir_device, guide_tx, device,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn scan_with_deadline(
        &self,
        id: &str,
        mode: &str,
        strict: &str,
        timeout_ms: u64,
        challenge: bool,
        tx: Option<mpsc::Sender<Progress>>,
        preview_tx: Option<mpsc::Sender<Vec<u8>>>,
        ir_device: Option<String>,
        guide_tx: Option<mpsc::Sender<(String, String)>>,
        device: Option<String>,
        deadline: Option<Instant>,
    ) -> Result<ScanEvidence> {
        match &self.supervisor {
            Some(sup) => {
                let fallback = Duration::from_millis(timeout_ms.saturating_add(3000));
                sup.run(deadline, fallback, move |stream| {
                    Self::scan_stream(
                        stream, id, mode, strict, timeout_ms, challenge, tx, preview_tx, ir_device,
                        guide_tx, device,
                    )
                })
                .await
            }
            None => {
                let stream = UnixStream::connect(&self.socket)
                    .await
                    .with_context(|| format!("connect worker at {}", self.socket.display()))?;
                Self::scan_stream(
                    stream, id, mode, strict, timeout_ms, challenge, tx, preview_tx, ir_device,
                    guide_tx, device,
                )
                .await
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn scan_stream(
        mut stream: UnixStream,
        id: &str,
        mode: &str,
        strict: &str,
        timeout_ms: u64,
        challenge: bool,
        tx: Option<mpsc::Sender<Progress>>,
        preview_tx: Option<mpsc::Sender<Vec<u8>>>,
        ir_device: Option<String>,
        guide_tx: Option<mpsc::Sender<(String, String)>>,
        device: Option<String>,
    ) -> Result<ScanEvidence> {
        let mut req = serde_json::json!({
            "op": "scan", "id": id, "mode": mode,
            "timeout_ms": timeout_ms, "strict": strict, "challenge": challenge,
            "preview": preview_tx.is_some(),
        });
        if let Some(dev) = ir_device {
            req["ir_device"] = dev.into();
        }
        if let Some(dev) = device {
            req["device"] = dev.into();
        }
        stream.write_all(format!("{req}\n").as_bytes()).await?;
        stream.flush().await?;

        let (rd, _wr) = stream.into_split();
        let mut lines = BufReader::new(rd).lines();
        // Generous slack over the worker's own timeout, so a hung
        // worker cannot hang the PAM stack indefinitely. The supervisor
        // also enforces RuntimeMaxUSec, so this is only the read-side
        // watchdog for the direct/dev socket.
        let budget = Duration::from_millis(timeout_ms.saturating_add(3000));

        loop {
            let line = match timeout(budget, lines.next_line()).await {
                Err(_) => return Err(anyhow!("worker timed out")),
                Ok(Ok(Some(l))) => l,
                Ok(Ok(None)) => return Err(anyhow!("worker closed the connection")),
                Ok(Err(e)) => return Err(anyhow!("worker read error: {e}")),
            };
            let ev: Event = match serde_json::from_str(&line) {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!("unparsable worker line: {e}");
                    continue;
                }
            };
            match ev {
                Event::FaceFound => {
                    if let Some(t) = &tx {
                        let _ = t.send(Progress::FaceFound).await;
                    }
                }
                Event::Progress { p } => {
                    if let Some(t) = &tx {
                        let _ = t.send(Progress::Value(p)).await;
                    }
                }
                Event::Challenge { prompt } => {
                    if let Some(t) = &tx {
                        let _ = t.send(Progress::Challenge(prompt)).await;
                    }
                }
                Event::Done {
                    embeddings,
                    model_id,
                    liveness,
                    stats,
                    spectrum,
                    luma,
                } => {
                    // H2: validate at daemon ingress. Malformed or
                    // adversarial evidence is rejected before matching —
                    // never normalized into an accepted sample.
                    validate_scan_evidence(&embeddings, &liveness, &spectrum, luma)?;
                    let usable = match stats {
                        Some(s) => s.usable,
                        // Legacy/test workers omit stats. Their explicit
                        // embeddings are the usable evidence.
                        None => embeddings.len() as u64,
                    };
                    if usable == 0 {
                        return Err(anyhow!("worker returned no usable frames"));
                    }
                    return Ok(ScanEvidence {
                        embeddings,
                        model_id,
                        liveness,
                        usable,
                        spectrum,
                        luma,
                    });
                }
                Event::Error { reason } => return Err(anyhow!("worker: {reason}")),
                Event::Preview { jpeg } => {
                    if let Some(t) = &preview_tx {
                        // Best-effort: a preview decode failure must not
                        // fail the scan, and a dropped pipe just means
                        // the app stopped reading.
                        use base64::engine::general_purpose::STANDARD as B64;
                        if let Ok(bytes) = B64.decode(jpeg) {
                            let _ = t.send(bytes).await;
                        }
                    }
                }
                Event::PoseStatus { status, reason } => {
                    if let Some(t) = &guide_tx {
                        let _ = t.send((status, reason)).await;
                    }
                }
                _ => {}
            }
        }
    }

    pub async fn ping(&self) -> bool {
        if self.supervisor.is_some() {
            return self.capabilities().await.is_ok();
        }
        let Ok(mut s) = UnixStream::connect(&self.socket).await else {
            return false;
        };
        if s.write_all(b"{\"op\":\"ping\",\"id\":\"p\"}\n")
            .await
            .is_err()
        {
            return false;
        }
        let (rd, _w) = s.into_split();
        let mut lines = BufReader::new(rd).lines();
        matches!(
            timeout(Duration::from_millis(800), lines.next_line()).await,
            Ok(Ok(Some(_)))
        )
    }

    /// Reachability plus capabilities for Diagnostics. With a transient
    /// supervisor this is one probe, not a ping followed by a second
    /// worker launch.
    pub async fn probe(&self) -> (bool, Option<Capabilities>) {
        if self.supervisor.is_none() {
            let up = self.ping().await;
            let caps = if up {
                self.capabilities().await.ok()
            } else {
                None
            };
            return (up, caps);
        }
        match self.capabilities().await {
            Ok(c) => (true, Some(c)),
            Err(_) => (false, None),
        }
    }

    /// Ask the worker what it can actually do here.
    ///
    /// This is also the daemon's only positive evidence that the models
    /// loaded: `build_engine` resolves the detector and the recognizer
    /// before the worker ever binds its socket, so a worker that answers
    /// at all is a worker whose recognition models are present and
    /// checksum-verified. That is what `models_ready` in Diagnostics
    /// reports, and it is deliberately conservative -- no reply means
    /// "not known to be ready", never an optimistic guess.
    pub async fn capabilities(&self) -> Result<Capabilities> {
        match &self.supervisor {
            Some(sup) => {
                sup.run(None, Duration::from_secs(20), Self::capabilities_stream)
                    .await
            }
            None => {
                let s = UnixStream::connect(&self.socket)
                    .await
                    .with_context(|| format!("connect worker at {}", self.socket.display()))?;
                Self::capabilities_stream(s).await
            }
        }
    }

    async fn capabilities_stream(mut s: UnixStream) -> Result<Capabilities> {
        s.write_all(b"{\"op\":\"capabilities\",\"id\":\"c\"}\n")
            .await?;
        s.flush().await?;

        let (rd, _w) = s.into_split();
        let mut lines = BufReader::new(rd).lines();
        // Generous relative to a local socket: the reply is already
        // computed, but a loaded machine can take a moment to schedule it.
        let deadline = Duration::from_millis(3000);
        while let Ok(Ok(Some(line))) = timeout(deadline, lines.next_line()).await {
            let Ok(ev) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if ev.get("ev").and_then(|v| v.as_str()) != Some("capabilities") {
                continue;
            }
            return Ok(serde_json::from_value(ev).unwrap_or_default());
        }
        Err(anyhow!("worker did not report capabilities"))
    }
}

/// H2: validate worker evidence at daemon ingress.
///
/// Rejects malformed dimensions, non-finite values, invalid norms,
/// excessive embedding counts, and malformed liveness values before
/// matching. Never normalizes: a malformed sample is an error, not a
/// match candidate.
pub(crate) fn validate_scan_evidence(
    embeddings: &[Vec<f32>],
    liveness: &Liveness,
    spectrum: &str,
    luma: Option<f32>,
) -> Result<()> {
    const MAX_EMBEDDINGS: usize = 64;
    const MAX_DIM: usize = 2048;
    if embeddings.is_empty() || embeddings.len() > MAX_EMBEDDINGS {
        return Err(anyhow!(
            "worker sent {} embeddings (allowed 1..={})",
            embeddings.len(),
            MAX_EMBEDDINGS
        ));
    }
    let dim = embeddings[0].len();
    if dim == 0 || dim > MAX_DIM {
        return Err(anyhow!("worker embedding dim {dim} out of range"));
    }
    for (i, e) in embeddings.iter().enumerate() {
        if e.len() != dim {
            return Err(anyhow!(
                "worker embedding {i} dim {} != first dim {dim}",
                e.len()
            ));
        }
        let mut norm_sq = 0.0f64;
        for v in e.iter() {
            if !v.is_finite() {
                return Err(anyhow!("worker embedding {i} has non-finite value"));
            }
            norm_sq += f64::from(*v) * f64::from(*v);
        }
        // Degenerate (all-zero) or explosive vectors carry no identity
        // information; matching them would be guessing.
        if !(1e-12 < norm_sq && norm_sq < 1e12) {
            return Err(anyhow!("worker embedding {i} has invalid norm"));
        }
    }
    for cue in liveness.deny.iter().chain(liveness.confirm.iter()) {
        if cue.is_empty() || cue.len() > 64 {
            return Err(anyhow!("malformed liveness cue"));
        }
        if !cue
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(anyhow!("malformed liveness cue"));
        }
    }
    if !liveness.score.is_finite() {
        return Err(anyhow!("malformed liveness score"));
    }
    match spectrum {
        "" | "rgb" | "ir" | "unknown" => {}
        _ => return Err(anyhow!("malformed spectrum")),
    }
    if let Some(l) = luma {
        if !l.is_finite() || !(0.0..=255.0).contains(&l) {
            return Err(anyhow!("malformed luma"));
        }
    }
    Ok(())
}
/// Supervise the worker process, restarting it with backoff.
///
/// A crashed worker must degrade to "password only", never to "any
/// face works", so callers treat an unreachable worker as
/// PAM_AUTHINFO_UNAVAIL. Not wired into `main` because the packaged
/// deployment restarts the worker from its systemd unit instead; kept
/// for dev runs and as the documented fallback.
#[allow(dead_code)]
pub async fn supervise(cmd: Vec<String>) {
    let mut backoff = Duration::from_millis(500);
    loop {
        let mut c = tokio::process::Command::new(&cmd[0]);
        c.args(&cmd[1..]).stdin(Stdio::null());
        match c.spawn() {
            Ok(mut child) => {
                backoff = Duration::from_millis(500);
                let status = child.wait().await;
                tracing::warn!("vision worker exited: {status:?}");
            }
            Err(e) => tracing::error!("cannot spawn vision worker: {e}"),
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live() -> Liveness {
        Liveness::default()
    }

    fn good_embeddings() -> Vec<Vec<f32>> {
        vec![vec![0.5, -0.25, 0.75, 0.1]]
    }

    #[test]
    fn accepts_well_formed_evidence() {
        assert!(validate_scan_evidence(&good_embeddings(), &live(), "rgb", Some(120.0)).is_ok());
        assert!(validate_scan_evidence(&good_embeddings(), &live(), "", None).is_ok());
        assert!(validate_scan_evidence(&good_embeddings(), &live(), "unknown", None).is_ok());
    }

    #[test]
    fn rejects_empty_and_excessive_counts() {
        assert!(validate_scan_evidence(&[], &live(), "", None).is_err());
        let many = vec![vec![0.5f32; 4]; 65];
        assert!(validate_scan_evidence(&many, &live(), "", None).is_err());
    }

    #[test]
    fn rejects_bad_dimensions() {
        assert!(validate_scan_evidence(&[vec![]], &live(), "", None).is_err());
        let wide = vec![vec![0.1f32; 2049]];
        assert!(validate_scan_evidence(&wide, &live(), "", None).is_err());
        let ragged = vec![vec![0.5f32; 4], vec![0.5f32; 3]];
        assert!(validate_scan_evidence(&ragged, &live(), "", None).is_err());
    }

    #[test]
    fn rejects_non_finite_and_degenerate_norms() {
        assert!(validate_scan_evidence(&[vec![f32::NAN, 0.1]], &live(), "", None).is_err());
        assert!(validate_scan_evidence(&[vec![f32::INFINITY, 0.1]], &live(), "", None).is_err());
        assert!(validate_scan_evidence(&[vec![0.0, 0.0]], &live(), "", None).is_err());
    }

    #[test]
    fn rejects_malformed_liveness_spectrum_luma() {
        let mut bad = live();
        bad.deny = vec!["ok cue".into()];
        assert!(validate_scan_evidence(&good_embeddings(), &bad, "", None).is_err());
        let mut bad = live();
        bad.score = f32::NAN;
        assert!(validate_scan_evidence(&good_embeddings(), &bad, "", None).is_err());
        assert!(validate_scan_evidence(&good_embeddings(), &live(), "xray", None).is_err());
        assert!(validate_scan_evidence(&good_embeddings(), &live(), "", Some(999.0)).is_err());
        assert!(validate_scan_evidence(&good_embeddings(), &live(), "", Some(f32::NAN)).is_err());
    }
}
