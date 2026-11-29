# Fingerprint support in faceid-nim

This document explains the fingerprint feature end to end: which files own
which job, how a scan actually travels from the reader to a PAM decision,
how enrollment works in the settings app, what is stored where, and what
breaks or changes behaviour when a given file is edited.

Fingerprint is **optional** and **off by default**. It is a fallback after a
face miss, never a replacement for the password. Nothing changes how the
machine authenticates until a user explicitly enables it in the app.

---

## 1. What the feature does, in one paragraph

On a scan, the privileged daemon (`faceid-nimd`) first runs the normal face
leg. If the face is rejected or the camera side is unavailable — and only if
there was **no liveness/spoof veto** — the daemon announces a stage change,
claims the first fingerprint reader through `fprintd`, verifies the allowed
fingers inside the remaining PAM deadline, and converts the result into a
normal auth outcome. A match unlocks, an explicit no-match is counted as one
locked-out failure, and any infrastructure problem (no reader, busy reader,
no prints, timeout, `fprintd` down) falls through to the password without
counting as a failure. Enrollment and print management go through a separate
D-Bus interface guarded by polkit; the app never talks to `fprintd` directly.

---

## 2. File structure

### 2.1 Source tree

```
daemon/
├── src/
│   ├── fingerprint.rs          # fprintd D-Bus client, backend seam, mock, verdicts
│   ├── fingerprint_dbus.rs     # org.faceidnim.Fingerprint1 (app management API)
│   ├── session.rs              # face -> fingerprint decision chain, lockout, audit
│   ├── ipc.rs                  # PAM auth socket + live stage lines (pam_info)
│   ├── config.rs               # fingerprint / fingerprint_after_face_ms / fingers
│   ├── authz.rs                # polkit action checks used by Fingerprint1
│   ├── dbus.rs                 # org.faceidnim.Daemon1, TestScan, Diagnostics
│   └── main.rs                 # wires the Engine and registers both D-Bus objects
app/
├── faceid_app/
│   ├── fingerprint_ui.py       # GTK4 UI: backend client, enrollment dialog, manager
│   ├── main.py                 # Overview / Identities / Settings / Fingerprint /
│   │                           # Security / Diagnostics pages and refresh logic
│   └── style.css               # segmented-ring pulse/shake keyframes for enroll
├── data/gschema.xml            # fingerprint settings keys (mirrors Config)
└── tests/
    ├── test_fingerprint_ui.py              # mock backend flow: retry/complete/verify
    ├── test_fingerprint_ui_integration.py  # app page/wiring source checks
    ├── test_dbus_policy.py                 # Fingerprint1 members are enumerated
    └── test_ui_animation_wiring.py         # sidebar page order
pam/pam_faceid.c                # sends timeout_ms, prints every info line via pam_info
shell-ext/faceid@nim/
├── extension.js                # maps ScanState -> HUD stage text
├── pill.js                     # SCAN_TEXT, setStageText(), scan glyph animation
└── dbusClient.js               # listen-only ScanState subscriber
shell-ext/tests/test-auth-stage.mjs  # HUD stage text/no-flash checks
packaging/
├── dbus/org.faceidnim.Daemon1.conf   # system-bus allowlist for Fingerprint1
├── polkit/org.faceidnim.policy       # enroll / delete / test authorisation
├── debian/control                    # Recommends: fprintd
├── pam-configs/faceid-nim            # PAM profile (Default: no)
└── systemd/*.service                 # daemon + worker + model fetch units
docs/HARDWARE_TEST_CHECKLIST.md   # physical-reader validation steps
scripts/verify_cross_distro.sh    # metadata, PAM profile, gschema, C build checks
```

### 2.2 Installed locations (after `dpkg -i`)

| Path | Contents |
|---|---|
| `/usr/libexec/faceid-nim/faceid-nimd` | Compiled daemon, includes both D-Bus interfaces |
| `/usr/libexec/faceid-nim/venv/` | Worker venv (vision stack; fingerprint is in the daemon) |
| `/usr/share/faceid-nim/app/faceid_app/` | `main.py`, `fingerprint_ui.py`, `style.css` |
| `/usr/share/gnome-shell/extensions/faceid@nim/` | `extension.js`, `pill.js`, `dbusClient.js` |
| `/usr/share/dbus-1/system.d/org.faceidnim.Daemon1.conf` | Bus policy |
| `/usr/share/polkit-1/actions/org.faceidnim.policy` | Polkit actions |
| `/lib/x86_64-linux-gnu/security/pam_faceid.so` | PAM module |
| `/etc/faceid-nim/config.toml` | `fingerprint`, `fingerprint_after_face_ms`, `fingers` |
| `/var/log/faceid-nim/audit.log` | Auth outcomes, including `fingerprint_*` reasons |

Fingerprints themselves are **never** stored by faceid-nim. They live in
`fprintd` (normally under `/var/lib/fprintd/`), owned by root and managed
through `fprintd`'s own polkit rules.

---

## 3. Runtime architecture

```
 lock screen / sudo / polkit
          |  pam_info()
          v
   pam_faceid.so ---- Unix socket ----> faceid-nimd (ipc.rs)
                                          |
                          session.rs: face leg -> fingerprint leg
                                          |                |
                                    worker (vision)     fingerprint.rs
                                                           |
                                                      fprintd (system bus)
                                                           |
                                                      physical reader
          ^                                      ^
          | ScanState (D-Bus signal)             | polkit + uid checks
   GNOME Shell extension                    app/faceid_app/fingerprint_ui.py
          |                                      |
        HUD text                    Fingerprint1 D-Bus management API
```

Two separate D-Bus interfaces exist:

- **`org.faceidnim.Daemon1`** — read-only scan state (`ScanState` signal),
  diagnostics, settings, `TestScan`. Emitted by the engine, consumed by the
  shell HUD and the app.
- **`org.faceidnim.Fingerprint1`** — app-side print management:
  `GetState`, `EnrollFinger`, `VerifyFinger`, `DeleteFinger`,
  `EnrollProgress` signal. Implemented in `fingerprint_dbus.rs`, registered
  at `/org/faceidnim/Fingerprint1` in `main.rs`.

The bus allowlist only lets calls reach the daemon; **authorisation happens
inside every method** with the caller's uid resolved from the bus sender.

---

## 4. Backend: `daemon/src/fingerprint.rs`

This is the whole fprintd integration. Layering, bottom to top:

1. **`Backend` trait** — one method per fprintd D-Bus operation
   (`discover`, `info`, `enrolled`, `subscribe`, `claim`, `release`,
   `verify_start`, `verify_stop`, `enroll_start`, `enroll_stop`,
   `delete_finger`, `delete_all`).
   `subscribe` must run **before** claim/start, otherwise a fast result can
   be missed while the signal match rule is still propagating.

2. **`Fprintd`** — the real `Backend`, a zbus client for
   `net.reactivated.Fprint` on the system bus. It maps D-Bus **error names**
   (never message text) into typed errors.

3. **`UnavailableBackend`** — used at startup when the system bus cannot be
   reached. Every call returns `NoService`, so a missing `fprintd` is an
   *unavailable* state, never a judged failure.

4. **`mock::MockBackend`** — dependency-free test double used by the Rust
   tests. It records the exact call order so tests can assert the lifecycle
   without hardware.

5. **`Client<B: Backend>`** — owns all lifecycle policy above the seam:
   - `verify()` — discover → subscribe → claim → `VerifyStart` → wait on
     status events → always `VerifyStop` + `Release` before returning.
   - `enroll()` — discover → subscribe → claim → `EnrollStart` → relay
     stage progress on an optional channel → always `EnrollStop` +
     `Release`.
   - `delete_finger()` / `delete()` — claim → delete → always release.
   - `verify_plan()` — empty `fingers` means fprintd's `"any"`; a non-empty
     list verifies each finger in turn **inside one shared deadline**.
   - `finish_verify()` / `finish_enroll()` — single cleanup choke point:
     stop + release with no early `?`, and cleanup errors are logged but
     never rewrite the verdict.

6. **`DynFprint`** — object-safe boxed wrapper used by `Engine` and by the
   `Fingerprint1` interface (`enrolled_probe`, `verify_boxed`,
   `reader_present`, `enroll_boxed`, `delete_finger_boxed`). It exists so
   `Engine` stays a plain type instead of being generic over a backend.

7. **Typed model**: `FprintError` (NoService, NoDevice, AlreadyInUse,
   PermissionDenied, NoPrints, DeviceGone, NotClaimed, Dbus, Internal),
   `Verdict` (Match / NoMatch / Unavailable / Timeout / Cancelled / Error),
   `EnrollOutcome` (Completed / Duplicate / DataFull / Failed / Unavailable /
   Timeout / Cancelled / Error), `EnrollProgress`, `Subscription`, and the
   fprintd status-word tables (`V_RETRIES`, `E_STAGE`, `E_RETRIES`,
   `E_COMPLETED`, `E_DUP`, `E_FULL`). Only `Match` and `NoMatch` are judged
   authentication decisions; everything else falls through.

`is_known_finger()` is the single vocabulary of legal fprintd finger names;
config validation and `Fingerprint1` both use it.

---

## 5. Unlock flow, step by step

1. `pam_faceid.so` connects to `/run/faceid-nim/auth.sock`, sends
   `{op:auth, user, service, timeout_ms}` and waits for line replies.
2. `ipc.rs` immediately writes an `info` line:
   `Scanning face… (or enter password)`. `pam_info()` prints it in the
   terminal/native prompt; the GNOME pill shows `Scanning face…`.
3. `session.rs` runs the face leg. On success → `ok`, no fingerprint.
4. On a liveness veto → `denied` with `liveness_deny:*`; **the fingerprint
   leg is skipped entirely**.
5. On face mismatch or camera-side failure, and `cfg.fingerprint == true`:
   - `FINGERPRINT_FALLBACK_INFO` is sent to the PAM caller via a per-attempt
     task-local channel, scoped in `ipc.rs` so overlapping scans cannot
     cross-talk;
   - `ScanState::FingerprintFallback` is emitted for the shell HUD, which
     calls `setStageText()` to change the label **in place** (no reset, no
     flash) to `Place finger on reader (or enter password)`;
   - `fingerprint_fallback()` calls `fingerprint_leg()`, which checks the
     reader, the enrolled prints and the allowed-finger list, then runs
     `DynFprint::verify_boxed` inside `min(remaining PAM budget,
     fingerprint_after_face_ms)`.
6. The result is translated in `fingerprint_fallback()`:
   | Result | Outcome | Audit reason |
   |---|---|---|
   | `Match(f)` | success | `fingerprint_match:<f>` |
   | `NoMatch` | denied, one lockout failure | `fingerprint_no_match` |
   | deadline expired | denied | `fingerprint_deadline_expired` |
   | reader timeout | unavailable | `fingerprint_timeout` |
   | no device / busy / no prints / service down | unavailable | `fingerprint_unavailable:<reason>` |
   | leg skipped | face result stands | `fingerprint_skipped:<why>` appended |
7. `ipc.rs` writes the final `ok` / `denied` / `unavail` line. PAM falls
   through to the password on anything except `ok`.

The absolute deadline comes from PAM and is shared by both legs; the
fingerprint window can never extend it.

---

## 6. Enrollment UI, the four states

`app/faceid_app/fingerprint_ui.py` owns all GTK fingerprint UI.

1. **Finger selector** — `FingerprintSettingsGroup` is an
   `Adw.PreferencesGroup` that reads `GetState`, shows enrolled fingers with
   test and delete buttons, and offers a finger combo plus a Scan button.
   If the reader is absent it shows only `No fingerprint reader detected`.

2. **Touch/swipe progress** — `FingerprintEnrollDialog` drives the segmented
   `FingerprintRing` and a `GtkProgressBar` from `EnrollStatus` signals:
   - `enroll-stage-passed` → increment progress, green pulse
     (`fingerprint-pulse-green`), text `Good — lift finger, then touch again.`
   - `enroll-retry-scan` / `-swipe-too-short` / `-finger-not-centered` /
     `-remove-and-retry` → amber shake (`fingerprint-shake-amber`) and
     specific guidance. `RETRY_MESSAGES` says `Swipe slower — try again.`
     and `Finger not centered — try again.` **without resetting progress**.

3. **Completion / test** — `enroll-completed` sets the ring to success, shows
   `Fingerprint ready for unlock`, hides Cancel/Retry, and reveals the
   **Test Scan** button which calls `VerifyStart` through `VerifyFinger`.

4. **No hardware / error** — empty `GetDevices()` or a D-Bus failure keeps
   the dialog clean; `friendly_error()` maps raw D-Bus names to actionable
   text, and the mock backend (`FACEID_MOCK_FPRINT=1`) drives the same
   signals without a reader.

`main.py` additionally exposes fingerprint state on every page: Overview
status switch + row, Identities enrolled counts and "Try it out" actions
(the new fingerprint enroll button is labelled literally **ADDD**), a
top-level **Fingerprint** page, Security detail, and Diagnostics values.
`_update_fingerprint_rows()` is the single mirror function fed by
`_apply_refresh()` from `diagnostics().fingerprint` and `GetState`.
The three enable switches mirror each other; the Settings switch owns the
save through `on_setting_changed()` → `SetSettings`, so only one write
happens per toggle.

---

## 7. Configuration and security boundaries

`config.toml` / gschema keys:

| Key | Default | Meaning |
|---|---|---|
| `fingerprint` | `false` | Enable the fallback leg. Off on install and upgrade. |
| `fingerprint_after_face_ms` | `5000` | Upper bound for the leg, clamped to 1000..10000; capped by remaining PAM budget. |
| `fingers` | `[]` | Allowed verify names; empty = any enrolled finger. Invalid names are a hard config error. |

Security rules worth knowing before changing anything:

- **Polkit**: `GetState` and `VerifyFinger` use `org.faceidnim.test`
  (`allow_active=yes`, promptless only at the local active session);
  `EnrollFinger` uses `org.faceidnim.enroll` (`auth_self`);
  `DeleteFinger` uses `org.faceidnim.delete` (`auth_self`). Remote/inactive
  callers are denied by `authz.rs`.
- **Caller uid** comes from the D-Bus sender, never from a method argument.
- The PAM socket only allows a caller to authenticate itself (root excepted
  for gdm/sudo), resolved via `SO_PEERCRED`.
- The app never holds biometric data or talks to fprintd directly.
- Audit lines contain reasons, cues and timings — **never** embeddings,
  images or scores. The same is true for the HUD text.
- The PAM profile ships `Default: no`, so installing or upgrading the
  package does not change authentication.

---

## 8. Tests and how to run them

```bash
cargo test --manifest-path daemon/Cargo.toml          # backend lifecycle + decision chain
pytest app/tests                                      # UI backend and page wiring
node --test shell-ext/tests/*.mjs                     # HUD stage text/no-flash
cargo fmt --manifest-path daemon/Cargo.toml --check
cargo clippy --manifest-path daemon/Cargo.toml --all-targets -- -D warnings
bash scripts/verify_cross_distro.sh                   # packaging/policy checks
FACEID_MOCK_FPRINT=1 xvfb-run -a python3 app/faceid_app/fingerprint_ui.py
```

Notable coverage: `fingerprint.rs` tests assert `Subscribe → Claim →
VerifyStart → VerifyStop → Release` ordering, no claim without a device,
busy/polkit/timeout paths, multi-finger rotation inside one window, and
enroll progress/completion. `session.rs` tests assert one failure per
attempt, liveness veto beats fingerprint, and the PAM stage line is emitted.
`test_fingerprint_ui.py` drives the mock through retry → completion → verify.

Physical-reader sign-off is in `docs/HARDWARE_TEST_CHECKLIST.md`; it cannot
be covered in CI.

---

## 9. What happens when you change a file

| If you change… | Effect / what to re-check |
|---|---|
| `fingerprint.rs` `Backend` or `DynFprint` | Every mock and the real client must be updated; `fingerprint_dbus.rs` and `session.rs` call through these traits. Missing a cleanup call breaks the lifecycle tests immediately. |
| `fingerprint.rs` `verify_plan()` | Changes whether configured fingers are tried one-by-one or as `"any"`; lockout counts and the shared deadline depend on the current single-request-level failure design. |
| `fingerprint.rs` status-word tables | fprintd result words stop classifying; retries can be misread as terminal verdicts. Keep in sync with the Python `RETRY_MESSAGES`. |
| `fingerprint_dbus.rs` method or signature | The app client in `fingerprint_ui.py` and the bus allowlist in `Daemon1.conf` must change together, or calls fail with AccessDenied/UnknownMethod. |
| `fingerprint_dbus.rs` polkit action | Changes who may enroll, delete or test prints. Weakening `test` lets non-active callers read state and open the reader. |
| `session.rs` fingerprint gate | Removing the `LivenessVeto` check would let a spoof-looking face fall through to the reader. Changing failure recording changes lockout behaviour. |
| `session.rs` `INFO_TX` / stage strings | PAM and terminal prompts change; the GNOME HUD will not follow unless `extension.js` is updated too. |
| `ipc.rs` reply loop | Stage lines may arrive late or not at all; the socket protocol must stay line-delimited JSON because `pam_faceid.c` parses only that. |
| `config.rs` validation | New keys need a matching gschema entry, a `SetSettings` path in the app, and an upgrade-default test; invalid values should fail closed. |
| `gschema.xml` | Must mirror `Config` field names, or the app writes keys the daemon ignores. |
| `fingerprint_ui.py` | The mock tests and the installed copy (rebuilt `.deb`) must be refreshed; changing D-Bus method names requires `fingerprint_dbus.rs` changes. |
| `style.css` keyframes | Animation alone must never be the only feedback — colour/text states carry the meaning. |
| `main.py` `_update_fingerprint_rows()` | Individual pages can silently show stale reader/enroll state. |
| `extension.js` / `pill.js` | Using `startScanning()` for the fallback reintroduces the reset/flash; use `setStageText()`. |
| `pam_faceid.c` | It must keep sending `timeout_ms` and printing every `info` line, or the shared deadline and stage messages disappear. |
| `Daemon1.conf` / `org.faceidnim.policy` | Even a correct daemon method becomes unusable if the bus member or polkit action is missing. |
| `debian/control` Recommends | Dropping `fprintd` removes the usual reader stack on fresh installs. |

After any of these, rebuild and reinstall:

```bash
make deb DEB_FLAGS=-d
sudo dpkg --purge faceid-nim
sudo dpkg -i dist/faceid-nim_1.1.1-1_amd64.deb
sudo systemctl restart faceid-nimd.service
sudo faceid-nim status
```

---

## 10. Known limits (deliberate, not bugs)

- **No fingerprint for a face match.** Fingerprint is only consulted after a
  face miss or camera-side failure; it is a fallback, not a second factor.
- **First reader only.** Discovery takes the first reader fprintd reports.
- **Enrollment stage count is best effort** — fprintd reports `-1` until the
  device is claimed; the UI falls back to 5 stages.
- **`fprintd` is recommended, not required.** With no service, every surface
  says so and the password still works.
- **Requires real hardware to prove.** Mock tests cover logic, not the
  sensor, the emitter, or the desktop lock screen.
