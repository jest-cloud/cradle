"""Exercise a v1-to-current upgrade with an old bridge copied into private state."""

import argparse
import json
import runpy
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]


def run(old, root):
    def call(binary, *args):
        result = json.loads(
            subprocess.check_output([binary, *args], cwd=root, timeout=30)
        )
        assert result.get("ok", True), result
        return result.get("data", result)

    previous = root / "previous"
    current = root / "devstack-mcp"
    shutil.copy2(old, previous)
    shutil.copy2(BASE / "dist/devstack-mcp", current)
    (root / ".cradle-worktree").touch()
    checkout = root / "ledger"
    runpy.run_path(str(BASE / "tools/test-compose.py"))["fixture"](checkout)
    sock = root / "state/cradle.sock"
    try:
        assert not call(previous, "--list")["projects"]
        view = call(previous, "--discover", checkout)
        original = call(previous, "--approve", checkout, view["approval"])
        before = call(current, "--list")
        assert before["update_required"] and before["manager_version"] == 1
        assert call(current, "--activate") == {"active": True, "stopped": 0}
        after = call(current, "--list")
        assert not after.get("update_required") and after["by_id"]
        (row,) = after["projects"]
        assert all(
            row[field] == original[field] for field in ["id", "root", "host", "port"]
        )
        assert call(current, "--activate")["active"]
        print(
            "Older manager identified, activation preserved checkout, hostname and port. Repeat was safe."
        )
    finally:
        if sock.exists():
            call(current, "--quit")
        for _ in range(80):
            if not sock.exists():
                break
            time.sleep(0.1)
        assert not sock.exists()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("previous_bridge", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="cr-update-", dir="/private/tmp") as root:
        run(args.previous_bridge.resolve(), Path(root))
