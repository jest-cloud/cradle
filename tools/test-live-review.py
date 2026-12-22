"""Live review, same-client and cross-client handoffs. Uses a private manager,
real Chrome tabs, existing HTTPS trust and disposable local client grants.
Install playwright-core under target/browser and run after building the bridge.
"""

import argparse
import json
import runpy
import secrets
import shutil
import subprocess as sp
import tempfile
import time
from pathlib import Path

util = runpy.run_path(str(Path(__file__).with_name("test-compose.py")))
Client, fresh = util["Client"], util["fresh"]
base = Path(__file__).resolve().parents[1]


def main(handoff_only):
    root = Path(tempfile.mkdtemp(prefix="cradle-review-", dir="/private/tmp"))
    print("Disposable test", root)
    exe = root / "devstack-mcp"
    state = root / "state"
    path = root / "review"
    shutil.copy2(base / "dist/devstack-mcp", exe)
    (state / "cache").mkdir(parents=True)
    cache = base / "dist/state/cache/lighter.tgz"
    if cache.is_file():
        shutil.copyfile(cache, state / "cache/lighter.tgz")
    for role in ("codex", "claude"):
        grant = state / (role + ".grant")
        grant.touch(mode=0o600)
        grant.write_text("grant_" + secrets.token_hex(24))
    util["fixture"](path)
    app = """const fs=require('fs'),file='/data/boots';
const boots=1+(fs.existsSync(file)?Number(fs.readFileSync(file)):0);
fs.writeFileSync(file,String(boots));
require('http').createServer((req,res)=>res.end('review-'+boots)).listen(3000)"""
    (path / "compose.yaml").write_text(
        json.dumps(
            {
                "volumes": {"record": {}},
                "services": {
                    "web": {
                        "image": util["NODE"],
                        "volumes": ["record:/data"],
                        "ports": ["3000:3000"],
                        "command": ["node", "-e", app],
                    }
                },
            }
        )
    )
    (path / "cradle.toml").unlink()
    daemon = sp.Popen([exe, "--daemon"])
    clients, leases = [], []
    browser = None
    success = False

    def bridge(*args):
        res = json.loads(sp.check_output([exe, *args]))
        assert res.get("ok", True), res
        return res.get("data", res)

    def acquire(client):
        plan = client.call("plan")
        assert not plan["blockers"], plan["blockers"]
        start = client.call("start", plan_id=plan["plan_id"], request_id=fresh())
        leases.append((client, start["lease_id"]))
        return client.poll(start)["urls"][0]

    def release(index):
        client, lease = leases[index]
        assert client.call("release", lease_id=lease, request_id=fresh())["released"]
        leases.pop(index)

    try:
        for _ in range(200):
            if (state / "cradle.sock").exists():
                break
            time.sleep(0.1)
        bridge("--approve", path, bridge("--discover", path)["approval"])
        for role in ("codex", "codex", "claude", "claude"):
            clients.append(
                Client(
                    {"command": str(exe), "args": ["--client", role]}, str(path), role
                )
            )
        # One checkout, two open browser tabs and no extra lease. The second
        # session joins the first. Test both possible release orders.
        url = acquire(clients[0])
        browser = sp.Popen(
            ["node", str(base / "tools/review-tabs.cjs"), url],
            stdin=sp.PIPE,
            stdout=sp.PIPE,
            text=True,
        )
        assert browser.stdout.readline().strip() == "review-1"
        release(0)
        for first, second in [(0, 1), (2, 3), (0, 2)]:
            for leaving in (0, 1):
                assert acquire(clients[first]) == acquire(clients[second]) == url
                assert len(leases) == 2 and leases[0][1] != leases[1][1]
                caller, token = leases[leaving]
                handoff = caller.call("handoff", lease_id=token, request_id=fresh())
                assert handoff["urls"] == [url]
                release(leaving)
                bridge("--end-review", path)
                assert bridge("--list")["projects"][0]["leases"] == 1
                survivor, key = leases[0]
                survivor.poll(
                    survivor.call(
                        "check", check="review.smoke", lease_id=key, request_id=fresh()
                    )
                )
                reply = survivor.call("handoff", lease_id=key, request_id=fresh())
                assert reply["urls"] == [url]
                release(0)
                bridge("--end-review", path)
                print("Surviving session passed", first, second, "released", leaving)
        if handoff_only:
            browser.stdin.close()
            assert browser.wait(30) == 0
            success = True
            return
        assert acquire(clients[0]) == url
        handoff = clients[0].call("handoff", lease_id=leases[0][1], request_id=fresh())
        assert handoff["urls"] == [url]
        release(0)
        print("Waiting for live expiration", handoff["review_until"])
        start = time.monotonic()
        while time.monotonic() - start < 1950:
            row = bridge("--list")["projects"][0]
            if row["state"] == "sleeping":
                break
            assert row["state"] == "ready" and not row["leases"]
            time.sleep(10)
        elapsed = time.monotonic() - start
        assert elapsed >= 1795 and row["state"] == "sleeping", (elapsed, row["state"])
        print("Asleep after", round(elapsed), "seconds")
        browser.stdin.write("wake\n")
        browser.stdin.flush()
        assert browser.stdout.readline().strip() == "review-2 review-2"
        assert browser.wait(15) == 0
        assert acquire(clients[2]) == url
        reply = util["probe"](url)
        assert reply == ["review-2", "200"], reply
        release(0)
        print("Two opens, one new boot, same volume and address")
        success = True
    finally:
        if browser and browser.poll() is None:
            browser.stdin.close()
            browser.wait(120)
        for c, lease in leases:
            c.call("release", lease_id=lease, request_id=fresh())
        for c in clients:
            c.close()
        if daemon.poll() is None:
            for cmd in ("--end-review", "--sleep", "--quit"):
                try:
                    bridge(cmd, path) if cmd != "--quit" else bridge(cmd)
                except (
                    sp.SubprocessError,
                    AssertionError,
                    OSError,
                    RuntimeError,
                ) as error:
                    print("Review cleanup", root, error)
            daemon.wait(30)
        if success and not (state / "engine/docker.sock").exists():
            shutil.rmtree(root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--handoff-only",
        action="store_true",
        help="Run all release orders without the 30-minute wait",
    )
    main(parser.parse_args().handoff_only)
