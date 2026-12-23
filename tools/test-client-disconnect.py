"""E12. Disconnect real stdio processes, wait for lease expiry and unpair.

Use a copy of the installed bridge, a temporary home for both registrations,
one disposable VM, the existing HTTPS authority and a ten-minute wall clock.
This does not launch or change either desktop application.
"""

import argparse
import json
import os
import runpy
import shutil
import subprocess as sp
import tempfile
import time
import tomllib
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace

BASE = Path(__file__).resolve().parents[1]
compose = runpy.run_path(str(BASE / "tools/test-compose.py"))
Client, fresh = compose["Client"], compose["fresh"]


def epoch(timestamp):
    return datetime.fromisoformat(timestamp).timestamp()


def run(binary, stopped, engines=False):
    root = Path(tempfile.mkdtemp(prefix="cr-disconnect-", dir="/private/tmp"))
    print("Disposable test", root, flush=True)
    engine = root / "state/engine"
    try:
        exercise(binary, root, stopped, engines)
    finally:
        if not any(
            p.exists()
            for p in (
                root / "state/cradle.sock",
                engine / "docker.sock",
                engine / "lighter.pid",
            )
        ):
            shutil.rmtree(root)
        else:
            print("Review isolated manager cleanup at", root)
    assert not root.exists(), "Disposable manager did not finish shutdown"


def exercise(binary, root, stopped, engines):
    home = root / "Temporary Home"
    home.mkdir(mode=0o700)
    state = root / "state"
    (state / "cache").mkdir(parents=True)
    state.chmod(0o700)
    exe = root / "devstack-mcp"
    shutil.copy2(binary, exe)
    cache = binary.parent / "state/cache/lighter.tgz"
    if cache.is_file():
        shutil.copyfile(cache, state / "cache/lighter.tgz")
    app = root / "lease"
    recovery = runpy.run_path(str(BASE / "tools/test-cold-recovery.py"))
    if stopped:
        recovery["fixture"](app)
        cli = next(
            path
            for path in ["/opt/homebrew/bin/docker", "/usr/local/bin/docker"]
            if Path(path).is_file()
        )
    else:
        compose["fixture"](app)
    paths = {
        "codex": home / ".codex/config.toml",
        "claude": home
        / "Library/Application Support/Claude/claude_desktop_config.json",
    }
    skills = {"codex": home / ".agents/skills", "claude": home / ".claude/skills"}

    def setup(action, role):
        return json.loads(
            sp.check_output(
                [exe, action, role],
                cwd=home,
                env={"HOME": str(home), "CRADLE_RUNNING_ONLY": "1"},
                timeout=15,
            )
        )

    def servers(role):
        text = paths[role].read_text()
        if role == "codex":
            return tomllib.loads(text).get("mcp_servers", {})
        return json.loads(text).get("mcpServers", {})

    for role in paths:
        assert setup("--pair", role)["connected"]
        assert setup("--skills", role)["files"] == (4 if role == "codex" else 2)
        assert servers(role)["devstack"] == {
            "command": str(exe),
            "args": ["--client", role],
        }

    def launch():
        daemon = sp.Popen([exe, "--daemon"], cwd=root)
        for _ in range(200):
            if (state / "cradle.sock").is_socket():
                return daemon
            assert daemon.poll() is None
            time.sleep(0.1)
        daemon.terminate()
        daemon.wait(30)
        raise TimeoutError("Disposable manager did not start")

    os.environ["CRADLE_RUNNING_ONLY"] = "1"
    daemon = launch()
    clients = []

    def bridge(*args):
        assert daemon.poll() is None
        reply = json.loads(sp.check_output([exe, *args], cwd=root, timeout=90))
        assert reply.get("ok", True), reply.get("error")
        return reply.get("data", reply)

    def connect(role):
        if engines:
            import client_engines

            c = client_engines.connect(home, app, role)
        else:
            c = Client(servers(role)["devstack"], str(app), role)
        clients.append(c)
        return c

    def start(client):
        plan = client.call("plan")
        assert not plan["blockers"], plan["blockers"]
        job = client.call("start", plan_id=plan["plan_id"], request_id=fresh())
        return job, client.poll(job)["urls"][0]

    def holders():
        (row,) = bridge("--list")["projects"]
        assert row["state"] == "ready" and not row["job"]
        return sorted((x["client"], x["until"]) for x in row["holders"])

    try:
        bridge("--approve", app, bridge("--discover", app)["approval"])
        peer = connect("claude")
        active, url = start(peer)
        original = compose["probe"](url)
        assert original[1] == "200"
        abandoned = {}
        for role in paths:
            c = connect(role)
            before = time.time()
            job, other = start(c)
            assert other == url
            expires = epoch(job["expires_at"])
            assert before + 599 <= expires <= time.time() + 600
            abandoned[role] = job
            c.close()
            assert c.p.returncode == 0
        expected = sorted((role, job["expires_at"]) for role, job in abandoned.items())
        first, last = map(
            epoch, (min(t for _, t in expected), max(t for _, t in expected))
        )
        assert holders() == sorted([*expected, ("claude", active["expires_at"])])
        print(
            "Both stdio transports closed without release. Three leases remain, one connected.",
            flush=True,
        )

        def wait_until(deadline):
            while (remaining := deadline - time.time()) > 0:
                time.sleep(min(remaining, 15))
                assert compose["probe"](url) == original

        wait_until(first - 300)
        renewed = peer.call("renew", lease_id=active["lease_id"], request_id=fresh())
        assert epoch(renewed["expires_at"]) > last + 120
        survivor = ("claude", renewed["expires_at"])
        print("Renewed only the surviving client halfway through.", flush=True)
        if stopped:
            # Capture all durable state while the renewed lease, two orphans,
            # a pin and a review are simultaneously active. Store no handles.
            lab = SimpleNamespace(daemon=daemon, root=root, state=state)
            env_id = active["environment_id"]
            review = peer.call(
                "handoff", lease_id=active["lease_id"], request_id=fresh()
            )
            assert review["urls"] == [url] and len(original[0]) == 36
            bridge("--timed-pin", env_id, "30")

            def snapshot():
                (row,) = bridge("--list")["projects"]
                assert row["id"] == env_id and row["url"] == url
                assert row["held"] and row["pinned"] and row["pin_until"]
                assert row["review_until"] == review["review_until"]
                _, engine_id, container, _, networks, ports, volume = recovery[
                    "bindings"
                ](lab, cli)
                return {
                    "environment": env_id,
                    "marker": compose["probe"](url)[0],
                    "url": url,
                    "pin": row["pin_until"],
                    "review": row["review_until"],
                    "engine": engine_id,
                    "container": container,
                    "networks": {k: v["NetworkID"] for k, v in networks.items()},
                    "ports": ports,
                    "volume": volume,
                    "disk": (state / "engine/data.img").stat().st_ino,
                }

            record = root / "before-stop.json"
            record.write_text(json.dumps(snapshot()))
        wait_until(first - 12)
        assert holders() == sorted([*expected, survivor])
        assert time.time() < first
        print("Both disconnected leases still protected before deadline.", flush=True)
        if stopped:
            # Interrupt only this test's manager, before either abandoned
            # lease expires. Allow the deadlines to pass on the real clock.
            recovery["interrupt_manager"](lab)
            recovery["stop_vm"](lab)
            time.sleep(max(0, last + 6 - time.time()))
            daemon = launch()
        else:
            wait_until(last + 6)
        assert holders() == [survivor]
        if stopped:
            lab.daemon = daemon
            assert snapshot() == json.loads(record.read_text())
            assert compose["probe"](url) == original
            print(
                "Original disk, volume data, service bindings, pin and review survived expiry with the VM off."
            )
            bridge("--unpin", env_id)
            bridge("--end-review", app)
            assert holders() == [survivor]
        for role, job in abandoned.items():
            client = connect(role)
            client.call(
                "renew",
                lease_id=job["lease_id"],
                request_id=fresh(),
                denied="LEASE_EXPIRED",
            )
            client.close()
        print(
            "Both expired leases rejected late renewal. Exactly the renewed lease survived.",
            flush=True,
        )

        def snapshot():
            files = [
                paths["claude"],
                state / "claude.grant",
                state / "skills-claude.json",
                *skills["claude"].rglob("*"),
            ]
            assert all(p.is_file() for p in files[:3])
            return {p: p.read_bytes() for p in files if p.is_file()}

        previous = snapshot()
        assert not setup("--unpair", "codex")["connected"]
        assert setup("--remove-skills", "codex")["files"] == 4
        assert not (state / "codex.grant").exists() and "devstack" not in servers(
            "codex"
        )
        assert not any(p.is_file() for p in skills["codex"].rglob("*"))
        assert previous == snapshot() and setup("--connection", "claude")["connected"]
        lease = active["lease_id"]
        peer.poll(
            peer.call("check", lease_id=lease, check="lease.smoke", request_id=fresh())
        )
        assert peer.call("handoff", lease_id=lease, request_id=fresh())["urls"] == [url]
        assert compose["probe"](url) == original
        assert peer.call("release", lease_id=lease, request_id=fresh())["released"]
        bridge("--end-review", app)
        bridge("--sleep", app)
        print(
            "Codex removed. Claude kept its files, check, handoff and original URL.",
            flush=True,
        )
        peer.close()
        bridge("--quit")
        assert daemon.wait(40) == 0
    finally:
        try:
            for c in clients:
                if c.p.poll() is None:
                    c.close()
        finally:
            # Interrupted runs may still hold leases. Stop only the private
            # manager and its own VM, using the launcher from that test.
            if daemon.poll() is None:
                daemon.terminate()
                daemon.wait(30)
            engine = state / "engine"
            if (engine / "docker.sock").exists():
                (launcher,) = (engine.parent / "cache").glob("lighter-*/bin/lighter")
                sp.run(
                    [launcher, "stop"],
                    cwd=root,
                    timeout=60,
                    check=True,
                    env={
                        "HOME": str(root),
                        "LIGHTER_HOME": str(engine),
                        "PATH": "/usr/bin:/bin",
                    },
                )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=BASE / "dist/devstack-mcp")
    parser.add_argument(
        "--stopped-vm",
        action="store_true",
        help="Stop the disposable manager and VM across the expiry deadline",
    )
    parser.add_argument(
        "--engines",
        action="store_true",
        help="Run isolated Codex and Claude Code processes",
    )
    args = parser.parse_args()
    run(args.binary.resolve(), args.stopped_vm, args.engines)
