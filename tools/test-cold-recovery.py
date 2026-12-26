"""Rehearse recovery using a synthetic environment, a private manager and dmx.

Requires existing local HTTPS trust, Docker CLI and a built bridge. This does
not reboot macOS. It checks an identity conflict, a stopped VM and a VM
loss with its manager still live, including one that leaves its sockets. Never use a host manager as a fixture.
"""

import dmx_test
import argparse
import json
import os
import runpy
import shutil
import signal
import socket
import sqlite3
import subprocess as sp
import tempfile
import time
from contextlib import closing
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
compose = runpy.run_path(str(ROOT / "tools/test-compose.py"))
fresh = compose["fresh"]
AgentLab = runpy.run_path(str(ROOT / "tools/test-agent-add.py"))["Lab"]


class Lab(AgentLab):
    def launch(self):
        # Keep diagnostics for negative cases and unexpected restart failures.
        with (self.root / "recovery.log").open("a") as log:
            self.daemon = sp.Popen([self.exe, "--daemon"], stderr=log)
        for _ in range(100):
            if (self.state / "cradle.sock").is_socket():
                return
            assert self.daemon.poll() is None
            time.sleep(0.05)
        raise TimeoutError("No test manager")


def fixture(app):
    compose["fixture"](app)
    (app / "cradle.toml").unlink()
    # The marker only exists in this container's private named volume. Read
    # it from disk on every request, including after the manager reconnects.
    server = """
const fs = require('node:fs'), path = '/data/marker'
if (!fs.existsSync(path)) {
  fs.writeFileSync(path, require('node:crypto').randomUUID(), {flag:'wx'})
}
require('node:http').createServer((_, res) => res.end(fs.readFileSync(path))).listen(3000)
"""
    web = {
        "image": compose["NODE"],
        "ports": ["3000:3000"],
        "volumes": ["record:/data"],
        "command": ["node", "-e", server],
    }
    (app / "compose.yaml").write_text(
        json.dumps({"volumes": {"record": {}}, "services": {"web": web}})
    )


def bindings(lab, cli):
    engine = lab.state / "engine"
    socket = engine / "docker.sock"
    assert socket.is_socket() and socket.resolve() == socket

    def docker(*args):
        return sp.check_output(
            [cli, "--host", "unix://" + str(socket), *args],
            cwd=lab.root,
            env={
                "HOME": str(lab.root),
                "DOCKER_CONFIG": str(lab.root / "docker"),
                "PATH": "/usr/bin:/bin",
            },
            text=True,
            timeout=30,
        ).strip()

    (cid,) = docker("ps", "-aq", "--no-trunc").splitlines()
    (web,) = json.loads(docker("inspect", cid))
    assert web["State"]["Running"]
    (volume,) = [m for m in web["Mounts"] if m["Destination"] == "/data"]
    assert volume["Type"] == "volume" and volume["Name"]
    network = web["NetworkSettings"]
    assert network["Networks"] and network["Ports"]["3000/tcp"]
    identity = docker("info", "--format", "{{.ID}}")
    assert identity
    return (
        str(dmx_test.daemon_pid(engine)),
        identity,
        cid,
        web["State"]["StartedAt"],
        network["Networks"],
        network["Ports"],
        volume["Name"],
    )


def interrupt_manager(lab):
    # Interrupt only this child. A graceful shutdown could drain the VM,
    # which must remain live for the independent binding check.
    assert lab.daemon.poll() is None
    lab.daemon.kill()
    lab.daemon.wait(15)
    (lab.state / "cradle.sock").unlink()
    assert (lab.state / "engine/docker.sock").is_socket()


def stopped(engine):
    return all(
        not os.path.lexists(engine / name) for name in ("docker.sock", "dmx.sock")
    )


def stop_vm(lab, *, live=False):
    engine = lab.state / "engine"
    if live:
        assert lab.root.parent == Path("/private/tmp")
        assert lab.root.name.startswith(("cr-cold-", "cradle-catalog-"))
        assert lab.state == lab.root / "state" and lab.daemon.poll() is None
    else:
        assert lab.daemon.poll() is not None
    assert engine.resolve() == engine and (engine / "docker.sock").is_socket()
    dmx_test.stop_engine(engine)


def crash_vm(lab):
    """Kill the engine outright, so it leaves its sockets behind."""
    engine = lab.state / "engine"
    assert lab.root.parent == Path("/private/tmp") and lab.daemon.poll() is None
    # This checks that the engine belongs to a disposable manager.
    os.kill(dmx_test.daemon_pid(engine), signal.SIGKILL)
    assert not stopped(engine)


def leave_sockets(engine):
    """What a killed engine leaves when no environment was using it."""
    assert engine.parent.parent.parent == Path("/private/tmp") and stopped(engine)
    for name in ("dmx.sock", "docker.sock"):
        with socket.socket(socket.AF_UNIX) as orphan:
            orphan.bind(str(engine / name))


def saved_state(lab, env_id):
    engine = lab.state / "engine"
    assert stopped(engine)
    image = engine / "data.img"
    assert image.is_file() and not image.is_symlink()
    disk = image.stat()
    assert disk.st_size > 0
    uri = (lab.state / "manager.sqlite").as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        assert db.execute("PRAGMA quick_check").fetchall() == [("ok",)]
        (record,) = db.execute("SELECT environment, version, state FROM environments")
        assert record[0] == env_id and record[2]
    return disk.st_dev, disk.st_ino, disk.st_size, disk.st_mtime_ns, record


def exercise(lab, cli):
    app = lab.root / "recovery"
    fixture(app)
    lab.approve(app)
    client = lab.client(app, "codex")
    plan = client.call("plan")
    assert not plan["blockers"], plan["blockers"]
    request = {"plan_id": plan["plan_id"], "request_id": fresh()}
    job = client.call("start", **request)
    env_id = job["environment_id"]
    (url,) = client.poll(job)["urls"]
    marker, code = compose["probe"](url)
    assert url.startswith("https://") and code == "200" and len(marker) == 36
    original = bindings(lab, cli)
    (launcher,) = (lab.state / "cache").glob("dmx-*/dmx")
    installed = launcher.stat().st_ino
    lab.bridge("--timed-pin", env_id, "30")
    review = client.call("handoff", lease_id=job["lease_id"], request_id=fresh())
    assert review["urls"] == [url]

    def protected():
        row = lab.listed()[str(app)]
        assert launcher.stat().st_ino == installed
        assert row["id"] == env_id and row["pinned"] and row["held"]
        assert row["leases"] == 1
        assert row["holders"] == [{"client": "codex", "until": job["expires_at"]}]
        assert row["review_until"] == review["review_until"]
        return row

    before = protected()
    assert before["state"] == "ready" and before["url"] == url and before["pin_until"]
    interrupt_manager(lab)
    lab.launch()
    warm = protected()
    assert warm["state"] == "ready" and warm["url"] == url
    assert warm["pin_until"] == before["pin_until"]
    assert client.call("start", **request) == job
    assert bindings(lab, cli) == original
    assert compose["probe"](url) == [marker, "200"]
    print("Reconnected to the same services, marker, lease, timed pin and review")

    interrupt_manager(lab)
    stop_vm(lab)
    saved = saved_state(lab, env_id)
    # A different disk must never be booted, even with the original config.
    engine = lab.state / "engine"
    disk = engine / "data.img"
    backup = engine / "original.img"
    disk.rename(backup)
    disk.touch(mode=0o600)
    with disk.open("wb") as f:
        f.truncate(saved[2])
    wrong = saved_state(lab, env_id)
    assert wrong[1] != saved[1]
    for _ in range(2):
        lab.launch()
        row = protected()
        assert row["state"] == "failed" and not row.get("url") and not row["can_retire"]
        assert "original private VM stopped" in row["latest_event"], row["latest_event"]
        assert "Keep the VM disk and manager journal together" in row["blocker"]
        status = client.call("status")
        assert status["state"] == "failed" and not status["urls"]
        error = client.call(
            "start", plan_id=plan["plan_id"], request_id=fresh(), denied="ENGINE_DOWN"
        )
        assert error["next_action"] in row["blocker"]
        unpin = json.loads(sp.check_output([lab.exe, "--unpin", env_id], timeout=25))
        assert unpin["ok"] is False and unpin["error"] == error
        assert protected()["state"] == "failed"
        lab.daemon.terminate()
        exit_code = lab.daemon.wait(30)
        assert exit_code == 0 and not (lab.state / "cradle.sock").exists()
        assert saved_state(lab, env_id) == wrong
    backup.replace(disk)
    assert saved_state(lab, env_id) == saved
    print("Two restarts rejected a replacement disk without touching it or the journal")

    def restored(prior):
        row = protected()
        assert row["state"] == "ready" and row["url"] == url, row["latest_event"]
        assert row["pin_until"] == before["pin_until"]
        assert client.call("start", **request) == job
        current = bindings(lab, cli)
        assert current[0] != prior[0] and current[3] != prior[3]
        assert current[1:3] == original[1:3] and current[5:] == original[5:]

        def networks(item):
            return {k: v["NetworkID"] for k, v in item[4].items()}

        assert networks(current) == networks(original)
        assert disk.stat().st_ino == saved[1]
        assert compose["probe"](url) == [marker, "200"]
        return current

    lab.launch()
    cold = restored(original)
    print(
        "Restored the original disk, container, network, volume, URL, lease, pin and review"
    )
    interrupt_manager(lab)
    lab.launch()
    assert protected()["url"] == url and bindings(lab, cli) == cold
    print("A second manager restart reconnected using the new durable VM identity")
    stop_vm(lab, live=True)
    deadline = time.monotonic() + 90
    while not (engine / "docker.sock").is_socket():
        assert lab.daemon.poll() is None and time.monotonic() < deadline
        time.sleep(0.2)
    cold = restored(cold)
    print("Independent VM loss recovered under a live manager")
    crash_vm(lab)
    deadline = time.monotonic() + 90
    while True:
        assert lab.daemon.poll() is None and time.monotonic() < deadline
        try:
            if str(dmx_test.daemon_pid(engine)) != cold[0]:
                break
        except (AssertionError, OSError):
            pass
        time.sleep(0.2)
    restored(cold)
    print("A killed engine recovered under a live manager despite its old sockets")
    client.call("release", lease_id=job["lease_id"], request_id=fresh())
    lab.bridge("--end-review", app)
    lab.bridge("--unpin", env_id)
    lab.bridge("--sleep", app)
    assert lab.listed()[str(app)]["state"] == "sleeping"
    leave_sockets(engine)
    plan = client.call("plan")
    assert not plan["blockers"], plan["blockers"]
    job = client.call("start", plan_id=plan["plan_id"], request_id=fresh())
    assert client.poll(job)["urls"] == [url]
    assert compose["probe"](url) == [marker, "200"]
    print("Started straight away after a dead engine left its sockets")
    client.call("release", lease_id=job["lease_id"], request_id=fresh())
    lab.bridge("--sleep", app)
    lab.bridge("--quit")
    assert lab.daemon.wait(30) == 0


def run(binary, cache):
    if not __debug__:
        raise RuntimeError("Run without -O so all recovery checks are enabled")
    cli = next(
        path
        for path in ("/opt/homebrew/bin/docker", "/usr/local/bin/docker")
        if Path(path).is_file()
    )
    # No fallback daemon may be spawned by a client during a restart.
    os.environ["CRADLE_RUNNING_ONLY"] = "1"
    root = Path(tempfile.mkdtemp(prefix="cr-cold-", dir="/private/tmp"))
    print("Disposable manager", root, flush=True)
    lab = Lab(root, binary)
    try:
        if cache.is_file():
            (lab.state / "cache").mkdir(exist_ok=True)
            dmx_test.cache_runtime(cache, lab.state)
        exercise(lab, cli)
    finally:
        if lab.daemon.poll() is None:
            lab.daemon.terminate()
            lab.daemon.wait(30)
        if (lab.state / "engine/docker.sock").is_socket():
            stop_vm(lab)
        for client in lab.clients:
            client.close()
    # Keep failed fixtures available for inspection.
    assert stopped(lab.state / "engine") and not (lab.state / "cradle.sock").exists()
    shutil.rmtree(root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "dist/devstack-mcp")
    parser.add_argument("--cache", type=Path)
    args = parser.parse_args()
    run(args.binary, args.cache or args.binary.parent / "state/cache/dmx.tgz")
