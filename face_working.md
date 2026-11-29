# faceid-nim Per‑File Working Details

This document explains what each key file does, how it works, and why it is important.
Organised by top‑level folder.

## `daemon/` — Rust root daemon

| File | What it does | How it works | Why it matters |
|---|---|---|---|
| `src/main.rs` | Entry point: PAM handler, D‑Bus service, signal supervisor. | Receives PAM auth requests via `pam_faceid.so`, forwards to D‑Bus, manages scan lifecycle signals. | The whole auth flow hinges on this — no main = no face unlock. |
| `src/config.rs` | Loads and validates `/etc/faceid-nim/config.toml`. | Parses TOML, checks required fields, applies defaults (tau, strictness, mode). | Wrong config → daemon refuses to start or misbehaves at runtime. |
| `src/matcher.rs` | Score matching and k‑of‑n voting logic. | Compares embedding cosine similarity against `tau`, enforces `vote_k` of `vote_n` matches. | Determines whether a scan unlocks or falls through to password. |
| `src/policy.rs` | Liveness policy enforcement (strictness levels, veto conditions). | Implements `light`/`heavy` strictness: classical cues + optional MiniFASNet‑V2 vote. | Controls spoof acceptance/rejection rate; too strict → false rejects, too lax → spoofs pass. |
| `src/audit.rs` | Audit event logging (spectrum, luma, match/reject decisions). | Emits structured log lines for `faceid-nim audit 20`; records `spectrum` and `luma`. | Enables debugging and the "room‑light auto‑mode" evidence trail. |
| `src/ipc.rs` | IPC channel between daemon and vision worker (Unix socket). | JSON‑payload messages: scan start/stop, embeddings, liveness cues, config updates. | Worker runs unprivileged; daemon never sees frames — IPC is the safe bridge. |
| `src/enroll.rs` | Enrollment pipeline: capture → embed → store template. | Captures frames, runs YuNet/SFace, stores encrypted template to disk. | Creates the face templates that are later matched against live scans. |
| `src/store.rs` | Template storage and retrieval from encrypted filesystem. | AES‑encrypted blob per identity; metadata (created, version, user). | Keeps face templates secret on disk; without this enrolled data is lost. |
| `src/session.rs` | Session management (active enrollments, timeouts, lockout state). | Tracks timeouts, lockout counts, per‑session state for lockout/retry logic. | Prevents brute‑force attacks and manages user‑visible lockout messages. |
| `src/authz.rs` | Authorization checks (PAM integration, polkit actions). | Validates polkit callers, inserts/removes `pam_faceid.so` line in `/etc/pam.d/common-auth`. | Ensures only authorized paths (polkit) can enable face unlock; password always works. |

## `vision/` — Python vision worker

| File | What it does | How it works | Why it matters |
|---|---|---|---|
| `faceid_vision/__init__.py` | Package init, exports key classes/functions. | Exposes `scan()`, `embed()`, `liveness()`, `cameras()`. | All other vision modules import from here; entry point for the worker. |
| `faceid_vision/cameras.py` | Camera auto‑detection and configuration (`auto_config()`). | Probes `/dev/video*`, classifies RGB vs mono‑IR nodes, outputs TOML camera lines. | Enables auto‑detect of IR sensors — no hardcoded paths needed. |
| `faceid_vision/landmarks.py` | Backend registry for face landmark detection. | MediaPipe Tasks API first, legacy `solutions.face_mesh` fallback; carries a reason on failure. | Broken landmark detection = no liveness cues (blink, attention, parallax). |
| `faceid_vision/detect.py` | YuNet face detector using ONNX Runtime. | Detects faces in frame, returns bbox + landmarks; runs on CPU via ONNX. | First step of every scan — no detection = no embedding, no unlock. |
| `faceid_vision/embed.py` | Face embedding extraction using SFace 128‑d ONNX model. | Crops face, runs SFace ONNX, outputs 128‑d cosine‑normalised vector. | Core biometric comparison data; embeddings are what get voted on. |
| `faceid_vision/align.py` | Face alignment/normalization (landmark‑based crop resize to 112×112). | Uses landmarks to warp crop to canonical size for ONNX models. | YuNet/SFace expect aligned inputs; mis‑aligned = poor embeddings. |
| `faceid_vision/quality.py` | Face image quality assessment. | Computes blurriness, lighting, occlusion scores. | Helps liveness decide whether a frame is worth processing. |
| `faceid_vision/fuse.py` | Fusion of recognition scores with liveness cues. | Combines cosine similarity vote with 7 classical cues + optional MiniFASNet‑V2. | Final unlock/reject decision; a single cue can veto the match. |
| `faceid_vision/matching.py` | Score comparison and k‑of‑n voting logic. | Computes cosine similarity, checks if `vote_k` of `vote_n` scores exceed `tau`. | The mathematical core of the "match" decision. |
| `faceid_vision/meter.py` | Room light meter: measures per‑scan light levels to drive auto mode. | Captures average brightness per spectrum (RGB vs IR); returns `luma` value. | Enables auto‑mode: dark → IR, lit → RGB; without this mode falls back manually. |
| `faceid_vision/liveness/` | Liveness detection subdirectory (passive checks). | `blink.py`, `glare.py`, `moire.py`, `planarity.py`, `attention.py`, `challenge.py`, `ear.py`. | 7 classical cues that together provide anti‑spoof without deep learning alone. |
| `faceid_vision/protocol.py` | IPC protocol between daemon and worker (socket‑based, JSON payloads). | Defines message types: `ScanState`, `Embedding`, `LivenessCues`, `Config`. | Guarantees both processes speak the same language; prevents version drift. |
| `faceid_vision/rt.py` | Single session factory used by `embed.py` and `liveness/passive.py`. | Creates a single MediaPipe/ONNX session; both modules share it to avoid drift. | Prevents the two modules from using different model versions or settings. |
| `faceid_vision/scan.py` | Orchestrates a full scan: detect → embed → liveness → score. | Calls detect → align → embed → fuse → matching in sequence; returns result. | The whole worker entry point; if this fails, nothing unlocks. |
| `faceid_vision/hardware.py` | Provider selection, cgroup/affinity‑aware CPU count, threads capped at 4. | Detects CPU cores, sets ONNX/OMP thread limits; caches to `/run/faceid-nim/worker/hardware.json`. | Ensures worker doesn't oversubscribe the host; caps threads for GNOME responsiveness. |
| `faceid_vision/__main__.py` | Entry point for the vision worker CLI. | Starts the unprivileged worker loop, connects to daemon via IPC. | Used by `faceid-nimd` to launch the worker; also used for manual testing. |

## `app/` — GNOME Face Unlock application

| File | What it does | How it works | Why it matters |
|---|---|---|---|
| `faceid_app/main.py` | Main application window and menu. | Creates GTK4 window, header bar, sidebar navigation (Overview, Identities, Cameras, Security, Settings). | The user's entry point; without this no GUI to enroll or enable. |
| `faceid_app/onboarding.py` | Enrollment wizard UI (9 head poses ~20 s). | Guides user through pose sequence, captures frames, calls daemon to store template. | First‑time setup flow; incomplete enrollment = no unlock. |
| `faceid_app/camera_discovery.py` | Re‑exports `vision.cameras.auto_config()` for app-wide camera detection. | Same probe logic as vision worker; feeds results into UI combo box. | Ensures app and worker see the same camera list (RGB/IR). |
| `faceid_app/camera_test.py` | Camera preview and test UI. | Opens preview from selected camera, shows live frame, allows test capture. | Lets user verify camera is working before enabling face unlock. |
| `faceid_app/prefs.py` | User preferences including `camera_mode` (off/rgb/ir/hybrid/auto). | TOML‑backed config; saves mode, tau, strictness, camera paths, vote counts. | Persists user choices across restarts; the app reads/write this on every change. |
| `faceid_app/auto_tune.py` | Auto‑tau calibration from embeddings NPZ (measures EER, writes tau through polkit). | Analyzes genuine/impostor separation from eval data, writes new `tau` to config. | Moves from default `tau=0.40` to user‑measured threshold; critical for accuracy. |
| `faceid_app/dbx_client.py` | D‑Bus client for communication with the daemon. | Wraps D‑Bus method calls: `SetPamEnabled`, `SetSettings`, `ScanState` signals. | Decouples UI from D‑Bus details; handles retries and error mapping. |
| `faceid_app/onboarding.py` | Enrollment wizard UI (9 head poses ~20 s). | Guides user through pose sequence, captures frames, calls daemon to store template. | First‑time setup flow; incomplete enrollment = no unlock. |
| `app/data/gschema.xml` | GSettings schema defining configurable keys (mode, tau, strictness, camera, ir_camera, etc.). | XML registry read by GNOME at first launch; validates values before write. | Without this the app can't save/load preferences via GSettings; schema drift was a latent bug. |
| `app/data/org.faceidnim.App.desktop` | Desktop entry for the Face Unlock app. | `.desktop` file; tells GNOME to launch `faceid_app.main.py`. | Required for the app to appear in the menu; missing = app invisible. |
| `app/data/org.faceidnim.App.metainfo.xml` | GNOME metainfo manifest (metadata, icons, URL). | Provides appstream data; shows project URL, summary, screenshots in Software Center. | Improves discoverability and provides the GitHub ↗ link in the UI. |
| `app/data/icons/` | Application icons (scalable SVG). | Various sizes for header bar, dash, and About dialog. | Visual branding; missing icons = fallback generic icon. |

## `packaging/` — Debian package infrastructure

| File | What it does | How it works | Why it matters |
|---|---|---|---|
| `packaging/scripts/fetch-models` | Downloads and checksum‑verifies models from manifest. | Uses `models/manifest.toml`, downloads ONNX files, verifies SHA‑256, caches to `models/downloaded/`. | Ensures the worker has models; without this face unlock stays disabled until models are manually fetched. |
| `packaging/scripts/gpu-devices` | Widens worker sandbox device access ONLY when a GPU is present. | Checks `/dev/dri/`; if GPU present, adds udev rules; otherwise removes stale drop‑in. | Prevents the worker from claiming GPU devices on machines without a GPU (arm64 fix). |
| `packaging/scripts/ir-emitter` | IR emitter status probe. | Reads `/sys/class/leds/` or `vcgencmd` to report IR emitter state. | User can see if IR is active; important for dark‑room auto‑mode verification. |
| `packaging/scripts/diagnose.sh` | Full diagnostic report (services, sockets, cameras, models, PAM, Wayland, config). | Runs systemctl, dpkg, python checks, outputs human‑readable status. | Helps troubleshoot "face unlock not working" issues quickly. |
| `packaging/systemd/faceid-nimd.service` | Systemd service for the Rust daemon. | `ExecStart=/usr/lib/faceid-nimd`, restarts on crash, D‑Bus system bus. | Daemon must be running for any face unlock operation. |
| `packaging/systemd/faceid-vision.service` | Systemd service for the Python worker. | `ExecStart=/usr/bin/faceid-nim-worker` (venv python), requires `faceid-nimd`. | Worker owns the camera; daemon cannot scan without it. |
| `packaging/systemd/faceid-nim-fetch-models.service` | Oneshot service that retries model fetch on every boot. | `ExecCondition` skips when models verified; retries `fetch-models` if missing. | Guarante models are fetched even if install ran offline. |
| `packaging/polkit/faceid-nim.policy` | Polkit action files for authorizing face unlock enrollment. | Defines `faceid-nim-enable`, `faceid-nim-disable`, `faceid-nim-set-settings` actions. | Only polkit‑authorized users (via `sudo`) can enable face unlock; keeps it opt‑in. |
| `packaging/pam-configs/faceid-nim` | PAM profile template for face unlock integration. | Template that `postinst` inserts into `/etc/pam.d/common-auth` (sufficient line). | The mechanical bridge between biometric auth and system password login. |
| `packaging/scripts/install.sh` | One‑liner that detects architecture and installs the right `.deb`. | Uses `dpkg --print-architecture` to pick `*_amd64.deb` or `*_arm64.deb`. | The user‑facing install command; prevents wrong‑arch installs. |

## `models/` — Model manifest and cache

| File | What it does | How it works | Why it matters |
|---|---|---|---|
| `manifest.toml` | Pinned model manifest: every model identified by SHA‑256, URL, license, optional flag. | Lists YuNet, SFace, MiniFASNet‑V2 with hashes; worker refuses to load a file that doesn't match. | Prevents stale/corrupt models; the `optional` flag lets face work without MiniFASNet‑V2. |
| `downloaded/yunet.onnx` | YuNet face detector ONNX model. | ~1.2 MB, MIT license, opset 11. | The detector that starts every scan; without it no face location. |
| `downloaded/sface.onnx` | SFace recognizer 128‑d embedding ONNX model. | ~3.5 MB, Apache‑2.0. | Produces the embedding vectors compared during matching. |
| `downloaded/minifasnet_v2.onnx` | MiniFASNet‑V2 anti‑spoof CNN ONNX model. | ~1.7 MB, Apache‑2.0, currently UNPINNED (refused unless pinned). | Passive CNN vote for anti‑spoof; one vote among seven classical cues. |

## `shell-ext/` — GNOME Shell extension

| File | What it does | How it works | Why it matters |
|---|---|---|---|
| `faceid@nm/extension.js` | Main GNOME Shell extension entry point. | Mediates between Shell and D‑Bus daemon; loads pill UI, handles mode changes. | The pill (Dynamic‑Island) only appears when this extension is loaded. |
| `faceid@nm/scanGuard.js` | Scan guard: prevents double‑unlock, manages scan lifecycle. | Tracks in‑flight scans; blocks new scan while one is active; timeout handling. | Prevents race conditions where two scans could conflict. |
| `faceid@nm/pill.js` | Lock‑screen pill UI: shows scan state, mode, and animation progress. | Renders thin track + progress arc + smiling face; reads state from D‑Bus signals. | The visible Dynamic‑Island; if this is broken, user sees no feedback. |
| `faceid@nm/faceGlyph.js` | Face glyph visual element. | Draws the face silhouette during scan; changes expression based on state. | Visual cue that the camera is active and scanning. |
| `faceid@nm/dbusClient.js` | D‑Bus client for communicating with `faceid-nimd`. | Wraps D‑Bus method calls and signals; handles connection loss reconnection. | Extension must talk to daemon; broken D‑Bus = extension non‑functional. |
| `faceid@nm/opening.js` | Opening animation engine (sequence controller, state machine). | Controls the scan‑start animation sequence (progress arc, smiling face, etc.). | Sets the tone for the unlock; bad animation = confusing user experience. |
| `faceid@nm/metadata.json` | Extension metadata (version, UUID, ...). | GNOME Shell reads this to know extension version and compatibility. | Required for extension loading; version mismatch = disabled extension. |
| `faceid@nm/glance-frames/` | PNG frame assets for the glance animation (37 frames total). | Individual PNGs compiled into the scrolling island animation. | Frame‑per‑frame animation of the pill; missing frames = broken animation. |
| `faceid@nm/glance-frames/metadata.json` | Frame ordering and timing metadata. | Maps frame index → timestamp; ensures smooth 16 ms‑clocked playback. | Timing correctness is essential for the 16 ms clockdriven animation. |
| `faceid@nm/stylesheet.css` | Extension stylesheet. | Colors, dimensions, responsive layout for the pill and opening animation. | Visual theming; wrong CSS = pill invisible or overflowing. |

## `linux-anim/` — Glance animation runtime

| File | What it does | How it works | Why it matters |
|---|---|---|---|
| `linux-anim/glance_anim/controller.py` | Animation controller: 16 ms clock, state machine. | Drives the island animation off a single clock keyed to elapsed time. | Synchronises all visual elements (progress arc, face glyph, result clips). |
| `linux-anim/glance_anim/geometry.py` | Geometry helpers: frame sizing, aspect‑ratio preservation. | Computes 216×216 PNG frames, letterboxing for Gtk.Video. | Ensures animation frames fit the pill geometry correctly. |
| `linux-anim/glance_anim/video.py` | Video clip player (H.264 source → PNG frame extraction). | Plays success/failure/splash clips; extracts PNG frames on demand. | Provides the video-based opening animations user can create. |
| `linux-anim/glance_anim/overlay.py` | Cairo overlay compositing. | Draws the animation on top of the lock-screen shield. | The pill composites over the lock-screen; without this nothing is visible. |
| `linux-anim/glance_anim/spring.py` | Spring easing function for animation progress. | Provides `outCubic`, `outBack`, `outExpo` easing for natural motion. | Makes the animation feel lively rather than mechanical. |
| `linux-anim/glance_anim/geometry.py` | Geometry helpers for frame sizing. | Computes frame placement within the pill area. | Ensures all elements line up correctly. |
| `linux-anim/run.sh` | Script to run the glance animation outside the lock screen. | Useful for development and testing the animation pipeline. | Development aid; not part of the shipped `.deb`. |
| `linux-anim/test_anim.py` | Animation test script. | Validates frame extraction, timing, and Cairo rendering. | Catches regressions in the animation pipeline. |

## `eval/` — Evaluation and FAR/FRR analysis

| File | What it does | How it works | Why it matters |
|---|---|---|---|
| `eval/far_frr.py` | FAR/FRR/EER computation from embedding NPZ data. | Enrolls templates, scores probe frames, reports EER + threshold for target FAR. | Enables users to measure their own `tau`; the default `0.40` is just a placeholder. |
| `eval/stats.py` | Rate reporting with Wilson confidence intervals. | Prevents misleading percentages from small sample sizes. | Honest reporting — the README explicitly says "publish measured numbers, never '99% accurate'". |
| `eval/apcer_bpcer.py` | APCER/BPcer computation for anti‑spoof evaluation. | Evaluates spoof vs live classification quality. | Helps tune the MiniFASNet‑V2 vote threshold and classical cue weights. |
| `eval/collect.py` | Collects embeddings and scores during evaluation runs. | Runs enrollment + probe captures, saves to `eval/data/genuine/` and `impostor/`. | Feeds the FAR/FRR pipeline; without this no threshold measurement. |
| `eval/data/` | Evaluation data directory (genuine & impostor sub‑folders, NPZ files). | Stores collected embeddings for analysis. | The raw material for all eval scripts. |
| `eval/test-report.md` | Documentation of evaluation methodology and results. | Describes how EER was measured, sample counts, and limitations. | Provides transparency; numbers here are per‑dataset, not universal. |

## `openings/` — GNOME Shell extension opening animations

| File | What it does | How it works | Why it matters |
|---|---|---|---|
| `openings/catalog.json` | JSON catalog of available opening animations. | Lists packaged animations (currently: "sunset" - warm amber halo on deep violet). | The app reads this to populate the "Active animation" combo box. |
| `openings/packages/` | Package definition files (`.faceopen`) for each opening animation. | ZIP‑like format with `opening.json` + optional `logo.svg`/`png`. | Users can create custom animations; PR adds to catalogue. |
| `openings/README.md` | Documentation for the opening animation system. | Explains `.faceopen` format, publishing to GitHub, install methods. | Users need this to create or install custom opening animations. |

## `debian/` — Debian build files

| File | What it does | How it works | Why it matters |
|---|---|---|---|
| `control` | Package metadata: architecture, dependencies, maintainer. | `Architecture: amd64` (overridden to `DEB_HOST_ARCH` by `override_dh_gencontrol`). | Wrong architecture = `.deb` installed on wrong hardware; broke arm64 builds. |
| `changelog` | Release history; `1.1.1-1` (jammy) is the latest with universal‑install fixes. | `dpkg-parsechangelog` reads this for version; must bump per release. | Package managers refuse to install if version doesn't increase. |
| `rules` | Makefile‑driven build recipe; overrides for cargo, gcc, dh_gencontrol (stamps arch). | Each recipe line is handed to shell separately; `if ... fi` must be one line with `\` continuations. | Build breaks if formatting is wrong; the `override_dh_gencontrol` fix ensures correct arch stanza. |
| `postinst` | Post‑installation: creates system user, auto‑detects cameras, fetches models, starts services, reports state. | Runs as root during `dpkg -i`; creates `/etc/faceid-nim/config.toml` with detected camera paths. | The whole first‑time setup depends on this running correctly. |
| `postrm` | Post‑removal: disables systemd units, cleans GPU drop‑in, purges user data on `purge`. | Runs as root during `dpkg -r` / `dpkg --purge`. | Ensures clean removal; leftover services/users cause issues on reinstall. |
| `prerm` | Pre‑removal: removes PAM profile from stack BEFORE module deletion (critical for unlock safety). | Removes `pam_faceid.so` line from `/etc/pam.d/common-auth` before the `.so` file is deleted. | Prevents PAM from trying to load a missing module (would lock out all users). |
| `compat` | Debhelper compatibility level. | Set to `13`. | Determines which debhelper features are available; must match `debhelper` version. |

## `scripts/` — General‑purpose CLI scripts

| File | What it does | How it works | Why it matters |
|---|---|---|---|
| `bin/faceid-nim` | POSIX sh command‑line front end. | Supports: `fetch-models`, `status`, `audit`, `restart`, `diagnose`, `tune`, `devices`, `ir-emitter`, `check-updates`. | The primary user interface for face‑unix maintenance outside the GUI. |
| `install.sh` | One‑liner that detects architecture and installs the right `.deb`. | Uses `dpkg --print-architecture` to pick `*_amd64.deb` or `*_arm64.deb`. | The recommended user‑facing install; prevents wrong‑arch installs. |
| `tune` | Hardware‑aware suggestion for camera mode, tau, votes. | Reads hardware.json, reports recommended mode based on CPU/RGB/IR presence. | Helps users optimize their setup for their specific hardware. |
| `check-updates` | Checks models/manifest for updates without downloading. | Compares local manifest hashes against remote; prints "updates available" if mismatched. | Lets users know if new models are available without downloading them. |

## Why Each Piece Matters

- **Security**: The PAM module is `sufficient` (password always works); the daemon never sees frames; the worker never sees templates. This boundary is the foundation of trust.
- **Correctness**: Model hashes in `manifest.toml` guarantee the worker runs verified code; the `optional` flag lets face unlock function even if MiniFASNet‑V2 is absent.
- **Usability**: Auto‑camera detection (`cameras.py`), one‑line install (`install.sh`), and live status (`faceid-nim status`) remove friction from setup and troubleshooting.
- **Transparency**: The audit log (`audit.rs`) records `spectrum` and `luma` so users can answer "why did it unlock in the dark / why did it reject?" — this was a latent bug where `luma` was silently discarded.
- **Maintainability**: Debhelper overrides, pinned dependencies, and the build‑before‑diff guard ensure repeated builds produce identical, verified artifacts.