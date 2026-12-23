"""Compare an isolated Cradle environment across a restart. Never reboot macOS.

--rehearse stops only the private manager and VM and verifies a same-boot
recovery. --prepare leaves the fixture running for a future manual reboot.
--resume PATH requires a changed macOS boot session and the original build.
Use --binary to copy a packaged helper without replacing the development one.
The runtime cache always comes from the current checkout.
"""

import dmx_test
import argparse
import json
import os
import runpy
import shlex
import shutil
import socket
import subprocess as sp
import tempfile
import time
import uuid
from datetime import datetime
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
TARGET = BASE / "target"
cold = runpy.run_path(str(BASE / "tools/test-cold-recovery.py"))
fresh = cold["fresh"]


def boot_id():
    return str(
        uuid.UUID(
            sp.check_output(
                ["/usr/sbin/sysctl", "-n", "kern.bootsessionuuid"], text=True
            ).strip()
        )
    )


def epoch(value):
    return datetime.fromisoformat(value).timestamp()


class Fixture(cold["Lab"]):
    def __init__(self, root, binary, *, resume=False):
        if not resume:
            super().__init__(root, binary)
            return
        self.root = root
        self.state = root / "state"
        self.exe = root / "devstack-mcp"
        self.clients = []
        self.launch()

    def launch(self):
        with (self.root / "recovery.log").open("a") as log:
            self.daemon = sp.Popen(
                [self.exe, "--daemon"],
                cwd=self.root,
                stdin=sp.DEVNULL,
                stdout=log,
                stderr=log,
                start_new_session=True,
            )
        for _ in range(200):
            # A socket left by a reboot alone is not a readiness signal.
            assert self.daemon.poll() is None, "Check recovery.log in the fixture"
            if (self.state / "cradle.sock").is_socket():
                try:
                    self.listed()
                    return
                except sp.CalledProcessError:
                    pass
            time.sleep(0.1)
        self.daemon.terminate()
        self.daemon.wait(30)
        raise TimeoutError("The isolated manager failed to start")

    def shutdown(self):
        for c in self.clients:
            c.close()
        if self.daemon.poll() is None:
            self.daemon.terminate()
            self.daemon.wait(30)
        if (self.state / "engine/docker.sock").is_socket():
            cold["stop_vm"](self)


def snapshot(lab):
    row = lab.listed()[str(lab.root / "recovery")]
    assert row["state"] == "ready" and row.get("url"), row.get("latest_event")
    assert row["held"] and row["pinned"] and row["pin_until"] and row["review_until"]
    cli = next(
        path
        for path in ("/opt/homebrew/bin/docker", "/usr/local/bin/docker")
        if Path(path).is_file()
    )
    _, engine, container, started, networks, ports, volume = cold["bindings"](lab, cli)
    marker, code = cold["compose"]["probe"](row["url"])
    assert code == "200" and row["url"].startswith("https://")
    # Never persist grant, lease, plan or request handles.
    return {
        "boot": boot_id(),
        "started": started,
        "holders": row["holders"],
        "saved": {
            "disk": (lab.state / "engine/data.img").stat().st_ino,
            "environment": row["id"],
            "marker": str(uuid.UUID(marker)),
            "engine": engine,
            "container": container,
            "volume": volume,
            "ports": ports,
            "networks": {k: v["NetworkID"] for k, v in networks.items()},
            "url": row["url"],
            "pin": row["pin_until"],
            "review": row["review_until"],
        },
    }


def prepare(rehearse, binary):
    root = Path(tempfile.mkdtemp(prefix="cr-reboot-", dir=TARGET))
    print("Private fixture", root, flush=True)
    lab = Fixture(root, binary)
    leave_running = False
    try:
        archive = BASE / "dist/state/cache/dmx.tgz"
        if archive.is_file():
            (lab.state / "cache").mkdir(exist_ok=True)
            dmx_test.cache_runtime(archive, lab.state)
        app = root / "recovery"
        cold["fixture"](app)
        lab.approve(app)
        client = lab.client(app, "codex")
        plan = client.call("plan")
        job = client.call("start", plan_id=plan["plan_id"], request_id=fresh())
        client.poll(job)
        lab.bridge("--timed-pin", job["environment_id"], "30")
        client.call("handoff", lease_id=job["lease_id"], request_id=fresh())
        before = snapshot(lab)
        assert before["holders"] == [{"client": "codex", "until": job["expires_at"]}]
        checkpoint = root / "before.json"
        checkpoint.touch(mode=0o600, exist_ok=False)
        checkpoint.write_text(json.dumps(before))
        client.close()
        lab.clients.clear()
        print("Saved the private data marker, bindings, URL and deadlines", flush=True)
        if not rehearse:
            print("After a manual restart, before", before["saved"]["review"], "run")
            print(shlex.join([
                "tools/serial", "python3", "tools/test-reboot.py",
                "--binary", str(binary), "--resume", str(root),
            ]))
            leave_running = True
            return
        cold["interrupt_manager"](lab)
        cold["stop_vm"](lab)
    finally:
        if not leave_running:
            lab.shutdown()
    # Rehearse socket files left on disk by an interrupted shutdown.
    # Never do this to a running daemon or in a real reboot checkpoint.
    for name in ("dmx.sock", "docker.sock"):
        with socket.socket(socket.AF_UNIX) as stale:
            stale.bind(str(lab.state / "engine" / name))
    # The same checkpoint must be refused as real reboot evidence.
    try:
        resume(root, binary)
    except SameBoot:
        print("Same boot refused as Mac reboot evidence")
    else:
        raise AssertionError("Accepted an unchanged boot session")
    resume(root, binary, rehearsal_lease=job["lease_id"])


class SameBoot(RuntimeError):
    pass


def resume(root, binary, *, rehearsal_lease=None):
    root = root.absolute()
    assert root.parent == TARGET and root.name.startswith("cr-reboot-")
    assert root.resolve(strict=True) == root and root.stat().st_uid == os.getuid()
    assert not root.stat().st_mode & 0o077
    for name in [
        ".cradle-worktree",
        "devstack-mcp",
        "before.json",
        "state/manager.sqlite",
        "state/engine/data.img",
    ]:
        item = root / name
        assert item.is_file() and item.resolve() == item
    before = json.loads((root / "before.json").read_text())
    real = rehearsal_lease is None
    if real and before["boot"] == boot_id():
        raise SameBoot("No Mac reboot detected. Left the fixture untouched.")
    assert (root / "devstack-mcp").read_bytes() == binary.read_bytes(), (
        "Restore the build used to prepare this fixture"
    )
    assert before["saved"]["disk"] == (root / "state/engine/data.img").stat().st_ino
    assert (
        min(epoch(before["saved"][key]) for key in ("pin", "review")) > time.time()
    ), "The 30-minute verification window elapsed"
    lab = Fixture(root, binary, resume=True)
    try:
        after = snapshot(lab)
        assert after["saved"] == before["saved"], (
            "Changed data, service identity, address or hold deadlines"
        )
        assert after["started"] != before["started"]
        assert (before["boot"] != after["boot"]) == real
        expires = epoch(before["holders"][0]["until"])
        if time.time() + 1 < expires:
            assert after["holders"] == before["holders"]
        elif time.time() > expires + 1:
            assert not after["holders"]
        if real:
            if time.time() < expires:
                print("Waiting for the original lease deadline", flush=True)
            time.sleep(max(0, expires + 2 - time.time()))
        else:
            lab.client(root / "recovery", "codex").call(
                "release", lease_id=rehearsal_lease, request_id=fresh()
            )
        final = snapshot(lab)
        assert not final["holders"] and final["saved"] == before["saved"]
        lab.bridge("--end-review", root / "recovery")
        lab.bridge("--unpin", final["saved"]["environment"])
        lab.bridge("--sleep", root / "recovery")
        assert lab.listed()[str(root / "recovery")]["state"] == "sleeping"
        lab.bridge("--quit")
        assert lab.daemon.wait(30) == 0
    finally:
        lab.shutdown()
    assert (
        cold["stopped"](lab.state / "engine")
        and not (lab.state / "cradle.sock").exists()
    )
    shutil.rmtree(root)
    print("Mac reboot verified" if real else "VM rehearsal passed on the same Mac boot")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run with assertions enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=BASE / "dist/devstack-mcp")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--prepare", action="store_true")
    mode.add_argument("--resume", type=Path)
    mode.add_argument("--rehearse", action="store_true")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    os.environ["CRADLE_RUNNING_ONLY"] = "1"
    if args.resume:
        resume(args.resume, binary)
    else:
        prepare(args.rehearse, binary)
