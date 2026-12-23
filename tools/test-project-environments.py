"""Exercise project registration, defaults and dormant routes without booting a VM."""
from pathlib import Path
import runpy
import subprocess
import tempfile
import time

base = Path(__file__).resolve().parents[1]
test = runpy.run_path(str(base / "tools/test-agent-add.py"))
git, worktree = test["git"], test["worktree"]


def save(lab, path):
    preview = lab.bridge("--discover-project", path)
    return lab.bridge("--save-project", path, preview["approval"])


def exercise(lab):
    main = lab.root / "demo"
    test["repository"](main, test["SITE"] + test["SHARED"])
    git(main, "branch", "-m", "trunk")
    first = worktree(main, "feat/extra-tab", lab.root / "linked worktree")
    for i in range(13):
        worktree(main, f"view-{i}")
    git(main, "branch", "no-folder")
    review = lab.bridge("--discover-project", first)
    assert review["root"] == str(main) and review["worktree_count"] == 15
    assert not lab.listed()
    started = time.monotonic()
    assert save(lab, first)["worktree_count"] == 15
    print(f"Saved project in {time.monotonic()-started:.1f}s", flush=True)
    for _ in range(180):
        if len(list(lab.state.glob("env_*.json"))) == 15:
            break
        time.sleep(1)
    print(f"Saved 15 worktrees in {time.monotonic()-started:.1f}s", flush=True)
    rows = lab.listed()
    assert len(rows) == 15, len(rows)
    assert rows[str(main)]["host"] == "demo.localhost"
    assert rows[str(first)]["host"] == "demo-feat--extra-tab.localhost"
    assert len({p["wake_url"] for p in rows.values()}) == 15
    assert {p["state"] for p in rows.values()} == {"sleeping"}
    assert len({s["key"] for p in rows.values() for s in p["instances"]
                if s["name"] == "db"}) == 1
    assert not (lab.state / "engine").exists()
    assert not git(main, "status", "--porcelain")
    assert not git(first, "status", "--porcelain")
    assert len(list((lab.state / ".cradle/projects").glob("*/config.yaml"))) == 1
    assert save(lab, main)["worktree_count"] == 15
    assert len(lab.listed()) == 15
    extra = worktree(main, "later")
    changed = worktree(main, "unsafe")
    (changed / "compose.yaml").write_text(test["SITE"].replace("python:", "other:"))
    for _ in range(30):
        time.sleep(1)
        if len(list(lab.state.glob("env_*.json"))) >= 16:
            break
    updated = lab.listed()
    assert str(extra) in updated and str(changed) not in updated
    assert len(updated) == 16
    assert rows[str(first)]["wake_url"] == updated[str(first)]["wake_url"]
    print("Inherited defaults, one shared provider, no engine, new worktree discovered and changed recipe blocked")
    moved = lab.root / "relocated"
    git(main, "worktree", "move", first, moved)
    git(moved, "branch", "-m", "fix/other-tab")
    for _ in range(60):
        time.sleep(1)
        env = lab.state / (rows[str(first)]["id"] + ".json")
        if str(moved) in env.read_text():
            break
    after = lab.listed()[str(moved)]
    assert after["id"] == rows[str(first)]["id"]
    assert after["wake_url"] == rows[str(first)]["wake_url"]
    assert after["branch"] == "fix/other-tab"
    git(main, "worktree", "remove", moved)
    for _ in range(60):
        if not env.exists():
            break
        time.sleep(1)
    assert not env.exists()
    assert not (lab.state / "tls" / after["host"]).exists()
    assert str(main) in lab.listed()
    assert not git(main, "status", "--porcelain")
    print("Git move and branch rename kept the address. Git removal cleaned up only the matching route.")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(dir=base / "target") as tmp:
        lab = test["Lab"](Path(tmp), base / "dist/devstack-mcp")
        try:
            exercise(lab)
        except subprocess.CalledProcessError as error:
            print(error.stderr)
            raise
        finally:
            lab.close()
