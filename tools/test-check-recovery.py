"""Crash a disposable manager during npm test. Requires tools/requirements.txt,
npm, the normal Lighter prerequisites and already trusted local HTTPS.
Run from this checkout after building devstack-mcp. No client configuration,
project approvals, Docker contexts or trust settings from the host are changed.
"""

import argparse
import json
import runpy
import secrets
import shutil
import subprocess as sp
import tempfile
import time
from datetime import datetime
from pathlib import Path

client_lib = runpy.run_path(str(Path(__file__).with_name("test-clients.py")))
Client, fresh = client_lib["Client"], client_lib["fresh"]
ROOT = Path(__file__).resolve().parents[1]


def fixture(path, lock=None):
    sp.run(["/usr/bin/git", "init", "-q", "-b", "main", path], check=True)
    (path / "pages").mkdir()
    (path / "pages/index.js").write_text(
        "export default function Page(){return <main>check</main>}"
    )
    (path / "tests").mkdir()
    (path / "tests/run.js").write_text("""
const fs = require("node:fs");
process.on("SIGTERM", () => {}); // timeout must handle a reluctant descendant
fs.appendFileSync("/tmp/starts", process.pid + "\\n");
const timer = setInterval(() => {
    if (fs.existsSync("/tmp/release")) {
        clearInterval(timer);
        fs.appendFileSync("/tmp/exits", process.pid + "\\n");
    }
}, 100);
""")
    (path / "package.json").write_text(
        json.dumps(
            {
                "name": "check-fixture",
                "private": True,
                "scripts": {"test": "node tests/run.js"},
                "dependencies": {
                    "next": "15.5.9",
                    "react": "19.2.3",
                    "react-dom": "19.2.3",
                },
            }
        )
    )
    if lock:
        shutil.copyfile(lock, path / "package-lock.json")
    else:
        sp.run(
            [
                "npm",
                "install",
                "--package-lock-only",
                "--ignore-scripts",
                "--no-fund",
                "--no-audit",
                "--registry=https://registry.npmjs.org",
                "--cache",
                path.parent / "npm",
            ],
            cwd=path,
            check=True,
        )


def wait_for(predicate, seconds=30):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        result = predicate()
        if result:
            return result
        time.sleep(0.25)
    raise TimeoutError("Fixture did not reach the expected state")


def run(binary, cache, timeout):
    docker_cli = next(
        path
        for path in ("/opt/homebrew/bin/docker", "/usr/local/bin/docker")
        if Path(path).is_file()
    )
    root = Path(tempfile.mkdtemp(prefix="check-", dir=ROOT / "target"))
    print("Disposable checkout and manager directory", root, flush=True)
    exe = root / "devstack-mcp"
    shutil.copyfile(binary, exe)
    exe.chmod(0o700)
    (root / ".cradle-worktree").touch()  # only an ephemeral HTTPS listener
    state = root / "state"
    state.mkdir(mode=0o700)
    if cache.is_file():
        (state / "cache").mkdir()
        shutil.copyfile(cache, state / "cache/lighter.tgz")
    for client in ("codex", "claude"):
        (state / (client + ".grant")).touch(mode=0o600, exist_ok=False)
        (state / (client + ".grant")).write_text("grant_" + secrets.token_hex(24))
    a, b = root / "first", root / "second"
    fixture(a)
    fixture(b, a / "package-lock.json")
    daemon = None
    clients, leases = {}, {}
    cid = None
    success = False

    def launch():
        nonlocal daemon
        sock = state / "cradle.sock"
        sock.unlink(missing_ok=True)  # only after wait() on the previous child
        daemon = sp.Popen([exe, "--daemon"], cwd=root)
        wait_for(lambda: sock.is_socket() and daemon.poll() is None)

    def bridge(*args, conflict=False):
        assert daemon.poll() is None
        reply = json.loads(sp.check_output([exe, *args]))
        if conflict:
            assert reply["error"]["code"] == "CONFLICT", reply
            return
        assert reply.get("ok", True), reply
        return reply.get("data", reply)

    def rows():
        return {Path(p["root"]): p for p in bridge("--list")["projects"]}

    def connect(path, name):
        client = Client(
            {"command": str(exe), "args": ["--client", name]}, str(path), name
        )
        clients[path] = client
        return client

    def docker(*args):
        sock = state / "engine/docker.sock"
        assert sock.is_socket() and not sock.is_symlink()
        return sp.check_output(
            [docker_cli, "--host", "unix://" + str(sock), *args],
            env={
                "HOME": str(root),
                "DOCKER_CONFIG": str(root / "docker"),
                "PATH": "/usr/bin:/bin",
            },
            timeout=10,
            text=True,
        ).strip()

    def starts():
        return docker(
            "exec", cid, "sh", "-c", "if test -f /tmp/starts; then cat /tmp/starts; fi"
        )

    def finished():
        return all(row["job"] is None for row in rows().values())

    try:
        launch()
        for path, name in [(a, "codex"), (b, "claude")]:
            bridge("--approve", path, bridge("--discover", path)["approval"])
            c = connect(path, name)
            job = c.call("start", plan_id=c.call("plan")["plan_id"], request_id=fresh())
            leases[path] = job["lease_id"]
            c.poll(job)
        clients[a].poll(
            clients[a].call(
                "check", check="first.smoke", lease_id=leases[a], request_id=fresh()
            )
        )
        bridge("--pin", b)
        clients[b].call("handoff", lease_id=leases[b], request_id=fresh())
        before = rows()
        inventory = set(docker("ps", "-aq", "--no-trunc").splitlines())
        cid = docker(
            "ps",
            "-q",
            "--no-trunc",
            "--filter",
            "label=cradle.environment=" + before[a]["id"],
        )
        assert len(inventory) == 2 and len(cid) == 64 and cid in inventory
        args = {"lease_id": leases[a], "request_id": fresh(), "check": "first.test"}
        check = clients[a].call("check", **args)
        pid = wait_for(starts)
        assert pid.isdigit()
        client = clients.pop(a)
        client.p.kill()
        client.p.wait(5)
        assert docker("exec", cid, "cat", f"/proc/{pid}/comm")
        print("Client killed with the test active. Killing fixture manager", flush=True)
        daemon.kill()
        daemon.wait(10)
        launch()
        first = connect(a, "codex")
        for attempt in range(2):
            if attempt:
                # Crash again while watching the original worker.
                daemon.kill()
                daemon.wait(10)
                launch()
            projects = rows()
            assert set(docker("ps", "-aq", "--no-trunc").splitlines()) == inventory
            for path in (a, b):
                for field in ("url", "leases", "holders", "pinned", "review_until"):
                    assert projects[path].get(field) == before[path].get(field), field
            assert projects[a]["held"] and projects[a]["job"] == "check"
            assert first.call("check", **args) == check
            status = first.call("status", job_id=check["job_id"])
            assert status["job"]["state"] == "failed" and status["poll_after_ms"] == 0
            assert "interrupt" in status["job"]["summary"].lower()
            assert starts() == pid and docker("exec", cid, "cat", f"/proc/{pid}/comm")
        first.call(
            "check", **dict(args, check="first.smoke"), denied="IDEMPOTENCY_CONFLICT"
        )
        first.call("check", **dict(args, request_id=fresh()), denied="NOT_READY")
        assert not json.loads(sp.check_output([exe, "--check", a, "first.test"]))["ok"]
        assert first.call("release", lease_id=leases.pop(a), request_id=fresh())[
            "protected"
        ]
        bridge("--unpin", a)
        bridge("--sleep", a, conflict=True)
        assert not rows()[a]["pinned"] and starts() == pid
        print(
            "Two recoveries kept one worker, both bindings and all protections",
            flush=True,
        )
        released = int(time.time())
        docker("exec", cid, "touch", "/tmp/release")
        wait_for(finished)
        assert starts() == pid == docker("exec", cid, "cat", "/tmp/exits")
        assert first.call("check", **args) == check
        status = first.call("status", job_id=check["job_id"])
        assert (
            status["job"]["state"] == "failed" and "exit 0" in status["job"]["summary"]
        )
        row = rows()[a]
        assert not row["held"] and not row["pinned"]
        assert datetime.fromisoformat(row["idle_at"]).timestamp() >= released + 900
        bridge("--check", a, "first.test")
        wait_for(finished)
        assert "npm test passed" in rows()[a]["latest_event"]
        assert len(starts().splitlines()) == 2
        assert first.call("status", job_id=check["job_id"]) == status
        # On the pinned checkout, let a desktop worker finish entirely while
        # the manager is down. The first list must see the reconciled result.
        cid = (inventory - {cid}).pop()
        bridge("--check", b, "second.test")
        second_pid = wait_for(starts)
        assert second_pid.isdigit()
        daemon.kill()
        daemon.wait(10)
        if timeout:
            print("Waiting for the in-guest timeout with the manager down", flush=True)
        else:
            docker("exec", cid, "touch", "/tmp/release")
        wait_for(
            lambda: docker("inspect", "-f", "{{json .ExecIDs}}", cid) in ("null", "[]"),
            140,
        )
        launch()
        recovered = rows()[b]
        assert recovered["held"] and recovered["job"] is None
        for field in ("url", "holders", "pinned", "review_until"):
            assert recovered[field] == before[b][field], field
        code = 124 if timeout else 0
        assert any(
            "interrupt" in event and f"exit {code}" in event
            for event in recovered["events"]
        )
        assert starts() == second_pid
        assert docker(
            "exec",
            cid,
            "sh",
            "-c",
            f"if test -r /proc/{second_pid}/stat; then cut -d' ' -f3 /proc/{second_pid}/stat; fi",
        ) in ("", "Z")
        assert first.call("check", **args) == check
        assert first.call("status", job_id=check["job_id"]) == status
        print(
            f"Reconciled desktop exit {code} during downtime. Pin, lease and review survived."
        )
        bridge("--sleep", a)
        assert rows()[b]["url"] == before[b]["url"]
        assert clients[b].call("status")["review_until"] == before[b]["review_until"]
        bridge("--sleep", b, conflict=True)
        print(
            "Exit 0 stayed interrupted. Idle timer, new check and independent sleep passed"
        )
        success = True
    finally:
        # Reattach only to our own state if an assertion fires during downtime.
        if (
            daemon
            and daemon.poll() is not None
            and (state / "engine/docker.sock").is_socket()
        ):
            launch()
        if daemon and daemon.poll() is None:
            if a in leases and a not in clients:
                connect(a, "codex")
            if (
                not success
                and cid
                and cid in docker("ps", "-q", "--no-trunc").splitlines()
            ):
                docker("exec", cid, "touch", "/tmp/release")
                wait_for(finished)
            for path, client in clients.items():
                # A failed launch invalidates its own leases. Preserve the
                # original error and still shut down this test manager.
                if path in leases and (success or rows()[path]["leases"]):
                    client.call("release", lease_id=leases[path], request_id=fresh())
                client.close()
                bridge("--end-review", path)
                bridge("--unpin", path)
                if rows()[path]["state"] == "ready":
                    bridge("--sleep", path)
            bridge("--quit")
            daemon.wait(15)
        assert not (state / "engine/docker.sock").exists()
        if success:
            shutil.rmtree(root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=ROOT / "dist/devstack-mcp")
    parser.add_argument(
        "--cache", type=Path, default=ROOT / "dist/state/cache/lighter.tgz"
    )
    parser.add_argument(
        "--timeout",
        action="store_true",
        help="Also wait for the real 110s guest timeout",
    )
    args = parser.parse_args()
    run(args.binary, args.cache, args.timeout)
