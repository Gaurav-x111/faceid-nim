/* faceid@nim -- lock-screen scan pill.
 *
 * Drives the Dynamic-Island pill from the daemon's ScanState signal.
 *
 * The pill lives in Main.uiGroup top chrome -- NOT inside the unlock
 * dialog. The screen shield destroys the unlock dialog the moment
 * authentication succeeds, so any success animation attached to it is
 * torn down before a frame plays (that was the "no animation after
 * verifying" bug). Being top chrome, the pill floats above the shield
 * and its curtain, and the whole success sequence -- final sweep,
 * checkmark, ✓ Verified, Welcome + identity -- plays out even while
 * the dialog slides away behind it.
 *
 * `session-modes` in metadata.json must include "unlock-dialog" or
 * GNOME disables the extension the moment the screen locks. */

import { Extension } from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';

import { DaemonClient } from './dbusClient.js';
import { FaceIdPill } from './pill.js';
import { filterTerminal } from './scanGuard.js';

export default class FaceIdExtension extends Extension {
    enable() {
        // Single-controller: enable() without a matching disable()
        // (shell reload edge) must never stack a second pill, a second
        // bus watch, or a second locked-changed handler — that is how
        // two animations end up playing over each other.
        if (this._pill || this._client) {
            try { this.disable(); } catch (e) {}
        }
        this._pill = new FaceIdPill();
        this._client = new DaemonClient();
        this._lockId = Main.screenShield?.connect?.('locked-changed',
            (_, locked) => this._onLocked(locked)) ?? 0;

        // Listen-only: the client subscribes to ScanState and calls no
        // daemon methods. There is deliberately no retry path here --
        // on the lock screen the retry path is the password prompt.
        this._client.connect((state, progress, reason) =>
            this._onState(state, progress, reason));

        // Above the screen shield (and the curtain it raises when it
        // locks), horizontally centred. The accessibility input region
        // shrinks to nothing while the pill is hidden.
        Main.layoutManager.addTopChrome(this._pill, { affectsInputRegion: true });
    }

    disable() {
        // Must fully tear down or the actor leaks into the shell.
        if (this._lockId && Main.screenShield) {
            Main.screenShield.disconnect(this._lockId);
            this._lockId = 0;
        }
        this._client?.destroy();
        this._client = null;
        if (this._pill) {
            Main.layoutManager?.removeChrome?.(this._pill);
            this._pill.destroy();
            this._pill = null;
        }
    }

    _onLocked(locked) {
        if (!this._pill || !locked)
            return;
        // A fresh lock: drop any stale overlay and sit back on top of
        // the shield's curtain (the shield raises its lightbox above
        // everything when locking, and locked-changed fires afterwards).
        this._pill.reset();
        this._lastTerminal = null;
        Main.uiGroup?.set_child_above_sibling?.(this._pill, null);
    }

    // Auth-stage HUD transition. The pill draws its glyph on a canvas
    // (faceGlyph.js) rather than exposing a St.Icon with `icon_name`, so
    // the four stages are mapped onto the pill's existing public API and
    // status label. Display-only: this never makes an auth decision.
    _updateAuthStage(stage) {
        if (!this._pill)
            return;
        switch (stage) {
        case 'face_scanning':
            this._pill.startScanning(null);
            break;
        case 'fprint_fallback':
            // Keep the scan animation running but tell the user *why*:
            // the face leg finished without a match and the reader is up.
            // setStageText updates the label in place; startScanning would
            // reset() the pill and flash a fresh card mid-handoff.
            this._pill.setStageText(
                'Place finger on reader (or enter password)');
            break;
        case 'verified':
            this._pill.showMatched(null);
            break;
        case 'password_fallback':
            this._pill.showRejected('Enter password');
            break;
        default:
            this._pill.reset();
        }
    }

    _onState(state, progress, reason) {
        try { log(`faceid@nim: ScanState ${state} ${progress} ${(reason || '').slice(0, 24)} visible=${this._pill?.visible} state=${this._pill?._state}`); } catch (e) {}
        if (!this._pill)
            return;

        // Terminal-state exclusivity (master audit 5F): two scans can
        // overlap on the bus and a stale terminal must not overwrite a
        // fresh one. Tested in shell-ext/tests/test-scan-guard.mjs.
        // Display-only: PAM decisions never flow through here.
        const f = filterTerminal(state, Date.now(), this._lastTerminal ?? null);
        this._lastTerminal = f.last;
        if (!f.show)
            return;

        // Stage aliases emitted by an updated daemon (or a PAM info
        // bridge) route through the same transition helper as the legacy
        // ScanState names below. Unknown stages are ignored here rather
        // than resetting a live pill.
        if (['face_scanning', 'fprint_fallback', 'verified',
             'password_fallback'].includes(state)) {
            this._updateAuthStage(state);
            return;
        }

        switch (state) {
        case 'waking':
        case 'searching':
            this._pill.startScanning(reason || null);
            break;
        case 'verifying':
            this._pill.setProgress(progress);
            break;
        case 'matched':
            // The daemon puts the winning identity's name in `reason`,
            // so the pill can greet the user by the id they chose.
            this._pill.showMatched(reason || null);
            break;
        case 'rejected':
            this._pill.showRejected('Face not recognised');
            break;
        case 'timeout':
            this._pill.showRejected('Timed out');
            break;
        case 'camera_error':
            this._pill.showRejected('Camera unavailable');
            break;
        default:
            this._pill.reset();
        }
    }
}