"""Exercise two running, empty Cradle worktrees and leave both running."""
import json
from pathlib import Path
import subprocess
import sys


host = Path(__file__).resolve().parents[1]
control = host / "tools/worktree"


def run(*args):
    return json.loads(subprocess.check_output(args, timeout=30))


def snapshot(root):
    status = run(control, "status", root)
    assert status["state"] == "running", status
    assert Path(status["root"]) == root
    state = root / "dist/state"
    return (
        status["pid"],
        (state / "cradle.sock").stat().st_ino,
        (state / "manager.sqlite").stat().st_ino,
    )


def main():
    if len(sys.argv) != 3:
        sys.exit("Expected two running development checkout paths.")
    first, second = (Path(arg).resolve() for arg in sys.argv[1:])
    assert len({host, first, second}) == 3
    registered = {Path(row["root"]) for row in run(control, "list")}
    for root in (first, second):
        assert root in registered
        assert snapshot(root)
        projects = run(root / "dist/devstack-mcp", "--list")
        assert projects["data"]["projects"] == [], "Use empty development builds."
    assert all(a != b for a, b in zip(snapshot(first), snapshot(second)))
    host_socket = host / "dist/state/cradle.sock"
    original = host_socket.stat().st_ino
    for target, other in [(first, second), (second, first)]:
        before = snapshot(target)
        peer = snapshot(other)
        run(control, "start", target)
        assert snapshot(target) == before
        run(control, "restart", target)
        after = snapshot(target)
        assert before[0] != after[0] and before[1] != after[1]
        assert before[2] == after[2], "Manager database replaced"
        assert snapshot(other) == peer
        assert host_socket.stat().st_ino == original
        print(f"{target.name} restarted. Peer and host unchanged.")


if __name__ == "__main__":
    main()
