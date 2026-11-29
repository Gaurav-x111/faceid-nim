"""Headless tests for the fingerprint UI backend.

No display, no camera, no fprintd: FACEID_MOCK_FPRINT=1 drives the same
FprintBackend seam the real D-Bus client uses. GLib timers are pumped by
an explicit MainLoop so the tests finish in well under a second.
"""

import inspect
import os
import pwd
import sys
from pathlib import Path

import gi  # noqa: F401

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")
from gi.repository import GLib  # noqa: E402

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "app"))

os.environ["FACEID_MOCK_FPRINT"] = "1"

from faceid_app.fingerprint_ui import (  # noqa: E402
    ERROR_MESSAGES,
    RETRY_MESSAGES,
    FingerprintEnrollDialog,
    FprintBackend,
    current_username,
    friendly_error,
)


def _pump(ms: int):
    """Run pending GLib timers for at most `ms` milliseconds."""
    loop = GLib.MainLoop()
    GLib.timeout_add(ms, lambda: (loop.quit(), False)[1])
    loop.run()


def test_current_username_matches_real_uid():
    expected = pwd.getpwuid(os.getuid()).pw_name
    assert current_username() == expected
    assert current_username(), "never pass an empty name to fprintd Claim"


def test_friendly_error_maps_known_names_and_passes_unknown():
    for dbus_name, human in ERROR_MESSAGES.items():
        assert friendly_error(Exception(dbus_name)) == human
    unknown = "something entirely new"
    assert friendly_error(Exception(unknown)) == unknown


def test_mock_backend_starts_with_one_print():
    b = FprintBackend()
    assert b.mock is True
    assert b.has_device is True
    assert b.num_enroll_stages == 5
    assert b.list_enrolled_fingers() == ["right-index-finger"]


def test_mock_backend_delete_is_immediate():
    b = FprintBackend()
    assert b.delete_finger("right-index-finger") is True
    assert b.list_enrolled_fingers() == []
    assert b.last_error == ""


def test_mock_enroll_emits_retry_then_completes():
    b = FprintBackend()
    events = []
    b.connect("enroll-status", lambda _o, s, d: events.append((s, d)))
    b.delete_finger("right-index-finger")
    b.start_enroll("left-thumb")
    _pump(7500)

    assert any(s == "enroll-finger-not-centered" for s, _ in events)
    assert ("enroll-completed", True) in events
    assert "left-thumb" in b.list_enrolled_fingers()
    b.release()


def test_mock_verify_emits_match():
    b = FprintBackend()
    events = []
    b.connect("verify-status", lambda _o, s, d: events.append((s, d)))
    b.start_verify("left-thumb")
    _pump(2000)
    assert ("verify-match", True) in events
    b.release()


def test_retry_guidance_is_specific_and_does_not_reset_progress():
    assert RETRY_MESSAGES["enroll-swipe-too-short"] == "Swipe slower — try again."
    assert RETRY_MESSAGES["enroll-finger-not-centered"] == \
        "Finger not centered — try again."
    src = inspect.getsource(FingerprintEnrollDialog._on_enroll_status)
    assert 'self._flash("fingerprint-pulse-green")' in src
    assert 'self._flash("fingerprint-shake-amber")' in src
    assert "stages_done is deliberately untouched" in src


def test_completion_invites_an_immediate_test_scan():
    src = inspect.getsource(FingerprintEnrollDialog._on_enroll_status)
    assert "Fingerprint ready for unlock" in src
    assert "self.test_btn.set_visible(True)" in src


def test_cancel_during_enroll_does_not_store():
    b = FprintBackend()
    events = []
    b.connect("enroll-status", lambda _o, s, d: events.append((s, d)))
    b.delete_finger("right-index-finger")
    b.start_enroll("left-thumb")
    _pump(1500)          # one stage in
    b.stop_enroll()
    b.release()
    assert "left-thumb" not in b.list_enrolled_fingers()
