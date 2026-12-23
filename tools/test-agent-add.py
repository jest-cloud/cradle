"""Check that agents can add their own checkouts, with throwaway Git repositories.

Runs private managers with synthetic client grants. Never starts a VM,
changes a client or touches the host's approvals. Needs the trusted local HTTPS
authority that the other manager tests use.
"""

import argparse
import concurrent.futures
import json
import runpy
import secrets
import shutil
import socket
import subprocess as sp
import tempfile
import time
from pathlib import Path

base = Path(__file__).resolve().parents[1]
Client = runpy.run_path(str(base / "tools/test-clients.py"))["Client"]
compose = runpy.run_path(str(base / "tools/test-compose.py"))["fixture"]


def git(repo, *args):
    identity = ["-c", "user.name=Cradle", "-c", "user.email=test@example.invalid"]
    return sp.check_output(["/usr/bin/git", "-C", repo, *identity, *args], text=True)


SITE = """services:
  web:
    image: python:3.13-alpine
    working_dir: /srv
    command: python -m http.server 8000
    volumes: ["./src:/srv"]
    ports: ["8000:8000"]
"""
# Every worktree gets its own database in one server.
SHARED = """    environment: {DATABASE: "${CRADLE_NAME:-dev}"}
    depends_on: [db]
  db:
    image: postgres:17-alpine
    x-cradle:
      share: project
      setup: createdb "$CRADLE_NAME"
      remove: dropdb "$CRADLE_NAME"
"""


def repository(path, compose=SITE):
    (path / "src/deep").mkdir(parents=True)
    (path / "src/deep/index.html").write_text("Site")
    if compose:
        (path / "compose.yaml").write_text(compose)
    git(path, "init", "-q", "-b", "main")
    git(path, "add", ".")
    git(path, "commit", "-qm", "Base")


class Lab:
    """A private manager with two synthetic grants and no approvals."""

    def __init__(self, root, binary):
        self.root = root
        self.exe = root / "devstack-mcp"
        shutil.copy2(binary, self.exe)
        (root / ".cradle-worktree").touch()
        self.state = root / "state"
        self.state.mkdir(mode=0o700)
        for name in ["codex", "claude"]:
            grant = self.state / f"{name}.grant"
            grant.touch(mode=0o600, exist_ok=False)
            grant.write_text("grant_" + secrets.token_hex(24))
        self.clients = []
        self.launch()

    def launch(self):
        self.daemon = sp.Popen([self.exe, "--daemon"], stderr=sp.DEVNULL)
        for _ in range(100):
            if (self.state / "cradle.sock").exists():
                return
            time.sleep(0.05)
        raise RuntimeError("No test manager")

    def bridge(self, *args):
        output = sp.check_output([self.exe, *args], text=True, stderr=sp.PIPE)
        reply = json.loads(output)
        assert reply.get("ok", True), reply
        return reply.get("data", reply)

    def approve(self, folder, *link):
        info = self.bridge("--discover", folder, *link)
        return self.bridge("--approve", folder, info["approval"], *link)

    def listed(self):
        return {p["root"]: p for p in self.bridge("--list")["projects"]}

    def setting(self, value):
        self.bridge("--agents", value, "--confirmed-in-desktop")

    def client(self, path, name="claude"):
        config = {"command": str(self.exe), "args": ["--client", name]}
        self.clients.append(Client(config, str(path), name))
        return self.clients[-1]

    def close(self):
        for item in self.clients:
            item.close()
        if self.daemon.poll() is None:
            self.daemon.terminate()
            self.daemon.wait(20)
        assert not (self.state / "engine/docker.sock").exists(), "A VM started"


def worktree(repo, name, path=None):
    path = path or repo.parent / f"{repo.name}-{name}"
    git(repo, "worktree", "add", "-q", "-b", name, path)
    return path


def adding(lab):
    # From an unknown checkout to a plan with nothing but tool calls.
    shop = lab.root / "shop"
    repository(shop, compose=None)
    c = lab.client(shop)
    error = c.call("inspect", denied="UNREGISTERED")
    assert (
        "stack_add" in error["next_action"] and "read-only" in error["next_action"]
    ), error
    assert not lab.listed()
    error = c.call("add", denied="INVALID_POLICY")
    assert "compose.yaml at the Git root" in error["next_action"], error
    assert not lab.listed()
    (shop / "compose.yaml").write_text(SITE)
    git(shop, "add", ".")
    git(shop, "commit", "-qm", "Describe how the site runs")
    first = c.call("add")
    assert first["added"] and first["worktree"] == str(shop)
    assert first["checks"] == ["shop.smoke"]
    assert c.call("inspect")["environment_id"] == first["environment_id"]
    plan = c.call("plan")
    assert plan["plan_id"] and plan["placements"], plan
    assert "Claude added" in lab.listed()[str(shop)]["latest_event"]
    print("An unknown checkout reaches a plan using only tool calls")

    # Any folder in another worktree works.
    returns = worktree(shop, "returns")
    deep = lab.client(returns / "src/deep", "codex")
    deep.call("inspect", denied="UNREGISTERED")
    added = deep.call("add")
    assert added["added"] and added["worktree"] == str(returns), added
    assert "Codex added" in lab.listed()[str(returns)]["latest_event"]
    assert lab.client(returns).call("plan")["plan_id"]
    direct = worktree(shop, "direct")
    assert lab.client(direct / "src").call("add")["worktree"] == str(direct)
    print("A folder inside another worktree adds that worktree")

    # Repeating a call changes nothing, including from two agents at once.
    events = lab.listed()[str(shop)]["events"]
    assert c.call("add") == {**first, "added": False}
    assert lab.listed()[str(shop)]["events"] == events
    pickup = worktree(shop, "pickup")
    agents = [lab.client(pickup, name) for name in ["codex", "claude"] * 3]
    with concurrent.futures.ThreadPoolExecutor() as pool:
        replies = list(pool.map(lambda agent: agent.call("add"), agents))
    assert sum(r["added"] for r in replies) == 1, replies
    assert len({r["environment_id"] for r in replies}) == 1
    print("Repeated and simultaneous calls add one checkout")

    # A new branch or Compose file stops the plan until the agent updates it.
    r = lab.client(returns)
    file = returns / "compose.yaml"
    for change in [
        lambda: git(returns, "checkout", "-q", "-b", "renamed"),
        lambda: file.write_text(SITE.replace("3.13", "3.14")),
    ]:
        change()
        assert r.call("inspect")["policy"] == "changed"
        error = r.call("plan", denied="APPROVAL_REQUIRED")
        assert "stack_add" in error["next_action"], error
        lab.bridge("--pin", returns)
        error = r.call("add", denied="IN_USE")
        assert "Sleep" in error["next_action"], error
        assert r.call("inspect")["policy"] == "changed"
        lab.bridge("--unpin", returns)
        assert r.call("add") == {**added, "added": False}
        assert r.call("plan")["plan_id"]
    row = lab.listed()[str(returns)]
    assert row["branch"] == "renamed" and "updated" in row["latest_event"], row
    print("Branch and Compose changes update an idle checkout only")

    # Retiring forgets a checkout. Adding it again is a new decision.
    lab.bridge("--retire", replies[0]["environment_id"], "--confirmed-in-desktop")
    for _ in range(100):
        if str(pickup) not in lab.listed():
            break
        time.sleep(0.05)
    agents[0].call("inspect", denied="UNREGISTERED")
    assert agents[0].call("add")["added"]


def refusals(lab):
    # An unclear service to open, another repository and a folder outside Git.
    many = lab.root / "many"
    service = SITE.split("\n", 1)[1]
    repository(many, SITE + service.replace("web:", "admin:"))
    error = lab.client(many).call("add", denied="INVALID_POLICY")
    assert "admin, web" in error["message"] and "open" in error["message"], error
    assert not lab.listed()
    for name in ["admin", "web"]:
        path = worktree(many, name)
        file = path / "compose.yaml"
        choice = f"  {name}:\n    x-cradle: {{open: true}}\n"
        file.write_text(file.read_text().replace(f"  {name}:\n", choice))
        assert lab.client(path).call("add")["added"]
        assert lab.listed()[str(path)]["service"] == f"many.{name}"
    before = lab.listed()
    shop = lab.root / "shop"
    repository(shop)
    (many / "escape").symlink_to(shop / "src")
    lab.client(many).call("add", worktree=f"{many}/escape", denied="AMBIGUOUS_ROOT")
    lab.client(lab.root).call("add", denied="AMBIGUOUS_ROOT")
    lab.client(many).call(
        "add", worktree=str(lab.root / "missing"), denied="AMBIGUOUS_ROOT"
    )
    lab.client(many).call("add", worktree=f"{many}/../shop", denied="AMBIGUOUS_ROOT")
    assert lab.listed().keys() == before.keys()
    print("Unclear and outside paths are refused")

    # Private Compose setups need no review. Machine-wide sharing does.
    ledger, letters = lab.root / "ledger", lab.root / "letters"
    for path in [ledger, letters]:
        compose(path)
        git(path, "add", ".")
        git(path, "commit", "-qm", "Base")
    m = lab.client(ledger)
    error = m.call("add", denied="APPROVAL_REQUIRED")
    assert "shares a service" in error["message"], error
    assert "Add checkout" in error["next_action"], error
    lab.approve(ledger)
    assert not m.call("add")["added"]
    (lab.root / "feature").mkdir()
    same = worktree(ledger, "same", lab.root / "feature/ledger")
    assert lab.client(same).call("add")["added"]
    policy = same / "cradle.toml"
    policy.write_text(policy.read_text().replace("pdf-v1", "pdf-v2"))
    lab.client(same).call("add", denied="APPROVAL_REQUIRED")
    (letters / "cradle.toml").unlink()
    private = lab.client(letters).call("add")
    assert private["added"]
    print("Machine-wide sharing needs one review per setup")

    # A linked service is never dropped or approved by an agent.
    consumer = lab.root / "consumer"
    compose(consumer)
    (consumer / "cradle.toml").unlink()
    lab.approve(consumer, "pdf", private["environment_id"], "pdf")
    linked = lab.client(consumer)
    assert not linked.call("add")["added"]
    git(consumer, "symbolic-ref", "HEAD", "refs/heads/other")
    error = linked.call("plan", denied="APPROVAL_REQUIRED")
    assert "stack_add" not in error["next_action"], error
    linked.call("add", denied="APPROVAL_REQUIRED")
    slots = lab.listed()[str(consumer)]["compose"]
    assert any(s["linked"] for s in slots), slots
    git(letters, "symbolic-ref", "HEAD", "refs/heads/other")
    error = lab.client(letters).call("add", denied="IN_USE")
    assert "Unlink" in error["message"], error
    print("Linked services stay a desktop decision")


def shared_data(lab):
    # The desktop approves one description of shared data for a repository.
    # Neither another repository nor an edit silently broadens that decision.
    shop, other = lab.root / "shop", lab.root / "other"
    for path in [shop, other]:
        repository(path, SITE + SHARED)
    client = lab.client(shop, "codex")
    error = client.call("add", denied="APPROVAL_REQUIRED")
    assert "shares a service" in error["message"], error
    assert not lab.listed()
    row = next(s for s in lab.approve(shop)["compose"] if s["service"] == "db")
    assert row["scope"] == "project" and row["separate"] == "setup", row
    assert row["sharing"]["setup"][-1] == 'createdb "$CRADLE_NAME"', row
    assert not client.call("add")["added"]
    feature = worktree(shop, "feature")
    f = lab.client(feature)
    assert f.call("add")["added"]
    scopes = {s["service"]: s["scope"] for s in f.call("inspect")["services"]}
    assert scopes == {"shop.web": "worktree", "shop.db": "project"}, scopes
    assert not f.call("plan")["blockers"]
    lab.client(other).call("add", denied="APPROVAL_REQUIRED")
    file = feature / "compose.yaml"
    file.write_text(file.read_text().replace("createdb", "createdb --echo"))
    f.call("plan", denied="APPROVAL_REQUIRED")
    f.call("add", denied="APPROVAL_REQUIRED")
    assert f.call("inspect")["policy"] == "changed"
    assert client.call("plan")["plan_id"]
    print("Shared data needs one desktop review per repository and setup")


def desktop_setting(lab):
    shop = lab.root / "shop"
    repository(shop)
    c = lab.client(shop)
    assert c.call("add")["added"]

    # Without trusted HTTPS the agent names the setup step.
    untrusted = worktree(shop, "untrusted")
    (lab.state / "authority").mkdir()
    u = lab.client(untrusted)
    error = u.call("add", denied="HTTPS_TRUST_REQUIRED")
    assert "Set up HTTPS" in error["next_action"], error
    assert str(untrusted) not in lab.listed()
    (lab.state / "authority").rmdir()
    assert u.call("add")["added"]
    print("Missing HTTPS trust is reported and adds nothing")

    # Only a confirmed desktop action changes the setting.
    assert lab.bridge("--list")["agents_can_add"] is True
    for args in [["off"], ["off", "--yes"], ["maybe", "--confirmed-in-desktop"]]:
        refused = sp.run([lab.exe, "--agents", *args], check=False, capture_output=True)
        assert refused.returncode != 0
    with socket.socket(socket.AF_UNIX) as raw:
        raw.settimeout(10)
        raw.connect(str(lab.state / "cradle.sock"))
        call = {
            "key": (lab.state / "claude.grant").read_text(),
            "tool": "desktop_agents",
            "args": {"allowed": False, "confirmed": True},
        }
        raw.sendall(json.dumps(call).encode() + b"\n")
        assert raw.recv(1024) == b"", "An agent grant must not reach the setting"
    assert lab.bridge("--list")["agents_can_add"] is True

    # Turning it off survives a restart and leaves earlier checkouts alone.
    lab.setting("off")
    lab.bridge("--quit")
    lab.daemon.wait(20)
    lab.launch()
    assert lab.bridge("--list")["agents_can_add"] is False
    last = worktree(shop, "last")
    z = lab.client(last)
    for action, code in [("inspect", "UNREGISTERED"), ("add", "ACCESS_DENIED")]:
        error = z.call(action, denied=code)
        assert "Agents can manage projects" in error["next_action"], error
        assert "stack_add" not in error["next_action"], error
    assert str(last) not in lab.listed()
    assert c.call("plan")["plan_id"]
    assert "Claude added" in str(lab.listed()[str(shop)]["events"])
    assert lab.approve(last / "src")["id"] == z.call("inspect")["environment_id"]
    git(last, "checkout", "-q", "-b", "moved")
    error = z.call("plan", denied="APPROVAL_REQUIRED")
    assert "stack_add" not in error["next_action"], error
    lab.setting("on")
    assert not z.call("add")["added"]
    assert z.call("plan")["plan_id"]
    lab.bridge("--quit")
    lab.daemon.wait(20)
    print("The setting is desktop only, survives a restart and can be undone")


def run(scenario, binary):
    with tempfile.TemporaryDirectory(dir="/private/tmp", prefix="cr-add-") as root:
        lab = Lab(Path(root).resolve(), binary)
        try:
            scenario(lab)
        finally:
            lab.close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=base / "dist/devstack-mcp")
    binary = parser.parse_args().binary
    # Each scenario owns its manager, so they can run side by side.
    with concurrent.futures.ThreadPoolExecutor() as pool:
        jobs = [
            pool.submit(run, scenario, binary)
            for scenario in [adding, refusals, shared_data, desktop_setting]
        ]
    for job in jobs:
        job.result()
    print("All agent-add scenarios passed. No VM started.")
