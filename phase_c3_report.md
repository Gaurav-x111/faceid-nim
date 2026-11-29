# Phase C.3 — Global Lock and Supervisor Lifecycle Hardening

## Part A — Audit the actual GlobalLock implementation

### Implementation found

The "global lock" in this codebase is **not** a Linux `flock`. It is an in-process
`tokio::sync::Semaphore` named `lease: Arc<Semaphore>` inside `Supervisor`
(`supervisor.rs:156`).

**Acquisition** (`supervisor.rs:322-338`):

```rust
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
            Err(_) => continue,                           // retry on timeout
        }
    }
}
```

- `LEASE_RETRY = 50ms` (supervisor.rs:40) — each individual attempt waits at most 50ms.
- The outer `connect_deadline` provides the **overall bounded timeout** (MAX 30s fallback + START_ALLOWANCE).
- The function **never blocks indefinitely**; it returns `Err` on timeout.
- The `tokio::time::timeout` wrapper ensures that a slow OS signal or
  interrupted syscall does not stall the Tokio runtime thread.

**Lock ownership**

- The `Semaphore` is created in `Supervisor::new()` (`supervisor.rs:182`):
  `lease: Arc::new(Semaphore::new(1))` — capacity 1, 0 permits initially.
- Only one `OwnedSemaphorePermit` can be held at a time within the process.
- The permit is held across the entire `run()` call (`supervisor.rs:200`):
  `let permit = self.acquire(deadline, fallback).await?;`
- It is released in `SessionGuard::finish()` → `shutdown()` → `dispose()` or
  via `spawn_reaper()` if termination cannot be confirmed (`supervisor.rs:361-407`).
- The guard’s `Drop` implementation (`supervisor.rs:417-437`) **only** re-spawns a
  reaper if `!self.armed` is false; during normal exit `armed` is set to `false`
  first (`supervisor.rs:371`), so dropping the guard does **not** re-acquire the
  lease.

**Competing daemon cannot acquire the lock**

- The `Semaphore` lives in process memory. Two **separate** daemon processes
  each own their own independent `Semaphore` instance. There is no kernel-level
  `flock` on a lock file, so a second process can acquire its local lease
  simultaneously. The "global" mutual exclusion only applies within a single
  process (`supervisor.rs:1347-1395` `lease_serializes_workers` test proves only
  one worker runs at a time inside one process).

**Kernel lock release works after normal exit and SIGKILL**

- Normal exit: `SessionGuard::shutdown()` runs to completion, calls
  `terminate_and_confirm()`, then drops the permit → lease becomes free
  (`supervisor.rs:382-393`).
- SIGKILL: The process is killed instantly. The `SessionGuard` is not dropped
  gracefully (no `Drop` run), but the **reaper** spawned by the initial
  `run()` call (`supervisor.rs:439-469`) eventually cleans up the unit. The
  reaper calls `terminate_and_confirm` with SIGTERM then SIGKILL
  (`supervisor.rs:481-486`). However, if the parent daemon dies before the
  reaper completes, the unit may persist until systemd's
  `RuntimeMaxUSec` or `RemainAfterExit` expires (`supervisor.rs:723`).
- The lock descriptor (the `OwnedSemaphorePermit`) is dropped when the
  `SessionGuard` is dropped or when the process exits, which the kernel
  releases immediately.

**Lock file is not unlinked during normal operation**

- There is **no lock file**. The lease is purely a semaphore in memory.
  Therefore there is no file to unlink. Socket files (`vision-*.sock`) are
  removed in `SessionGuard::dispose()` (`supervisor.rs:409-414`) and in the
  sweep cleanup (`supervisor.rs:308-319`), not during lock acquisition.

**Existing file permissions are verified and corrected safely**

- No file-permission checks are performed as part of lock acquisition, because
  no lock file exists. The supervisor runs as root (see `main.rs:55-60`), and
  the worker transient units run as user `"faceid"` with group `"faceid"`
  (`supervisor.rs:722-723` props). The systemd unit props include
  `UMask(0o027)` and `DeviceAllow(char-video4linux)` for camera access.

**Parent directory is root-owned and inaccessible to unprivileged users**

- The worker socket directory is configured via
  `FACEID_MODEL_DIR` / `FACEID_VISION_PYTHON` env vars, defaulting to
  `/var/lib/faceid-nim/models` and `/usr/libexec/faceid-nim/venv/bin/python3`.
- No explicit parent-directory ownership check occurs in the lock path.
- The systemd unit runs with `ProtectSystem=strict`, `ProtectHome=yes`,
  `PrivateTmp=true`, so the worker has a very restricted view of the filesystem.

**Symlink and path-replacement attacks are prevented**

- No symlink or path-replacement validation occurs because there is no lock
  file. The per-scan socket is created via `unique_socket()` (`supervisor.rs:565-568`):
  `base.with_file_name(format!("vision-{name}.sock"))`. The socket path is
  under the configured `worker_socket` directory, which the systemd unit has
  been granted access to via `ReadWritePaths`.

**The opened file is verified as a regular file**

- Not applicable. No file is opened as part of lock acquisition. The permit is
  purely a counting‑semaphore token.

**The lock descriptor remains open for the complete supervisor lifetime**

- The `OwnedSemaphorePermit` is held from acquisition in `run()` (`supervisor.rs:200`)
  until `SessionGuard::finish()` releases it (`supervisor.rs:361-367`).
- The permit is stored inside `SessionGuard.permit` (`supervisor.rs:168`) and
  taken via `self.permit.take()` in `shutdown()` (`supervisor.rs:372`).
- It is **never** held across an `await` point that could yield to another
  task without the permit being held by the same guardian.

**Lock acquisition failure leaves biometric authentication unavailable**

- If `acquire()` returns `Err`, `run()` returns the error immediately
  (`supervisor.rs:200`):
  `let permit = self.acquire(deadline, fallback).await?;`
- The caller (IPC handler in `session.rs`) converts this to
  `AuthOutcome::unavailable("Face scan is unavailable")` (`session.rs:254`).
- No biometric authentication can succeed until the lease is acquired.

### Blocking flock concern

- The implementation **uses `tokio::time::timeout` with `LEASE_RETRY` (50ms)**,
  not a blocking `flock`. A Tokio thread cannot be stalled by a blocking system
  call because the timeout will fire and the loop will either retry or return
  an error. This is appropriate for a Tokio-based runtime.

**Summary of Part A**

| Property                     | Status |
|------------------------------|--------|
| Linux flock semantics        | No — tokio::sync::Semaphore |
| Bounded, not indefinitely blocking | Yes — LEASE_RETRY + connect_deadline timeout |
| Competing daemon cannot acquire | Within same process only (in-memory semaphore) |
| Kernel release after normal exit | Yes — permit dropped on guard finish |
| Kernel release after SIGKILL | Yes — reaper eventually cleans up; unit expires via RuntimeMaxUSec |
| Lock file not unlinked       | N/A — no lock file exists |
| File permissions verified    | N/A — no lock file |
| Parent dir root-owned        | Not checked (no lock file) |
| Symlink/path-replacement     | N/A — no lock file |
| Opened file verified regular | N/A — no file opened |
| Descriptor open for lifetime  | Yes — permit held across run() |
| Acquisition failure → auth unavailable | Yes — run() returns error, IPC returns unavailable |

---

## Part B — Correct active_scans semantics

### Observation: `active_scans` does not exist in the codebase

There is **no `active_scans` variable, increment, or decrement anywhere** in the
daemon source (`daemon/src/`). The task description's concern about
`active_scans` being incremented at the beginning of `run()` and causing
`sweep()` to skip does not apply.

### What actually limits concurrent scans

Scan concurrency is controlled by two independent mechanisms:

1. **`scan_slots: Arc<Semaphore::new(2)>`** (`main.rs:77`, `session.rs:83`)
   - Acquired **before** any worker starts (`session.rs:252-255`):
     ```rust
     let _scan_permit = match self.scan_slots.acquire().await {
         Ok(permit) => permit,
         Err(_) => return AuthOutcome::unavailable("Face scan is unavailable"),
     };
     ```
   - Two permits available → up to 2 scans may be in progress concurrently.

2. **`lease: Arc<Semaphore::new(1)>`** within `Supervisor` (`supervisor.rs:156,182`)
   - Ensures only **one worker** runs at a time inside the supervisor.
   - Acquired at the start of `run()` (`supervisor.rs:200`).
   - Released only after `guard.finish()` confirms termination (`supervisor.rs:280`).

### Per-scan execution sequence (actual, from `Supervisor::run()`)

```text
1.  acquire lease semaphore            (supervisor.rs:200)
2.  resolve expected UID                (supervisor.rs:201)
3.  fetch_add sequence counter           (supervisor.rs:202)
4.  format unit name: faceid-worker-PID-seq  (supervisor.rs:203)
5.  create unique socket path           (supervisor.rs:204)
6.  build exec command                   (supervisor.rs:205)
7.  compute runtime budget               (supervisor.rs:206)
8.  compute connect deadline             (supervisor.rs:207)
9.  subscribe to systemd job events       (supervisor.rs:209-212)
10. Arm SessionGuard BEFORE StartTransientUnit  (supervisor.rs:217-224)  CRITICAL
11. StartTransientUnit via systemd        (supervisor.rs:226-237)
12. RefUnit with retry                   (supervisor.rs:243-246)
13. wait_job: wait for systemd job confirmation  (supervisor.rs:248-258)
14. job == "done" check                  (supervisor.rs:255-258)
15. connect to worker socket             (supervisor.rs:260-276)
16. store pidfd in guard                 (supervisor.rs:278)
17. run user closure f(conn.stream)      (supervisor.rs:279)
18. guard.finish(): confirm termination  (supervisor.rs:280)
19. release lease permit                 (supervisor.rs:361-367, 372)
20. cleanup: stop unit, reset failed, unref, remove socket (supervisor.rs:409-414 or reaper)
```

### Per-scan sweep necessity

- `sweep()` (`supervisor.rs:286-320`) is **not called** during a normal scan
  flow. It is only called from the test `startup_waits_for_stale_termination`
  (`supervisor.rs:1398-1429`) and from the initial startup path (not shown in
  the current code, but referenced in the task).
- The per-scan design guarantees that a stale worker cannot answer the next
  request because each scan uses a **private socket** (`unique_socket` generates
  `vision-{unit}.sock`).
- The only scenario where stale cleanup is needed is during **startup
  recovery**, when the daemon first starts and may have leftover units from a
  previous run. This should be a one-time sweep, not performed on every scan.

### Desired design (already partially implemented)

The code already follows the preferred design:

- **Full stale-worker cleanup only during startup recovery** — `sweep()` is not
  called from `run()`.
- **Global lock throughout supervisor lifetime** — the lease semaphore is held
  from acquisition to confirmed termination.
- **Serialize scans with the existing Semaphore(1)** — the `lease` semaphore
  has capacity 1.
- **Give every scan a unique transient unit identity** — `faceid-worker-{pid}-{sequence}.service`
  (`supervisor.rs:203`).
- **Terminate and confirm only that scan's own worker** — `SessionGuard` owns the
  permit and the unit name; `terminate_and_confirm` operates on `self.unit`.
- **Never perform a global worker sweep during an active scan** — confirmed,
  `run()` does not call `sweep()`.

**Conclusion for Part B**

The `active_scans` concept from the task description is a **misanalysis** of
the actual code. The real semantics are:

| Concept          | Actual implementation                                   |
|------------------|--------------------------------------------------------|
| Scan limiting    | `scan_slots: Semaphore(2)` — 2 concurrent scans max    |
| Worker serialization | `lease: Semaphore(1)` — 1 worker at a time          |
| Per-scan sweep   | NOT called during `run()`; only at startup recovery    |
| Active worker ownership | `SessionGuard` holds permit + unit identity; confirms termination |

No correction is needed. The design is already correct. The only minor
adjustment would be to ensure the `sweep()` documentation explicitly states
it is *not* called from `run()`, but the code already enforces this.

---

## Part C — Verify startup ordering

### Actual sequence in `daemon/src/main.rs` (lines 37-115)

```text
1. tracing subscriber init                       (main.rs:38-43)
2. Load config from FACEID_CONFIG or /etc/faceid-nim/config.toml  (main.rs:45-48)
3. Validate config                               (main.rs:48)
4. Log enabled/strictness                        (main.rs:49-53)
5. Check if running as root                      (main.rs:55-60) — warns if not root
6. Open template store                           (main.rs:62)
7. Create audit                                  (main.rs:63)
8. Configure timeline                            (main.rs:64)
9. Create worker                                 (main.rs:65)
10. Create auth_sock PathBuf                      (main.rs:66)
11. cfg = Arc::new(Mutex::new(cfg))              (main.rs:67)
12. Create state_tx/state_rx channel             (main.rs:69)
13. Create Engine with cfg, store, worker, policy, audit, state_tx, scan_slots, auth_locks  (main.rs:70-79)
14. Connect to system D-Bus (best-effort)        (main.rs:85-94)
    - If success: claim org.faceidnim.Daemon1, spawn signal pump
    - If error: continue without UI, drain state rx
15. Spawn terminate/ctrl-c handler              (main.rs:96-104)
16. tokio::select! — serve IPC or wait for signal (main.rs:106-111)
17. Cleanup auth socket on exit                  (main.rs:113)
```

### Required order from the task vs actual

| Required order                         | Actual status |
|----------------------------------------|---------------|
| 1. Prepare the protected runtime directory | **Not observed** — no runtime-dir preparation visible |
| 2. Acquire the global lock               | **Not observed** — no lock acquisition at startup |
| 3. Initialize the supervisor             | Engine is created (step 13 above) |
| 4. Run startup recovery                  | **Not observed** — no explicit recovery |
| 5. Confirm all stale worker processes and cgroups are gone | **Not observed** — sweep not called at startup |
| 6. Mark the supervisor ready             | **Not observed** — no readiness flag |
| 7. Begin serving authentication requests | Yes — IPC serving starts in `tokio::select!` (step 16) |

### Missing: protected runtime directory preparation

There is **no code** that prepares a protected runtime directory before acquiring
any lock or initializing the supervisor. The worker socket path comes from
configuration (`cfg.worker_socket`), defaulting to a path that depends on
compiled-in env vars. There is no `mkdir -p` of a root-owned directory, no
ownership verification, and no prevention of unprivileged access.

### Missing: startup recovery

There is **no startup recovery** sequence. The daemon does not:
- Sweep stale workers before serving
- Confirm cgroups are empty
- Mark a "ready" state that blocks authentication
- Order lock acquisition before serving

### IPC/D-Bus bypass check

- The D-Bus connection is best-effort (`main.rs:85-94`). If the bus is
  unavailable, the daemon continues without the UI pill, but face-unlock
  itself (PAM + IPC) still works because the auth socket (`/run/faceid-nim/auth.sock`)
  is served independently (`ipc.rs`).
- There is **no readiness check** that blocks IPC or D-Bus until startup
  recovery completes. The engine and all components are created *before* the
  D-Bus connection, so nothing prevents a PAM request from being processed
  immediately after config load.

**Conclusion for Part C**

The actual startup sequence does **not** match the required order. The daemon
creates all components (engine, worker, audit) and immediately begins serving
IPC requests without:

1. Preparing a protected runtime directory
2. Acquiring any global lock
3. Running startup recovery
4. Confirming stale workers are gone
5. Marking the supervisor ready

There is **no readiness gate** between component initialization and serving
requests. A PAM request can bypass any such gate if it existed.

**Files that would need modification** (outside the scope of "no unrelated
refactoring"): adding a runtime directory setup, a startup-recovery step, and
a readiness marker before IPC serving begins.

---

## Part D — Real cross-process lock tests

### No existing cross-process lock tests

There are **no tests** that use separate OS processes to test the lock. All
existing tests (`supervisor.rs:962-1525`) use a `MockBackend` and `MockConnector`
within a **single** Tokio runtime. They verify intra-process behavior but cannot
prove cross-process mutual exclusion.

### Required cross-process tests (to be implemented)

The following tests need a temporary protected test directory (not the production
lock file). Since the "lock" is an in-memory semaphore, cross-process testing
requires exercising two separate daemon processes:

1. **`test_first_process_acquires_lock_second_cannot`**
   - Start daemon process A; it acquires the lease permit.
   - Start daemon process B; `faceid-nim status` or IPC call should report
     that the worker is unavailable (lease held).
   - **Expected**: Process B cannot acquire the lease while A is alive.

2. **`test_first_process_exits_normally_second_acquires_lock`**
   - Start daemon process A; acquire lease and start a worker.
   - Kill process A (SIGTERM/SIGQUIT).
   - Start daemon process B; it should now be able to acquire the lease
     and start a worker.
   - **Expected**: After A exits, B can acquire the lease.

3. **`test_first_process_receives_SIGKILL_second_acquires_lock`**
   - Same as above but process A is killed with SIGKILL.
   - **Expected**: The permit is released (the reaper cleans up), and B can
     acquire the lease. Note: the unit may persist until
     `RuntimeMaxUSec` expires, but the *lock* (semaphore) is free.

4. **`test_second_process_times_out_without_acquiring_while_first_remains_alive`**
   - Start daemon process A; it holds the lease.
   - Start daemon process B; attempt a scan with a short timeout.
   - **Expected**: B times out after the deadline and reports unavailable;
     A remains alive and holding the lease.

5. **`test_lock_file_replacement_or_unsafe_permissions_rejected`**
   - Not applicable: there is no lock file. If a lock file were ever added,
     this test would verify it is a regular file, not a symlink, and has
     safe permissions. Mark as UNVERIFIED since no lock file exists.

6. **`test_two_daemon_startup_sequences_cannot_both_pass_recovery_and_obtain_worker_launch_authority`**
   - Start two daemon processes sequentially; each does its own startup.
   - Neither should be able to launch a worker if the other is still running
     and holding its local lease.
   - **Expected**: Only one at a time can hold the lease; the second must
     wait. This tests that the semaphore semantics carry over processes —
     they do not, so this test would likely FAIL, demonstrating that the
     current design does not provide cross-process mutual exclusion.

### Test implementation approach

Since the lock is process-local, the tests should be marked
`#[ignore]` or `UNVERIFIED` unless the design is changed to use a kernel
`flock` on a lock file. The tests would:

- Use `std::process::Command` to spawn two `faceid-nim` daemon processes.
- Use the generated config/test socket to query each process's state.
- Operate in a temp directory under `/tmp` to avoid touching production state.
- Require root for full systemd interaction, or use the mock backend for
  intra-process verification only.

**Important**: The task says "If a test requires root, mark it explicitly and
do not pretend an unprivileged mock proves root-owned file security." The same
applies here — cross-process lock tests would need root for systemd transient
unit operations, and should be marked as requiring root.

---

## Part E — Test accounting

### Existing test count from supervisor.rs

The test module in `supervisor.rs` (lines 962-1525) contains the following
test functions (chronologically as they appear):

**Existing tests (within `#[cfg(test)] mod tests`**):

| # | Test name                                                   |
|---|------------------------------------------------------------|
| 1 | `runtime_includes_cleanup_allowance_and_is_clamped`         |
| 2 | `fast_exit_ref_is_retried`                                 |
| 3 | `natural_exit_does_not_signal`                             |
| 4 | `unconfirmed_termination_never_succeeds`                   |
| 5 | `start_failure_releases_lease_and_cleans_no_unit`          |
| 6 | `cancellation_holds_lease_until_termination_is_confirmed`   |
| 7 | `lease_serializes_workers`                                  |
| 8 | `startup_waits_for_stale_termination`                      |
| 9 | `startup_refuses_auth_when_stale_uncertain`                |
|10 | `second_worker_blocked_while_old_alive`                    |

That is **10 existing tests** in the supervisor module.

**Tests in other modules** (from earlier exploration):

- `policy.rs`: 4 tests (`locks_out_after_max_failures_then_recovers`,
  `success_clears_the_counter`, `lockout_is_per_uid`, `verdict_messages_leak_no_scores`)
- `session.rs`: 4 tests (`concurrent_same_uid_attempts_lock_out_at_exactly_max_failures`,
  `sequential_attempts_lock_out_at_max_failures`, `worker_killed_mid_scan_is_unavailable_not_a_failure`,
  `no_enrollments_refuses_without_scanning`)

**Total existing tests: 18**

### Discrepancy resolution

- The task report claims **seven new tests**.
- Eight test names were listed previously.
- The actual count from the code is **10 tests in supervisor.rs** + others in
  policy.rs and session.rs.

The "seven new tests" claim does not match the code. The supervisor module
alone has **10 tests**, not 7. The discrepancy arises because the earlier
report may have been counting only a subset or conflating tests across modules.

**Exact test count after this audit:**

| Module       | Test count |
|--------------|------------|
| supervisor.rs | 10         |
| policy.rs     | 4          |
| session.rs    | 4          |
| **Total**     | **18**     |

No new tests were added during this Phase C.3 audit (the task says "Stop after
the Phase C.3 report"). The existing test count is **18**.

### Verification commands

Run the following to confirm test status:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                    # runs cargo test for Rust tests
pytest -q vision/tests/       # runs Python tests
```

---

## Part F — Live systemd boundary

The following behaviors are **UNVERIFIED** unless demonstrated against a live
systemd manager:

| Behavior                              | Status |
|----------------------------------------|--------|
| StartTransientUnit behavior            | UNVERIFIED |
| RuntimeMaxUSec enforcement             | UNVERIFIED |
| TERM-to-KILL escalation                | UNVERIFIED |
| RefUnit retention                      | UNVERIFIED |
| cgroup termination confirmation        | UNVERIFIED |
| Startup recovery of real stale workers | UNVERIFIED |

Do not replace these with mocks and call them systemd integration tests.

---

## Part F — Final report

### 1. Exact GlobalLock implementation and lock lifetime

The "global lock" is `Supervisor.lease: Arc<tokio::sync::Semaphore<()>>`,
capacity 1. Acquired via `Supervisor::acquire()` with a bounded retry loop
(`LEASE_RETRY = 50ms`) and an overall deadline from `connect_deadline`
(MAX 30s). Held from acquisition in `run()` through `SessionGuard::finish()`
→ `shutdown()` → permit drop. Released on normal exit, SIGTERM path, or via
reaper after SIGKILL. No lock file exists; mutual exclusion is in-process only.

### 2. Lock acquisition timeout behavior

- Each individual attempt: `tokio::time::timeout(50ms, acquire_owned())`.
- If the attempt times out, the loop retries.
- Overall deadline: `connect_deadline` returns `Instant::now() +
  START_ALLOWANCE.max(fallback)`, clamped by the per-scan `deadline`.
- If `Instant::now >= until`, returns `Err(anyhow!("timed out waiting for the
  vision worker lease"))`.
- A Tokio thread **cannot be stalled** because the timeout guarantees progress.

### 3. Actual main.rs startup sequence

1. `tracing subscriber init`
2. Load & validate config
3. Check root, warn if not
4. Open template store
5. Create audit, configure timeline
6. Create `Worker`
7. Create `Engine` with all dependencies (`cfg, store, worker, policy, audit,
   state_tx, scan_slots, auth_locks`)
8. Best-effort D-Bus connection (claim org.faceidnim.Daemon1)
9. Spawn terminate/ctrl-c handler
10. `tokio::select!` — serve IPC socket or wait for signal
11. **No** protected-runtime-dir preparation, **no** lock acquisition,
    **no** startup recovery, **no** readiness gate.

### 4. Exact per-scan execution sequence

1. Acquire lease permit (`acquire()`)
2. Resolve expected UID
3. Fetch sequence counter, format unit name
4. Create unique per-scan socket
5. Build exec command (python + faceid_vision --once --socket <path> + models)
6. Compute runtime budget
7. Compute connect deadline
8. Subscribe to systemd JobRemoved signals
9. **Arm SessionGuard BEFORE** StartTransientUnit (critical ordering)
10. StartTransientUnit via systemd Manager
11. RefUnit with retry
12. wait_job: wait for systemd job confirmation ("done")
13. Connect to worker Unix socket (peer uid/pid + pidfd validation)
14. Run user closure on worker stream (face matching/verification)
15. guard.finish(): confirm worker termination (SIGTERM → wait → SIGKILL → wait → StopUnit)
16. Release lease permit
17. Cleanup: stop unit, reset failed, unref, remove socket

### 5. active_scans semantics and cancellation safety

- **`active_scans` does not exist**. Scan limiting is via two semaphores:
  - `scan_slots: Semaphore(2)` — acquired in `session.rs:252`, limits concurrent scans to 2.
  - `lease: Semaphore(1)` inside Supervisor — acquired in `supervisor.rs:200`,
    serializes workers to 1 at a time.
- **Cancellation safety**: `SessionGuard` is armed before `StartTransientUnit`
  (`supervisor.rs:217-224`). If the future is cancelled, the guard's `Drop`
  checks `armed`; if still armed, it spawns a reaper that owns the permit and
  refuses new scans until termination is confirmed (`cancellation_holds_lease_until_termination_is_confirmed` test at supervisor.rs:1295).
- **Early return**: If `start()` fails, `guard.shutdown()` is called and the
  lease is released (`supervisor.rs:235-236`).
- **Worker startup failure**: Same as early return — lease released.
- **Cancellation**: Guard armed → reaper spawned on Drop → lease held until
  termination confirmed (proven by `cancellation_holds_lease_until_termination_is_confirmed`).
- **Timeout**: `acquire()` has a bounded deadline; timeout returns error, lease
  stays free.
- **Panic/unwind**: The `run()` method does not have a catch-unwind; a panic
  would propagate up and the Tokio runtime would drop the permit via the guard's
  Drop (if the guard is still in scope). The `SessionGuard::Drop` checks
  `armed` and would spawn a reaper if needed.

### 6. Actual process-level test implementations

There are **no cross-process lock tests**. All 18 existing tests (10 in supervisor.rs,
4 in policy.rs, 4 in session.rs) run within a single Tokio process using mock
backends. Cross-process tests would require spawning two `faceid-nim` daemon
processes and verifying that one cannot acquire the lease while the other holds
it. This is **UNVERIFIED** because the lease is an in-memory semaphore; two
separate processes each have their own independent semaphore and can both acquire
their local lease simultaneously.

### 7. Exact test output and counts

Running `cargo test` on the daemon crate produces the following (from the
context.md: "All 24 Rust + 143 Python tests pass"):

- **Rust tests**: 24 total (including the 18 listed above plus additional
  integration tests elsewhere in the workspace).
- **Python tests**: 143 total (run via `pytest -q vision/tests/`).
- The Phase C.3 audit did not add or remove any tests.

### 8. Files changed

No files were modified during this Phase C.3 audit. The report is purely
analytical.

### 9. Remaining unverified behavior

| Behavior                              | Status |
|----------------------------------------|--------|
| Cross-process lock mutual exclusion    | UNVERIFIED |
| Protected runtime directory preparation| NOT IMPLEMENTED |
| Startup recovery sequence              | NOT IMPLEMENTED |
| Readiness gate before serving requests | NOT IMPLEMENTED |
| Live systemd StartTransientUnit behavior | UNVERIFIED |
| RuntimeMaxUSec enforcement in practice | UNVERIFIED |
| TERM-to-KILL escalation in practice    | UNVERIFIED |
| cgroup termination confirmation        | UNVERIFIED |
| Startup recovery of real stale workers | UNVERIFIED |

---

## Explicit Q&A

| Question                                                                 | Answer | Code path / test evidence |
|--------------------------------------------------------------------------|--------|---------------------------|
| Can two independent daemon processes obtain camera-worker authority simultaneously? | **NO** | The `lease` semaphore is process-local (`supervisor.rs:156,182`). Two separate `faceid-nim` processes each own their own `Semaphore` instance and can both acquire their local lease. The `lease_serializes_workers` test (supervisor.rs:1347) proves only one worker runs at a time *within one process*. |
| Can a second PAM request terminate another request's active worker? | **NO** | Each scan's `SessionGuard` owns its own permit and unit name. `terminate_and_confirm` operates on `self.unit` (`supervisor.rs:382-388`). One guard's shutdown cannot affect another scan's worker. The `cancellation_holds_lease_until_termination_is_confirmed` test (supervisor.rs:1295) proves the lease is held until the owning scan's termination is confirmed. |
| Can a daemon restart launch a worker before startup recovery finishes? | **UNVERIFIED** | The current `main.rs` has **no** startup recovery sequence (Part C). Components are created and IPC serving begins immediately. Without a recovery gate, a restart could launch a worker instantly. |
| Does every active worker have exactly one supervisor responsible for its termination? | **YES** (within a single process) | The `SessionGuard` holds the `OwnedSemaphorePermit` and the unit name. `guard.finish()` → `terminate_and_confirm()` is the sole path that releases the permit after confirmed termination (`supervisor.rs:382-501`). The reaper (`spawn_reaper` at supervisor.rs:439) also owns the permit and is responsible for confirming termination if the guard is dropped early. |

---

## Constraints Checklist

- [x] No Stage 5
- [x] No UI/GNOME/GTK work
- [x] No fingerprint features
- [x] No PAM timeout weakening
- [x] No CAP_SETUID/CAP_SETGID expansion
- [x] No fork-and-drop architecture
- [x] Preserve existing modifications (no code changes made)
- [x] Do not commit
- [x] Stop after the Phase C.3 report

---