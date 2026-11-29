# faceid-nim

Face unlock for Ubuntu 22.04+ / Debian 12+ with GNOME: enroll once, then
GDM login, lock-screen unlock, `sudo` and polkit prompts can accept your
face. Optional **fingerprint fallback**. RGB, IR and hybrid cameras are
supported. Your password always works (`sufficient` PAM flag).

> **This is a convenience feature, not Face ID.** On an ordinary RGB
> webcam it can be defeated by a good video replay; IR is substantially
> stronger. Twins and lookalikes raise false accepts. GNOME Keyring still
> needs your real password after a face login — that is a GNOME limit.

## What it is

| Piece | Job |
|---|---|
| `pam_faceid.so` (C) | Asks the daemon over a socket; no AI, no camera. |
| `faceid-nimd` (Rust) | Root daemon: policy, encrypted template vault, voting, D-Bus, audit. |
| vision worker (Python) | Unprivileged: camera, embeddings and liveness evidence. |
| `faceid@nim` (GJS) | Listen-only lock-screen pill driven by `ScanState`. |
| Face Unlock app (GTK4) | Enrollment, identities, settings, fingerprint and animation UI. |

The worker never sees templates, the daemon never sees frames, and the UI
never sees biometric data.

## Demo

[![▶ Play the demo + setup video on YouTube](https://img.youtube.com/vi/Q23h0znq0v8/maxresdefault.jpg)](https://youtu.be/Q23h0znq0v8)

Click the thumbnail to play the demo + setup video on YouTube:
https://youtu.be/Q23h0znq0v8

A real `sudo` unlock: the iPhone video plays once on the Dynamic-Island
pill, holds its last frame while the scan finishes, then resolves to
✓ Verified — one animation, no scanner rings after the video.

![sudo unlock: the iPhone pill plays once, holds, then Verified](docs/demo/demo.gif)

| Identities | Security | Diagnostics |
|---|---|---|
| ![enrolled identity and Test-a-scan row](docs/demo/identities.png) | ![honest limitations](docs/demo/Security.png) | ![copyable commands](docs/demo/diagnostics.png) |

## Before you download the `.deb` (prerequisites)

- Ubuntu 22.04+ (jammy) or Debian 12+, on **amd64 or arm64**, with
  **GNOME Shell 45+** (the lock-screen pill needs it; the PAM unlock
  itself works on any session). 24.04 ships Shell 46 — supported.
- A working **webcam** (`/dev/video*`). An IR sensor is optional but
  recommended — the app auto-detects it.
- **~1 GB free disk** (app + ~500 MB recognition models) and
  **internet access** for the one-time model download.
- `sudo` access (install touches PAM, systemd services and `/etc`).
- Know that **GNOME Keyring still needs your real password** after a
  face login — that is a GNOME limitation, not a bug.
- Keep a **root shell or recovery option** handy while enabling anything
  under `/etc/pam.d/` (see [Recovery](#recovery)).

## Setup

1. **Download** the `.deb` for your architecture — `amd64` or `arm64` —
   from the [releases page](https://github.com/Gaurav-x111/faceid-nim/releases),
   or directly:
   ```sh
   curl -L -o faceid-nim.deb \
     https://github.com/Gaurav-x111/faceid-nim/releases/download/v1.1.1-1/faceid-nim_1.1.1-1_amd64.deb
   # use ..._arm64.deb on ARM machines
   ```

2. **Install** it:
   ```sh
   sudo apt install ./faceid-nim.deb
   sudo faceid-nim status          # confirm services, models, bus name
   ```
   The install downloads and verifies the models, detects cameras,
   starts the services, and leaves face unlock **disabled**.

3. **Log out and back in once** so GNOME loads the new shell extension:
   ```sh
   gnome-extensions list | grep faceid       # confirm it is installed
   ```

4. **Enroll a face** in the app (9 head poses, ~20 s; no animation):
   ```sh
   faceid-app                                # open Face Unlock
   ```

5. **Test a scan** — real scan, nothing unlocked, no failure counted.
   Use the app's **Test a scan** button, or:
   ```sh
   busctl --system call org.faceidnim.Daemon1 /org/faceidnim/Daemon1 \
     org.faceidnim.Daemon1 TestScan
   ```

6. **Enable** with the Overview switch. Polkit asks for your password;
   `pam_faceid.so` becomes `sufficient` in `/etc/pam.d/common-auth`:
   ```sh
   grep faceid /etc/pam.d/common-auth        # verify the PAM line
   ```

7. **Verify unlock** — first `sudo`, then the lock screen:
   ```sh
   sudo -k && sudo true
   loginctl lock-session                     # or press Super+L
   gsettings set org.gnome.desktop.interface enable-animations true
   ```

8. **Optional fingerprint** — install `fprintd`, enroll a print, then
   turn on **Enable fingerprint unlock** on the Overview/Fingerprint page
   (the app's enroll button is labelled **ADDD**):
   ```sh
   sudo apt install fprintd libfprint-2-2
   fprintd-list $USER                        # already-enrolled prints
   fprintd-enroll $USER                      # if the list is empty
   busctl --system call org.faceidnim.Daemon1 /org/faceidnim/Fingerprint1 \
     org.faceidnim.Fingerprint1 GetState
   sudo faceid-nim status                    # fingerprint: on/off + reader
   ```
   Face runs first; the reader is a fallback after a face miss, never a
   replacement for your password.

What each step actually does, line by line:
**[working.md](working.md)**.

## How it is done

A `sufficient` PAM module calls a root Rust daemon over a Unix socket.
The daemon owns policy, lockout, encrypted templates and D-Bus; an
unprivileged Python worker owns the camera and produces embeddings plus
liveness evidence. The GNOME Shell extension only listens to the
daemon's `ScanState` signal and renders the iPhone pill. Fingerprint
management goes through `org.faceidnim.Fingerprint1` with polkit checks,
and `fprintd` keeps the prints — this app stores none.

Per-file detail: [face_working.md](face_working.md) and
[fingerprint.md](fingerprint.md).

## Recovery

The PAM line is `sufficient`, so your password normally still works. If
a prompt hangs: `Ctrl+Alt+F3` → log in at the console →
`sudo pam-auth-update --package --remove faceid-nim` (or
`sudo apt remove faceid-nim`), then return with `Ctrl+Alt+F2`.
Keep a root shell open while editing `/etc/pam.d/`.
Full steps: [working.md#recovery](working.md#recovery).

## Scan not working

| Symptom | Fix |
|---|---|
| Nothing changes on lock after install | Log out and back in once (GNOME caches extension code). |
| Island never appears | `journalctl --user -b \| grep faceid`; reinstall and re-login if the shell copy is stale. |
| `worker_reachable: false` | `sudo systemctl restart faceid-nimd faceid-vision` |
| Models missing | `sudo faceid-nim fetch-models` |
| Face not recognised | More even light, re-enroll, or lower strictness / `tau`. |
| Fingerprint never runs | `fprintd-list $USER`, confirm the enable switch, check `sudo faceid-nim status`. |
| Still stuck | `sudo faceid-nim diagnose` and [working.md#scan-not-working](working.md#scan-not-working). |

## Read more

- [working.md](working.md) — what every setup step does, and how face
  and fingerprint work together.
- [face_working.md](face_working.md) — the face stack, file by file.
- [fingerprint.md](fingerprint.md) — fingerprint backend, D-Bus, UI,
  security rules and change-impact map.
