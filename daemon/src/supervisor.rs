//! Per-scan vision-worker supervisor.
//!
//! The worker holds the camera and runs ML code; it must never run with
//! the daemon's privileges. Instead of forking and dropping privileges
//! in `pre_exec` (which deadlocks on the CLOEXEC handshake), every scan
//! asks systemd for a one-shot transient service. Systemd drops groups
//! and uid before exec, applies the sandbox, and guarantees that a
//! worker cannot outlive `RuntimeMaxUSec` even if this whole daemon
//! crashes.
//!
//! The invariants that matter:
//!   * one worker at a time (`LEASE`), held through CONFIRMED
//!     termination, never released on a timeout alone;
//!   * `RefUnit` immediately after StartTransientUnit, with the unit
//!     kept alive by RemainAfterExit so a fast exit cannot race GC;
//!   * a private socket per scan, so a stale worker can never answer
//!     the next request;
//!   * peer credentials + pidfd + MainPID + cgroup emptiness are all
//!     checked before evidence is trusted or the lease is released.

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UnixStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use zbus::zvariant::{OwnedObjectPath, Value};

const CLEANUP_ALLOWANCE: Duration = Duration::from_secs(3);
const START_ALLOWANCE: Duration = Duration::from_secs(30);
#[cfg(not(test))]
const STOP_GRACE: Duration = Duration::from_millis(1_500);
#[cfg(test)]
const STOP_GRACE: Duration = Duration::from_millis(80);
const CONFIRM_INTERVAL: Duration = Duration::from_millis(25);
const CONFIRM_POLLS: usize = 3;
const LEASE_RETRY: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    /// Command prefix; the unique `--socket <path>` and the model
    /// arguments are appended by `Supervisor::exec_for`.
    pub exec_prefix: Vec<String>,
    /// Extra arguments appended after `--socket <path>`.
    pub exec_suffix: Vec<String>,
    /// The packaged worker socket. Its directory is where per-scan
    /// sockets are created.
    pub worker_socket: PathBuf,
    pub user: String,
    pub group: String,
    pub supplementary_groups: Vec<String>,
    pub read_write_paths: Vec<String>,
    pub read_only_paths: Vec<String>,
}

impl SupervisorConfig {
    /// The packaged layout, with env overrides for development. The
    /// device/mode/strictness stay per-request; only the interpreter and
    /// model locations are fixed here.
    pub fn packaged(worker_socket: PathBuf) -> Self {
        let python = std::env::var("FACEID_VISION_PYTHON")
            .unwrap_or_else(|_| "/usr/libexec/faceid-nim/venv/bin/python3".to_string());
        let model_dir = std::env::var("FACEID_MODEL_DIR")
            .unwrap_or_else(|_| "/var/lib/faceid-nim/models".into());
        let manifest = std::env::var("FACEID_MANIFEST")
            .unwrap_or_else(|_| "/usr/share/faceid-nim/models/manifest.toml".into());
        Self {
            exec_prefix: vec![
                python,
                "-m".into(),
                "faceid_vision".into(),
                "--once".into(),
                "--socket".into(),
            ],
            exec_suffix: vec![
                "--model-dir".into(),
                model_dir,
                "--manifest".into(),
                manifest,
            ],
            worker_socket,
            user: "faceid".into(),
            group: "faceid".into(),
            supplementary_groups: vec!["video".into()],
            read_write_paths: vec!["/run/faceid-nim/worker".into()],
            read_only_paths: vec![
                "/var/lib/faceid-nim/models".into(),
                "/usr/share/faceid-nim/models".into(),
            ],
        }
    }
}

#[derive(Debug, Clone)]
pub struct UnitSpec {
    pub unit: String,
    pub exec: Vec<String>,
    pub runtime: Duration,
}

#[derive(Debug, Clone, Default)]
pub struct CgroupState {
    pub exists: bool,
    pub populated: u64,
    pub procs: usize,
}

pub struct WorkerConn {
    pub stream: UnixStream,
    /// Held for the lifetime of the worker; readable once it exits.
    pub pidfd: Option<OwnedFd>,
}

#[async_trait]
pub trait JobWatch: Send {
    async fn wait_job(&mut self, unit: &str, deadline: Instant) -> Result<String>;
}

#[async_trait]
pub trait SystemdBackend: Send + Sync {
    async fn subscribe(&self) -> Result<Box<dyn JobWatch>>;
    async fn exists(&self, unit: &str) -> Result<bool>;
    async fn start(&self, spec: &UnitSpec) -> Result<()>;
    async fn ref_unit(&self, unit: &str) -> Result<()>;
    async fn unref_unit(&self, unit: &str) -> Result<()>;
    async fn kill(&self, unit: &str, whom: &str, signal: i32) -> Result<()>;
    async fn stop(&self, unit: &str) -> Result<()>;
    async fn reset_failed(&self, unit: &str) -> Result<()>;
    async fn processes(&self, unit: &str) -> Result<Vec<(String, u32, String)>>;
    async fn main_pid(&self, unit: &str) -> Result<u32>;
    async fn exec_main_status(&self, unit: &str) -> Result<i32>;
    async fn active_state(&self, unit: &str) -> Result<String>;
    async fn cgroup_state(&self, unit: &str) -> Result<CgroupState>;
    async fn list_units(&self) -> Result<Vec<String>>;
}

#[async_trait]
pub trait Connector: Send + Sync {
    async fn connect(
        &self,
        unit: &str,
        socket: &Path,
        expected_uid: u32,
        backend: &dyn SystemdBackend,
        deadline: Instant,
    ) -> Result<WorkerConn>;
}

pub struct Supervisor {
    backend: Arc<dyn SystemdBackend>,
    connector: Arc<dyn Connector>,
    cfg: Arc<SupervisorConfig>,
    lease: Arc<Semaphore>,
    sequence: AtomicU64,
}

/// Held across the handler. If the request future is cancelled (the PAM
/// deadline, a caller drop), `Drop` spawns a reaper that owns the permit
/// and keeps refusing new scans until termination is confirmed.
struct SessionGuard {
    backend: Arc<dyn SystemdBackend>,
    unit: String,
    socket: PathBuf,
    pidfd: Option<OwnedFd>,
    permit: Option<OwnedSemaphorePermit>,
    armed: bool,
}

impl Supervisor {
    pub fn new(
        backend: Arc<dyn SystemdBackend>,
        connector: Arc<dyn Connector>,
        cfg: SupervisorConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            backend,
            connector,
            cfg: Arc::new(cfg),
            lease: Arc::new(Semaphore::new(1)),
            sequence: AtomicU64::new(0),
        })
    }

    /// Run `f` on a fresh worker connection, then wait for confirmed
    /// termination before returning. `f` sees only the socket.
    pub async fn run<F, Fut, T>(
        &self,
        deadline: Option<Instant>,
        fallback: Duration,
        f: F,
    ) -> Result<T>
    where
        F: FnOnce(UnixStream) -> Fut + Send,
        Fut: std::future::Future<Output = Result<T>> + Send,
        T: Send,
    {
        let permit = self.acquire(deadline, fallback).await?;
        let expected_uid = uid_for(&self.cfg.user)?;
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let unit = format!("faceid-worker-{}-{}.service", std::process::id(), sequence);
        let socket = unique_socket(&self.cfg.worker_socket, &unit);
        let exec = self.exec_for(&socket);
        let runtime = runtime_for(deadline, fallback);
        let start_by = connect_deadline(deadline, fallback);

        let mut watch = match self.backend.subscribe().await {
            Ok(w) => w,
            Err(e) => return Err(e.context("subscribe to systemd job events")),
        };

        // Arm the guard BEFORE StartTransientUnit: if this future is
        // cancelled mid-call the unit may still have been created, and
        // the reaper must own the lease until it is gone.
        let mut guard = SessionGuard {
            backend: self.backend.clone(),
            unit: unit.clone(),
            socket: socket.clone(),
            pidfd: None,
            permit: Some(permit),
            armed: true,
        };

        if let Err(e) = self
            .backend
            .start(&UnitSpec {
                unit: unit.clone(),
                exec,
                runtime,
            })
            .await
        {
            let _ = guard.shutdown().await;
            return Err(e.context("start transient vision worker"));
        }

        // RefUnit MUST come before the job can finish and the unit can
        // be collected. RemainAfterExit keeps it around during this
        // tiny window; retry covers the gap between start returning and
        // the unit becoming visible.
        if let Err(e) = self.ref_with_retry(&unit, start_by).await {
            let _ = guard.shutdown().await;
            return Err(e.context("reference transient vision worker"));
        }

        let job = match watch.wait_job(&unit, start_by).await {
            Ok(j) => j,
            Err(e) => {
                let _ = guard.shutdown().await;
                return Err(e.context("wait for vision worker start"));
            }
        };
        if job != "done" {
            let _ = guard.shutdown().await;
            return Err(anyhow!("vision worker start job finished as {job}"));
        }

        let conn = match self
            .connector
            .connect(
                &unit,
                &socket,
                expected_uid,
                self.backend.as_ref(),
                start_by,
            )
            .await
        {
            Ok(c) => c,
            Err(e) => {
                let _ = guard.shutdown().await;
                return Err(e);
            }
        };

        guard.pidfd = conn.pidfd;
        let result = f(conn.stream).await;
        guard.finish(result).await
    }

    /// Kill leftovers from a previous daemon before serving. A stale
    /// worker may still own the camera; it must be gone before the next
    /// scan can succeed.
    ///
    /// Fail closed: if the unit list cannot be read, or a stale worker
    /// cannot be *confirmed* gone, this returns an error. The daemon
    /// must then refuse to serve (no D-Bus name, no auth socket) rather
    /// than race a leftover worker for the camera; PAM falls back to the
    /// password.
    pub async fn sweep(&self) -> Result<()> {
        let units = self
            .backend
            .list_units()
            .await
            .context("list units during startup recovery")?;
        for unit in units {
            if unit == "faceid-vision.service" {
                // Legacy persistent worker: stop it rather than let
                // it race the private per-scan socket/camera.
                tracing::warn!("stopping legacy persistent vision worker");
                self.backend
                    .stop(&unit)
                    .await
                    .with_context(|| format!("stop legacy worker {unit}"))?;
                continue;
            }
            if !unit.starts_with("faceid-worker-") {
                continue;
            }
            tracing::warn!(%unit, "killing stale vision worker");
            terminate_and_confirm(self.backend.as_ref(), &unit, None, STOP_GRACE)
                .await
                .with_context(|| format!("confirm stale worker {unit} is gone"))?;
            let _ = self.backend.stop(&unit).await;
            let _ = self.backend.reset_failed(&unit).await;
            let _ = self.backend.unref_unit(&unit).await;
        }
        if let Some(dir) = self.cfg.worker_socket.parent() {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.starts_with("vision-") && name.ends_with(".sock") {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
        Ok(())
    }

    async fn acquire(
        &self,
        deadline: Option<Instant>,
        fallback: Duration,
    ) -> Result<OwnedSemaphorePermit> {
        let until = connect_deadline(deadline, fallback);
        loop {
            if Instant::now() >= until {
                return Err(anyhow!("timed out waiting for the vision worker lease"));
            }
            match tokio::time::timeout(LEASE_RETRY, self.lease.clone().acquire_owned()).await {
                Ok(Ok(permit)) => return Ok(permit),
                Ok(Err(_)) => return Err(anyhow!("vision worker lease closed")),
                Err(_) => continue,
            }
        }
    }

    fn exec_for(&self, socket: &Path) -> Vec<String> {
        let mut exec = self.cfg.exec_prefix.clone();
        exec.push(socket.display().to_string());
        exec.extend(self.cfg.exec_suffix.iter().cloned());
        exec
    }

    async fn ref_with_retry(&self, unit: &str, until: Instant) -> Result<()> {
        loop {
            match self.backend.ref_unit(unit).await {
                Ok(()) => return Ok(()),
                Err(e) if is_missing_unit(&e) && Instant::now() < until => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl SessionGuard {
    async fn finish<T>(self, result: Result<T>) -> Result<T> {
        match self.shutdown().await {
            Ok(()) => result,
            Err(e) => Err(anyhow!(
                "vision worker termination could not be confirmed: {e}"
            )),
        }
    }

    async fn shutdown(mut self) -> Result<()> {
        self.armed = false;
        let permit = self.permit.take();
        // If StartTransientUnit itself failed (or was never issued),
        // there may be no unit at all. That is safe to release: no
        // connection was ever made to a worker. Any ambiguous error
        // still goes through confirmation.
        if self.pidfd.is_none() && matches!(self.backend.exists(&self.unit).await, Ok(false)) {
            let _ = std::fs::remove_file(&self.socket);
            drop(permit);
            return Ok(());
        }
        let confirmed = terminate_and_confirm(
            self.backend.as_ref(),
            &self.unit,
            self.pidfd.as_ref(),
            STOP_GRACE,
        )
        .await;
        match confirmed {
            Ok(()) => {
                self.dispose().await;
                drop(permit);
                Ok(())
            }
            Err(e) => {
                tracing::error!(unit = %self.unit, "could not confirm vision worker termination: {e}");
                spawn_reaper(
                    self.backend.clone(),
                    self.unit.clone(),
                    self.socket.clone(),
                    self.pidfd.take(),
                    permit,
                );
                Err(e)
            }
        }
    }

    async fn dispose(&self) {
        let _ = self.backend.stop(&self.unit).await;
        let _ = self.backend.reset_failed(&self.unit).await;
        let _ = self.backend.unref_unit(&self.unit).await;
        let _ = std::fs::remove_file(&self.socket);
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let permit = self.permit.take();
        let backend = self.backend.clone();
        let unit = self.unit.clone();
        let socket = self.socket.clone();
        let pidfd = self.pidfd.take();
        // Drop can run outside a runtime during shutdown; the guard is
        // then moot because the process is going away. Otherwise hold
        // the lease until the worker is provably gone.
        if tokio::runtime::Handle::try_current().is_ok() {
            spawn_reaper(backend, unit, socket, pidfd, permit);
        } else {
            tracing::error!(%unit, "vision worker cleanup needed outside a runtime");
        }
    }
}

fn spawn_reaper(
    backend: Arc<dyn SystemdBackend>,
    unit: String,
    socket: PathBuf,
    pidfd: Option<OwnedFd>,
    permit: Option<OwnedSemaphorePermit>,
) {
    tokio::spawn(async move {
        let _permit = permit;
        loop {
            if pidfd.is_none() && matches!(backend.exists(&unit).await, Ok(false)) {
                let _ = std::fs::remove_file(&socket);
                return;
            }
            match terminate_and_confirm(backend.as_ref(), &unit, pidfd.as_ref(), STOP_GRACE).await {
                Ok(()) => {
                    let _ = backend.stop(&unit).await;
                    let _ = backend.reset_failed(&unit).await;
                    let _ = backend.unref_unit(&unit).await;
                    let _ = std::fs::remove_file(&socket);
                    tracing::info!(%unit, "stale vision worker confirmed gone");
                    return;
                }
                Err(e) => {
                    tracing::error!(%unit, "vision worker still not confirmed gone: {e}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    });
}

async fn terminate_and_confirm(
    backend: &dyn SystemdBackend,
    unit: &str,
    pidfd: Option<&OwnedFd>,
    grace: Duration,
) -> Result<()> {
    if confirmed_once(backend, unit, pidfd).await {
        return Ok(());
    }

    let _ = backend.kill(unit, "all", libc::SIGTERM).await;
    if wait_confirmed(backend, unit, pidfd, grace).await {
        return Ok(());
    }

    let _ = backend.kill(unit, "all", libc::SIGKILL).await;
    if wait_confirmed(backend, unit, pidfd, grace).await {
        return Ok(());
    }

    // RemainAfterExit keeps the unit visible for StopUnit even after
    // every process is gone.
    let _ = backend.stop(unit).await;
    if wait_confirmed(backend, unit, pidfd, grace).await {
        return Ok(());
    }

    Err(anyhow!(
        "unit {unit} still has processes or an unreadable pidfd"
    ))
}

async fn wait_confirmed(
    backend: &dyn SystemdBackend,
    unit: &str,
    pidfd: Option<&OwnedFd>,
    window: Duration,
) -> bool {
    let until = Instant::now() + window;
    let mut consecutive = 0;
    loop {
        if confirmed_once(backend, unit, pidfd).await {
            consecutive += 1;
            if consecutive >= CONFIRM_POLLS {
                return true;
            }
        } else {
            consecutive = 0;
        }
        if Instant::now() >= until {
            return false;
        }
        tokio::time::sleep(CONFIRM_INTERVAL).await;
    }
}

async fn confirmed_once(backend: &dyn SystemdBackend, unit: &str, pidfd: Option<&OwnedFd>) -> bool {
    // A worker that never got as far as a pidfd is not automatically
    // "gone"; require the cgroup/process checks to prove it.
    let pidfd_exited = pidfd.map(pidfd_readable).unwrap_or(true);

    let processes_empty = match backend.processes(unit).await {
        Ok(p) => p.is_empty(),
        Err(_) => false,
    };
    let cgroup_ok = match backend.cgroup_state(unit).await {
        Ok(cg) => !cg.exists || (cg.populated == 0 && cg.procs == 0),
        Err(_) => false,
    };
    let state_ok = match backend.active_state(unit).await {
        Ok(state) => matches!(state.as_str(), "inactive" | "failed" | "active"),
        Err(_) => pidfd_exited,
    };
    // A unit that never ran has -1 here. That is not a confirmed
    // termination even if an empty cgroup is visible.
    let ran_ok = match backend.exec_main_status(unit).await {
        Ok(status) => status >= 0,
        Err(_) => pidfd_exited,
    };

    processes_empty && cgroup_ok && pidfd_exited && state_ok && ran_ok
}

fn pidfd_readable(fd: &OwnedFd) -> bool {
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd for the duration of the call.
    let n = unsafe { libc::poll(&mut pfd, 1, 0) };
    n > 0 && (pfd.revents & libc::POLLIN) != 0
}

fn unique_socket(base: &Path, unit: &str) -> PathBuf {
    let name = unit.trim_end_matches(".service");
    base.with_file_name(format!("vision-{name}.sock"))
}

fn runtime_for(deadline: Option<Instant>, fallback: Duration) -> Duration {
    let budget = match deadline {
        Some(d) => d.saturating_duration_since(Instant::now()),
        None => fallback,
    };
    (budget + CLEANUP_ALLOWANCE).clamp(Duration::from_secs(2), Duration::from_secs(180))
}

fn connect_deadline(deadline: Option<Instant>, fallback: Duration) -> Instant {
    let hard = Instant::now() + START_ALLOWANCE.max(fallback);
    match deadline {
        Some(d) => d.min(hard).max(Instant::now()),
        None => hard,
    }
}

fn uid_for(user: &str) -> Result<u32> {
    nix::unistd::User::from_name(user)
        .ok()
        .flatten()
        .map(|u| u.uid.as_raw())
        .ok_or_else(|| anyhow!("cannot resolve worker user {user}"))
}

fn is_missing_unit(e: &anyhow::Error) -> bool {
    let s = e.to_string();
    s.contains("NoSuchUnit") || s.contains("UnknownUnit") || s.contains("NoUnit")
}

// ---- real systemd backend -------------------------------------------

pub struct Systemd {
    conn: zbus::Connection,
    cfg: Arc<SupervisorConfig>,
}

impl Systemd {
    pub async fn connect(cfg: SupervisorConfig) -> Result<Arc<Self>> {
        let conn = zbus::Connection::system()
            .await
            .context("connect to the system bus")?;
        Ok(Arc::new(Self {
            conn,
            cfg: Arc::new(cfg),
        }))
    }

    async fn manager(&self) -> zbus::Result<zbus::Proxy<'static>> {
        zbus::Proxy::new(
            &self.conn,
            "org.freedesktop.systemd1".to_string(),
            "/org/freedesktop/systemd1".to_string(),
            "org.freedesktop.systemd1.Manager".to_string(),
        )
        .await
    }

    async fn unit_path(&self, unit: &str) -> zbus::Result<OwnedObjectPath> {
        self.manager().await?.call("GetUnit", &(unit,)).await
    }

    async fn unit_proxy(&self, unit: &str) -> zbus::Result<zbus::Proxy<'static>> {
        let path = self.unit_path(unit).await?;
        zbus::Proxy::new(
            &self.conn,
            "org.freedesktop.systemd1".to_string(),
            path,
            "org.freedesktop.systemd1.Unit".to_string(),
        )
        .await
    }

    async fn service_proxy(&self, unit: &str) -> zbus::Result<zbus::Proxy<'static>> {
        let path = self.unit_path(unit).await?;
        zbus::Proxy::new(
            &self.conn,
            "org.freedesktop.systemd1".to_string(),
            path,
            "org.freedesktop.systemd1.Service".to_string(),
        )
        .await
    }
}

struct RealJobWatch {
    stream: zbus::proxy::SignalStream<'static>,
}

#[async_trait]
impl JobWatch for RealJobWatch {
    async fn wait_job(&mut self, unit: &str, deadline: Instant) -> Result<String> {
        use zbus::export::futures_util::StreamExt;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(anyhow!("timed out waiting for systemd job"));
            }
            let msg = match tokio::time::timeout(remaining, self.stream.next()).await {
                Ok(Some(m)) => m,
                Ok(None) => return Err(anyhow!("systemd job signal stream ended")),
                Err(_) => return Err(anyhow!("timed out waiting for systemd job")),
            };
            let (_, _, name, result): (u32, OwnedObjectPath, String, String) =
                msg.body().deserialize()?;
            if name == unit {
                return Ok(result);
            }
        }
    }
}

#[async_trait]
impl SystemdBackend for Systemd {
    async fn subscribe(&self) -> Result<Box<dyn JobWatch>> {
        let proxy = self.manager().await?;
        let stream = proxy.receive_signal("JobRemoved").await?;
        Ok(Box::new(RealJobWatch { stream }))
    }

    async fn exists(&self, unit: &str) -> Result<bool> {
        match self.unit_path(unit).await {
            Ok(_) => Ok(true),
            Err(e) if is_missing_unit(&anyhow!(e.to_string())) => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    async fn start(&self, spec: &UnitSpec) -> Result<()> {
        let argv = spec.exec.clone();
        let path = argv
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("empty worker command"))?;
        let exec_start = vec![(path, argv, false, 0u64, 0u64, 0u64, 0u64, 0u32, 0i32, 0i32)];
        let runtime_usec = u64::try_from(spec.runtime.as_micros()).unwrap_or(u64::MAX);
        let props: Vec<(&str, Value<'_>)> = vec![
            (
                "Description",
                Value::from("faceid-nim vision worker (per scan)"),
            ),
            ("Type", Value::from("exec")),
            ("ExecStart", Value::from(exec_start)),
            ("User", Value::from(self.cfg.user.clone())),
            ("Group", Value::from(self.cfg.group.clone())),
            (
                "SupplementaryGroups",
                Value::from(self.cfg.supplementary_groups.clone()),
            ),
            ("UMask", Value::from(0o027u32)),
            ("KillMode", Value::from("control-group")),
            ("KillSignal", Value::from(libc::SIGTERM)),
            ("SendSIGKILL", Value::from(true)),
            ("TimeoutStopUSec", Value::from(1_500_000u64)),
            ("RuntimeMaxUSec", Value::from(runtime_usec)),
            // Keep a fast-exiting unit visible until RefUnit lands.
            ("RemainAfterExit", Value::from(true)),
            ("Restart", Value::from("no")),
            ("DevicePolicy", Value::from("closed")),
            (
                "DeviceAllow",
                Value::from(vec![("char-video4linux".to_string(), "rw".to_string())]),
            ),
            ("NoNewPrivileges", Value::from(true)),
            ("ProtectSystem", Value::from("strict")),
            (
                "ReadWritePaths",
                Value::from(self.cfg.read_write_paths.clone()),
            ),
            (
                "ReadOnlyPaths",
                Value::from(self.cfg.read_only_paths.clone()),
            ),
            ("ProtectHome", Value::from("yes")),
            ("PrivateTmp", Value::from(true)),
            ("PrivateNetwork", Value::from(true)),
            ("ProtectKernelTunables", Value::from(true)),
            ("ProtectKernelModules", Value::from(true)),
            ("ProtectControlGroups", Value::from(true)),
            ("ProtectClock", Value::from(true)),
            ("ProtectHostname", Value::from(true)),
            ("ProtectKernelLogs", Value::from(true)),
            (
                "RestrictAddressFamilies",
                Value::from((true, vec!["AF_UNIX".to_string(), "AF_NETLINK".to_string()])),
            ),
            (
                "SystemCallArchitectures",
                Value::from(vec!["native".to_string()]),
            ),
            ("RestrictNamespaces", Value::from(0u64)),
            ("RestrictRealtime", Value::from(true)),
            ("RestrictSUIDSGID", Value::from(true)),
            ("LockPersonality", Value::from(true)),
            (
                "SystemCallFilter",
                Value::from((true, vec!["@system-service".to_string()])),
            ),
            ("SystemCallErrorNumber", Value::from(libc::EPERM)),
            ("CapabilityBoundingSet", Value::from(0u64)),
            (
                "Environment",
                Value::from(vec!["MPLCONFIGDIR=/run/faceid-nim/worker/mpl".to_string()]),
            ),
        ];
        let aux: Vec<(&str, Vec<(&str, Value<'_>)>)> = Vec::new();
        let manager = self.manager().await?;
        manager
            .call::<_, _, OwnedObjectPath>(
                "StartTransientUnit",
                &(spec.unit.as_str(), "fail", props, aux),
            )
            .await?;
        Ok(())
    }

    async fn ref_unit(&self, unit: &str) -> Result<()> {
        self.manager()
            .await?
            .call::<_, _, ()>("RefUnit", &(unit,))
            .await?;
        Ok(())
    }

    async fn unref_unit(&self, unit: &str) -> Result<()> {
        self.manager()
            .await?
            .call::<_, _, ()>("UnrefUnit", &(unit,))
            .await?;
        Ok(())
    }

    async fn kill(&self, unit: &str, whom: &str, signal: i32) -> Result<()> {
        self.manager()
            .await?
            .call::<_, _, ()>("KillUnit", &(unit, whom, signal))
            .await?;
        Ok(())
    }

    async fn stop(&self, unit: &str) -> Result<()> {
        self.manager()
            .await?
            .call::<_, _, OwnedObjectPath>("StopUnit", &(unit, "replace"))
            .await?;
        Ok(())
    }

    async fn reset_failed(&self, unit: &str) -> Result<()> {
        self.manager()
            .await?
            .call::<_, _, ()>("ResetFailedUnit", &(unit,))
            .await?;
        Ok(())
    }

    async fn processes(&self, unit: &str) -> Result<Vec<(String, u32, String)>> {
        let p: Vec<(String, u32, String)> = self
            .manager()
            .await?
            .call("GetUnitProcesses", &(unit,))
            .await?;
        Ok(p)
    }

    async fn main_pid(&self, unit: &str) -> Result<u32> {
        let p = self.service_proxy(unit).await?;
        Ok(p.get_property::<u32>("MainPID").await?)
    }

    async fn exec_main_status(&self, unit: &str) -> Result<i32> {
        let p = self.service_proxy(unit).await?;
        Ok(p.get_property::<i32>("ExecMainStatus").await?)
    }

    async fn active_state(&self, unit: &str) -> Result<String> {
        let p = self.unit_proxy(unit).await?;
        Ok(p.get_property::<String>("ActiveState").await?)
    }

    async fn cgroup_state(&self, unit: &str) -> Result<CgroupState> {
        let p = self.unit_proxy(unit).await?;
        let cg = p.get_property::<String>("ControlGroup").await?;
        let dir = Path::new("/sys/fs/cgroup").join(cg.trim_start_matches('/'));
        let events = match std::fs::read_to_string(dir.join("cgroup.events")) {
            Ok(e) => e,
            Err(_) => return Ok(CgroupState::default()),
        };
        let populated = events
            .lines()
            .find_map(|l| l.strip_prefix("populated "))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let procs = std::fs::read_to_string(dir.join("cgroup.procs"))
            .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
            .unwrap_or(0);
        Ok(CgroupState {
            exists: true,
            populated,
            procs,
        })
    }

    async fn list_units(&self) -> Result<Vec<String>> {
        type UnitRow = (
            String,
            String,
            String,
            String,
            String,
            String,
            OwnedObjectPath,
            u32,
            String,
            OwnedObjectPath,
        );
        let rows: Vec<UnitRow> = self.manager().await?.call("ListUnits", &()).await?;
        Ok(rows.into_iter().map(|r| r.0).collect())
    }
}

// ---- real connector -------------------------------------------------

pub struct RealConnector;

#[async_trait]
impl Connector for RealConnector {
    async fn connect(
        &self,
        unit: &str,
        socket: &Path,
        expected_uid: u32,
        backend: &dyn SystemdBackend,
        deadline: Instant,
    ) -> Result<WorkerConn> {
        let stream = loop {
            match UnixStream::connect(socket).await {
                Ok(s) => break s,
                Err(e) if Instant::now() < deadline => {
                    tracing::debug!(%unit, "worker socket not ready: {e}");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(e) => return Err(anyhow!("connect worker at {}: {e}", socket.display())),
            }
        };

        let cred =
            peer_cred(&stream).ok_or_else(|| anyhow!("worker peer credentials unavailable"))?;
        if cred.uid() != expected_uid {
            return Err(anyhow!(
                "worker peer uid {} != expected {expected_uid}",
                cred.uid()
            ));
        }
        let pid = cred.pid();
        if pid <= 0 {
            return Err(anyhow!("worker peer has no pid"));
        }
        let pid = pid as u32;

        let main = backend
            .main_pid(unit)
            .await
            .context("read worker MainPID")?;
        if main != pid {
            return Err(anyhow!("worker peer pid {pid} != MainPID {main}"));
        }
        let pidfd = pidfd_open(pid)?;
        Ok(WorkerConn {
            stream,
            pidfd: Some(pidfd),
        })
    }
}

fn peer_cred(stream: &UnixStream) -> Option<nix::sys::socket::UnixCredentials> {
    use nix::sys::socket::{getsockopt, sockopt::PeerCredentials};
    let fd = stream.as_raw_fd();
    // SAFETY: borrowed fd lives as long as `stream`.
    let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
    getsockopt(&borrowed, PeerCredentials).ok()
}

fn pidfd_open(pid: u32) -> Result<OwnedFd> {
    // SAFETY: plain syscall; the returned fd is owned here.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("pidfd_open");
    }
    // SAFETY: fd is a fresh kernel fd, ownership transferred exactly once.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as i32) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockState {
        units: Mutex<Vec<String>>,
        events: Mutex<Vec<String>>,
        alive: Mutex<bool>,
        job_result: Mutex<String>,
        ref_failures: Mutex<u32>,
        runtime: Mutex<Option<Duration>>,
        immortal: Mutex<bool>,
        pid: Mutex<u32>,
        exec: Mutex<Option<Vec<String>>>,
        start_failure: Mutex<Option<String>>,
    }

    struct MockBackend {
        state: Arc<MockState>,
    }

    impl MockBackend {
        fn new() -> (Arc<Self>, Arc<MockState>) {
            let state = Arc::new(MockState {
                alive: Mutex::new(true),
                job_result: Mutex::new("done".into()),
                pid: Mutex::new(4242),
                ..Default::default()
            });
            (
                Arc::new(Self {
                    state: state.clone(),
                }),
                state,
            )
        }
    }

    struct MockWatch {
        state: Arc<MockState>,
    }

    #[async_trait]
    impl JobWatch for MockWatch {
        async fn wait_job(&mut self, unit: &str, _deadline: Instant) -> Result<String> {
            self.state
                .events
                .lock()
                .unwrap()
                .push(format!("job:{unit}"));
            Ok(self.state.job_result.lock().unwrap().clone())
        }
    }

    #[async_trait]
    impl SystemdBackend for MockBackend {
        async fn subscribe(&self) -> Result<Box<dyn JobWatch>> {
            Ok(Box::new(MockWatch {
                state: self.state.clone(),
            }))
        }

        async fn exists(&self, unit: &str) -> Result<bool> {
            Ok(self.state.units.lock().unwrap().iter().any(|u| u == unit))
        }

        async fn start(&self, spec: &UnitSpec) -> Result<()> {
            if let Some(e) = self.state.start_failure.lock().unwrap().clone() {
                return Err(anyhow!(e));
            }
            self.state.events.lock().unwrap().push("start".into());
            self.state.units.lock().unwrap().push(spec.unit.clone());
            *self.state.runtime.lock().unwrap() = Some(spec.runtime);
            *self.state.exec.lock().unwrap() = Some(spec.exec.clone());
            Ok(())
        }

        async fn ref_unit(&self, unit: &str) -> Result<()> {
            let mut f = self.state.ref_failures.lock().unwrap();
            if *f > 0 {
                *f -= 1;
                return Err(anyhow!("org.freedesktop.systemd1.NoSuchUnit"));
            }
            self.state
                .events
                .lock()
                .unwrap()
                .push(format!("ref:{unit}"));
            Ok(())
        }

        async fn unref_unit(&self, unit: &str) -> Result<()> {
            self.state
                .events
                .lock()
                .unwrap()
                .push(format!("unref:{unit}"));
            Ok(())
        }

        async fn kill(&self, unit: &str, whom: &str, signal: i32) -> Result<()> {
            self.state
                .events
                .lock()
                .unwrap()
                .push(format!("kill:{unit}:{whom}:{signal}"));
            if signal == libc::SIGKILL && !*self.state.immortal.lock().unwrap() {
                *self.state.alive.lock().unwrap() = false;
            }
            Ok(())
        }

        async fn stop(&self, unit: &str) -> Result<()> {
            self.state
                .events
                .lock()
                .unwrap()
                .push(format!("stop:{unit}"));
            Ok(())
        }

        async fn reset_failed(&self, unit: &str) -> Result<()> {
            self.state
                .events
                .lock()
                .unwrap()
                .push(format!("reset:{unit}"));
            Ok(())
        }

        async fn processes(&self, _unit: &str) -> Result<Vec<(String, u32, String)>> {
            if *self.state.alive.lock().unwrap() {
                Ok(vec![("worker".into(), 4242, "/worker".into())])
            } else {
                Ok(Vec::new())
            }
        }

        async fn main_pid(&self, _unit: &str) -> Result<u32> {
            Ok(*self.state.pid.lock().unwrap())
        }

        async fn exec_main_status(&self, _unit: &str) -> Result<i32> {
            Ok(0)
        }

        async fn active_state(&self, _unit: &str) -> Result<String> {
            Ok(if *self.state.alive.lock().unwrap() {
                "active".into()
            } else {
                "inactive".into()
            })
        }

        async fn cgroup_state(&self, _unit: &str) -> Result<CgroupState> {
            if *self.state.alive.lock().unwrap() {
                Ok(CgroupState {
                    exists: true,
                    populated: 1,
                    procs: 1,
                })
            } else {
                Ok(CgroupState {
                    exists: true,
                    populated: 0,
                    procs: 0,
                })
            }
        }

        async fn list_units(&self) -> Result<Vec<String>> {
            Ok(self.state.units.lock().unwrap().clone())
        }
    }

    struct MockConnector;

    #[async_trait]
    impl Connector for MockConnector {
        async fn connect(
            &self,
            _unit: &str,
            _socket: &Path,
            _uid: u32,
            _backend: &dyn SystemdBackend,
            _deadline: Instant,
        ) -> Result<WorkerConn> {
            let (a, _b) = UnixStream::pair()?;
            Ok(WorkerConn {
                stream: a,
                pidfd: None,
            })
        }
    }

    fn current_user() -> String {
        nix::unistd::User::from_uid(nix::unistd::geteuid())
            .ok()
            .flatten()
            .map(|u| u.name)
            .unwrap_or_else(|| "root".into())
    }

    #[test]
    fn runtime_includes_cleanup_allowance_and_is_clamped() {
        let now = Instant::now();
        let five = runtime_for(Some(now + Duration::from_secs(5)), Duration::ZERO);
        assert!(five >= Duration::from_millis(7_900) && five < Duration::from_secs(8));
        assert_eq!(
            runtime_for(Some(now - Duration::from_secs(1)), Duration::ZERO),
            Duration::from_secs(3)
        );
        assert_eq!(
            runtime_for(None, Duration::from_secs(500)),
            Duration::from_secs(180)
        );
    }

    #[tokio::test]
    async fn fast_exit_ref_is_retried() {
        let (backend, state) = MockBackend::new();
        *state.ref_failures.lock().unwrap() = 2;
        let sup = Supervisor::new(
            backend,
            Arc::new(MockConnector),
            SupervisorConfig {
                exec_prefix: vec!["/bin/true".into()],
                exec_suffix: vec![],
                worker_socket: PathBuf::from("/tmp/faceid-test/vision.sock"),
                user: current_user(),
                group: current_user(),
                supplementary_groups: vec![],
                read_write_paths: vec![],
                read_only_paths: vec![],
            },
        );
        let _ = sup
            .run(None, Duration::from_secs(1), |_s| async { Ok(()) })
            .await;
        let events = state.events.lock().unwrap().clone();
        assert_eq!(events.iter().filter(|e| e.starts_with("ref:")).count(), 1);
    }

    #[tokio::test]
    async fn natural_exit_does_not_signal() {
        let (backend, state) = MockBackend::new();
        *state.alive.lock().unwrap() = false;
        let sup = Supervisor::new(
            backend,
            Arc::new(MockConnector),
            SupervisorConfig {
                exec_prefix: vec!["/bin/true".into()],
                exec_suffix: vec![],
                worker_socket: PathBuf::from("/tmp/faceid-test/vision.sock"),
                user: current_user(),
                group: current_user(),
                supplementary_groups: vec![],
                read_write_paths: vec![],
                read_only_paths: vec![],
            },
        );
        sup.run(None, Duration::from_secs(1), |_s| async { Ok(()) })
            .await
            .unwrap();
        let events = state.events.lock().unwrap().clone();
        assert!(!events.iter().any(|e| e.starts_with("kill:")));
    }

    #[tokio::test]
    async fn unconfirmed_termination_never_succeeds() {
        let (backend, state) = MockBackend::new();
        *state.immortal.lock().unwrap() = true;
        let sup = Supervisor::new(
            backend,
            Arc::new(MockConnector),
            SupervisorConfig {
                exec_prefix: vec!["/bin/true".into()],
                exec_suffix: vec![],
                worker_socket: PathBuf::from("/tmp/faceid-test/vision.sock"),
                user: current_user(),
                group: current_user(),
                supplementary_groups: vec![],
                read_write_paths: vec![],
                read_only_paths: vec![],
            },
        );
        let err = sup
            .run(None, Duration::from_secs(1), |_s| async { Ok(()) })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("termination"));
    }

    #[tokio::test]
    async fn start_failure_releases_lease_and_cleans_no_unit() {
        let (backend, state) = MockBackend::new();
        *state.start_failure.lock().unwrap() = Some("start exploded".into());
        let sup = Supervisor::new(
            backend,
            Arc::new(MockConnector),
            SupervisorConfig {
                exec_prefix: vec!["/bin/true".into()],
                exec_suffix: vec![],
                worker_socket: PathBuf::from("/tmp/faceid-test/vision.sock"),
                user: current_user(),
                group: current_user(),
                supplementary_groups: vec![],
                read_write_paths: vec![],
                read_only_paths: vec![],
            },
        );
        let err = sup
            .run(None, Duration::from_secs(1), |_s| async { Ok(()) })
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("start exploded"));
        assert!(
            state.events.lock().unwrap().is_empty(),
            "no unit existed, so nothing may be signalled or stopped"
        );

        // The lease must be free again immediately; a failed start is
        // not allowed to wedge all future scans.
        *state.start_failure.lock().unwrap() = None;
        sup.run(None, Duration::from_secs(1), |_s| async { Ok(()) })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn cancellation_holds_lease_until_termination_is_confirmed() {
        let (backend, state) = MockBackend::new();
        let sup = Supervisor::new(
            backend,
            Arc::new(MockConnector),
            SupervisorConfig {
                exec_prefix: vec!["/bin/true".into()],
                exec_suffix: vec![],
                worker_socket: PathBuf::from("/tmp/faceid-test/vision.sock"),
                user: current_user(),
                group: current_user(),
                supplementary_groups: vec![],
                read_write_paths: vec![],
                read_only_paths: vec![],
            },
        );
        let first = sup.clone();
        let h = tokio::spawn(async move {
            first
                .run(None, Duration::from_secs(1), |_s| async {
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok(())
                })
                .await
        });
        for _ in 0..100 {
            if state.events.lock().unwrap().iter().any(|e| e == "start") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        *state.immortal.lock().unwrap() = true;
        h.abort();
        let _ = h.await;

        let second = sup.clone();
        let s = tokio::spawn(async move {
            second
                .run(None, Duration::from_secs(3), |_s| async { Ok(()) })
                .await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            !s.is_finished(),
            "lease was released before termination was confirmed"
        );

        *state.immortal.lock().unwrap() = false;
        s.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn lease_serializes_workers() {
        let (backend, state) = MockBackend::new();
        let sup = Supervisor::new(
            backend,
            Arc::new(MockConnector),
            SupervisorConfig {
                exec_prefix: vec!["/bin/true".into()],
                exec_suffix: vec![],
                worker_socket: PathBuf::from("/tmp/faceid-test/vision.sock"),
                user: current_user(),
                group: current_user(),
                supplementary_groups: vec![],
                read_write_paths: vec![],
                read_only_paths: vec![],
            },
        );
        let a = sup.clone();
        let first = tokio::spawn(async move {
            a.run(None, Duration::from_secs(1), |_s| async {
                tokio::time::sleep(Duration::from_millis(80)).await;
                Ok(())
            })
            .await
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        let b = sup.clone();
        let second = tokio::spawn(async move {
            b.run(None, Duration::from_secs(1), |_s| async { Ok(()) })
                .await
        });
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        let events = state.events.lock().unwrap().clone();
        let starts: Vec<_> = events.iter().filter(|e| *e == "start").collect();
        assert_eq!(starts.len(), 2);
        // The first unit must be stopped before the second starts.
        let first_stop = events
            .iter()
            .position(|e| e.starts_with("stop:faceid-worker-"))
            .expect("first unit stopped");
        let second_start = events
            .iter()
            .enumerate()
            .filter(|(_, e)| *e == "start")
            .nth(1)
            .map(|(i, _)| i)
            .unwrap();
        assert!(first_stop < second_start);
    }
    #[tokio::test]
    async fn startup_waits_for_stale_termination() {
        let (backend, state) = MockBackend::new();
        // Record a stale unit that mimics a previous worker.
        state
            .units
            .lock()
            .unwrap()
            .push("faceid-worker-stale-1.service".into());
        let sup = Supervisor::new(
            backend,
            Arc::new(MockConnector),
            SupervisorConfig {
                exec_prefix: vec!["/bin/true".into()],
                exec_suffix: vec![],
                worker_socket: PathBuf::from("/tmp/faceid-test/vision.sock"),
                user: current_user(),
                group: current_user(),
                supplementary_groups: vec![],
                read_write_paths: vec![],
                read_only_paths: vec![],
            },
        );
        // Daemon startup sweeps stale workers before serving; sweep() is
        // called exactly once from main(), never from an ordinary run().
        sup.sweep()
            .await
            .expect("sweep recovers a confirmable stale unit");
        let events = state.events.lock().unwrap().clone();
        assert!(
            events
                .iter()
                .any(|e| e == "kill:faceid-worker-stale-1.service:all:15"),
            "sweep must SIGTERM the stale unit, got: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| e == "kill:faceid-worker-stale-1.service:all:9"),
            "sweep must SIGKILL the stale unit, got: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|e| e == "stop:faceid-worker-stale-1.service"),
            "sweep must stop the stale unit, got: {events:?}"
        );
        // Serving still works after recovery.
        let res = sup
            .run(None, Duration::from_secs(1), |_s| async { Ok(()) })
            .await;
        assert!(
            res.is_ok(),
            "run should succeed after sweeping stale unit: {res:?}"
        );
    }

    #[tokio::test]
    async fn startup_refuses_auth_when_stale_uncertain() {
        let (backend, state) = MockBackend::new();
        // Make termination impossible by marking the unit immortal.
        *state.immortal.lock().unwrap() = true;
        // Add a stale unit.
        state
            .units
            .lock()
            .unwrap()
            .push("faceid-worker-stale-2.service".into());
        let sup = Supervisor::new(
            backend,
            Arc::new(MockConnector),
            SupervisorConfig {
                exec_prefix: vec!["/bin/true".into()],
                exec_suffix: vec![],
                worker_socket: PathBuf::from("/tmp/faceid-test/vision.sock"),
                user: current_user(),
                group: current_user(),
                supplementary_groups: vec![],
                read_write_paths: vec![],
                read_only_paths: vec![],
            },
        );
        // Startup sweeps the stale unit. Because it is immortal, termination
        // can never be confirmed; sweep must return promptly with an error
        // (fail closed: the daemon must not serve while a stale worker may
        // still own the camera).
        let res = tokio::time::timeout(Duration::from_secs(5), sup.sweep()).await;
        let swept = res.expect("sweep must not hang on an unconfirmable stale unit");
        assert!(
            swept.is_err(),
            "an unconfirmable stale worker must fail startup closed, got: {swept:?}"
        );
        let events = state.events.lock().unwrap().clone();
        assert!(
            events
                .iter()
                .any(|e| e.starts_with("kill:faceid-worker-stale-2.service")),
            "sweep must still attempt to terminate the stale unit, got: {events:?}"
        );
    }

    #[tokio::test]
    async fn second_worker_blocked_while_old_alive() {
        let (backend, state) = MockBackend::new();
        // Prevent the first worker from ever confirming termination.
        *state.immortal.lock().unwrap() = true;
        let sup = Supervisor::new(
            backend,
            Arc::new(MockConnector),
            SupervisorConfig {
                exec_prefix: vec!["/bin/true".into()],
                exec_suffix: vec![],
                worker_socket: PathBuf::from("/tmp/faceid-test/vision.sock"),
                user: current_user(),
                group: current_user(),
                supplementary_groups: vec![],
                read_write_paths: vec![],
                read_only_paths: vec![],
            },
        );
        // First scan acquires the lease and starts a worker that will never terminate.
        let first = sup.clone();
        let h = tokio::spawn(async move {
            first
                .run(None, Duration::from_secs(1), |_s| async {
                    // Simulate a long‑running worker that never exits.
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    Ok(())
                })
                .await
        });
        // Wait until the "start" event appears (the worker has been launched).
        for _ in 0..200usize {
            if state.events.lock().unwrap().iter().any(|e| *e == "start") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Attempt a second scan; it must block on the lease because the first
        // worker still holds it and has not confirmed termination.
        let second = sup.clone();
        let second_res = tokio::time::timeout(
            Duration::from_secs(2),
            second.run(None, Duration::from_millis(200), |_s| async { Ok(()) }),
        )
        .await;
        // The second run should either time out or return an error because the
        // lease is still held. It must not succeed silently.
        match second_res {
            Ok(Ok(())) => panic!("second run should have blocked"),
            Ok(Err(e)) => {
                // Expected: some error indicating the lease is held.
                eprintln!("second run error (expected): {e}");
            }
            Err(_) => {
                // The timeout itself is acceptable – the test verifies that the
                // second scan did not slip through.
            }
        }
        // Wait for the first future to finish (it will after the 30 s sleep,
        // releasing the lease).
        let _ = h.await;
    }
}
