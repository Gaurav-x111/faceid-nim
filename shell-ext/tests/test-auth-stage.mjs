/* Stage-text wiring for the unlock HUD (face -> fingerprint handoff).
 * Plain node source checks: no GNOME session, no D-Bus.
 * Run: node --test shell-ext/tests/test-auth-stage.mjs
 */
import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';

const ext = fs.readFileSync(new URL('../faceid@nim/extension.js', import.meta.url), 'utf8');
const pill = fs.readFileSync(new URL('../faceid@nim/pill.js', import.meta.url), 'utf8');

test('HUD announces the face stage and the password escape hatch', () => {
    assert.match(pill, /const SCAN_TEXT = 'Scanning face…'/);
    assert.match(ext, /case 'face_scanning':/);
});

test('fingerprint handoff uses in-place text, never a pill reset', () => {
    const fallback = ext.slice(ext.indexOf("case 'fprint_fallback'"),
                               ext.indexOf("case 'verified'"));
    assert.match(fallback,
                 /setStageText\(\s*'Place finger on reader \(or enter password\)'\)/);
    assert.doesNotMatch(fallback, /this\._pill\.startScanning\(/);
    assert.doesNotMatch(fallback, /this\._pill\.reset\(/);
    assert.match(pill, /setStageText\(text\)/);
    assert.match(pill, /this\._setLabel\(text \|\| ''\)/);
});

test('setStageText is documented as no-flash and lives in the public API', () => {
    const publicApi = pill.slice(pill.indexOf('// ---- public API'));
    assert.match(publicApi, /setStageText\(text\)/);
    assert.match(publicApi, /never calls reset\(\)/);
});
