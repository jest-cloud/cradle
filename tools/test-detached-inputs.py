"""Use disposable Git repositories and stale plans. No VM should start."""

import argparse
import json
import runpy
import secrets
from pathlib import Path

helpers = runpy.run_path(str(Path(__file__).with_name("test-agent-add.py")))
git = helpers["git"]


def verify_compose(lab):
    catalog = runpy.run_path(str(Path(__file__).with_name("test-catalog.py")))
    main = catalog["fixture"](lab.root)[0]
    detached = lab.root / "ledger-detached"
    git(main, "worktree", "add", "-q", "--detach", detached)
    machine = lab.bridge("--configuration", "machine", "")
    args = ("--configuration", "machine", "", machine["revision"], machine["draft"])
    lab.bridge(*args, lab.bridge(*args)["approval"])
    lab.approve(detached)
    client = lab.client(detached)
    assert lab.listed()[str(detached)]["branch"] == "detached"
    plan = client.call("plan")
    source = detached / "pdf/server.cjs"
    source.write_text(source.read_text() + "\n// review this edit\n")
    new_file = detached / "pdf/new.cjs"
    new_file.write_text("module.exports = true")
    client.call(
        "start",
        plan_id=plan["plan_id"],
        request_id=secrets.token_hex(16),
        denied="APPROVAL_REQUIRED",
    )
    row = lab.listed()[str(detached)]
    assert sorted(row["changed_inputs"]) == [
        "Added · pdf/new.cjs",
        "Changed · pdf/server.cjs",
    ], row
    git(detached, "add", "pdf/new.cjs")
    lab.approve(detached)
    row = lab.listed()[str(detached)]
    assert (
        next(r["scope"] for r in row["compose"] if r["service"] == "pdf") == "worktree"
    )
    assert not row.get("job") and not row.get("held")
    print(
        "Detached Compose refused stale input, reported dirty and untracked paths and selected a private renderer"
    )


def verify_mounted(lab):
    main = lab.root / "site"
    helpers["repository"](main)
    detached = lab.root / "site-detached"
    git(main, "worktree", "add", "-q", "--detach", detached)
    c = lab.client(detached, "codex")
    assert c.call("add")["worktree"] == str(detached)

    def status():
        return lab.listed()[str(detached)]

    assert status()["branch"] == "detached"

    def verify(plan, denial, *changes):
        c.call(
            "start",
            plan_id=plan["plan_id"],
            request_id=secrets.token_hex(16),
            denied=denial,
        )
        view = status()
        assert sorted(view["changed_inputs"]) == sorted(changes), view
        assert not view.get("held") and not view.get("job")
        logs = c.call("logs", service="site.web")
        assert "index.html" not in json.dumps(logs)

    plan = c.call("plan")
    tracked = detached / "src/deep/index.html"
    fresh = detached / "src/new.html"
    tracked.write_text("Dirty")
    fresh.write_text("New")
    verify(plan, "STALE_PLAN", "Changed · src/deep/index.html", "Added · src/new.html")
    plan = c.call("plan")
    assert not status()["changed_inputs"]
    fresh.unlink()
    verify(plan, "STALE_PLAN", "Removed · src/new.html")
    plan = c.call("plan")
    compose = detached / "compose.yaml"
    compose.write_text(compose.read_text() + "\n")
    verify(plan, "APPROVAL_REQUIRED", "Changed · compose.yaml")
    assert c.call("inspect")["policy"] == "changed"
    c.call("add")
    assert c.call("plan")["plan_id"]
    assert not status()["changed_inputs"]
    assert git(main, "status", "--porcelain") == ""
    print(
        "Detached checkout with a mounted folder passed dirty, added, removed, stale and reapproved input checks"
    )


def exercise(lab):
    verify_compose(lab)
    verify_mounted(lab)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("dist/devstack-mcp"))
    helpers["run"](exercise, parser.parse_args().binary)
