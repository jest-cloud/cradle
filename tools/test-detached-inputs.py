"""Use disposable Git repositories and stale plans. No VM should start."""

import argparse
import json
import runpy
import secrets
from pathlib import Path

helpers = runpy.run_path(str(Path(__file__).with_name("test-agent-add.py")))
git = helpers["git"]


def repository(root, kind):
    manifest = {"dependencies": {"next": "1.0.0"}}
    if kind == "tanstack":
        manifest = {
            "dependencies": {"@tanstack/react-start": "1.0.0"},
            "devDependencies": {"vite": "8.0.0"},
        }
        (root / "vite.config.mts").write_text("export default {}")
    packages = {}
    for dependencies in manifest.values():
        for name, version in dependencies.items():
            packages["node_modules/" + name] = {
                "version": version,
                "resolved": f"https://registry.npmjs.org/{name}/-/{version}.tgz",
                "integrity": "sha512-test",
            }
    (root / "src").mkdir()
    (root / "src/page.tsx").write_text("export default () => null")
    (root / "package.json").write_text(json.dumps(manifest))
    (root / "package-lock.json").write_text(json.dumps({"packages": packages}))
    git(root, "init", "-q", "-b", "main")
    git(root, "add", ".")
    git(root, "commit", "-qm", "Test app")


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


def exercise(lab):
    verify_compose(lab)
    for kind in ("next", "tanstack"):
        verify_app(lab, kind)


def verify_app(lab, kind):
    main = lab.root / kind
    main.mkdir()
    repository(main, kind)
    detached = lab.root / (kind + "-detached")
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
        logs = c.call("logs", service=kind + "-detached.web")
        assert "page.tsx" not in json.dumps(logs)

    plan = c.call("plan")
    tracked = detached / "src/page.tsx"
    fresh = detached / "src/new.tsx"
    tracked.write_text("export default () => 'dirty'")
    fresh.write_text("export default () => 'new'")
    verify(plan, "STALE_PLAN", "Changed · src/page.tsx", "Added · src/new.tsx")
    plan = c.call("plan")
    assert not status()["changed_inputs"]
    fresh.unlink()
    verify(plan, "STALE_PLAN", "Removed · src/new.tsx")
    plan = c.call("plan")
    lock = detached / "package-lock.json"
    lock.write_text(lock.read_text() + "\n")
    verify(plan, "APPROVAL_REQUIRED", "Changed · package-lock.json")
    assert c.call("inspect")["policy"] == "changed"
    c.call("add")
    assert c.call("plan")["plan_id"]
    assert not status()["changed_inputs"]
    assert git(main, "status", "--porcelain") == ""
    print(
        kind,
        "detached checkout, dirty, added, removed, stale and reapproved input checks passed",
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("dist/devstack-mcp"))
    helpers["run"](exercise, parser.parse_args().binary)
