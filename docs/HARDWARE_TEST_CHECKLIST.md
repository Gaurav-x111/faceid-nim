# Physical Hardware Validation Checklist

This checklist is for the tests that **cannot run in CI**: they need a real
machine, a real face, a real camera and (for the fingerprint section) a real
reader. Everything else is CI-green — see `scripts/verify_cross_distro.sh`
and `CONTEXT.md`. Work through the sections in order and record the observed
result next to each step; an empty box means **NOT RUN**, not "passed".

How to read a result:
- `faceid-nim status` — live state of landmarks, anti-spoof, provider, models.
- `sudo faceid-nim audit 20` — last 20 decisions with `spectrum`, `luma`,
  `result`, `reason`, and `deny_cues` but **no** embeddings or scores.
- `faceid-nim diagnose` — end-to-end self-check.
- Password must work after **every** step. If it ever does not, stop and
  revert: `sudo pam-auth-update --package --remove faceid-nim` and
  `sudo faceid-nim` disable in the app.

---

## 1. Real Fingerprint Reader (`fprintd`)

_Requires `fprintd` installed and an actual reader._

- [ ] `sudo apt install fprintd libfprint-2-2` and confirm the package is present.
- [ ] `fprintd-list $USER` — list enrolled prints. If empty, enroll one:
      `fprintd-enroll $USER` (follow the on-screen prompts, several swipes).
- [ ] `fprintd-verify $USER` — confirm the reader verifies the enrolled finger
      (`verify-match`) on the physical device before involving faceid-nim.
- [ ] `gdbus call --system --dest net.reactivated.Fprint \
        --object-path /net/reactivated/Fprint/Manager \
        --method net.reactivated.Fprint.Manager.GetDevices`
      — returns a **non-empty** object path list (e.g.
      `/net/reactivated/Fprint/Device/0`). Record it:
      `______________________________________`
- [ ] In the Face Unlock app → Settings → Fingerprint: the reader row reads
      **"Reader detected"** (not "No fingerprint reader detected"). This is
      driven by `diagnostics().fingerprint.reader`.
- [ ] Enable the switch **"Use fingerprint after a face miss"**; set the
      window to e.g. 5000 ms; close the app (settings persist via polkit).
- [ ] Confirm it reached the daemon: `faceid-nim status` shows fingerprint on,
      and `grep fingerprint /etc/faceid-nim/config.toml` shows the keys.

### Sequential face → fingerprint decision table

For each case, run a lock/unlock (or `sudo` if testing that service) and then
`sudo faceid-nim audit 5`. Note the `result`/`reason` of the **last** line.

- [ ] **Face match, normal light** → unlocks on face alone; audit `success` with
      the identity name, **no** `fingerprint_*` reason (fingerprint must not
      run when the face already matched).
- [ ] **Face mismatch (look away / different person), finger enrolled** →
      after the face miss, scan the enrolled finger within the window →
      unlocks; audit last line `success` / `fingerprint_match:<finger>`.
- [ ] **Face mismatch, wrong finger** → no unlock; audit `failure` /
      `fingerprint_no_match`; one lockout failure counted, not two.
- [ ] **Late finger** — let the face miss, then wait past the PAM deadline
      (profile default `timeout=10000`) before touching the reader → no unlock;
      audit `timeout` / `fingerprint_timeout` or
      `fingerprint_deadline_expired`. Never a success.
- [ ] **Liveness veto beats fingerprint** — hold a printed photo / phone
      screen so the face matches but liveness denies (moire/glare), then
      scan the correct finger → **no unlock**; audit `failure` /
      `liveness_deny:...` with **no** `fingerprint_*` reason at all (the
      fingerprint leg must never run after a veto).
- [ ] **No print / no reader** — with `fingers` cleared or the reader
      unplugged, a face miss falls through to the password; audit shows
      `fingerprint_skipped:no_device` or `no_enrolled_fingers`, never a
      hard lockout.
- [ ] **Reader busy** — hold the reader with `fprintd-verify` in another
      terminal, then attempt unlock → falls through to password; audit
      `unavailable` / `fingerprint_unavailable:fingerprint device already
      claimed`.
- [ ] **Password never breaks**: stop the daemon
      (`sudo systemctl stop faceid-nimd`), confirm `sudo` still prompts and
      accepts the password, then restart (`sudo systemctl start faceid-nimd`).

---

## 2. IR Emitter & Webcams

_Requires an IR-capable webcam; IR emitter enablement only if the sensor has one._

- [ ] `faceid-nim cameras` (or the app's Cameras page) — every `/dev/videoN`
      is listed and classified RGB / IR / none; no camera is mislabelled IR
      on suspicion alone. Record the picks:
      RGB `______________` IR `______________`
- [ ] If the IR sensor has a separate illuminator, enable it with
      `sudo faceid-nim ir-emitter --probe` / `linux-enable-ir-emitter`, then
      `faceid-nim status` reports the IR node usable (luma above the
      `IR_USABLE_LUMA = 25` floor).
- [ ] `python3 app/faceid_app/auto_tune.py` — the suggested mode is `auto`
      when both RGB and a **live** IR node exist; if the IR node is present
      but black/dim, the summary honestly withholds IR and suggests `rgb`.
- [ ] **Auto mode, dark room** (lights off, emitter on) — unlock works;
      `sudo faceid-nim audit 5` shows `spectrum: ir` with a low `luma`.
- [ ] **Auto mode, lit room** — unlock works; audit shows `spectrum: rgb`
      with a higher `luma`. This is the core auto-mode promise.
- [ ] **Dual-spectrum enrollment** — enroll once with both sensors present;
      confirm the identity has both RGB and IR templates (the store is v2;
      `faceid-nim status` / app shows both spectra). A dark-room unlock must
      not be rejected as "re-enroll needed".
- [ ] **Backlit / low-light RGB-only** — face still unlocks on an RGB-only
      machine without a false liveness veto; note any glare rejection.
- [ ] **Presentation attacks** (each must be rejected, audit shows a liveness
      veto or a no-match, never `success`):
  - [ ] printed photo of the enrolled user
  - [ ] phone/tablet screen replaying the user's face
  - [ ] video replay (recorded then played back)
  - [ ] mask / cut-out, if available
- [ ] **Attention check** — looking away at your phone while "unlocking"
      does not unlock when `require_attention` is on and landmarks loaded.

---

## 3. Desktop & PAM End-to-End

_Requires a graphical session and a display manager (GDM / lightdm / sddm)._

- [ ] `sudo pam-auth-update` — the "Face unlock (faceid-nim)" profile is
      listed and **off by default**; enabling it adds
      `[success=end default=ignore] pam_faceid.so quiet timeout=10000`
      to `/etc/pam.d/common-auth` and does **not** remove the password module.
- [ ] Toggle the profile on, then off again with `sudo pam-auth-update
      --package --remove faceid-nim` — `/etc/pam.d/common-auth` returns to a
      working password-only stack (no dangling `pam_faceid.so` reference).
- [ ] **GDM / lightdm / sddm lock screen**: with the profile enabled and the
      app enabled, approaching the laptop unlocks once; audit `success`.
- [ ] **`sudo` in a terminal**: with the face present, `sudo -k && sudo true`
      succeeds without typing the password; with the face absent it falls
      through to the password prompt.
- [ ] **Password fallback**: stop the daemon (`sudo systemctl stop
      faceid-nimd faceid-vision`), then lock/unlock and `sudo` using only the
      password. Re-enable the units afterwards. This is the fail-closed
      invariant — nothing may lock the user out.
- [ ] **GNOME Shell HUD restart resilience**: with the pill visible,
      `sudo systemctl restart faceid-nimd` — the extension reconnects on
      `NameOwnerChanged` and resumes showing state; no stale "Verified"
      pill persists from the dead owner. The HUD shows only state names /
      progress — never frames, embeddings or scores.
- [ ] **Desktop-agnostic check**: log into a non-GNOME session (Cinnamon,
      XFCE, KDE, COSMIC) with the package installed. The daemon and PAM work
      face-first without GNOME Shell; the app opens if GTK4/libadwaita are
      present; absence of `org.gnome.Shell` never blocks authentication.
- [ ] **Reinstall / upgrade**: `sudo apt install --reinstall
      ./dist/faceid-nim_1.1.1-1_amd64.deb` — services come back enabled,
      PAM profile intact, enrolled data preserved, audit still readable.
- [ ] **Purge**: `sudo apt purge faceid-nim` — PAM profile removed first,
      daemon/vision/fetch-models units stopped, `/var/lib/faceid-nim`,
      `/var/log/faceid-nim`, `/etc/faceid-nim` removed, password login still
      works. (Do this last, on a machine you can reinstall onto.)

---

## 4. Calibration & Reporting (needs a real user cohort)

- [ ] Collect genuine and impostor similarity scores with `eval/far_frr.py`
      on the real camera(s), per spectrum (RGB and IR separately).
- [ ] Run `python3 app/faceid_app/auto_tune.py --npz <scores.npz>
      --enroll-label <label>` and record the measured tau and EER:
      `tau = ______` `EER = ______`
- [ ] Replace the placeholder `tau = 0.40` in
      `/etc/faceid-nim/config.toml` with the measured value (stays within
      0.35..0.60), then verify unlock FRR/FAR is acceptable over several
      days. **Report the measured EER — never "99% accurate".**

---

### Sign-off

- Machine / distro / arch: `______________________________`
- Kernel / glibc: `______________________________`
- Cameras (RGB / IR): `______________________________`
- Fingerprint reader: `______________________________`
- Sections run: 1 [ ] 2 [ ] 3 [ ] 4 [ ]
- Password fallback confirmed after every section: [ ]
- Overall: [ ] PASS  [ ] PARTIAL  [ ] FAIL — notes: `______________________`
