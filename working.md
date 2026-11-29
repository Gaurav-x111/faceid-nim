# working.md — setup, step by step, and how it works

This is the practical guide: what you run, what each step actually does,
and how the face and fingerprint legs work together.

Attached references:

- [face_working.md](face_working.md) — the face stack, file by file.
- [fingerprint.md](fingerprint.md) — fingerprint backend, D-Bus API, UI,
  security rules and change-impact map.

## Before you start

- Ubuntu 22.04+ (jammy) or Debian 12+, on **amd64 or arm64**, with
  **GNOME Shell 45+** (the pill needs it; the PAM unlock works on any
  session). 24.04 ships Shell 46 — supported.
- A working **webcam** (`/dev/video*`). An IR sensor is optional but
  recommended — the app auto-detects it.
- **~1 GB free disk** (app + ~500 MB recognition models) and internet
  access for the one-time model download.
- `sudo` access (install touches PAM, systemd services and `/etc`).
- GNOME Keyring still needs your real password after a face login —
  that is a GNOME limitation, not a bug.
- Keep a **root shell or recovery option** open while enabling anything
  under `/etc/pam.d/` (see [Recovery](#recovery)).

---

## Step 1 — Download the `.deb`

Pick `faceid-nim_*_amd64.deb` or `faceid-nim_*_arm64.deb` from the
[releases page](https://github.com/Gaurav-x111/faceid-nim/releases).

**Why the architecture matters:** the daemon is a compiled Rust binary and
the bundled worker wheels are architecture-specific. The release workflow
builds each architecture on a native runner; do not rename a file to
force an install.

Demo and setup walkthrough: https://youtu.be/Q23h0znq0v8

## Step 2 — Install

```sh
sudo apt install ./faceid-nim_1.1.1-1_amd64.deb
```

**What this does:**

- Unpacks `faceid-nimd`, the PAM module, the GTK4 app, the GNOME Shell
  extension, the worker venv, D-Bus/polkit/systemd units and the CLI.
- Creates the unprivileged `faceid` user and the state directories.
- Downloads and SHA-256-verifies the recognition models (retries on a
  later boot if the machine was offline).
- Detects RGB/IR cameras and sizes the inference threads to the machine.
- Enables `faceid-nimd`, `faceid-vision` and `faceid-nim-fetch-models`,
  then prints what it actually managed to set up.
- **Leaves face unlock DISABLED.** Installing or upgrading never changes
  how you authenticate; the PAM profile ships `Default: no`.

If the machine was offline: `sudo faceid-nim fetch-models`.

## Step 3 — Log out and back in once

GNOME Shell caches extension code. The lock-screen pill loads the newly
installed `faceid@nim` copy only after a fresh login. Without this step
the app works but the lock-screen animation may look stale.

## Step 4 — Check the real state

```sh
sudo faceid-nim status
```

This reports live truth, not just what is installed:

- **Services** — daemon, worker, fetch-models, and whether
  `org.faceidnim.Daemon1` is actually owned on the system bus.
- **Sockets** — `auth.sock` for PAM, `vision.sock` for the worker. An idle
  worker is normal: per-scan workers exist only during a scan.
- **Models** — detector, recognizer, landmarks and the optional
  anti-spoof model; `unpinned; not loaded` is the honest shipping state.
- **Liveness** — what is really running, reported from the worker's
  capabilities.
- **Config / animation / PAM** — effective values and the profile state.

Use `sudo faceid-nim audit 20` for recent decisions (reasons, never
biometrics), and `sudo faceid-nim diagnose` for a full report.

## Step 5 — Enroll a face

Open **Face Unlock** → the wizard checks service, camera and models, then
captures **9 head poses (~20 s)**.

**What happens:** the unprivileged worker detects the face, aligns each
frame, produces a 128-d embedding and liveness evidence, and sends only
those numbers to the daemon. The daemon encrypts and stores templates per
identity. **Enrollment never plays the lock-screen animation.**

## Step 6 — Test a scan (before enabling)

**Test a scan** runs a real camera scan through the normal voting rule
and plays the lock-screen animation, but does not unlock anything and
does not touch the failure counter. Use it to fix light, camera choice or
strictness before touching PAM.

## Step 7 — Enable face unlock

Flip the enable switch in **Overview** (or Settings).

**What happens:** polkit asks for your password, the daemon's protected
`SetPamEnabled` operation runs, `pam-auth-update` inserts
`pam_faceid.so` with the `sufficient` flag into
`/etc/pam.d/common-auth`, and the daemon saves the setting. Because the
module is `sufficient`, **a failed or unavailable face scan falls through
to your password**, and a successful face scan short-circuits it.
Saving settings alone never enables PAM.

## Step 8 — Try it without locking yourself out

```sh
sudo -k && sudo true     # island verifies; silent for sudo by design
```

Then lock with `Super+L`: the island opens at the top, scans, and shows
`✓ Verified / Welcome / <name>` at login or `✓ Verified` for sudo.

GNOME animations must be on or the iPhone video degrades to a plain logo
pop (unlock still works):

```sh
gsettings set org.gnome.desktop.interface enable-animations true
```

## Step 9 — Optional fingerprint

Requires `fprintd` and a real reader:

```sh
sudo apt install fprintd libfprint-2-2
fprintd-list $USER          # enrolled prints
fprintd-enroll $USER        # if the list is empty
```

In the app, open **Fingerprint** → **Add a new fingerprint identity**
(button labelled **ADDD**), or enroll with `fprintd-enroll`. Then turn on
**Enable fingerprint unlock** in Overview, Fingerprint or Settings, and
set the fingerprint window in Settings.

**What happens:** the app talks to `org.faceidnim.Fingerprint1` on the
system bus, not to `fprintd` directly. Every call checks polkit with the
caller's uid resolved from the bus: enroll/delete require your password,
state/verify are promptless only for the active local session. Full
detail: [fingerprint.md](fingerprint.md).

---

## How face unlock and fingerprint work together

1. PAM (login, lock, `sudo`, polkit) or the app's Test scan calls the
   daemon over the auth socket with a deadline.
2. The daemon immediately prints **"Scanning face… (or enter password)"**
   to the terminal/native prompt and shows **"Scanning face…"** on the
   GNOME HUD. The password box stays ready.
3. **Face leg:** the worker detects, embeds and checks liveness; the
   daemon votes the templates against `tau` and applies the strictness
   policy. A match ends the attempt as a success.
4. **Veto wins.** A spoof/liveness veto stops everything — the
   fingerprint leg never runs, whatever the match score.
5. **On a face mismatch or a camera-side failure**, and only if
   `fingerprint = true`, the daemon prints **"Place finger on reader (or
   enter password)"** into the native prompt and changes the HUD text
   **in place** (no modal, no flash). It then claims the reader through
   `fprintd`, verifies the allowed fingers inside the *remaining* PAM
   deadline, and always releases the device.
6. **Outcome:** a print match unlocks; an explicit no-match is one
   lockout failure; no reader, busy reader, no prints, timeout or a dead
   `fprintd` is *unavailable* and falls through to the password without
   counting as a failure. Nothing is stored by faceid-nim — prints stay
   in `fprintd`.

The fingerprint window (`fingerprint_after_face_ms`, default 5000 ms) is
an upper bound inside the PAM deadline; a second leg can never extend
the attempt. `fingers = []` means any enrolled finger; named fingers are
tried in order within the same window.

| Face result | Fingerprint enabled? | Outcome |
|---|---|---|
| Match | either | Unlock, no fingerprint leg |
| Liveness/spoof veto | either | Deny; fingerprint never runs |
| Mismatch / camera failure | off | Password fallback |
| Mismatch / camera failure | on, print matches | Unlock (`fingerprint_match:<finger>`) |
| Mismatch / camera failure | on, no match | Deny, one lockout failure |
| Mismatch / camera failure | on, no reader/busy/no prints | Password fallback, no failure counted |

## How the animation is driven

The shell extension only listens to the `ScanState` D-Bus signal. It
never makes an auth decision and never calls a privileged method. The
iPhone video plays once, holds its last frame while the scan finishes,
then resolves to the result card. `extension.js` maps the fingerprint
handoff to `setStageText()` so the status line changes without
restarting the pill. Camera mode, scanner style and opening animation
are read from `~/.config/faceid-nim/openings.json` at every scan.

---

## Recovery

The PAM line is `sufficient`, so your password normally still works. If
a prompt hangs or PAM is misconfigured:

1. `Ctrl+Alt+F3` → log in at the text console (or use a root shell you
   kept open).
2. Remove the profile entry:
   ```sh
   sudo pam-auth-update --package --remove faceid-nim
   sudo systemctl restart faceid-nimd.service
   ```
3. Or remove the package entirely:
   ```sh
   sudo apt remove faceid-nim     # keeps config
   sudo dpkg --purge faceid-nim   # removes config too
   ```
4. `Ctrl+Alt+F2` (or `F1`) back to the graphical session.

Always keep a root shell or recovery option open while editing anything
under `/etc/pam.d/`.

## Scan not working

| Symptom | What to do |
|---|---|
| Nothing changes on lock after install | Log out and back in once — GNOME caches extension code. |
| Island never appears | `journalctl --user -b \| grep faceid`; a `TypeError` means a stale shell copy — reinstall and re-login. |
| `worker_reachable: false` | `sudo systemctl restart faceid-nimd faceid-vision`, then `sudo faceid-nim status`. |
| "vision worker is not running" / models missing | `sudo faceid-nim fetch-models`. |
| No IR camera in the app | Refresh the camera page; combo webcams list the mono node as IR. |
| Face not recognised repeatedly | More even light, re-enroll, or lower strictness/`tau` (measure with `eval/`). |
| Fingerprint never runs | `fprintd-list $USER`, confirm the enable switch, check `sudo faceid-nim status` and `sudo faceid-nim audit 20`. |
| Reader busy | Close GNOME Settings / `fprintd-verify`; fprintd allows one claimer at a time. |
| App opens blank | Update to the latest build (libadwaita 1.4 issue fixed). |
| `_apt Permission denied` at the end | Benign — apt drops the sandbox when the `.deb` lives in your home dir. |

## Read more

- [face_working.md](face_working.md) — every file in the face stack and
  what it does.
- [fingerprint.md](fingerprint.md) — fingerprint file structure, backend,
  enrollment states, stage messages, tests and what changes when you edit
  each file.
