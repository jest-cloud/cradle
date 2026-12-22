"""Serve the npm workspace fixture with this checkout's build of Cradle.

Runs dist/devstack-mcp as a private manager with its own VM in a short temporary
folder. Copies the fixture to a Git repository there, approves it, checks
settings and live edits over trusted HTTPS, then retires the environment. The host
and other worktrees are not used. Build first with tools/build-mac.sh.
"""

import argparse
import hashlib
import json
import secrets
import shutil
import socket
import subprocess as sp
import tempfile
import time
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
HOME = Path()


def bridge(*args, fails=False):
    command = [HOME / "devstack-mcp", *args]
    out = sp.run(command, check=False, capture_output=True, text=True)
    if fails:
        assert out.returncode, args
        return out.stderr
    assert out.returncode == 0, out.stderr
    reply = json.loads(out.stdout)
    assert reply.get("ok", True), reply
    return reply.get("data", reply)


def manager(tool, **args):
    """The same call an agent makes, with this manager's desktop key."""
    key = (HOME / "state/desktop.grant").read_text()
    with socket.socket(socket.AF_UNIX) as s:
        s.settimeout(60)
        s.connect(str(HOME / "state/cradle.sock"))
        s.sendall(json.dumps({"key": key, "tool": tool, "args": args}).encode() + b"\n")
        return s.makefile().readline()


def fetch(url):
    # macOS curl uses the Keychain, so this also checks the certificate.
    command = ["/usr/bin/curl", "-q", "-fsS", "--max-time", "20", "--noproxy", "*", url]
    return sp.run(command, check=False, capture_output=True, text=True).stdout


def wait(what, check, seconds=60):
    start = time.monotonic()
    while time.monotonic() < start + seconds:
        result = check()
        if result:
            print(f"{what} · {time.monotonic() - start:.1f}s", flush=True)
            return result
        time.sleep(0.5)
    raise TimeoutError(what)


def edit(path, old, new):
    text = path.read_text()
    assert old in text
    path.write_text(text.replace(old, new))


def run(root, hold):
    app = root / "apps/web"
    shutil.copytree(
        BASE / "fixtures/npm-workspace",
        root,
        ignore=shutil.ignore_patterns("node_modules", ".next"),
    )
    sp.run(["git", "init", "-q", "-b", "main", root], check=True)
    secret = "sb_secret_" + secrets.token_hex(16)
    edit(app / "cradle.toml", "env = [", 'env = ["NEXT_PUBLIC_SUPABASE_ANON_KEY", ')
    values = app / ".env.cradle"
    values.touch(0o600)
    values.write_text(
        "NEXT_PUBLIC_SUPABASE_ANON_KEY=sb_publishable_fixture\n"
        "NEXT_PUBLIC_SUPABASE_URL=https://db.example.test\n"
        f"SUPABASE_SERVICE_ROLE_KEY={secret}\nDEMO_UNDECLARED={secret}\n"
    )

    review = bridge("--discover", app)
    assert review["linked"] == ["packages/contracts"], review
    assert review["settings"] == [
        "NEXT_PUBLIC_SUPABASE_ANON_KEY",
        "NEXT_PUBLIC_SUPABASE_URL",
        "SUPABASE_SERVICE_ROLE_KEY",
    ]
    bridge("--approve", app, review["approval"])
    env = review["id"]

    def row():
        return next(p for p in bridge("--list")["projects"] if p["id"] == env)

    def ready():
        project = row()
        assert project["state"] != "failed", project["latest_event"]
        return project.get("url")

    def sleep():
        wait("Asleep", lambda: not (row()["held"] or row()["requests"]), 30)
        bridge("--sleep", env)
        wait("Stopped", lambda: row()["state"] == "sleeping", 40)

    try:
        assert not row()["settings_on"]
        bridge("--settings-on", root)
        assert row()["settings_on"]
        bridge("--start", root)
        url = wait("Environment ready with settings", ready, 400)
        page = fetch(url)
        assert "App edit 0" in page and "Package edit 0" in page
        assert json.loads(fetch(url + "/api/settings")) == {
            "url": "https://db.example.test",
            "key": hashlib.sha256(secret.encode()).hexdigest(),
            "other": None,
        }

        if (BASE / "target/browser/node_modules/playwright-core").is_dir():
            sp.run(
                [
                    "node",
                    BASE / "tools/workspace-browser.cjs",
                    url,
                    app,
                    root / "packages/contracts",
                ],
                input=secret,
                text=True,
                check=True,
                timeout=160,
            )
        edit(app / "src/app/page.tsx", "App edit 0", "App edit 1")
        wait("App edit served", lambda: "App edit 1" in fetch(url))
        source = root / "packages/contracts/src"
        edit(source / "index.ts", "Package edit 0", "Package edit 1")
        wait("Linked package edit served", lambda: "Package edit 1" in fetch(url))
        (source / "added.ts").write_text('export const text = "Package edit 2"\n')
        edit(source / "index.ts", '"Package edit 1"', "text")
        edit(source / "index.ts", "import", 'import { text } from "./added"\nimport')
        wait("New package file served", lambda: "Package edit 2" in fetch(url))

        if hold:
            release = HOME / "release"
            print(
                f"Holding {url} for {root}. Create {release} to continue.", flush=True
            )
            wait("Released", release.exists, 1200)

        for check in review["checks"]:
            bridge("--check", root, check)
            wait(check, lambda: row()["job"] is None, 60)
            event = row()["latest_event"]
            assert "exit 0" in event, event

        assert row()["settings_on"]
        shown = json.dumps(row()) + "".join(
            manager(tool, worktree=str(root), **args)
            for tool, args in [
                ("stack_inspect", {}),
                ("stack_status", {}),
                ("stack_plan", {}),
                ("stack_logs", {"service": review["service"], "lines": 100}),
            ]
        )
        assert secret not in shown and "db.example.test" not in shown
        for file in (HOME / "state").iterdir():
            assert not file.is_file() or secret.encode() not in file.read_bytes(), file
        sleep()
        bridge("--settings-off", root)
        assert not row()["settings_on"]
        bridge("--start", root)
        url = wait("Environment ready without settings", ready, 90)
        off = json.loads(fetch(url + "/api/settings"))
        assert off == {"url": None, "key": None, "other": None}
        assert "are off" in manager("stack_status", worktree=str(root))

        # A start must not fall back to running without enabled settings.
        sleep()
        bridge("--settings-on", root)
        edit(values, "https://db.example.test", "https://alternate.example.test")
        bridge("--start", root)
        wait("Changed target refused", lambda: row()["state"] == "failed", 90)
        event = row()["latest_event"]
        assert "target changed" in event and "alternate.example.test" not in event
        assert secret not in manager("stack_status", worktree=str(root))
        bridge("--settings-off", root)
        bridge("--settings-on", root)
        values.write_text("SUPABASE_SERVICE_ROLE_KEY=x\n")
        bridge("--start", root)
        wait("Incomplete settings refused", lambda: row()["state"] == "failed", 60)
        assert ".env.cradle" in row()["latest_event"], row()["latest_event"]

        lock = root / "package-lock.json"
        edit(lock, '"resolved": "packages/contracts"', '"resolved": "../outside"')
        assert "Links must point" in bridge("--discover", app, fails=True)
        print("Workspace environment, live edits and settings verified.")
    finally:
        if row()["state"] == "ready":
            sleep()
        bridge("--retire", env, "--confirmed-in-desktop")
        wait(
            "Retired",
            lambda: all(p["id"] != env for p in bridge("--list")["projects"]),
        )


def main(hold, cache):
    state = HOME / "state"
    state.mkdir(mode=0o700)
    shutil.copy2(BASE / "dist/devstack-mcp", HOME / "devstack-mcp")
    (HOME / ".cradle-worktree").touch()  # its own listener, no host settings
    if cache and cache.is_file():
        (state / "cache").mkdir(mode=0o700)
        shutil.copyfile(cache, state / "cache/lighter.tgz")
    with open(HOME / "daemon.log", "wb") as log:
        daemon = sp.Popen([HOME / "devstack-mcp", "--daemon"], stdout=log, stderr=log)
    try:
        wait("Manager running", (state / "cradle.sock").is_socket, 10)
        run(HOME / "shop-mono", hold)
    finally:
        daemon.terminate()
        daemon.wait(30)
        engine = state / "engine"
        if (engine / "docker.sock").exists():
            launcher = next(engine.glob("cradle-pilot-*/lighter-*/bin/lighter"))
            environment = {
                "HOME": str(HOME),
                "LIGHTER_HOME": str(engine),
                "PATH": "/usr/bin:/bin",
            }
            sp.run(
                [launcher, "stop"], cwd=HOME, timeout=60, check=True, env=environment
            )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--hold", action="store_true", help="pause for a browser check")
    parser.add_argument("--cache", type=Path, help="an already downloaded lighter.tgz")
    parser.add_argument("--dir", default="/private/tmp", help="a short parent folder")
    args = parser.parse_args()
    HOME = Path(tempfile.mkdtemp(dir=args.dir, prefix="cr-ws-")).resolve()
    print("Temporary manager", HOME, flush=True)
    main(args.hold, args.cache)
    # Reached only after a clean run. A failed one leaves its log and state.
    shutil.rmtree(HOME)
