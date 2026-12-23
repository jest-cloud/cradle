"""Test reviewed Compose source sync in disposable checkouts and a private VM.

Uses the existing trusted HTTPS authority. Pass --policy-only to exercise only
desktop approval and MCP refusals without starting a VM.
"""

import argparse
import json
import runpy
import shutil
import subprocess as sp
import tempfile
import time
from pathlib import Path

base = Path(__file__).resolve().parents[1]
compose = runpy.run_path(str(base / "tools/test-compose.py"))
add = runpy.run_path(str(base / "tools/test-agent-add.py"))
git, fresh, probe = add["git"], compose["fresh"], compose["probe"]


def edit(root, label):
    (root / "web/src/label.cjs").write_text(f"module.exports = {json.dumps(label)};\n")


def checkout(root):
    compose["fixture"](root)
    (root / "web/src").mkdir(parents=True)
    (root / "web/Dockerfile").write_text(f"""FROM {compose["NODE"]}
WORKDIR /app
COPY . .
RUN test ! -e src/label.cjs && test ! -e .env
USER node
CMD ["node", "--watch", "server.cjs"]
""")
    (root / "web/.env").write_text("MUST_STAY_PRIVATE=1\n")
    (root / "web/package-lock.json").write_text("{}")
    # Only an actual process reload picks up the changed module.
    (root / "web/server.cjs").write_text("""
const label = require('./src/label.cjs');
const host = require('node:os').hostname();
require('node:http').createServer(async(_, r) => {
  try { r.end([label,host,await (await fetch('http://pdf:3000')).text()].join('|')) }
  catch { r.statusCode = 503; r.end() }
}).listen(3000)
""")
    edit(root, "one")
    doc = json.loads((root / "compose.yaml").read_text())
    doc["services"]["web"] = {
        "build": "./web",
        "ports": ["3000:3000"],
        "depends_on": ["pdf"],
    }
    (root / "compose.yaml").write_text(json.dumps(doc))
    with (root / "cradle.toml").open("a") as config:
        config.write("""
[services.web]
scope = "worktree"
[services.web.live_reload]
target = "/app"
files = ["src/label.cjs"]
""")
    git(root, "add", ".")
    git(root, "commit", "-qm", "Reviewed app")


def reply(url, label):
    last = None
    for _ in range(80):
        try:
            text, code = probe(url)
            last = (text, code)
            parts = text.split("|")
            if code == "200" and len(parts) == 3 and parts[0] == label:
                return parts[1:]
        except sp.CalledProcessError as err:
            last = err
        time.sleep(0.25)
    raise AssertionError((url, label, last))


def exercise(lab, args):
    first = lab.root / "ledger"
    second = lab.root / "feature"
    checkout(first)
    git(first, "worktree", "add", "-q", "-b", "feature", second)
    a, b = lab.client(first, "codex"), lab.client(second)
    a.call("add", denied="APPROVAL_REQUIRED")
    view = lab.bridge("--discover", first)
    assert next(s for s in view["compose"] if s["service"] == "web")["live_reload"] == {
        "files": ["src/label.cjs"],
        "target": "/app",
    }
    lab.approve(first)
    b.call("add", denied="APPROVAL_REQUIRED")
    lab.approve(second)
    stale = b.call("plan")
    edit(second, "two")
    assert b.call("inspect")["policy"] == "approved"
    assert not b.call("add")["added"]
    # Other files in the image need a new build, not a new review.
    for name in ["web/package-lock.json", "web/server.cjs"]:
        path = second / name
        original = path.read_text()
        old = b.call("plan")
        path.write_text(original + "\n")
        assert b.call("inspect")["policy"] == "approved", name
        assert not b.call("add")["added"]
        b.call("start", denied="STALE_PLAN", plan_id=old["plan_id"], request_id=fresh())
        path.write_text(original)
    for name in [
        "web/Dockerfile",
        "compose.yaml",
        "cradle.toml",
        "web/src/label.cjs",
    ]:
        path = second / name
        original = path.read_text()
        if name.endswith("label.cjs"):
            path.unlink()
        elif name == "compose.yaml":
            changed = json.loads(original)
            changed["services"]["web"]["command"] = ["node", "server.cjs"]
            path.write_text(json.dumps(changed))
        else:
            path.write_text(original + "\n")
        assert b.call("inspect")["policy"] == "changed", name
        refusal = b.call("plan", denied="APPROVAL_REQUIRED")
        assert "stack_add" not in refusal["next_action"]
        if path.exists():
            b.call("add", denied="APPROVAL_REQUIRED")
        path.write_text(original)
    assert b.call("inspect")["policy"] == "approved"
    print("Allowlist, desktop consent, changed policy, build inputs and removal passed")
    if args.policy_only:
        return

    if args.cache.is_file():
        (lab.state / "cache").mkdir(exist_ok=True)
        shutil.copyfile(args.cache, lab.state / "cache/lighter.tgz")
        builder = args.cache.with_name("docker-buildx")
        if builder.is_file():
            shutil.copy2(builder, lab.state / "cache/docker-buildx")
    b.call("start", denied="STALE_PLAN", plan_id=stale["plan_id"], request_id=fresh())

    def start(client):
        plan = client.call("plan")
        assert not plan["blockers"], plan["blockers"]
        job = client.call("start", plan_id=plan["plan_id"], request_id=fresh())
        return client.poll(job)["urls"][0], job["lease_id"]

    one, lease_a = start(a)
    two, lease_b = start(b)
    main, shared = reply(one, "one")
    feature, same = reply(two, "two")
    assert one != two and main != feature and shared == same
    for label in ("three", "four"):
        edit(second, label)
        assert reply(two, label) == [feature, shared]
        assert reply(one, "one") == [main, shared]
        assert b.call("inspect")["policy"] == "approved"
        assert b.call("status")["urls"] == [two]
    b.poll(b.call("check", lease_id=lease_b, request_id=fresh(), check="ledger.smoke"))
    print(
        "Node reloaded twice at the same URL. Both containers and their shared provider survived"
    )

    recipe = second / "web/Dockerfile"
    reviewed = recipe.read_text()
    recipe.write_text(reviewed + "\n")
    edit(second, "held")
    b.call("plan", denied="APPROVAL_REQUIRED")
    assert any("paused" in warning for warning in b.call("status")["warnings"])
    for _ in range(32):
        if "Source sync paused" in lab.listed()[str(second)]["latest_event"]:
            break
        time.sleep(0.5)
    else:
        raise AssertionError("Manager did not report that sync paused")
    assert probe(two) == [f"four|{feature}|{shared}", "200"]
    recipe.write_text(reviewed)
    assert reply(two, "held") == [feature, shared]

    # A changed build input leaves the older build running until a new start.
    (second / "web/package-lock.json").write_text('{"changed":true}')
    edit(second, "five")
    assert reply(two, "five") == [feature, shared]
    for _ in range(40):
        if any("older build" in text for text in b.call("status")["warnings"]):
            break
        time.sleep(0.5)
    else:
        raise AssertionError("Manager did not report the older build")
    for action, more in [("check", {"check": "ledger.smoke"}), ("handoff", {})]:
        b.call(action, denied="NOT_READY", lease_id=lease_b, request_id=fresh(), **more)
    rebuilt, newer = start(b)
    host, provider = reply(two, "five")
    assert rebuilt == two and host != feature and provider == shared
    assert not any("older build" in text for text in b.call("status")["warnings"])
    assert reply(one, "one") == [main, shared]
    for lease in (lease_b, newer):
        b.call("release", lease_id=lease, request_id=fresh())
    lab.bridge("--sleep", second)
    edit(second, "asleep")
    wake, lease_b = start(b)
    assert wake == two and reply(two, "asleep")[1] == shared
    assert reply(one, "one") == [main, shared]
    print(
        "Dockerfile edit paused sync, restoring it resumed sync, a new build, sleep and wake kept the original URL"
    )
    for client, lease, path in [(b, lease_b, second), (a, lease_a, first)]:
        client.call("release", lease_id=lease, request_id=fresh())
        lab.bridge("--sleep", path)
    lab.bridge("--quit")
    lab.daemon.wait(30)


def run(args):
    root = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="cr-live-"))
    print("Disposable manager", root)
    lab = add["Lab"](root, base / "dist/devstack-mcp")
    engine = lab.state / "engine"
    try:
        exercise(lab, args)
    finally:
        for client in lab.clients:
            client.close()
        if lab.daemon.poll() is None:
            lab.daemon.terminate()
            lab.daemon.wait(30)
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
        if not any((engine / file).exists() for file in ("docker.sock", "lighter.pid")):
            shutil.rmtree(root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--policy-only", action="store_true")
    parser.add_argument(
        "--cache", type=Path, default=base / "dist/state/cache/lighter.tgz"
    )
    run(parser.parse_args())
