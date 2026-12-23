"""Exercise both actual local desktop registrations. Run only for an approved checkout."""

import argparse
import json
from pathlib import Path
import subprocess
import time
import tomllib
import uuid
from urllib.parse import urlparse

from jsonschema import Draft202012Validator, FormatChecker


def fresh():
    return uuid.uuid4().hex


class Client:
    def __init__(self, config, worktree, label, *, env=None):
        self.worktree = worktree
        self.label = label
        self.i = 0
        self.p = subprocess.Popen(
            [config["command"], *config["args"]],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
            cwd=worktree,
            env=env,
        )
        version = "2025-11-25"
        handshake = self.rpc(
            "initialize",
            {
                "protocolVersion": version,
                "clientInfo": {"name": label + "-verification", "version": "1.0"},
                "capabilities": {},
            },
        )
        assert handshake["protocolVersion"] == version
        self.write({"jsonrpc": "2.0", "method": "notifications/initialized"})
        self.tools = {t["name"]: t for t in self.rpc("tools/list", {})["tools"]}
        assert len(self.tools) == 13
        print(label, "initialized, thirteen tools")

    def write(self, msg):
        self.p.stdin.write(json.dumps(msg) + "\n")
        self.p.stdin.flush()

    def rpc(self, method, params):
        self.i += 1
        self.write({"jsonrpc": "2.0", "method": method, "id": self.i, "params": params})
        r = json.loads(self.p.stdout.readline())
        assert r["id"] == self.i and "result" in r, r.get("error")
        return r["result"]

    def call(self, action, /, *, denied=None, **args):
        name = "stack_" + action
        args = {"worktree": self.worktree, **args}
        result = self.rpc("tools/call", {"name": name, "arguments": args})
        body = result["structuredContent"]
        assert json.loads(result["content"][0]["text"]) == body
        Draft202012Validator(
            self.tools[name]["outputSchema"], format_checker=FormatChecker()
        ).validate(body)
        if denied:
            assert result["isError"] and body["error"]["code"] == denied
            return body["error"]
        assert not result["isError"], body.get("error")
        return body["data"]

    def poll(self, job):
        until = time.monotonic() + 420
        while time.monotonic() < until:
            s = self.call("status", job_id=job["job_id"])
            if s["job"]["state"] == "passed":
                print(self.label, s["job"]["summary"])
                return s
            if s["job"]["state"] == "failed":
                raise RuntimeError(s["job"]["summary"])
            time.sleep(max(0.5, s["poll_after_ms"] / 1000))
        raise RuntimeError("job timeout")

    def close(self):
        self.p.stdin.close()
        self.p.wait(5)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("root")
    parser.add_argument("--handoff", action="store_true")
    parser.add_argument(
        "--second",
        type=Path,
        help="Also test another approved worktree of the same project against the same providers",
    )
    args = parser.parse_args()
    root = str(Path(args.root).resolve())
    home = Path.home()
    cd = tomllib.loads((home / ".codex/config.toml").read_text())["mcp_servers"][
        "devstack"
    ]
    cl = json.loads(
        (
            home / "Library/Application Support/Claude/claude_desktop_config.json"
        ).read_text()
    )["mcpServers"]["devstack"]
    assert (
        cd["command"]
        == cl["command"]
        == str((Path(__file__).resolve().parents[1] / "dist/devstack-mcp"))
    )
    exercise(cd, cl, root, args.handoff)
    if args.second:
        second = str(args.second.resolve())
        assert second != root
        peer = Client(cl, second, "claude")
        try:
            info = peer.call("inspect")
            assert info["members"] == [second] and info["policy"] == "approved"
            plan = peer.call("plan")
            shared = [p for p in plan["placements"] if p["scope"] != "worktree"]
            assert all(p["action"] == "reuse" for p in shared)
            print("Shared providers", ", ".join(p["service"] for p in shared))
        finally:
            peer.close()
        exercise(cd, cl, second, args.handoff)
        a, b = Client(cd, root, "codex"), Client(cl, second, "claude")
        try:
            first = a.call("status")
            other = b.call("status")
            assert first["state"] == other["state"] == "ready"
            assert first["environment_id"] != other["environment_id"]
            assert first["urls"] != other["urls"]
            print("Side-by-side environments ready", first["urls"][0], other["urls"][0])
        finally:
            a.close()
            b.close()


def exercise(cd, cl, root, handoff=False):
    a, b = Client(cd, root, "codex"), Client(cl, root, "claude")
    held = []
    try:
        inspected = a.call("inspect")
        assert inspected == b.call("inspect") and inspected["policy"] == "approved"
        print("Approved", inspected["services"][0]["service"])
        a.call("inspect", worktree="/", denied="UNREGISTERED")
        plan = a.call("plan")
        assert not plan["blockers"]
        b.call(
            "start", plan_id=plan["plan_id"], request_id=fresh(), denied="STALE_PLAN"
        )
        request = dict(plan_id=plan["plan_id"], request_id=fresh())
        one = a.call("start", **request)
        held.append((a, one["lease_id"]))
        assert a.call("start", **request) == one
        print("First start accepted. Replay and cross-client plan checks passed.")
        plan = b.call("plan")
        assert plan["additional_mib"] == 0
        two = b.call("start", plan_id=plan["plan_id"], request_id=fresh())
        held.append((b, two["lease_id"]))
        assert one["lease_id"] != two["lease_id"]
        assert one["job_id"] != two["job_id"]
        ready = a.poll(one)
        assert ready["state"] == "ready" and len(ready["urls"]) == 1
        url = ready["urls"][0]
        print("HTTPS:", url)
        assert url.startswith("https://") and urlparse(url).hostname.endswith(
            ".localhost"
        )
        subprocess.run(
            [
                "/usr/bin/curl",
                "-q",
                "-fsS",
                "--noproxy",
                "*",
                "-o",
                "/dev/null",
                "--max-time",
                "45",
                url,
            ],
            check=True,
        )
        renew = a.call("renew", lease_id=one["lease_id"], request_id=fresh())
        assert renew["lease_id"] == one["lease_id"]
        b.call(
            "release",
            lease_id=one["lease_id"],
            request_id=fresh(),
            denied="LEASE_EXPIRED",
        )
        assert b.poll(two)["urls"] == [url]
        a.call(
            "check",
            lease_id=one["lease_id"],
            check="invalid.shell",
            request_id=fresh(),
            denied="CHECK_DENIED",
        )
        for i, test in enumerate(inspected["checks"]):
            client, key = held[i % 2]
            job = client.call("check", lease_id=key, check=test, request_id=fresh())
            assert client.poll(job)["urls"] == [url]
        logs = b.call(
            "logs",
            service=inspected["services"][0]["service"],
            lines=10,
        )
        assert logs["lines"] and len(logs["lines"]) <= 10
        assert a.call("release", lease_id=one["lease_id"], request_id=fresh())[
            "protected"
        ]
        held.pop(0)
        assert b.call("status")["urls"] == [url]
        if handoff:
            h = b.call("handoff", lease_id=two["lease_id"], request_id=fresh())
            assert h["urls"] == [url]
            print("Review through", h["review_until"])
        assert b.call("release", lease_id=two["lease_id"], request_id=fresh())[
            "released"
        ]
        held.clear()
        print("Passed. Independent leases and shared environment verified.")
    finally:
        for client, key in held:
            try:
                client.call("release", lease_id=key, request_id=fresh())
            except Exception:
                pass
        a.close()
        b.close()


if __name__ == "__main__":
    main()
