"""Per-scan worker lifecycle: --once and SIGTERM shutdown.

The systemd supervisor launches one worker per scan with --once. That
mode must accept exactly one request and then unlink its socket, and an
idle worker must exit promptly on SIGTERM (systemd's stop signal).
"""
from __future__ import annotations

import signal
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path
from types import SimpleNamespace

from faceid_vision.__main__ import _serve


class _Engine:
    """No request reaches the engine in these lifecycle tests."""


def _args(sock: Path, once: bool) -> SimpleNamespace:
    return SimpleNamespace(
        socket=str(sock),
        once=once,
        device="",
        source=None,
        ir_device=None,
        mode="rgb",
        auto_dark_luma=28.0,
        auto_light_luma=42.0,
    )


def test_once_serves_one_connection_then_unlinks(tmp_path):
    sock_path = tmp_path / "worker.sock"
    seen: list[bytes] = []

    def client() -> None:
        for _ in range(200):
            try:
                s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                s.connect(str(sock_path))
                break
            except OSError:
                s.close()
                time.sleep(0.01)
        else:
            raise AssertionError("worker never bound its socket")
        with s:
            s.sendall(b'{"id":"p1","op":"ping"}\n')
            seen.append(s.recv(4096))

    t = threading.Thread(target=client)
    t.start()
    old_term = signal.getsignal(signal.SIGTERM)
    old_int = signal.getsignal(signal.SIGINT)
    try:
        rc = _serve(_Engine(), _args(sock_path, once=True))
    finally:
        signal.signal(signal.SIGTERM, old_term)
        signal.signal(signal.SIGINT, old_int)
    t.join(timeout=2)

    assert rc == 0
    assert not t.is_alive(), "one --once request must end the server loop"
    assert seen and b'"pong"' in seen[0]
    assert not sock_path.exists(), "worker must unlink its socket on exit"


def test_sigterm_exits_idle_worker_and_unlinks_socket(tmp_path):
    sock_path = tmp_path / "worker.sock"
    root = Path(__file__).resolve().parents[1]
    script = """
import sys
from types import SimpleNamespace
from faceid_vision.__main__ import _serve
args = SimpleNamespace(socket=sys.argv[1], once=False, device="",
                       source=None, ir_device=None, mode="rgb",
                       auto_dark_luma=28.0, auto_light_luma=42.0)
raise SystemExit(_serve(object(), args))
"""
    proc = subprocess.Popen(
        [sys.executable, "-c", script, str(sock_path)],
        cwd=root,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    try:
        for _ in range(300):
            if sock_path.exists():
                break
            if proc.poll() is not None:
                break
            time.sleep(0.01)
        assert sock_path.exists(), "worker did not bind before SIGTERM"
        time.sleep(0.05)  # let _serve install its handlers after bind()
        proc.send_signal(signal.SIGTERM)
        rc = proc.wait(timeout=3)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()

    assert rc == 0, proc.stderr.read().decode(errors="replace")
    assert not sock_path.exists(), "SIGTERM must unlink the socket on exit"


def test_stopping_event_aborts_in_flight_scan(tmp_path, monkeypatch):
    import faceid_vision.__main__ as worker_main

    started = threading.Event()
    aborted = threading.Event()

    def fake_scan(engine, msg, args, send):
        started.set()
        while not stopping.is_set():
            time.sleep(0.01)
        aborted.set()
        return {"id": msg.get("id", ""), "ev": "error",
                "reason": "client_closed"}

    # stopping must be defined before fake_scan so the closure resolves
    # at call time (Python resolves names at runtime, not definition time).
    stopping = threading.Event()
    monkeypatch.setattr(worker_main, "_handle_scan", fake_scan)
    daemon_side, worker_side = socket.socketpair()
    t = threading.Thread(
        target=worker_main._session,
        args=(_Engine(), worker_side, _args(tmp_path / "unused.sock", False),
              stopping),
    )
    t.start()
    try:
        daemon_side.sendall(b'{"id":"s1","op":"scan"}\n')
        assert started.wait(timeout=2), "scan never started"
        stopping.set()  # what SIGTERM does to the worker
        assert aborted.wait(timeout=2), "active scan ignored the stop flag"
        reply = daemon_side.recv(4096)
    finally:
        daemon_side.close()
        t.join(timeout=2)

    assert b'"client_closed"' in reply
    assert not t.is_alive()
