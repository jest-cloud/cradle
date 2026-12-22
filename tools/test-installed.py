"""Exercise an installed Cradle.app with a disposable home folder.

python3 tools/test-installed.py build/release-0.1.1/Cradle.app
Starts a private manager without a VM. Never touches the real home folder,
Keychain, clients or another Cradle installation.
"""

import json
import pathlib
import plistlib
import shutil
import subprocess as sp
import sys
import tempfile
import time

source = pathlib.Path(sys.argv[1]).resolve()
info = plistlib.loads((source / "Contents/Info.plist").read_bytes())
assert info["CFBundleIdentifier"] == "io.jest.cradle"
assert info["CFBundleExecutable"] == "Cradle" and int(info["CFBundleVersion"]) > 0
sp.run(["codesign", "--verify", "--deep", "--strict", source], check=True)

with tempfile.TemporaryDirectory(prefix="cradle-", dir="/private/tmp") as temp:
    root = pathlib.Path(temp)
    home = root / "home"
    state = home / "Library/Application Support/Cradle"
    app = root / "Applications/Cradle.app"
    exe = app / "Contents/Helpers/devstack-mcp"
    codex = home / ".codex/config.toml"
    claude = home / "Library/Application Support/Claude/claude_desktop_config.json"
    for file, text in [
        (codex, "# mine\n[mcp_servers.other]\ncommand = 'keep'\n"),
        (claude, '{"theme":"dark"}'),
    ]:
        file.parent.mkdir(parents=True)
        file.write_text(text)
    before = json.loads(claude.read_text()), codex.read_text()
    shutil.copytree(source, app, symlinks=True)

    def bridge(*args, fail=None, exe=exe):
        out = sp.run(
            [exe, *args],
            env={"HOME": str(home), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin"},
            capture_output=True,
            text=True,
            timeout=60,
        )
        if fail:
            assert out.returncode and fail in out.stderr, out
            return None
        assert out.returncode == 0, out.stderr
        reply = json.loads(out.stdout)
        assert reply.get("ok", True), reply
        return reply.get("data", reply)

    # macOS opens a quarantined app from a random folder.
    moved = root / "AppTranslocation/1/d/Cradle.app"
    shutil.copytree(source, moved, symlinks=True)
    bridge(
        "--pair",
        "codex",
        fail="Applications folder",
        exe=moved / "Contents/Helpers/devstack-mcp",
    )
    assert not state.exists() and codex.read_text() == before[1]

    def install():
        for client in ["codex", "claude"]:
            assert bridge("--pair", client)["connected"]
            assert bridge("--skills", client)["files"] in (2, 4)
        assert str(exe) in codex.read_text()
        listed = bridge("--list")
        assert listed["build"] == info["CFBundleVersion"], listed
        assert "update_required" not in listed

    install()
    assert (state / "cradle.sock").exists() and state.stat().st_mode & 0o077 == 0
    assert not (exe.parent / "state").exists()
    sp.run(["codesign", "--verify", "--deep", "--strict", app], check=True)

    bridge("--uninstall", "keep", "yes", fail="Uninstall Cradle from its Settings")
    assert (state / "cradle.sock").exists()
    assert bridge("--uninstall", "keep", "--confirmed-in-desktop")["data_kept"]
    assert (state / "manager.sqlite").exists() and not (state / "cradle.sock").exists()
    assert not list(state.glob("c*.grant"))

    install()
    edited = home / ".claude/skills/devstack-worktree/SKILL.md"
    edited.write_text("my notes")
    bridge("--uninstall", "delete", "--confirmed-in-desktop")
    assert not state.exists() and edited.read_text() == "my notes"
    assert not (home / ".claude/skills/devstack-onboard").exists()
    after = json.loads(claude.read_text())
    assert after.pop("mcpServers", {}) == {} and after == before[0]
    assert "devstack" not in codex.read_text() and before[1] in codex.read_text()
    for _ in range(40):
        if sp.run(["pgrep", "-f", str(root)], capture_output=True).returncode:
            break
        time.sleep(0.1)
    else:
        raise AssertionError("A process from the uninstalled copy is still running")
print("Installed app state, clients, relocation guard and uninstall passed")
