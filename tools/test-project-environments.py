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
    agent = lab.client(first)
    settings = agent.call("inspect")["settings"]
    assert settings["options"][0]["worktree"] == "inherit"
    change = dict(service="db", scope="project", placement="private", revision=settings["revision"])
    assert agent.call("configure", action="preview", **change)["affected"] == 15
    assert agent.call("inspect")["settings"] == settings
    saved = agent.call("configure", action="save", **change)["settings"]
    assert saved["options"][0]["effective_private"]
    agent.call("configure", action="save", denied="INVALID_POLICY", **change)
    snapshot = lab.listed()
    assert snapshot[str(first)]["service_settings"] == saved
    assert snapshot[str(main)]["service_settings"]["options"][0]["project_private"]
    lab.bridge("--service-setting", first, saved["revision"], "db", "worktree", "configured")
    local = agent.call("inspect")["settings"]
    assert not local["options"][0]["effective_private"]
    assert local["options"][0]["project_private"]
    agent.call("configure", action="save", service="db", scope="worktree", placement="inherit", revision=local["revision"])
    reset = agent.call("inspect")["settings"]
    assert reset["options"][0]["effective_private"] and reset["options"][0]["worktree"] == "inherit"
    assert next(s for s in agent.call("plan")["placements"] if s["service"] == "demo.db")["scope"] == "worktree"
    lab.bridge("--service-setting", main, lab.listed()[str(main)]["service_settings"]["revision"], "db", "project", "configured")
    assert not agent.call("inspect")["settings"]["options"][0]["effective_private"]
    print("Agent and desktop changes round-trip, including preview, stale edit and worktree reset.")
    candidate = lab.root / "candidate"
    test["repository"](candidate, test["SITE"] + test["SHARED"])
    assert not lab.bridge("--discover-project", candidate)["suggestions"]
    revision = agent.call("inspect")["settings"]["revision"]
    advertised = agent.call("configure", scope="project", placement="offer", service="db",
                            revision=revision, action="save")["settings"]
    assert advertised["options"][0]["offered"]
    assert lab.bridge("--discover-project", candidate)["suggestions"][0]["from"] == "demo.db"
    lab.bridge("--service-setting", first, advertised["revision"], "db", "project", "withdraw")
    assert not lab.bridge("--discover-project", candidate)["suggestions"]
    print("Suggested a provider only while its owner opted in.")
    assert len(lab.listed()) == 15
    extra = worktree(main, "later")
    changed = worktree(main, "unsafe")
    (changed / "compose.yaml").write_text(test["SITE"].replace("python:", "other:"))
    for _ in range(3):
        assert lab.bridge("--refresh-projects")["requested"]
    for _ in range(30):
        time.sleep(1)
        if len(list(lab.state.glob("env_*.json"))) >= 16 and lab.listed()[str(main)]["family"]["pending"] == [str(changed)]:
            break
    updated = lab.listed()
    assert str(extra) in updated and str(changed) not in updated
    assert len(updated) == 16 and updated[str(main)]["family"]["pending"] == [str(changed)]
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
    git(changed, "restore", "compose.yaml")
    assert lab.bridge("--refresh-projects")["requested"]
    for _ in range(30):
        if len(list(lab.state.glob("env_*.json"))) == 16 and not lab.listed()[str(main)]["family"]["pending"]:
            break
        time.sleep(1)
    rows = lab.listed()
    assert str(changed) in rows and not rows[str(main)]["family"]["pending"]
    print("Correcting the rejected recipe and refreshing enrolled the worktree without a new prompt")
    before = git(main, "worktree", "list", "--porcelain")
    assert sum(line.startswith("worktree ") for line in before.splitlines()) == 16
    main_row = rows[str(main)]
    family = main_row["family"]
    assert len(family["members"]) == 16
    # Stale and unconfirmed actions cannot remove anything.
    for revision, confirm in [("invalid", "--confirmed-in-desktop"), (family["revision"], "cancel")]:
        attempt = subprocess.run([lab.exe, "--remove-project", main_row["id"], revision, confirm],
                                 capture_output=True, text=True)
        assert attempt.returncode or '"ok":false' in attempt.stdout
    assert len(lab.listed()) == 16
    receipt = lab.bridge("--remove-project", main_row["id"], family["revision"], "--confirmed-in-desktop")
    assert receipt["removed"] == 16
    assert not lab.listed()
    assert git(main, "worktree", "list", "--porcelain") == before
    assert not git(main, "status", "--porcelain")
    assert not git(extra, "status", "--porcelain")
    assert not list((lab.state / "tls").glob("*/cert.pem"))
    print("Removal checks passed. Git worktrees and source are intact.")


def lifecycle(lab):
    main = lab.root / "sample"
    test["repository"](main, test["SITE"] + test["SHARED"])
    child = worktree(main, "feature")
    save(lab, main)
    deadline = time.monotonic() + 60
    while len(list(lab.state.glob("env_*.json"))) != 2:
        assert time.monotonic() < deadline
        time.sleep(0.25)
    rows = lab.listed()
    old = rows[str(child)]
    env = lab.state / (old["id"] + ".json")
    cert = lab.state / "tls" / old["host"] / "cert.pem"
    owner = rows[str(main)]
    app = lab.client(child)
    original = app.call("inspect")["settings"]
    app.call("configure", scope="worktree", action="save", service="db", placement="offer",
             revision=original["revision"], denied="INVALID_POLICY")
    assert app.call("inspect")["settings"] == original
    # Simulate an unavailable volume without changing Git's worktree list.
    offline = lab.root / "offline"
    child.rename(offline)
    time.sleep(17)
    assert lab.listed()[str(child)]["missing"]
    assert env.is_file() and cert.is_file()
    test["repository"](child)
    assert lab.listed()[str(child)]["missing"]
    app.call("inspect", denied="UNREGISTERED")
    replacement = lab.root / "replacement"
    child.rename(replacement)
    offline.rename(child)
    assert not lab.listed()[str(child)]["missing"]
    assert app.call("inspect")["environment_id"] == old["id"]
    # The identity and the list of worktrees must remain unchanged on a refusal.
    lab.bridge("--pin", child)
    args = ["--remove-project", owner["id"], owner["family"]["revision"], "--confirmed-in-desktop"]
    refused = subprocess.run([lab.exe, *args], text=True, capture_output=True)
    assert refused.returncode or '"ok":false' in refused.stdout
    assert len(lab.listed()) == 2
    lab.bridge("--unpin", old["id"])
    receipt = lab.bridge(*args)
    assert receipt["removed"] == 2
    assert not lab.listed() and not cert.exists() and not env.exists()
    assert not git(main, "status", "--porcelain")
    assert not git(child, "status", "--porcelain")
    assert not git(replacement, "status", "--porcelain")
    save(lab, main)
    deadline = time.monotonic() + 60
    while not env.exists():
        assert time.monotonic() < deadline
        time.sleep(0.25)
    restored = lab.listed()[str(child)]
    assert restored["id"] == old["id"] and restored["wake_url"] == old["wake_url"]
    assert restored["instances"] == old["instances"]
    assert not (lab.state / "engine").exists()
    control=lab.client(main,"codex")
    app.call("remove",action="preview",denied="CONFLICT")
    plan=control.call("remove",action="preview")
    assert not plan["removed"] and plan["affected"]==2 and plan["project_id"]==owner["id"]
    control.call("remove",action="remove",revision="stale",project_id=plan["project_id"],denied="CONFLICT")
    assert len(lab.listed())==2
    lab.setting("off")
    control.call("remove",action="remove",revision=plan["revision"],project_id=plan["project_id"],denied="CONFLICT")
    lab.setting("on")
    assert control.call("remove",action="remove",revision=plan["revision"],project_id=plan["project_id"])["removed"]
    assert not lab.listed() and child.is_dir() and main.is_dir()
    print("Unavailable and replaced paths, active hold refusal, retry, re-add and agent removal passed")


def dependencies(lab):
    initial = lab.bridge("--list")
    assert not initial["projects"]
    lab.bridge("--shared-setting", initial["machine_revision"], "queue", "create_shared", "redis:7-alpine")
    shared = lab.bridge("--list")["machine_services"]
    assert len(shared) == 1 and shared[0]["from"] == "shared.queue" and not shared[0]["always"]
    owner = lab.root / "source"
    consumer = lab.root / "consumer"
    test["repository"](owner)
    test["repository"](consumer, test["SITE"] + '    environment: {TENANT: "${CRADLE_NAME}"}\n')
    child = worktree(consumer, "feature")
    save(lab, owner)
    save(lab, consumer)
    deadline = time.monotonic() + 60
    while len(list(lab.state.glob("env_*.json"))) != 3:
        assert time.monotonic() < deadline
        time.sleep(0.25)
    author = lab.client(owner)
    client = lab.client(child, "codex")
    def change(agent, service, placement, action="save", denied=None, **details):
        current = agent.call("inspect")["settings"]
        return agent.call("configure", scope="project", service=service, action=action, placement=placement,
                          revision=current["revision"], denied=denied, **details)
    image = "redis:7-alpine"
    revision = client.call("inspect")["settings"]["revision"]
    action = dict(scope="machine", service="shared.queue", placement="always", revision=revision)
    assert not client.call("configure", action="preview", **action)["saved"]
    assert client.call("configure", action="save", **action)["settings"]["shared"][0]["always"]
    client.call("configure", action="save", denied="INVALID_POLICY", **action)
    lab.bridge("--shared-setting", lab.bridge("--list")["machine_revision"], "shared.queue", "auto")
    change(client, "queue", "connect", image=image, **{"from": "shared.queue"})
    for path in [child,consumer]:
        assert next(row["key"] for row in lab.listed()[str(path)]["instances"] if row["name"]=="queue") == shared[0]["key"]
    change(client,"queue","remove")
    assert lab.bridge("--list")["machine_services"] == shared
    print("Shared service before first project, standalone binding, stale edit, auto and always passed")
    change(author, "web", "add_project", image=image, denied="INVALID_POLICY")
    assert not change(author, "cache", "add_project", "preview", image=image)["saved"]
    assert not author.call("inspect")["settings"]["additional"]
    change(author, "cache", "add_project", image=image)
    name = "source.cache"
    change(author, "cache", "offer")
    available = client.call("inspect")["settings"]["available"]
    assert dict(image=image, **{"from":name}) in available
    change(client, "cache", "connect", image="redis:6", denied="INVALID_POLICY", **{"from":name})
    assert change(client, "cache", "connect", image=image, **{"from":name})["affected"] == 2
    change(client, "cache", "offer", denied="INVALID_POLICY")
    change(client, "other", "connect", image=image, denied="INVALID_POLICY", **{"from": "missing.db"})
    snapshot = lab.listed()
    def cache(row):
        return next(s["key"] for s in row["instances"] if s["name"] == "cache")
    assert cache(snapshot[str(owner)]) == cache(snapshot[str(consumer)]) == cache(snapshot[str(child)])
    assert not client.call("inspect")["settings"]["options"]
    # Prevent silent redirection to a second server.
    client.call("plan", private_services=["consumer.cache"], denied="INVALID_POLICY")
    change(client, "logs", "add_private", image="nginx:1.29")
    assert cache(lab.listed()[str(child)]) == cache(snapshot[str(owner)])
    change(client, "logs", "remove")
    change(author, "cache", "withdraw")
    change(author, "cache", "remove", denied="INVALID_POLICY")
    settings = client.call("inspect")["settings"]
    client.call("configure", scope="worktree", service="cache", action="save", placement="remove",
                revision=settings["revision"], denied="INVALID_POLICY")
    lab.bridge("--service-setting", child, settings["revision"], "cache", "project", "remove")
    client.call("configure", scope="project", service="cache", action="save", placement="remove",
                revision=settings["revision"], denied="INVALID_POLICY")
    assert not client.call("inspect")["settings"]["additional"]
    change(author, "cache", "remove")
    change(client, "search", "add_private", image="nginx:1.29")
    rows = lab.listed()
    keys = {s["key"] for member in [child, consumer] for s in rows[str(member)]["instances"] if s["name"]=="search"}
    assert len(keys) == 2
    change(client, "search", "remove")
    assert all(not git(path,"status","--porcelain") for path in [child,consumer,owner])
    home = lab.state / ".cradle"
    configs = list(home.rglob("*.yaml"))
    assert {"config.yaml", "dependencies.yaml"}.issubset({p.name for p in configs})
    assert any(p.parent.name=="environments" for p in configs)
    for file in configs:
        assert "version: 1" in file.read_text(), file.name
    directory = home / "shared/config.yaml"
    original = directory.read_bytes()
    revision = author.call("inspect")["settings"]["revision"]
    directory.write_text("version: 77\nproviders: {}\n")
    author.call("configure",scope="machine",action="save",placement="always",service="shared.queue",
                revision=revision,denied="INVALID_POLICY")
    assert directory.read_text().startswith("version: 77")
    directory.write_bytes(original)
    assert author.call("inspect")["settings"]["revision"] == revision
    assert not (lab.state / "engine").exists()
    print("Image-only add, preview, exact existing binding, version rejection, private copies, disconnect and removal passed")


if __name__ == "__main__":
    for scenario in (exercise, lifecycle, dependencies):
        with tempfile.TemporaryDirectory(dir=base / "target") as tmp:
            lab = test["Lab"](Path(tmp), base / "dist/devstack-mcp")
            try:
                scenario(lab)
            except subprocess.CalledProcessError as error:
                print(error.stderr)
                raise
            finally:
                lab.close()
