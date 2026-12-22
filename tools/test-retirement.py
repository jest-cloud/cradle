"""Exercise only throwaway Git repositories, a private manager and a test VM."""

import json
import runpy
import secrets
import shutil
import subprocess as sp
import tempfile
import time
from pathlib import Path

base = Path(__file__).resolve().parents[1]
compose = runpy.run_path(str(base / "tools/test-compose.py"))
Client, fresh = compose["Client"], compose["fresh"]


def git(repo, *args):
    return sp.check_output(
        [
            "/usr/bin/git",
            "-C",
            repo,
            "-c",
            "user.name=Cradle",
            "-c",
            "user.email=test@example.invalid",
            *args,
        ],
        text=True,
    ).strip()


def test(root):
    exe = root / "devstack-mcp"
    shutil.copy2(base / "dist/devstack-mcp", exe)
    (root / ".cradle-worktree").touch()
    state = root / "state"
    state.mkdir(mode=0o700)
    for name in ["codex", "claude"]:
        (state / f"{name}.grant").touch(mode=0o600, exist_ok=False)
        (state / f"{name}.grant").write_text("grant_" + secrets.token_hex(24))
    cache = base / "dist/state/cache/lighter.tgz"
    if cache.is_file():
        (state / "cache").mkdir()
        shutil.copyfile(cache, state / "cache/lighter.tgz")
    main = root / "ledger"
    parent = root / "other"
    parent.mkdir()
    child = parent / "ledger"
    compose["fixture"](main)
    git(main, "add", ".")
    git(main, "commit", "-qm", "Base")
    git(main, "worktree", "add", "-q", "-b", "feat/item", child)
    clients = []

    def bridge(*args):
        reply = json.loads(sp.check_output([exe, *args], text=True))
        assert reply.get("ok", True), reply
        return reply.get("data", reply)

    def enroll(path, name):
        info = bridge("--discover", path)
        bridge("--approve", path, info["approval"])
        client = Client(
            {"command": str(exe), "args": ["--client", name]}, str(path), name
        )
        clients.append(client)
        return client, info

    def start(c):
        job = c.call("start", plan_id=c.call("plan")["plan_id"], request_id=fresh())
        url = c.poll(job)["urls"][0]
        return url, job["lease_id"]

    def release(c, lease):
        c.call("release", lease_id=lease, request_id=fresh())

    def wait_removed(env):
        for _ in range(120):
            if all(row["id"] != env for row in bridge("--list")["projects"]):
                return
            time.sleep(0.25)
        raise RuntimeError("Approval retained")

    daemon = sp.Popen([exe, "--daemon"])
    socket = state / "engine/docker.sock"
    try:
        for _ in range(100):
            if (state / "cradle.sock").exists():
                break
            time.sleep(0.05)
        a, primary = enroll(main, "codex")
        b, feature = enroll(child, "claude")
        a.call("retire", request_id=fresh(), denied="ACCESS_DENIED")
        b.call("retire", request_id=fresh(), denied="NOT_MERGED")
        (child / "change").write_text("one")
        b.call("retire", request_id=fresh(), denied="UNCOMMITTED_WORK")
        git(child, "add", ".")
        git(child, "commit", "-qm", "First")
        b.call("retire", request_id=fresh(), denied="NOT_MERGED")
        b.call("retire", request_id=fresh(), into="feat/item", denied="ACCESS_DENIED")
        print("Primary, untouched, dirty, unmerged and self-target refusals passed")
        git(main, "merge", "-q", "--no-ff", "feat/item", "-m", "Merge")
        one, first = start(a)
        two, second = start(b)
        expected = compose["probe"](one)
        assert expected[1] == "200" and compose["probe"](two) == expected
        b.call("retire", request_id=fresh(), denied="IN_USE")
        bridge("--pin", child)
        release(b, second)
        b.call("retire", request_id=fresh(), denied="IN_USE")
        bridge("--unpin", feature["id"])
        request = fresh()
        job = b.call("retire", into="main", request_id=request)
        assert job["merged"] == "ancestor"
        assert b.poll(job)["state"] == "retired"
        assert compose["probe"](one) == expected
        assert not (state / "tls" / feature["host"]).exists()
        assert git(child, "status", "--porcelain") == ""
        git(main, "worktree", "remove", child)
        assert b.call("retire", into="main", request_id=request) == job
        b.call(
            "retire", into="other", request_id=request, denied="IDEMPOTENCY_CONFLICT"
        )
        print(
            "Lease, pin, scoped retirement, certificate cleanup, surviving provider and replay passed"
        )

        git(main, "worktree", "add", "-q", "-b", "feat/next", child)
        c, orphan = enroll(child, "claude")
        third, lease = start(c)
        release(c, lease)
        bridge("--pin", child)
        bridge("--review", child)
        git(main, "worktree", "remove", child)
        assert compose["probe"](third)[1] == "410"
        old = next(p for p in bridge("--list")["projects"] if p["id"] == orphan["id"])
        assert old["missing"] and old["held"]
        git(main, "worktree", "add", "-q", "-b", "feat/new", child)
        d, new = enroll(child, "codex")
        assert d.call("inspect")["environment_id"] == new["id"] != orphan["id"]
        bridge("--unpin", orphan["id"])
        bridge("--end-review", orphan["id"])
        bridge("--retire", orphan["id"], "--confirmed-in-desktop")
        wait_removed(orphan["id"])
        assert compose["probe"](one) == expected
        assert d.call("inspect")["environment_id"] == new["id"]
        print(
            "Missing-folder controls, replaced checkout and persistent sibling passed"
        )
        for idx in range(2):
            (child / "change").write_text(str(idx))
            git(child, "commit", "-qam", f"Edit {idx}")
        git(main, "merge", "--squash", "feat/new")
        git(main, "commit", "-qm", "Squashed")
        objects = git(main, "count-objects", "-v")
        job = d.call("retire", request_id=fresh())
        assert job["merged"] == "content" and d.poll(job)["state"] == "retired"
        assert git(main, "count-objects", "-v") == objects
        release(a, first)
        bridge("--sleep", primary["id"])
        bridge("--quit")
        daemon.wait(20)
        daemon = sp.Popen([exe, "--daemon"])
        for _ in range(100):
            if (state / "cradle.sock").exists():
                break
            time.sleep(0.05)
        assert d.poll(job)["state"] == "retired"
        assert b.call("retire", into="main", request_id=request)["merged"] == "ancestor"
        bridge("--quit")
        daemon.wait(20)
        print("Squash, unchanged Git objects and replay after restart passed")
    finally:
        for client in clients:
            client.close()
        if daemon.poll() is None:
            daemon.terminate()
            daemon.wait(20)
        if socket.exists():
            launcher = next(socket.parent.glob("cradle-pilot-*/lighter-*/bin/lighter"))
            sp.run(
                [launcher, "stop"],
                cwd=root,
                timeout=60,
                check=True,
                env={
                    "HOME": str(root),
                    "LIGHTER_HOME": str(socket.parent),
                    "PATH": "/usr/bin:/bin",
                },
            )


if __name__ == "__main__":
    root = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="cr-ret-"))
    print("Test root", root)
    try:
        test(root)
    finally:
        if not (root / "state/engine/docker.sock").exists():
            shutil.rmtree(root)
