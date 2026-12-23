"""Check the development build guard without compiling or running a VM."""
import fcntl
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile

source = Path(__file__).resolve().parent
with tempfile.TemporaryDirectory() as tmp:
    base = Path(tmp).resolve()
    one, two = base / "primary", base / "linked checkout"
    env = dict(os.environ)
    for name in ("CARGO_TARGET_DIR", "CRADLE_SERIAL_PID"):
        env.pop(name, None)
    sp.run(["git", "init", "-q", "-b", "main", one], check=True)
    (one / "tools").mkdir()
    for name in ("serial", "build-rust.sh", "build-mac.sh", "package-mac.sh", "worktree"):
        shutil.copy2(source / name, one / "tools")
    (one / "VERSION").write_text("0.1")
    sp.run(["git", "add", "."], cwd=one, check=True)
    sp.run(["git", "-c", "user.email=test@example.invalid", "-c", "user.name=Test",
            "commit", "-qm", "fixture"], cwd=one, check=True)
    sp.run(["git", "worktree", "add", "-q", "--detach", two], cwd=one, check=True)
    host = one / "dist/Cradle Build.app/Contents/MacOS/cradle-build"
    host.parent.mkdir(parents=True)
    host.write_text("#!/bin/sh\nexit 1\n")
    host.chmod(0o700)

    def run(*args):
        return sp.run(args, env=env, cwd=two, capture_output=True, text=True, timeout=5)

    # No command or hook in the other checkout should execute while busy.
    with sp.Popen(["tools/serial", sys.executable, "-c", "print('busy', flush=True); input()"],
                  env=env, cwd=one, stdin=sp.PIPE, stdout=sp.PIPE, text=True) as held:
        try:
            assert held.stdout.readline().strip() == "busy"
            for args in [("tools/build-rust.sh",), ("tools/build-mac.sh",),
                         ("tools/package-mac.sh",), ("tools/worktree", "rebuild")]:
                out = run(*args)
                assert out.returncode and "Cradle is busy" in out.stderr, out
        finally:
            held.communicate("\n", timeout=5)
    (two / "target/debug").mkdir(parents=True)
    with (two / "target/debug/.cargo-build-lock").open("w") as cargo:
        fcntl.flock(cargo, fcntl.LOCK_EX)
        out = run("tools/serial", "true")
        assert out.returncode and "Cargo is busy" in out.stderr, out
    assert run("tools/serial", "true").returncode == 0
    assert run("tools/serial", "sh", "-c", "exit 7").returncode == 7

print("Linked checkouts, Cargo contention, lock release and exit status passed")
