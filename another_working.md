# faceid-nim Working Overview

This document explains where and how the setup works, with a directory structure
and a small list of what each folder and key file does.

## Directory Structure

| Folder / File | What it does |
|---|---|
| `app/` | GNOME Face Unlock application (GTK4). Handles enrollment, identity management, camera mode selection, settings, and opening animations. |
| `app/data/` | App data: GSettings schema (`gschema.xml`), desktop entry, metainfo, icons, and onboarding/prefs UI. |
| `daemon/` | Rust root daemon. Manages D-Bus, policy, encrypted template storage, matching voting, and PAM integration. |
| `debian/` | Debian build files (control, rules, postinst/postrm). Creates the `.deb` package; a symlink to `packaging/debian/`. |
| `eval/` | Evaluation tools: collect embeddings, compute FAR/FRR/EER, APcer/BPcer, and analyze thresholds (`tau`). |
| `faceid-nim-dynamic-island/` | Dynamic island related code for GNOME Shell integration. |
| `linux-anim/` | Glance animation runtime: controller, geometry, overlay, video playback, and frame extraction. |
| `models/` | Model manifest (`manifest.toml`) and cached ONNX models (YuNet detector, SFace recognizer, MiniFASNet-V2 anti-spoof). |
| `openings/` | GNOME Shell extension opening animations: catalog, package definitions (`.faceopen`), and README. |
| `packaging/` | Debian packaging scripts: fetch-models, gpu-devices, ir-emitter, diagnose, and systemd unit files. |
| `scripts/` | General‑purpose scripts (install.sh, tune, diagnose, etc.). |
| `shell-ext/` | GNOME Shell extension (`faceid@nm`). Mediates between Shell and D‑Bus daemon; pill UI, scan guard, opening engine, and frame assets. |
| `vision/` | Python vision worker. Camera discovery, YuNet detection, SFace embedding, MediaPipe liveness cues, room‑light meter, and scan orchestration. |
| `vision/faceid_vision/` | Inner vision package: cameras, detector, embedder, align, quality, liveness checks, fuse, matching, and CLI entry point. |
| `_archive/` | Older/or removed code kept for reference. |
| `dist/` | Output directory for built `.deb` packages. |
| `assets/` | Project icons, logos, and other assets. |
| `CONTEXT.md` | Session context and audit log of verified fixes. |
| `Makefile` | Build convenience targets: `make daemon`, `make pam`, `make test`, `make deb`. |
| `pyproject.toml` | Project metadata and dependencies (build system for the vision Python package). |
| `LICENSE` | Project license. |
| `.venv/` | Development virtual environment. |

## How Setup Works

1. **Install `.deb`** — `dpkg` extracts a venv‑based Python worker, systemd services (`faceid-nimd`, `faceid-vision`), PAM module (`pam_faceid.so`), and GNOME Shell extension.
2. **Post‑install** (`debian/postinst`):
   - Auto‑detects cameras (RGB + IR if present).
   - Fetches and checksum‑verifies models from the manifest.
   - Creates `/etc/faceid-nim/config.toml` with detected camera paths.
   - Starts `faceid-nimd` and `faceid-vision` services.
   - Prints live state (`faceid-nim status`).
3. **First login** — Log out and back in so GNOME Shell loads the extension.
4. **Enable face unlock** — Use the app GUI or `faceid-nim status`/`polkit` to enable; the PAM module then bridges biometric auth to system login/sudo.
5. **Tune / calibrate** — Run `faceid-nim tune` for hardware‑aware suggestions, or use `eval/` tools to measure your own `tau` threshold.