"""Exercise an installed Cradle.app with a disposable home folder.

python3 tools/test-installed.py build/release-0.1.1/Cradle.app
Starts a private manager without a VM. Never touches the real home folder,
Keychain, clients or another Cradle installation.
"""

import hashlib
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

    # Git keeps the worktree administration directory and inode during
    # a move. A different clone or a replacement checkout must never inherit it.
    repo = root / "store"
    original = root / "before"
    managed = home / ".cradle"
    after = managed / "worktrees/store"
    profile = managed / "profiles/store"
    def git(*args):
        return sp.check_output(["/usr/bin/git", "-C", repo, *args], text=True).strip()
    repo.mkdir()
    git("init", "-q", "-b", "main")
    git("-c", "user.name=Test", "-c", "user.email=test@example.invalid",
        "commit", "--allow-empty", "-qm", "example")
    git("worktree", "add", "-qb", "feature", original)
    legacy = pathlib.Path(sp.check_output(
        [exe, "--profile-path", original], env={"HOME": str(home)}, text=True
    ).strip())
    legacy.mkdir(parents=True, mode=0o700)
    (legacy / "compose.yaml").write_text("services: {web: {image: example, ports: ['80']}}")
    old = bridge("--discover", original)
    admin = pathlib.Path(git("-C", original, "rev-parse", "--absolute-git-dir"))
    md = admin.stat()
    identity = hashlib.sha256(
        f'"{original}"|"{repo / ".git"}"|"{admin}"|{md.st_dev}|{md.st_ino}'.encode()
    ).hexdigest()
    record = dict(name="store", original=str(original), identity=identity,
                  device=original.stat().st_dev, inode=original.stat().st_ino)
    for folder in (managed, profile.parent, after.parent):
        folder.mkdir(mode=0o700)
    git("worktree", "move", original, after)
    legacy.rename(profile)
    binding = legacy.with_suffix(".home")
    binding.write_text(json.dumps(record))
    marker = profile / ".repository"
    marker.write_text(legacy.name)
    for path in [repo, after]:
        assert bridge("--setup-source", path) == dict(
            main=str(repo), folder=str(profile), file="compose.yaml", local=True
        )
    saved = bridge("--discover", after)
    assert old["id"] == saved["id"] and old["host"] == saved["host"]
    assert old["approval"] != saved["approval"] and saved["root"] == str(after)
    marker.write_text("different")
    bridge("--discover", after, fail="uniquely match")
    marker.write_text(legacy.name)
    binding.write_text(json.dumps(dict(record, inode=0)))
    bridge("--discover", after, fail="managed checkout changed")
    binding.write_text(json.dumps(dict(record, identity="0" * 64)))
    bridge("--discover", after, fail="original Git worktree identity")
    binding.unlink()
    bridge("--discover", after, fail="Missing managed worktree registration")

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
