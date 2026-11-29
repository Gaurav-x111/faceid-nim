#!/usr/bin/env python3
"""
FaceID@NIM — GTK4 / Libadwaita Fingerprint Enrollment, Storage & Verification UI.
Talks directly to net.reactivated.Fprint over System D-Bus, with an optional
FACEID_MOCK_FPRINT=1 simulator for UI testing without hardware.
"""

import json
import math
import os
import pwd
import sys
import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")
from gi.repository import Adw, Gdk, Gio, GLib, GObject, Gtk  # noqa: E402

FPRINT_BUS = "net.reactivated.Fprint"
FPRINT_MANAGER_PATH = "/net/reactivated/Fprint/Manager"
FPRINT_MANAGER_IFACE = "net.reactivated.Fprint.Manager"
FPRINT_DEVICE_IFACE = "net.reactivated.Fprint.Device"

FINGER_LABELS = {
    "right-index-finger": "Right Index Finger",
    "left-index-finger": "Left Index Finger",
    "right-thumb": "Right Thumb",
    "left-thumb": "Left Thumb",
    "right-middle-finger": "Right Middle Finger",
    "left-middle-finger": "Left Middle Finger",
    "right-ring-finger": "Right Ring Finger",
    "left-ring-finger": "Left Ring Finger",
    "right-little-finger": "Right Little Finger",
    "left-little-finger": "Left Little Finger",
}

RETRY_MESSAGES = {
    "enroll-retry-scan": "Scan didn't register — lift and try again.",
    "enroll-swipe-too-short": "Swipe slower — try again.",
    "enroll-finger-not-centered": "Finger not centered — try again.",
    "enroll-remove-and-retry": "Lift your finger completely, then touch again.",
}

# fprintd D-Bus error names -> something a user can act on. The daemon's
# Rust client maps the same names; keep the two vocabularies in step so a
# reader that is busy shows the same story in the app and in the audit log.
ERROR_MESSAGES = {
    "net.reactivated.Fprint.Error.NoSuchDevice": "No fingerprint reader is connected.",
    "net.reactivated.Fprint.Error.AlreadyInUse": "The reader is busy (another app is using it).",
    "net.reactivated.Fprint.Error.PermissionDenied": "Polkit denied reader access.",
    "net.reactivated.Fprint.Error.NoEnrolledPrints": "No print is enrolled for that finger.",
    "net.reactivated.Fprint.Error.ClaimDevice": "Could not claim the reader.",
    "net.reactivated.Fprint.Error.NoActionInProgress": "No scan is running.",
}


def current_username() -> str:
    """The account fprintd must act on.

    fprintd rejects an empty username in Claim/ListEnrolledFingers, so
    never pass one: resolve it from the real uid (not from $USER, which a
    user can spoof). Falls back to getlogin() on the rare system where
    pwd has no entry.
    """
    try:
        return pwd.getpwuid(os.getuid()).pw_name
    except KeyError:
        pass
    try:
        return os.getlogin() or ""
    except OSError:
        return ""


def friendly_error(err: Exception) -> str:
    """Map a GLib.Error (or any exception) to a short, safe message."""
    name = getattr(err, "domain", None)
    msg = getattr(err, "message", None) or str(err)
    for key, value in ERROR_MESSAGES.items():
        if key in msg or (name and key.endswith(name or "")):
            return value
    return msg or "Fingerprint reader error."


# ---------------------------------------------------------------------------
# 1. Custom Segmented Progress Ring Widget
# ---------------------------------------------------------------------------
class FingerprintRing(Gtk.DrawingArea):
    """Animated circular progress ring with state-aware color feedback."""

    # Two palettes: a canvas does not inherit Adwaita CSS colors, so the
    # ring has to follow the style manager itself. Without this, the
    # "success" green is unreadable on a dark lock-screen settings view.
    PALETTES = {
        "light": {
            "idle": (0.55, 0.58, 0.64, 0.35),
            "active": (0.21, 0.52, 0.89, 1.0),
            "success": (0.12, 0.64, 0.38, 1.0),
            "warn": (0.78, 0.53, 0.10, 1.0),
            "error": (0.80, 0.18, 0.22, 1.0),
            "track": (0.50, 0.50, 0.50, 0.18),
        },
        "dark": {
            "idle": (0.62, 0.65, 0.70, 0.40),
            "active": (0.42, 0.67, 0.98, 1.0),
            "success": (0.32, 0.85, 0.55, 1.0),
            "warn": (0.96, 0.74, 0.24, 1.0),
            "error": (0.96, 0.42, 0.46, 1.0),
            "track": (0.75, 0.75, 0.75, 0.16),
        },
    }

    def _palette(self) -> dict:
        try:
            dark = Adw.StyleManager.get_default().get_dark()
        except Exception:
            dark = False
        return self.PALETTES["dark" if dark else "light"]

    def __init__(self, total_stages: int = 5):
        super().__init__()
        self.set_content_width(148)
        self.set_content_height(148)
        self.set_halign(Gtk.Align.CENTER)
        self.set_valign(Gtk.Align.CENTER)
        self._total = max(1, total_stages)
        self._completed = 0
        self._state = "idle"
        self.set_draw_func(self._on_draw)

    def set_progress(self, completed: int, total: int, state: str = "active"):
        self._completed = max(0, min(completed, total))
        self._total = max(1, total)
        self._state = state
        self.queue_draw()

    def _on_draw(self, _area, cr, width, height):
        cx, cy = width / 2.0, height / 2.0
        radius = min(width, height) / 2.0 - 12.0
        line_w = 8.0
        palette = self._palette()

        # Background track
        cr.set_line_width(line_w)
        cr.set_line_cap(1)  # ROUND
        cr.set_source_rgba(*palette["track"])
        cr.arc(cx, cy, radius, 0, 2 * math.pi)
        cr.stroke()

        # Segmented progress arcs
        r, g, b, a = palette.get(self._state, palette["active"])
        cr.set_source_rgba(r, g, b, a)
        gap = 0.14 if self._total > 1 else 0.0
        seg_angle = (2 * math.pi) / self._total
        start_offset = -math.pi / 2.0

        for i in range(self._completed):
            a0 = start_offset + i * seg_angle + gap / 2.0
            a1 = start_offset + (i + 1) * seg_angle - gap / 2.0
            cr.arc(cx, cy, radius, a0, a1)
            cr.stroke()

        # Center stylized concentric fingerprint ridges
        cr.set_line_width(3.0)
        cr.set_source_rgba(r, g, b, 0.85 if self._state != "idle" else 0.45)
        for rad in (12, 21, 30, 39):
            cr.arc(cx, cy + 4, rad, math.pi * 1.15, math.pi * 1.85)
            cr.stroke()
            cr.arc(cx, cy - 2, rad * 0.72, math.pi * 0.15, math.pi * 0.85)
            cr.stroke()


# ---------------------------------------------------------------------------
# 2. D-Bus Backend (Real fprintd + Built-in Mock Simulator)
# ---------------------------------------------------------------------------
class FprintBackend(GObject.GObject):
    """Fingerprint management through the daemon, or a local mock.

    Production never talks to fprintd directly: org.faceidnim.Fingerprint1
    resolves the caller's uid from the bus and checks polkit on every
    operation. The mock branch drives the same signals locally so the UI
    can be tested without hardware or a daemon.
    """

    __gsignals__ = {
        "enroll-status": (GObject.SignalFlags.RUN_FIRST, None, (str, bool)),
        "verify-status": (GObject.SignalFlags.RUN_FIRST, None, (str, bool)),
    }

    DAEMON_BUS = "org.faceidnim.Daemon1"
    DAEMON_PATH = "/org/faceidnim/Fingerprint1"
    DAEMON_IFACE = "org.faceidnim.Fingerprint1"

    def __init__(self):
        super().__init__()
        self.mock = os.environ.get("FACEID_MOCK_FPRINT", "0") == "1"
        self._proxy = None
        self._signal_id = None
        self.last_error = ""
        self._state = {"reader": self.mock, "enrolled": [], "stages": 5}
        self._enroll_pending = False

        # Mock simulator state
        self._mock_enrolled = ["right-index-finger"]
        self._mock_step = 0
        self._mock_timer = None

        if not self.mock:
            try:
                bus = Gio.bus_get_sync(Gio.BusType.SYSTEM, None)
                self._proxy = Gio.DBusProxy.new_sync(
                    bus, Gio.DBusProxyFlags.NONE, None,
                    self.DAEMON_BUS, self.DAEMON_PATH, self.DAEMON_IFACE, None)
                self._signal_id = self._proxy.connect("g-signal", self._on_dbus_signal)
            except GLib.Error as err:
                self.last_error = friendly_error(err)
                self._proxy = None

    # ---- daemon plumbing ------------------------------------------------

    def _on_dbus_signal(self, _proxy, _sender, signal_name, params):
        if signal_name == "EnrollProgress":
            try:
                session, finger, stage, stages, result = params.unpack()
                self.emit("enroll-status", result or "enroll-stage-passed", False)
            except Exception:
                pass

    def refresh_state(self) -> bool:
        """Fetch reader/enrolled/stages from the daemon. Never raises."""
        if self.mock:
            self._state = {"reader": True,
                           "enrolled": list(self._mock_enrolled), "stages": 5}
            return True
        if not self._proxy:
            self.last_error = "Fingerprint service is unavailable."
            return False
        try:
            res = self._proxy.call_sync(
                "GetState", None,
                Gio.DBusCallFlags.ALLOW_INTERACTIVE_AUTHORIZATION, 6000, None)
            self._state = json.loads(res.unpack()[0])
            self.last_error = ""
            return True
        except GLib.Error as err:
            self.last_error = friendly_error(err)
            return False
        except (ValueError, IndexError):
            self.last_error = "Fingerprint service returned bad state."
            return False

    def _call_async(self, method, arg=None, callback=None, timeout=35000):
        """Async daemon call with interactive polkit authorization."""
        if not self._proxy:
            if callback:
                callback(None, "Fingerprint service is unavailable.")
            return
        variant = GLib.Variant("(s)", (arg,)) if arg is not None else None

        def done(proxy, result, _data):
            try:
                reply = proxy.call_finish(result)
                error = None
            except GLib.Error as err:
                reply, error = None, friendly_error(err)
            if callback:
                callback(reply, error)

        self._proxy.call(method, variant,
                         Gio.DBusCallFlags.ALLOW_INTERACTIVE_AUTHORIZATION,
                         timeout, None, done, None)

    # ---- shared properties ---------------------------------------------

    @property
    def has_device(self) -> bool:
        if self.mock:
            return True
        return bool(self._state.get("reader"))

    @property
    def num_enroll_stages(self) -> int:
        try:
            return max(1, int(self._state.get("stages", 5)))
        except (TypeError, ValueError):
            return 5

    def list_enrolled_fingers(self, username: str = "") -> list[str]:
        if self.mock:
            return list(self._mock_enrolled)
        self.refresh_state()
        enrolled = self._state.get("enrolled", [])
        return list(enrolled) if isinstance(enrolled, list) else []

    # ---- mock helpers ---------------------------------------------------

    def _cancel_mock_timer(self):
        if self._mock_timer is not None:
            try:
                GLib.source_remove(self._mock_timer)
            except Exception:
                pass
            self._mock_timer = None

    def _mock_delete(self, finger: str) -> bool:
        if finger in self._mock_enrolled:
            self._mock_enrolled.remove(finger)
        return True

    def _mock_enroll(self, finger: str):
        self._mock_step = 0
        self._cancel_mock_timer()

        def _tick():
            self._mock_step += 1
            if self._mock_step == 3:
                self.emit("enroll-status", "enroll-finger-not-centered", False)
                return True
            stage = self._mock_step if self._mock_step < 3 else self._mock_step - 1
            if stage < self.num_enroll_stages:
                self.emit("enroll-status", "enroll-stage-passed", False)
                return True
            if finger not in self._mock_enrolled:
                self._mock_enrolled.append(finger)
            self._mock_timer = None
            self.emit("enroll-status", "enroll-completed", True)
            return False

        self._mock_timer = GLib.timeout_add(1100, _tick)

    def _mock_verify(self):
        self._cancel_mock_timer()

        def _tick():
            self._mock_timer = None
            self.emit("verify-status", "verify-match", True)
            return False

        self._mock_timer = GLib.timeout_add(1200, _tick)

    # ---- operations -----------------------------------------------------

    def delete_finger(self, finger: str, username: str = "") -> bool:
        if self.mock:
            ok = self._mock_delete(finger)
            self.last_error = ""
            return ok

        def done(_reply, error):
            if error:
                self.last_error = error
            else:
                self.last_error = ""
            self.refresh_state()

        self._call_async("DeleteFinger", finger, done, timeout=10000)
        return True  # optimistic; the refreshed state is the truth

    def start_enroll(self, finger: str, username: str = ""):
        if self.mock:
            self._enroll_pending = True
            self._mock_enroll(finger)
            return
        self._enroll_pending = True

        def done(reply, error):
            self._enroll_pending = False
            if error:
                self.last_error = error
                self.emit("enroll-status", "enroll-failed", True)
                return
            try:
                result = json.loads(reply.unpack()[0])
            except (ValueError, IndexError, AttributeError):
                result = {"result": "error", "message": "Bad daemon reply"}
            self.last_error = result.get("message", "") if result.get("result") != "completed" else ""
            if result.get("result") == "completed":
                self.refresh_state()
            self.emit("enroll-status",
                      "enroll-completed" if result.get("result") == "completed"
                      else f"enroll-{result.get('result', 'failed')}", True)

        self._call_async("EnrollFinger", finger, done, timeout=35000)

    def start_verify(self, finger: str = "any", username: str = ""):
        if self.mock:
            self._mock_verify()
            return

        def done(reply, error):
            if error:
                self.last_error = error
                self.emit("verify-status", "verify-unknown-error", True)
                return
            try:
                result = json.loads(reply.unpack()[0])
            except (ValueError, IndexError, AttributeError):
                result = {"result": "error"}
            label = {
                "match": "verify-match", "no_match": "verify-no-match",
                "timeout": "verify-unknown-error", "unavailable": "verify-unknown-error",
                "error": "verify-unknown-error", "cancelled": "verify-unknown-error",
            }.get(result.get("result"), "verify-unknown-error")
            self.last_error = (result.get("detail") or "") if label != "verify-match" else ""
            self.emit("verify-status", label, True)

        self._call_async("VerifyFinger", finger, done, timeout=15000)

    def stop_enroll(self):
        # The daemon bounds enrollment with a 30 s window and owns the
        # claim lifecycle; there is no client-side stop to issue.
        if self.mock:
            self._cancel_mock_timer()
            self._enroll_pending = False

    def stop_verify(self):
        if self.mock:
            self._cancel_mock_timer()

    def release(self):
        # No-op: the daemon claims/releases the reader itself. Closing a
        # dialog can no longer strand a claim in fprintd.
        if self.mock:
            self._cancel_mock_timer()
        self.refresh_state()

    def close(self):
        if self._signal_id and self._proxy:
            self._proxy.disconnect(self._signal_id)
            self._signal_id = None
        self._cancel_mock_timer()


# 3. Interactive Scan & Store Modal Dialog
# ---------------------------------------------------------------------------
class FingerprintEnrollDialog(Adw.Window):
    """Multi-stage fingerprint scan, store, and live test-verify dialog."""

    def __init__(self, parent, backend: FprintBackend, finger: str, on_done=None):
        super().__init__(transient_for=parent, modal=True, default_width=400, default_height=460)
        self.backend = backend
        self.finger = finger
        self.on_done = on_done
        self.stages_total = backend.num_enroll_stages
        self.stages_done = 0
        self._enrolling = False
        self._verifying = False

        self.set_title(f"Enroll {FINGER_LABELS.get(finger, finger)}")
        self.connect("close-request", self._on_close_request)

        # Layout
        root = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        header = Adw.HeaderBar()
        root.append(header)

        content = Gtk.Box(
            orientation=Gtk.Orientation.VERTICAL,
            spacing=18,
            margin_top=24,
            margin_bottom=24,
            margin_start=28,
            margin_end=28,
            vexpand=True,
            valign=Gtk.Align.CENTER,
        )
        root.append(content)

        self.ring = FingerprintRing(self.stages_total)
        content.append(self.ring)

        self.title_label = Gtk.Label(label=FINGER_LABELS.get(finger, finger))
        self.title_label.add_css_class("title-2")
        content.append(self.title_label)

        self.status_label = Gtk.Label(
            label="Place your finger on the reader, then lift and repeat.",
            wrap=True,
            justify=Gtk.Justification.CENTER,
        )
        self.status_label.add_css_class("dim-label")
        content.append(self.status_label)

        self.progress_bar = Gtk.ProgressBar(show_text=True)
        self.progress_bar.set_fraction(0.0)
        self.progress_bar.set_text(f"0 / {self.stages_total} scans")
        content.append(self.progress_bar)

        # Action buttons
        btn_box = Gtk.Box(spacing=12, halign=Gtk.Align.CENTER, margin_top=8)
        self.cancel_btn = Gtk.Button(label="Cancel")
        self.cancel_btn.connect("clicked", lambda *_: self.close())
        btn_box.append(self.cancel_btn)

        self.test_btn = Gtk.Button(label="Test Scan")
        self.test_btn.add_css_class("pill")
        self.test_btn.set_visible(False)
        self.test_btn.connect("clicked", self._on_test_scan)
        btn_box.append(self.test_btn)

        self.retry_btn = Gtk.Button(label="Try Again")
        self.retry_btn.add_css_class("pill")
        self.retry_btn.set_visible(False)
        self.retry_btn.connect("clicked", self._on_retry)
        btn_box.append(self.retry_btn)

        self.done_btn = Gtk.Button(label="Done")
        self.done_btn.add_css_class("suggested-action")
        self.done_btn.add_css_class("pill")
        self.done_btn.set_visible(False)
        self.done_btn.connect("clicked", lambda *_: self.close())
        btn_box.append(self.done_btn)

        content.append(btn_box)
        self.set_content(root)

        # Connect signals & start enrollment
        self._enroll_sig = self.backend.connect("enroll-status", self._on_enroll_status)
        self._verify_sig = self.backend.connect("verify-status", self._on_verify_status)
        self._begin_enroll()

    def _begin_enroll(self):
        self.stages_done = 0
        self.retry_btn.set_visible(False)
        self.cancel_btn.set_visible(True)
        try:
            self._enrolling = True
            self.ring.set_progress(0, self.stages_total, "active")
            self.progress_bar.set_fraction(0.0)
            self.progress_bar.set_text(f"0 / {self.stages_total} scans")
            self.status_label.set_label(
                "Place your finger on the reader, then lift and repeat.")
            self.backend.start_enroll(self.finger)
        except GLib.Error as err:
            self._enrolling = False
            self.ring.set_progress(0, self.stages_total, "error")
            self.status_label.set_label(
                f"Could not start sensor: {friendly_error(err)}")

    def _on_retry(self, _btn):
        self._begin_enroll()

    def _flash(self, css_class: str, ms: int = 500) -> None:
        """One-shot visual acknowledgement; progress state is unchanged."""
        self.ring.add_css_class(css_class)

        def clear():
            self.ring.remove_css_class(css_class)
            return False

        GLib.timeout_add(ms, clear)

    def _on_enroll_status(self, _backend, status: str, done: bool):
        if status == "enroll-stage-passed":
            self.stages_done += 1
            frac = min(1.0, self.stages_done / self.stages_total)
            self.progress_bar.set_fraction(frac)
            self.progress_bar.set_text(f"{self.stages_done} / {self.stages_total} scans")
            self.ring.set_progress(self.stages_done, self.stages_total, "active")
            self.status_label.set_label("Good — lift finger, then touch again.")
            self._flash("fingerprint-pulse-green")
        elif status in RETRY_MESSAGES:
            # Amber + shake, but stages_done is deliberately untouched:
            # a bad tap must never throw away the good taps before it.
            self.ring.set_progress(self.stages_done, self.stages_total, "warn")
            self.status_label.set_label(RETRY_MESSAGES[status])
            self._flash("fingerprint-shake-amber")
        elif status == "enroll-completed":
            self._enrolling = False
            self.backend.stop_enroll()
            self.backend.release()
            self.progress_bar.set_fraction(1.0)
            self.progress_bar.set_text("Stored securely in fprintd")
            self.ring.set_progress(self.stages_total, self.stages_total, "success")
            self.status_label.set_label("Fingerprint ready for unlock")
            self.cancel_btn.set_visible(False)
            self.retry_btn.set_visible(False)
            self.test_btn.set_visible(True)
            self.done_btn.set_visible(True)
            if self.on_done:
                self.on_done()
        elif done or status in ("enroll-failed", "enroll-disconnected", "enroll-data-full"):
            self._enrolling = False
            self.backend.stop_enroll()
            self.backend.release()
            self.ring.set_progress(self.stages_done, self.stages_total, "error")
            detail = self.backend.last_error or f"Enrollment stopped ({status})."
            self.status_label.set_label(f"{detail} Try again.")
            # Allow a fresh attempt without reopening the dialog.
            self.retry_btn.set_visible(True)

    def _on_test_scan(self, _btn):
        self.test_btn.set_sensitive(False)
        self.status_label.set_label("Touch the sensor to verify your new print…")
        self.ring.set_progress(self.stages_total, self.stages_total, "active")
        self._verifying = True
        self.backend.start_verify(self.finger)

    def _on_verify_status(self, _backend, status: str, done: bool):
        if status == "verify-match":
            self.ring.set_progress(self.stages_total, self.stages_total, "success")
            self.status_label.set_label("Match confirmed! Unlock will work.")
        elif status == "verify-no-match":
            self.ring.set_progress(self.stages_total, self.stages_total, "warn")
            self.status_label.set_label("No match — try placing your finger squarely.")
        elif status in ("verify-unknown-error", "verify-disconnected"):
            self.ring.set_progress(self.stages_total, self.stages_total, "error")
            detail = self.backend.last_error or f"Verify failed ({status})."
            self.status_label.set_label(detail)
        if done:
            self._verifying = False
            self.backend.stop_verify()
            self.backend.release()
            self.test_btn.set_sensitive(True)

    def _on_close_request(self, _win):
        if self._enrolling:
            self.backend.stop_enroll()
        if self._verifying:
            self.backend.stop_verify()
        self.backend.release()
        self.backend.disconnect(self._enroll_sig)
        self.backend.disconnect(self._verify_sig)
        return False


# ---------------------------------------------------------------------------
# 4. Settings Group (Wire directly into your existing FaceID Settings Page)
# ---------------------------------------------------------------------------
class FingerprintSettingsGroup(Adw.PreferencesGroup):
    """Displays enrolled fingers, delete buttons, and '+ Enroll Finger'."""

    def __init__(self, parent_window):
        super().__init__(
            title="Fingerprint Fallback",
            description="Used automatically if FaceID times out or doesn't match (blocked on spoof veto).",
        )
        self.parent_window = parent_window
        self.backend = FprintBackend()
        self._rows = []
        self.refresh()

    def refresh(self):
        for row in self._rows:
            self.remove(row)
        self._rows.clear()

        # Reader presence is daemon state, not a local guess. Fetch it
        # once here so the "no reader" row is only shown when the daemon
        # actually reports no reader.
        self.backend.refresh_state()

        if not self.backend.has_device:
            row = Adw.ActionRow(
                title="No fingerprint reader detected",
                subtitle="Connect a supported USB/built-in reader and ensure fprintd is running.",
            )
            self.add(row)
            self._rows.append(row)
            return

        enrolled = self.backend.list_enrolled_fingers()

        # One line of honest state before the per-finger rows. A device
        # with zero prints is a different situation from a device with
        # prints, and both differ from a backend that could not be read.
        status = Adw.ActionRow(
            title=f"{len(enrolled)} finger(s) enrolled",
            subtitle=("Ready for fallback" if enrolled else
                      "Enroll a finger to enable fingerprint fallback"),
        )
        status.add_css_class("dim-label")
        self.add(status)
        self._rows.append(status)

        if self.backend.last_error:
            err_row = Adw.ActionRow(
                title="Last reader error",
                subtitle=self.backend.last_error,
            )
            err_row.add_css_class("warning")
            self.add(err_row)
            self._rows.append(err_row)

        for finger in enrolled:
            row = Adw.ActionRow(
                title=FINGER_LABELS.get(finger, finger),
                subtitle="Stored in fprintd · tap to test",
            )
            test_btn = Gtk.Button(icon_name="fingerprint-symbolic",
                                  valign=Gtk.Align.CENTER,
                                  tooltip_text="Test this finger")
            test_btn.add_css_class("flat")
            test_btn.connect("clicked", self._on_test, finger)
            row.add_suffix(test_btn)
            del_btn = Gtk.Button(icon_name="user-trash-symbolic",
                                 valign=Gtk.Align.CENTER,
                                 tooltip_text="Delete this print")
            del_btn.add_css_class("flat")
            del_btn.add_css_class("destructive-action")
            del_btn.connect("clicked", self._on_delete, finger)
            row.add_suffix(del_btn)
            self.add(row)
            self._rows.append(row)

        # Add new finger picker row
        available = [f for f in FINGER_LABELS if f not in enrolled]
        if available:
            combo = Adw.ComboRow(title="Enroll New Finger")
            model = Gtk.StringList.new([FINGER_LABELS[f] for f in available])
            combo.set_model(model)

            enroll_btn = Gtk.Button(label="Scan", valign=Gtk.Align.CENTER)
            enroll_btn.add_css_class("suggested-action")
            enroll_btn.connect("clicked", self._on_enroll_clicked, combo, available)
            combo.add_suffix(enroll_btn)
            self.add(combo)
            self._rows.append(combo)

    def _on_enroll_clicked(self, _btn, combo, available):
        finger = available[combo.get_selected()]
        dlg = FingerprintEnrollDialog(
            self.parent_window, self.backend, finger, on_done=self.refresh
        )
        dlg.present()

    def _on_delete(self, _btn, finger: str):
        # Deleting a stored print is destructive and polkit-gated by
        # fprintd; confirm first so a stray click cannot wipe a print.
        label = FINGER_LABELS.get(finger, finger)
        dlg = Adw.AlertDialog(
            heading=f"Delete {label}?",
            body="This removes the stored print from fprintd. You can "
                 "enroll it again at any time.",
        )
        dlg.add_response("cancel", "Cancel")
        dlg.add_response("delete", "Delete")
        dlg.set_response_appearance("delete", Adw.ResponseAppearance.DESTRUCTIVE)

        def _response(_dialog, result):
            if result == "delete":
                self.backend.delete_finger(finger)
            self.refresh()

        dlg.connect("response", _response)
        dlg.present(self.parent_window)

    def _on_test(self, _btn, finger: str):
        """One-shot verify: a toast reports the sensor's verdict."""
        label = FINGER_LABELS.get(finger, finger)

        def _done(_backend, status, _done_flag):
            if status == "verify-match":
                self._toast(f"{label}: match confirmed")
            elif status == "verify-no-match":
                self._toast(f"{label}: no match — try again")
            elif status in ("verify-unknown-error", "verify-disconnected"):
                self._toast(self.backend.last_error or f"{label}: verify failed")

        sid = self.backend.connect("verify-status", _done)
        self.backend.start_verify(finger)

        def _cleanup():
            self.backend.disconnect(sid)
            self.backend.stop_verify()
            self.backend.release()
            return False

        GLib.timeout_add(6000, _cleanup)

    def _toast(self, text: str):
        # The main app Window owns an Adw.ToastOverlay; the standalone
        # preview does not. Use whichever is available, never raise from
        # a feedback path.
        try:
            overlay = getattr(self.parent_window, "toasts", None)
            if overlay is not None:
                overlay.add_toast(Adw.Toast(title=text))
            elif hasattr(self.parent_window, "toast"):
                self.parent_window.toast(text)
        except Exception:
            pass


# ---------------------------------------------------------------------------
# 5. Standalone Preview Runner (Test UI immediately!)
# ---------------------------------------------------------------------------
class _PreviewApp(Adw.Application):
    def __init__(self):
        super().__init__(application_id="org.faceid.nim.FingerprintPreview")

    def do_activate(self):
        win = Adw.ApplicationWindow(application=self, title="FaceID@NIM — Fingerprint UI", default_width=520, default_height=420)
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL)
        box.append(Adw.HeaderBar())
        page = Adw.PreferencesPage()
        page.add(FingerprintSettingsGroup(win))
        box.append(page)
        win.set_content(box)
        win.present()


if __name__ == "__main__":
    app = _PreviewApp()
    sys.exit(app.run(sys.argv))
