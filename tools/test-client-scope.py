"""Check path, checkout, log and grant boundaries in disposable manager state."""

import argparse
import json
import runpy
import secrets
import socket
import subprocess
from pathlib import Path

helpers = runpy.run_path(str(Path(__file__).with_name("test-agent-add.py")))
compose = helpers["compose"]
repository = helpers["repository"]


def request_id():
    return secrets.token_hex(20)


def reject_arguments(client, tool, **extra):
    client.i += 1
    client.write(
        {
            "jsonrpc": "2.0",
            "method": "tools/call",
            "id": client.i,
            "params": {
                "name": tool,
                "arguments": {"worktree": client.worktree, **extra},
            },
        }
    )
    denial = json.loads(client.p.stdout.readline())
    assert denial["id"] == client.i and denial["error"]["code"] == -32602


def exercise(lab):
    selected, other, unknown = [
        lab.root / name for name in ("ledger", "letters", "outside")
    ]
    compose(selected)
    compose(other)
    repository(unknown, "apps/site")
    # Reuse a shared provider in both checkouts to make the target significant.
    lab.approve(selected)
    lab.approve(other)
    codex = lab.client(selected, "codex")
    claude = lab.client(other, "claude")
    home = codex.call("inspect")
    away = claude.call("inspect")
    assert home["environment_id"] != away["environment_id"]
    assert home["members"] == [str(selected)] and away["members"] == [str(other)]
    before = lab.listed()
    # Real symlinks to approved roots, an unapproved project and an app folder.
    # Establish that agent-side registration is permitted throughout this test.
    assert lab.bridge("--list")["agents_can_add"]
    alias = lab.root / "alias"
    alias.symlink_to(other)
    jump = selected / "crossing"
    jump.symlink_to(unknown)
    app = selected / "apps"
    app.symlink_to(unknown / "apps")
    for path in [alias, jump, jump / "apps/site", app / "site"]:
        codex.call("add", worktree=str(path), denied="AMBIGUOUS_ROOT")
        for action in ("inspect", "plan", "status"):
            codex.call(action, worktree=str(path), denied="UNREGISTERED")
        codex.call(
            "logs", worktree=str(path), service="letters.web", denied="UNREGISTERED"
        )
    # The Compose contract rejects the old app selector at the RPC boundary.
    reject_arguments(codex, "stack_add", app="apps/site")
    assert lab.listed().keys() == before.keys()
    print("Root, app and intermediate symlinks refused without changing approvals")

    for client, own, peer in [
        (codex, "ledger", "letters"),
        (claude, "letters", "ledger"),
    ]:
        client.call("logs", service=own + ".web")
        for svc in (peer + ".web", own + ".pdf", peer + ".pdf"):
            client.call("logs", service=svc, denied="ACCESS_DENIED")
        client.call(
            "logs", service=own + ".web", worktree=str(unknown), denied="UNREGISTERED"
        )
        # Only the enrolled private service has logs. MCP parameters cannot
        # supply a shell command in place of a named check.
        reject_arguments(
            client, "stack_check", lease_id="test", check="ledger.smoke",
            request_id=request_id(), command="unapproved",
        )
    plan = codex.call("plan")["plan_id"]
    claude.call(
        "start",
        plan_id=plan,
        worktree=str(selected),
        request_id=request_id(),
        denied="STALE_PLAN",
    )
    codex.call(
        "start",
        plan_id=plan,
        worktree=str(other),
        request_id=request_id(),
        denied="STALE_PLAN",
    )
    print(
        "Shared logs, mismatched service names, unregistered targets and foreign plans denied"
    )

    # The desktop and each client have distinct grants. A raw request under
    # either synthetic MCP principal must still fail the manager's allowlist.
    for who in ("codex", "claude"):
        key = (lab.state / (who + ".grant")).read_text()
        for method in (
            "desktop_list",
            "desktop_diagnose",
            "desktop_apply",
            "desktop_pin",
            "desktop_cancel_start",
            "desktop_boot_log",
            "desktop_quit",
        ):
            with socket.socket(socket.AF_UNIX) as sock:
                sock.settimeout(10)
                sock.connect(str(lab.state / "cradle.sock"))
                sock.sendall(
                    json.dumps(
                        {
                            "key": key,
                            "tool": method,
                            "args": {"environment_id": home["environment_id"]},
                        }
                    ).encode()
                    + b"\n"
                )
                assert sock.recv(1) == b""
    grant = lab.state / "codex.grant"
    original = grant.read_text()
    grant.write_text("grant_" + secrets.token_hex(24))
    codex.call("logs", service="ledger.web", denied="ENGINE_DOWN")
    assert claude.call("inspect") == away
    grant.unlink()
    grant.symlink_to(lab.state / "claude.grant")
    refused = subprocess.run(
        [lab.exe, "--client", "codex"],
        input="",
        text=True,
        capture_output=True,
        check=False,
    )
    assert refused.returncode != 0 and "private, user-owned grant" in refused.stderr
    assert claude.call("inspect") == away
    grant.unlink()
    grant.touch(mode=0o600)
    grant.write_text(original)
    assert codex.call("inspect") == home
    assert lab.listed().keys() == before.keys()
    print(
        "Agent grants refused desktop-only methods. Rotating one grant preserved its peer."
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("dist/devstack-mcp"))
    helpers["run"](exercise, parser.parse_args().binary)
