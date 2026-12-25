"""Exercise a private copy of the bridge in disposable Codex and Claude homes."""

import argparse
import json
import shutil
import subprocess
import tempfile
import tomllib
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]


def exercise(source, root, client):
    home = root / "Empty Home"
    home.mkdir(parents=True)
    bridge = root / "devstack-mcp"
    shutil.copy2(source, bridge)
    state = root / "state"
    grant = state / f"{client}.grant"
    codex = client == "codex"
    settings = home / (
        ".codex/config.toml"
        if codex
        else "Library/Application Support/Claude/claude_desktop_config.json"
    )
    skills = home / (".agents" if codex else ".claude") / "skills"
    key = "mcp_servers" if codex else "mcpServers"
    parse = tomllib.loads if codex else json.loads

    def run(action, *, fail=False, payload=""):
        result = subprocess.run(
            [bridge, action, client],
            check=False,
            cwd=home,
            env={"HOME": str(home), "CRADLE_RUNNING_ONLY": "1"},
            input=payload,
            text=True,
            capture_output=True,
            timeout=10,
        )
        if fail:
            assert result.returncode > 0, action
            return
        result.check_returncode()
        if action == "--client":
            return [json.loads(line)["result"] for line in result.stdout.splitlines()]
        return json.loads(result.stdout)

    assert not run("--connection")["connected"]
    assert not run("--unpair")["connected"]
    assert run("--remove-skills")["files"] == 0
    assert not any(home.iterdir())
    run("--client", fail=True)
    assert run("--pair")["connected"]
    assert run("--connection")["connected"]
    registration = parse(settings.read_text())[key]["devstack"]
    assert registration == {"command": str(bridge), "args": ["--client", client]}
    original = grant.read_bytes()
    assert original not in settings.read_bytes()
    for path in (grant, settings):
        assert path.stat().st_mode & 0o077 == 0
    assert run("--pair")["connected"] and grant.read_bytes() == original
    # Only stdio discovery. Never launch a manager or ask it to run a tool.
    handshake, discovery = run(
        "--client",
        payload=(
            '{"jsonrpc":"2.0","id":1,"method":"initialize",'
            '"params":{"protocolVersion":"2025-11-25"}}\n'
            '{"jsonrpc":"2.0","method":"notifications/initialized"}\n'
            '{"jsonrpc":"2.0","id":2,"method":"tools/list"}\n'
        ),
    )
    assert handshake["protocolVersion"] == "2025-11-25"
    assert len(discovery["tools"]) == 13
    assert "Add project" in handshake["instructions"]
    add = next(t for t in discovery["tools"] if t["name"] == "stack_add")
    assert "project" in add["inputSchema"]["properties"]["scope"]["enum"]
    count = 4 if codex else 2
    assert run("--skills")["files"] == count
    for name in ("devstack-worktree", "devstack-onboard"):
        assert "scope: project" in (skills / name / "SKILL.md").read_text()
        files = ["SKILL.md", "agents/openai.yaml"] if codex else ["SKILL.md"]
        for filename in files:
            bundled = BASE / "skills" / client / name / filename
            assert (skills / name / filename).read_bytes() == bundled.read_bytes()
    assert run("--skills")["files"] == 0
    edited = skills / "devstack-worktree/SKILL.md"
    extra = edited.with_name("notes.txt")
    edited.write_text("local edit")
    extra.write_text("my notes")
    assert not run("--unpair")["connected"]
    assert not grant.exists()
    assert "devstack" not in parse(settings.read_text()).get(key, {})
    run("--client", fail=True)
    assert (skills / "devstack-onboard/SKILL.md").exists()
    assert run("--remove-skills")["files"] == count - 1
    assert run("--remove-skills")["files"] == 0
    assert {p for p in skills.rglob("*") if p.is_file()} == {edited, extra}
    run("--skills", fail=True)
    assert edited.read_text() == "local edit" and extra.read_text() == "my notes"

    previous = (
        "# keep me\nmodel='custom'\n[mcp_servers.other]\ncommand='keep'\n"
        if codex
        else '{"number":123456789012345678901, "mcpServers":{"other":{"command":"keep"}}}'
    )
    settings.write_text(previous)
    assert run("--pair")["connected"] and grant.read_bytes() != original
    assert any(
        p.read_text() == previous and p.stat().st_mode & 0o077 == 0
        for p in (state / "backups").iterdir()
    )
    assert not run("--unpair")["connected"]
    assert parse(settings.read_text()) == parse(previous)
    if codex:
        assert "# keep me" in settings.read_text()
    print(client, "install, handshake, thirteen tools, skill removal and merge passed")

    # Failed backups must leave the grant absent and settings intact.
    (state / "backups").rename(state / "saved")
    (state / "backups").touch()
    run("--pair", fail=True)
    assert not grant.exists() and parse(settings.read_text()) == parse(previous)
    (state / "backups").unlink()
    assert run("--pair")["connected"]
    # Existing private grants must work across bridge upgrades without rotation.
    legacy = b"grant_" + b"a" * 40
    grant.write_bytes(legacy)
    assert run("--connection")["connected"]
    assert run("--pair")["connected"] and grant.read_bytes() == legacy
    private = state / "unrelated.grant"
    grant.rename(private)
    grant.symlink_to(private)
    run("--client", fail=True)
    assert run("--pair")["connected"] and not grant.is_symlink()
    assert private.read_bytes() == legacy and grant.read_bytes() != legacy
    grant.chmod(0o644)
    assert not run("--connection")["connected"]
    run("--client", fail=True)
    assert run("--pair")["connected"] and grant.stat().st_mode & 0o077 == 0
    if codex:
        changed = settings.read_text() + 'env = { KEEP = "yes" }\n'
    else:
        config = parse(settings.read_text())
        config[key]["devstack"]["env"] = {"KEEP": "yes"}
        changed = json.dumps(config)
    settings.write_text(changed)
    assert run("--connection")["connected"]
    assert not run("--unpair")["connected"]
    assert not run("--connection")["connected"]
    run("--pair", fail=True)
    assert not grant.exists() and settings.read_text() == changed
    settings.write_text(previous)
    assert run("--pair")["connected"]
    settings.unlink()
    assert not run("--unpair")["connected"]
    assert not grant.exists() and not settings.exists()
    settings.write_text(previous)
    moved = home / "other"
    settings.parent.rename(moved)
    settings.parent.symlink_to(moved, target_is_directory=True)
    run("--pair", fail=True)
    assert not grant.exists() and (moved / settings.name).read_text() == previous
    assert not (state / "cradle.sock").exists()
    print(client, "failed writes, unsafe grants, edits and linked folders passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bridge", type=Path, default=BASE / "dist/devstack-mcp")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="cradle-clients-") as directory:
        for name in ("codex", "claude"):
            exercise(args.bridge.resolve(), Path(directory).resolve() / name, name)
