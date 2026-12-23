"""Helpers for disposable managers. Never use the user's default dmx home."""

import json
import os
import shutil
import socket
import time
from pathlib import Path


GUEST = "dmx-guest-0.5.0.tar.gz"


def cache_runtime(archive, state):
    """Reuse verified downloads across tests, keeping VM disks independent."""
    cache = state / "cache"
    cache.mkdir(exist_ok=True)
    shutil.copyfile(archive, cache / "dmx.tgz")
    shutil.copyfile(archive.with_name(GUEST), cache / GUEST)
    builder = archive.with_name("docker-buildx")
    if builder.is_file():
        shutil.copy2(builder, cache / builder.name)


def daemon_pid(engine, *, quit=False):
    path = engine / "dmx.sock"
    assert path.resolve() == path and path.is_socket() and path.stat().st_uid == os.getuid()
    assert engine.name == "engine" and engine.parent.name == "state"
    root = engine.parent.parent
    if root.parent != Path("/private/tmp"):
        # The reboot checkpoint must survive the system clearing /tmp.
        assert root.parent == Path(__file__).resolve().parents[1] / "target"
        assert root.name.startswith("cr-reboot-") and (root / ".cradle-worktree").is_file()
        assert root.stat().st_uid == os.getuid() and not root.stat().st_mode & 0o077

    with socket.socket(socket.AF_UNIX) as client:
        client.settimeout(5)
        client.connect(str(path))
        with client.makefile("rb") as reader:

            def request(method, seq):
                frame = b"\0" + json.dumps(dict(method=method, id=seq, params={})).encode()
                client.sendall(len(frame).to_bytes(4, "big") + frame)
                size = int.from_bytes(reader.read(4), "big")
                assert 1 < size <= 65536 and reader.read(1) == b"\0"
                reply = json.loads(reader.read(size - 1))
                assert reply["id"] == seq and reply["ok"], reply
                return reply["result"]

            hello = request("hello", 1)
            pid = hello["pid"]
            assert pid > 1 and hello["version"] == "0.5.0" and hello["protocol"] == 1
            if quit:
                state = request("status", 2)
                assert state["pid"] == pid and not state["launchd"]
                assert state["docker_socket"] == str(engine / "docker.sock")
                request("quit", 3)
    return pid


def stop_engine(engine):
    pid = daemon_pid(engine, quit=True)
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            if not any(os.path.lexists(engine / s) for s in ("dmx.sock", "docker.sock")):
                return
        time.sleep(0.1)
    raise TimeoutError("The disposable dmx daemon did not exit")
