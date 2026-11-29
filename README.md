# faceid-nim

Face unlock for Ubuntu 22.04+ / Debian 12+ with GNOME: enroll once, then
GDM login, lock-screen unlock, `sudo` and polkit prompts can accept your
face. Optional **fingerprint fallback**. RGB, IR and hybrid cameras are
supported. Your password always works (`sufficient` PAM flag).

> **This is a convenience feature, not Face ID.** On an ordinary RGB
> webcam it can be defeated by a good video replay; IR is substantially
> stronger. Twins and lookalikes raise false accepts. GNOME Keyring still
> needs your real password after a face login — that is a GNOME limit.

## Demo

[▶ Play the demo + setup video](https://youtu.be/Q23h0znq0v8)

A real `sudo` unlock: the iPhone video plays once on the Dynamic-Island
pill, holds its last frame while the scan finishes, then resolves to
✓ Verified — one animation, no scanner rings after the video.

| Identities | Security | Diagnostics |
|---|---|---|
| Enrolled identity and Test-a-scan row | Honest limitations | Copyable commands |

## Before you download the `.deb` (prerequisites)

- Ubuntu 22.04+ (jammy) or Debian 12+, on **amd64 or arm64**, with
  **GNOME Shell 45+** (the pill needs it; the PAM unlock works on any
  session). 24.04 ships Shell 46 — supported.
- A working **webcam** (`/dev/video*`). An IR sensor is optional but
  recommended — the app auto-detects it.
- **~1 GB free disk** (app + ~500 MB recognition models) and internet
  access for the one-time model download.
- `sudo` access (install touches PAM, systemd services and `/etc`).
- GNOME Keyring still needs your real password after a face login.
- Keep a **root shell or recovery option** handy while enabling anything
  under `/etc/pam.d/` (see [Recovery](#recovery)).

## Setup

1. Download the `.deb` for your architecture from the
   [releases page](https://github.com/Gaurav-x111/faceid-nim/releases).
2. Install: `sudo apt install ./faceid-nim_*_amd64.deb` (or `_arm64.deb`).
3. **Log out and back in once** so GNOME loads the new shell extension.
4. Open **Face Unlock**, enroll your face, run **Test a scan**, then flip
   the enable switch in Overview.
5. Verify: `sudo -k && sudo true`, then lock with `Super+L`.
6. Optional: enroll a fingerprint on the **Fingerprint** page and turn on
   **Enable fingerprint unlock**.

Every step and what it actually does: **[working.md](working.md)**.

## How it is done

| Piece | Job |
|---|---|
| `pam_faceid.so` (C) | Asks the daemon over a socket; no AI, no camera. |
| `faceid-nimd` (Rust) | Root daemon: policy, template vault, voting, D-Bus, audit. |
| vision worker (Python) | Unprivileged: camera, embeddings and liveness evidence. |
| `faceid@nim` (GJS) | Listen-only lock-screen pill driven by `ScanState`. |
| Face Unlock app (GTK4) | Enrollment, identities, settings, fingerprint and animation UI. |

The worker never sees templates, the daemon never sees frames, and the UI
never sees biometric data. Face runs first; fingerprint, when enabled, is
a fallback after a face miss — never a replacement for the password.

## Recovery (locked out, PAM broken)

The PAM line is `sufficient`, so the password normally still works. If a
prompt hangs: `Ctrl+Alt+F3` → log in as root →
`sudo pam-auth-update --package --remove faceid-nim` or
`sudo apt remove faceid-nim`. Keep a root shell open while editing
`/etc/pam.d/`. Full steps: [working.md#recovery](working.md#recovery).

## Scan not working

| Symptom | Fix |
|---|---|
| Nothing changes on lock after install | Log out and back in once (GNOME caches extension code). |
| `worker_reachable: false` | `sudo systemctl restart faceid-nimd faceid-vision` |
| Models missing | `sudo faceid-nim fetch-models` |
| Face not recognised | Improve light, re-enroll, or lower strictness / `tau`. |
| Fingerprint never runs | Check `fprintd-list $USER`, enable the switch, and confirm `sudo faceid-nim status`. |
| Still stuck | `sudo faceid-nim diagnose` and [working.md](working.md#scan-not-working). |

## Read more

- [working.md](working.md) — what each setup step does, and how face and
  fingerprint work together.
- [face_working.md](face_working.md) — face stack, file by file.
- [fingerprint.md](fingerprint.md) — fingerprint backend, D-Bus, UI and
  change-impact map.
