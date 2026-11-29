//! Configuration, read from /etc/faceid-nim/config.toml.
//!
//! Every field has a defensible default, because a daemon that refuses
//! to start on a malformed config is a daemon that can lock you out.
//! Parse failures are logged and defaults are used.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static SAVE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    pub strictness: Strictness,
    /// Recognition threshold. There is no sensible universal default:
    /// measure it with eval/far_frr.py on your own camera.
    pub tau: f32,
    pub vote_k: usize,
    pub vote_n: usize,
    pub scan_timeout_ms: u64,
    pub max_failures: u32,
    pub lockout_secs: u64,
    /// Primary (colour) camera node. `rgb_device` is accepted as an
    /// alias in the config file; `camera` stays the canonical key so
    /// existing deployments and save() keep working.
    #[serde(alias = "rgb_device")]
    pub camera: String,
    #[serde(alias = "ir_device")]
    pub ir_camera: Option<String>,
    pub mode: CameraMode,
    pub require_attention: bool,
    /// PAM services allowed to ask for a face unlock. Anything not on
    /// this list is refused before the camera is ever opened.
    pub allowed_services: Vec<String>,
    pub data_dir: PathBuf,
    pub worker_socket: PathBuf,
    pub auth_socket: PathBuf,
    pub audit_log: PathBuf,
    /// Opt-in lock/unlock timeline (JSON, no sudo/polkit entries).
    /// Off by default: nothing extra is written until the user ticks
    /// the checkbox in the app.
    #[serde(default)]
    pub timeline_enabled: bool,
    #[serde(default = "default_timeline_log")]
    pub timeline_log: PathBuf,
    /// Users never offered face unlock (e.g. ["guest"]). They fall
    /// through to password immediately, before the camera opens.
    /// Empty by default: no one is excluded.
    #[serde(default)]
    pub exclude_users: Vec<String>,
    /// Opt-in fingerprint fallback (fprintd) after a face deny or
    /// timeout. Off until the user turns it on, like `enabled`: an
    /// install or upgrade must never change how the machine
    /// authenticates. The session chain consults this only at the
    /// decision table's eligible outcomes and its fingerprint-only
    /// path; every "NEVER" gate wins over this switch.
    #[serde(default)]
    pub fingerprint: bool,
    /// How long the fingerprint leg may run after the face leg has
    /// finished. Clamped to 1000..=10000 in validate(): it is a
    /// budget WITHIN the PAM deadline, never an excuse to extend it.
    #[serde(default = "default_fingerprint_after_face_ms")]
    pub fingerprint_after_face_ms: u64,
    /// Restrict which fingers may VERIFY ("any" semantics when
    /// empty, per fprintd's press-device default). Never restricts
    /// enrollment; empty by default so every enrolled finger works.
    /// Every entry must be a real fprintd 1.94.x finger name; with
    /// several entries each configured finger is verified in turn
    /// within the leg's window. A name outside the vocabulary is a
    /// hard configuration error: the daemon refuses to start (and
    /// SetSettings refuses the change) rather than silently ignoring
    /// an entry the admin wrote down.
    #[serde(default)]
    pub fingers: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Strictness {
    Off,
    Light,
    Heavy,
}

impl Strictness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Light => "light",
            Self::Heavy => "heavy",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CameraMode {
    Rgb,
    Ir,
    Both,
    /// Explicit alias for "RGB matches, IR liveness": recognition runs
    /// on the colour camera, spoof cues on the infrared one. Behaviours
    /// as `both` (RGB-primary) at the worker.
    Hybrid,
    /// Per-scan room-light decision in the worker: dark -> IR primary,
    /// lit -> RGB primary. The worker reports the resolved spectrum in
    /// `ev_done.spectrum` so voting can gate templates by spectrum.
    Auto,
}

impl CameraMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rgb => "rgb",
            Self::Ir => "ir",
            Self::Both => "both",
            Self::Hybrid => "hybrid",
            Self::Auto => "auto",
        }
    }
}

fn default_timeline_log() -> PathBuf {
    PathBuf::from("/var/log/faceid-nim/timeline.jsonl")
}

fn default_fingerprint_after_face_ms() -> u64 {
    5000
}

impl Default for Config {
    fn default() -> Self {
        Self {
            // Off until the user turns it on, deliberately. Installing
            // the package must never change how the machine
            // authenticates.
            enabled: false,
            strictness: Strictness::Light,
            tau: 0.40,
            vote_k: 3,
            vote_n: 5,
            // Short, because with PAM the password box is typically
            // unusable until the face attempt finishes.
            scan_timeout_ms: 4000,
            max_failures: 5,
            lockout_secs: 60,
            camera: "/dev/video0".into(),
            ir_camera: None,
            mode: CameraMode::Rgb,
            require_attention: true,
            // H1: sudo and polkit-1 are NOT in defaults. A face match
            // must never silently become a root path: gdm-password,
            // login and gnome-screensaver stay (physical console), and
            // anything else needs an explicit opt-in plus a warning in
            // the app. Existing installs keep their on-disk list;
            // this only governs fresh defaults.
            allowed_services: vec![
                "gdm-password".into(),
                "login".into(),
                "gnome-screensaver".into(),
            ],
            data_dir: PathBuf::from("/var/lib/faceid-nim"),
            worker_socket: PathBuf::from("/run/faceid-nim/worker/vision.sock"),
            auth_socket: PathBuf::from("/run/faceid-nim/auth.sock"),
            audit_log: PathBuf::from("/var/log/faceid-nim/audit.log"),
            timeline_enabled: false,
            timeline_log: default_timeline_log(),
            exclude_users: Vec::new(),
            fingerprint: false,
            fingerprint_after_face_ms: default_fingerprint_after_face_ms(),
            fingers: Vec::new(),
        }
    }
}

impl Config {
    pub fn load(path: &std::path::Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<Config>(&text) {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!(
                        "config parse error in {}: {e}; using defaults",
                        path.display()
                    );
                    Config::default()
                }
            },
            Err(_) => {
                tracing::info!("no config at {}; using defaults", path.display());
                Config::default()
            }
        }
    }

    pub fn save(&self, path: &std::path::Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension(format!(
            "toml.tmp.{}.{}",
            std::process::id(),
            SAVE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| -> anyhow::Result<()> {
            std::fs::write(&tmp, toml::to_string_pretty(self)?)?;
            Ok(std::fs::rename(&tmp, path)?)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

    pub fn service_allowed(&self, service: &str) -> bool {
        self.allowed_services.iter().any(|s| s == service)
    }

    /// H3/O1/O5: which incoming settings keys are security-sensitive.
    /// Returns the changed protected key names (empty = cosmetic-only
    /// change, the weaker ACTION_SETTINGS suffices). Compares against
    /// the live config so a no-op resend of the same values does not
    /// demand an admin password it does not need.
    pub fn protected_settings_changed(&self, incoming: &Config) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.enabled != incoming.enabled {
            out.push("enabled");
        }
        if (self.tau - incoming.tau).abs() > f32::EPSILON {
            out.push("tau");
        }
        if self.strictness != incoming.strictness {
            out.push("strictness");
        }
        if self.vote_k != incoming.vote_k || self.vote_n != incoming.vote_n {
            out.push("votes");
        }
        if self.allowed_services != incoming.allowed_services {
            out.push("allowed_services");
        }
        if self.max_failures != incoming.max_failures || self.lockout_secs != incoming.lockout_secs
        {
            out.push("lockout_policy");
        }
        if self.require_attention != incoming.require_attention {
            out.push("require_attention");
        }
        // Fingerprint policy is biometric-policy: enabling or
        // disabling the finger leg demands the same admin action as
        // enabling face unlock. The window is cosmetic ("how long a
        // fallback may run once the face leg has already finished")
        // and stays on the weaker path, like camera/mode.
        if self.fingerprint != incoming.fingerprint {
            out.push("fingerprint");
        }
        if self.fingers != incoming.fingers {
            out.push("fingers");
        }
        out
    }

    /// Fail closed on a nonsense threshold rather than authenticating
    /// everyone who walks past. Returns an error (not just a clamp)
    /// for configurations that cannot be meaningfully sanitized:
    /// unknown finger names, because a partial restriction would look
    /// like policy while not doing what the admin thinks it does.
    pub fn validate(&mut self) -> Result<(), String> {
        // `fingers` is validated BEFORE anything is clamped: a wrong
        // name must not be neuanced into silence. Duplicates are
        // reported too -- the verify rotation would start the same
        // finger twice, and a config that asks for that almost always
        // means a copy-paste slip the admin should see.
        let mut bad: Vec<&str> = Vec::new();
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for f in &self.fingers {
            if !crate::fingerprint::is_known_finger(f) || !seen.insert(f.as_str()) {
                bad.push(f);
            }
        }
        if !bad.is_empty() {
            return Err(format!(
                "fingers: {bad:?}: every entry must be one of {:?} and appear once",
                crate::fingerprint::FINGER_NAMES
            ));
        }
        if !(0.0..=1.0).contains(&self.tau) {
            tracing::error!(
                "tau {} out of range; clamping to 0.9 (fail closed)",
                self.tau
            );
            self.tau = 0.9;
        }
        if self.vote_k == 0 {
            self.vote_k = 1;
        }
        if self.vote_n < self.vote_k {
            self.vote_n = self.vote_k;
        }
        self.scan_timeout_ms = self.scan_timeout_ms.clamp(500, 15_000);
        self.max_failures = self.max_failures.clamp(1, 20);
        self.lockout_secs = self.lockout_secs.clamp(10, 3600);
        self.fingerprint_after_face_ms = self.fingerprint_after_face_ms.clamp(1_000, 10_000);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn parse(text: &str) -> Config {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let mut p = std::env::temp_dir();
        p.push(format!(
            "faceid-cfg-test-{}-{}.toml",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(text.as_bytes()).unwrap();
        let c = Config::load(&p);
        let _ = std::fs::remove_file(&p);
        c
    }

    #[test]
    fn hybrid_mode_parses() {
        let c = parse("mode = \"hybrid\"\n");
        assert_eq!(c.mode, CameraMode::Hybrid);
        assert_eq!(c.mode.as_str(), "hybrid");
    }

    #[test]
    fn rgb_ir_device_aliases_parse() {
        // The new key spelling from the hybrid-mode docs...
        let c = parse(concat!(
            "mode = \"hybrid\"\n",
            "rgb_device = \"/dev/video1\"\n",
            "ir_device = \"/dev/video3\"\n"
        ));
        assert_eq!(c.mode, CameraMode::Hybrid);
        assert_eq!(c.camera, "/dev/video1");
        assert_eq!(c.ir_camera.as_deref(), Some("/dev/video3"));
    }

    #[test]
    fn legacy_keys_still_parse() {
        // ...and the original spelling keeps working, so an untouched
        // installed config never silently changes behaviour.
        let c = parse(concat!(
            "camera = \"/dev/video0\"\n",
            "ir_camera = \"/dev/video2\"\n"
        ));
        assert_eq!(c.camera, "/dev/video0");
        assert_eq!(c.ir_camera.as_deref(), Some("/dev/video2"));
        assert_eq!(c.mode, CameraMode::Rgb); // default unchanged
    }

    #[test]
    fn save_roundtrips_hybrid() {
        let c = Config {
            mode: CameraMode::Hybrid,
            camera: "/dev/video1".into(),
            ir_camera: Some("/dev/video3".into()),
            ..Config::default()
        };
        let mut p = std::env::temp_dir();
        p.push(format!("faceid-cfg-save-{}.toml", std::process::id()));
        assert!(c.save(&p).is_ok());
        let back = parse(&std::fs::read_to_string(&p).unwrap());
        let _ = std::fs::remove_file(&p);
        assert_eq!(back.mode, CameraMode::Hybrid);
        assert_eq!(back.camera, "/dev/video1");
        assert_eq!(back.ir_camera.as_deref(), Some("/dev/video3"));
    }

    #[test]
    fn auto_mode_parses() {
        let c = parse("mode = \"auto\"\n");
        assert_eq!(c.mode, CameraMode::Auto);
        assert_eq!(c.mode.as_str(), "auto");
    }

    /// The exact config postinst generates on a fresh install must parse
    /// and keep its auto-detected cameras.
    ///
    /// This test exists because `Config::load` degrades to ALL defaults
    /// on a parse error, silently. A malformed generated config would
    /// therefore not look like a broken install -- it would quietly put
    /// `camera` back to /dev/video0 and `mode` back to rgb, and the user
    /// would be told the auto-detection worked. `ir_camera` is absent
    /// here on purpose: that is what a machine with no IR sensor gets,
    /// and it must stay absent rather than becoming a bogus node.
    #[test]
    fn generated_postinst_config_keeps_its_values() {
        let c = parse(concat!(
            "enabled = false\n",
            "strictness = \"light\"\n",
            "mode = \"auto\"\n",
            "tau = 0.40\n",
            "vote_k = 3\n",
            "vote_n = 5\n",
            "scan_timeout_ms = 4000\n",
            "max_failures = 5\n",
            "lockout_secs = 60\n",
            "require_attention = true\n",
            "camera = \"/dev/video1\"\n",
            "ir_camera = \"/dev/video3\"\n",
            "worker_socket = \"/run/faceid-nim/worker/vision.sock\"\n",
            "auth_socket = \"/run/faceid-nim/auth.sock\"\n",
        ));
        assert_eq!(c.mode, CameraMode::Auto, "mode silently fell back");
        assert_eq!(c.camera, "/dev/video1", "camera silently fell back");
        assert_eq!(c.ir_camera.as_deref(), Some("/dev/video3"));
        assert!(!c.enabled, "install must never enable face unlock");
    }

    #[test]
    fn generated_config_without_ir_sensor_keeps_rgb_camera() {
        let c = parse(concat!(
            "enabled = false\n",
            "mode = \"auto\"\n",
            "camera = \"/dev/video0\"\n",
        ));
        assert_eq!(c.camera, "/dev/video0", "camera silently fell back");
        assert_eq!(c.mode, CameraMode::Auto);
        assert_eq!(c.ir_camera, None);
    }

    /// H1: fresh defaults must not include privilege-escalation paths.
    /// sudo and polkit-1 need an explicit opt-in with a warning.
    #[test]
    fn default_allowed_services_exclude_privileged_paths() {
        let c = Config::default();
        assert!(c.service_allowed("gdm-password"));
        assert!(c.service_allowed("login"));
        assert!(c.service_allowed("gnome-screensaver"));
        assert!(!c.service_allowed("sudo"), "sudo needs explicit opt-in");
        assert!(
            !c.service_allowed("polkit-1"),
            "polkit-1 needs explicit opt-in"
        );
        let text = std::fs::read_to_string("../packaging/faceid-nim-config.toml")
            .expect("shipped default config");
        assert!(
            !text.contains("\"sudo\""),
            "shipped config must not list sudo"
        );
        assert!(
            !text.contains("\"polkit-1\""),
            "shipped config must not list polkit-1"
        );
    }

    /// H3/O1/O5: protected-key diffing. Cosmetic-only changes need no
    /// elevation; any protected change is reported so SetSettings can
    /// demand the admin action instead of smuggling through auth_self.
    #[test]
    fn protected_settings_diffing() {
        let cur = Config::default();
        // Identical resend: no elevation.
        let same = Config::default();
        assert!(cur.protected_settings_changed(&same).is_empty());
        // Cosmetic-only (camera/mode/timeout display) stays empty.
        let cosmetic = Config {
            camera: "/dev/video9".into(),
            mode: CameraMode::Auto,
            timeline_enabled: !cur.timeline_enabled,
            ..Config::default()
        };
        assert!(cur.protected_settings_changed(&cosmetic).is_empty());
        // Each protected key flags.
        let c = Config {
            enabled: !cur.enabled,
            ..Config::default()
        };
        assert!(cur.protected_settings_changed(&c).contains(&"enabled"));
        let c = Config {
            tau: 0.9,
            ..Config::default()
        };
        assert!(cur.protected_settings_changed(&c).contains(&"tau"));
        let c = Config {
            strictness: Strictness::Heavy,
            ..Config::default()
        };
        assert!(cur.protected_settings_changed(&c).contains(&"strictness"));
        let c = Config {
            vote_k: 9,
            ..Config::default()
        };
        assert!(cur.protected_settings_changed(&c).contains(&"votes"));
        let c = Config {
            allowed_services: vec!["sudo".into()],
            ..Config::default()
        };
        assert!(cur
            .protected_settings_changed(&c)
            .contains(&"allowed_services"));
        let c = Config {
            max_failures: 1,
            ..Config::default()
        };
        assert!(cur
            .protected_settings_changed(&c)
            .contains(&"lockout_policy"));
        let c = Config {
            require_attention: !cur.require_attention,
            ..Config::default()
        };
        assert!(cur
            .protected_settings_changed(&c)
            .contains(&"require_attention"));
    }

    // ---- fingerprint keys (Stage 2: configuration only) ---------------

    /// Stage 2 gate: a pre-fingerprint config must deserialize and
    /// keep the fingerprint leg OFF. An upgrade that silently enables
    /// a new biometric path is exactly what the default forbids.
    #[test]
    fn old_config_without_fingerprint_keys_stays_disabled() {
        let c = parse(concat!(
            "enabled = true\n",
            "strictness = \"light\"\n",
            "mode = \"auto\"\n",
            "camera = \"/dev/video1\"\n",
            "ir_camera = \"/dev/video3\"\n",
        ));
        assert!(!c.fingerprint, "upgrade must not enable fingerprint");
        assert_eq!(c.fingerprint_after_face_ms, 5000);
        assert!(c.fingers.is_empty());
    }

    #[test]
    fn fingerprint_defaults() {
        let c = Config::default();
        assert!(!c.fingerprint);
        assert_eq!(c.fingerprint_after_face_ms, 5000);
        assert!(c.fingers.is_empty());
    }

    /// The keys the staging plan will soon act on must round-trip
    /// through the TOML on disk exactly like the camera keys do.
    #[test]
    fn fingerprint_keys_roundtrip() {
        let c = Config {
            fingerprint: true,
            fingerprint_after_face_ms: 4200,
            fingers: vec!["right-index-finger".into(), "left-thumb".into()],
            ..Config::default()
        };
        let mut p = std::env::temp_dir();
        p.push(format!(
            "faceid-cfg-fp-roundtrip-{}.toml",
            std::process::id()
        ));
        assert!(c.save(&p).is_ok());
        let back = parse(&std::fs::read_to_string(&p).unwrap());
        let _ = std::fs::remove_file(&p);
        assert!(back.fingerprint);
        assert_eq!(back.fingerprint_after_face_ms, 4200);
        assert_eq!(
            back.fingers,
            vec!["right-index-finger".to_string(), "left-thumb".to_string()]
        );
    }

    /// The window is a budget inside the PAM deadline, never an excuse
    /// to extend it: out-of-range values clamp to the same 1000..=10000
    /// envelope validate() enforces, both directions.
    #[test]
    fn fingerprint_window_clamps_in_validate() {
        let mut c = parse("fingerprint_after_face_ms = 100\n");
        assert_eq!(
            c.fingerprint_after_face_ms, 100,
            "load must not clamp; validate does"
        );
        c.validate().expect("in-range clamped value valid");
        assert_eq!(c.fingerprint_after_face_ms, 1_000);

        let mut c = parse("fingerprint_after_face_ms = 99999\n");
        c.validate().expect("clamped to the envelope, valid");
        assert_eq!(c.fingerprint_after_face_ms, 10_000);

        let mut c = parse("fingerprint_after_face_ms = 2500\n");
        c.validate().expect("pass-through value valid");
        assert_eq!(
            c.fingerprint_after_face_ms, 2500,
            "in-range values pass through"
        );
    }

    /// The `fingers` list is validated against fprintd's actual finger
    /// vocabulary, hard-fail (no clamp): fprintd stocks its tempfile
    /// database at exact names, so "any", "index-finger" or a typo
    /// would silently mean "no restriction" and look like policy.
    #[test]
    fn fingers_must_be_vocabulary_duplicates_or_errors() {
        // The defaults and a valid list pass.
        Config::default().validate().expect("defaults valid");
        let mut c = parse("fingers = [\"right-index-finger\", \"left-thumb\"]\n");
        c.validate().expect("valid names pass");
        // Every documented vocabulary name is accepted, all ten.
        let mut c = parse(&format!(
            "fingers = [{}]\n",
            crate::fingerprint::FINGER_NAMES
                .iter()
                .map(|f| format!("{f:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        c.validate().expect("all ten vocabulary names pass");

        for bad in [
            "any",
            "index-finger",
            "right-thumb-finger",
            "Right-Index-Finger",
        ] {
            let mut c = parse(&format!("fingers = [\"{bad}\"]"));
            let err = c
                .validate()
                .expect_err(&format!("reject {bad:?} with a hard error"));
            assert!(
                err.contains(bad),
                "the error must name the offending entry: {err}"
            );
            assert!(
                err.contains("right-index-finger"),
                "the error must list the vocabulary so an admin can fix it: {err}"
            );
        }
        // Duplicates reject too: verify would start the same finger
        // twice, which is a synonym for a copy-paste slip.
        let mut c = parse("fingers = [\"right-index-finger\", \"right-index-finger\"]\n");
        let err = c.validate().expect_err("duplicate names reject");
        assert!(
            err.contains("right-index-finger"),
            "the error must name the duplicate: {err}"
        );
        // Case matters in fprintd's vocabulary; titles reject rather
        // than silently widen.
        let mut c = parse("fingers = [\"Right-Index-Finger\"]\n");
        assert!(c.validate().is_err());
    }

    #[test]
    fn fingerprint_protected_settings_diffing() {
        let cur = Config::default();
        assert!(cur.protected_settings_changed(&cur.clone()).is_empty());
        // Enabling / disabling the finger leg is biometric policy and
        // flags like every other protected key.
        let c = Config {
            fingerprint: true,
            ..Config::default()
        };
        assert!(cur.protected_settings_changed(&c).contains(&"fingerprint"));
        // A finger allow-list is also authorization-relevant policy.
        let c = Config {
            fingers: vec!["right-index-finger".into()],
            ..Config::default()
        };
        assert!(cur.protected_settings_changed(&c).contains(&"fingers"));
        // The window is fallback budget, not biometric policy...
        let c = Config {
            fingerprint_after_face_ms: 9000,
            ..Config::default()
        };
        assert!(
            cur.protected_settings_changed(&c).is_empty(),
            "window-only change must stay cosmetic"
        );
        // ...and a no-op resend changes nothing: the daemon compares
        // incoming settings against the LIVE config, so a
        // fingerprint-enabled configuration that is resent untouched
        // is cosmetic, exactly like the camera/mode no-op in
        // protected_settings_diffing above.
        let both = Config {
            fingerprint: true,
            fingerprint_after_face_ms: 4200,
            fingers: vec!["left-thumb".into()],
            ..Config::default()
        };
        assert!(both.protected_settings_changed(&both.clone()).is_empty());
    }

    /// Fingerprint settings must not disturb the shipped-default
    /// contract pinned by `default_allowed_services_exclude_privileged_paths`
    /// and the postinst config tests: an untouched machine config
    /// without fingerprint keys keeps its values after the struct
    /// gained three new fields.
    #[test]
    fn generated_postinst_config_ignores_fingerprint_extension() {
        let c = parse(concat!(
            "enabled = false\n",
            "mode = \"auto\"\n",
            "camera = \"/dev/video1\"\n",
            "ir_camera = \"/dev/video3\"\n",
        ));
        assert_eq!(c.camera, "/dev/video1");
        assert_eq!(c.mode, CameraMode::Auto);
        assert!(!c.fingerprint);
        assert_eq!(c.fingerprint_after_face_ms, 5000);
    }
}
