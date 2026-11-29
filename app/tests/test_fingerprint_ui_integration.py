"""Fingerprint UI wiring: status, enrollment, diagnostics, security.

Headless source-level checks in the style of test_ui_animation_wiring.py:
no display, no camera, no fprintd. The behaviour is exercised by
test_fingerprint_ui.py (mock backend) and by the Xvfb smoke driver.
"""
import inspect

from faceid_app import main


def _src(method):
    return inspect.getsource(method)


def test_fingerprint_is_a_top_level_section():
    names = [n for n, _l, _i in main.PAGES]
    assert "fingerprint" in names
    assert main.PAGES[names.index("fingerprint")][1] == "Fingerprint"
    assert '_fingerprint_page()' in _src(main.Window._build)


def test_overview_status_has_enable_switch_and_fingerprint_row():
    src = _src(main.Window._overview_page)
    assert "Enable fingerprint unlock" in src
    assert 'title="Fingerprint"' in src
    assert "self.ov_fp_row" in src
    assert "self.overview_fp_row" in src
    assert "_on_overview_fp" in src


def test_enable_switch_is_on_off_only_and_mirrors_settings():
    src = _src(main.Window._on_overview_fp)
    assert "self.sw_fingerprint.set_active(active)" in src
    assert "self.fp_page_switch" in src
    assert "self.on_setting_changed()" in src
    # No new authentication policy: the switch only drives the existing
    # daemon-owned `fingerprint` setting.
    assert "fingerprint_mode" not in src


def test_identities_shows_both_enrollment_types():
    src = _src(main.Window._identities_page)
    assert 'title="Face enrolled"' in src
    assert 'title="Fingerprint enrolled"' in src
    assert "id_face_count_row" in src
    assert "id_fp_count_row" in src
    assert 'title="Try it out"' in src


def test_try_it_out_has_all_three_fingerprint_actions():
    src = _src(main.Window._identities_page)
    for title in ("Add a new fingerprint identity", "Test fingerprint identity",
                  "Test fingerprint sensor"):
        assert title in src, title
    for handler in ("on_add_fingerprint_identity",
                    "on_test_fingerprint_identity",
                    "on_test_fingerprint_sensor"):
        assert handler in src, handler
        assert hasattr(main.Window, handler), handler


def test_ADDD_is_the_literal_label_on_new_fingerprint_enroll():
    src = _src(main.Window._identities_page) + _src(main.Window._fingerprint_page)
    assert src.count('label="ADDD"') == 2
    assert 'label="Add a new fingerprint identity"' not in src
    # The face enrollment button keeps its original label.
    assert 'label="Enroll"' in _src(main.Window._identities_page)


def test_fingerprint_page_has_controls_and_management_group():
    src = _src(main.Window._fingerprint_page)
    assert 'title="Fingerprint unlock"' in src
    for row in ("fp_page_switch", "fp_page_reader_row",
                "fp_page_enrolled_row", "fp_page_window_row"):
        assert row in src, row
    assert "FingerprintSettingsGroup" in src
    assert "Fingerprint management unavailable" in src


def test_security_and_diagnostics_mention_fingerprint():
    sec = _src(main.Window._security_page)
    assert 'title="Fingerprint fallback"' in sec
    assert "sec_fp_mode_row" in sec
    assert "sec_fp_reader_row" in sec
    assert "Prints stay with fprintd" in sec
    diag = _src(main.Window._diagnostics_page)
    assert 'title="Fingerprint"' in diag
    for row in ("diag_fp_enabled_row", "diag_fp_reader_row",
                "diag_fp_enrolled_row", "diag_fp_window_row",
                "diag_fp_allowed_row"):
        assert row in diag, row
    assert any("Fingerprint1" in cmd and "GetState" in cmd
               for _title, cmd in main.CLI_COMMANDS)


def test_fingerprint_rows_refresh_from_daemon_state():
    src = _src(main.Window._update_fingerprint_rows)
    for row in ("overview_fp_row", "id_face_count_row", "id_fp_count_row",
                "fp_page_reader_row", "fp_page_enrolled_row",
                "fp_page_window_row", "sec_fp_mode_row", "sec_fp_reader_row",
                "diag_fp_enabled_row", "diag_fp_reader_row",
                "diag_fp_enrolled_row", "diag_fp_window_row",
                "diag_fp_allowed_row"):
        assert row in src, row
    assert "self._fingerprint_backend()" in _src(main.Window._apply_refresh)
    assert "_update_fingerprint_rows(" in _src(main.Window._apply_refresh)
