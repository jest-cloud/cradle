"""Run the Ledger invoice and Letters acceptance example with disposable Git
repositories, local desktop configuration reviews and an isolated Lighter VM.
Requires a built bridge, existing HTTPS trust, pdftotext and jsonschema.
"""

import json
import os
import runpy
import secrets
import shutil
import subprocess as sp
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
util = runpy.run_path(str(Path(__file__).with_name("test-clients.py")))
Client, fresh = util["Client"], util["fresh"]


def git(path, *args):
    sp.run(
        [
            "/usr/bin/git",
            "-C",
            path,
            "-c",
            "user.name=Cradle",
            "-c",
            "user.email=local@localhost",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            *args,
        ],
        check=True,
    )


def fixture(root):
    for name in ["ledger", "letters"]:
        project = root / name
        shutil.copytree(BASE / "examples" / name, project)
        git(project, "init", "-qb", "main")
        git(project, "add", ".")
        git(project, "commit", "-qm", "Initial application")
    target = root / "invoices"
    git(root / "ledger", "worktree", "add", "-qb", "invoices", str(target))
    source = target / "pdf/server.cjs"
    source.write_text(
        source.read_text().replace("Thank you for your business", "New invoice footer")
    )
    git(target, "commit", "-qam", "Change the PDF footer")
    return [root / name for name in ("ledger", "letters", "invoices")]


def visit(url):
    return sp.check_output(
        ["/usr/bin/curl", "-qfsS", "--noproxy", "*", "--max-time", "60", url]
    )


def check_invoice(url, footer):
    html = visit(url).decode()
    assert "Invoice 42" in html and f"<footer>{footer}</footer>" in html, html[:200]
    data = visit(url.rstrip("/") + "/invoice/42.pdf")
    assert data.startswith(b"%PDF-")
    text = sp.check_output(["pdftotext", "-", "-"], input=data).decode()
    assert "Invoice 42" in text and footer in text, text[:300]
    print("Invoice 42 matched in HTML and PDF", footer)


class Session:
    def __init__(self, state, paths, bridge):
        self.state = state
        self.paths = paths
        self.bridge = bridge
        self.clients, self.held, self.urls = [], [], []

    def start(self, checkpoint=lambda: None):
        i = len(self.urls)
        c = self.clients[i]
        plan = c.call("plan")
        assert not plan["blockers"], plan["blockers"]
        print("Starting", self.paths[i].name, plan["additional_mib"], "MiB")
        checkpoint()
        job = c.call("start", plan_id=plan["plan_id"], request_id=fresh())
        self.held.append((c, job["lease_id"], self.paths[i]))
        url = c.poll(job)["urls"][0]
        self.urls.append(url)
        checkpoint()
        c.poll(
            c.call(
                "check",
                lease_id=job["lease_id"],
                check=("letters" if i == 1 else "ledger") + ".smoke",
                request_id=fresh(),
            )
        )
        checkpoint()
        reply = c.call("handoff", lease_id=job["lease_id"], request_id=fresh())
        dashboard = next(
            row
            for row in self.bridge("--list")["projects"]
            if row["root"] == str(self.paths[i])
        )
        assert reply["urls"] == [url] and dashboard["url"] == url
        assert len(set(self.urls)) == len(self.urls)

    def sleep_last(self):
        c, key, path = self.held.pop()
        c.call("release", lease_id=key, request_id=fresh())
        self.bridge("--end-review", path)
        self.bridge("--sleep", path)

    def resources(self):
        return self.bridge("--list", "--resources")["resources"]


@contextmanager
def session(
    binary=BASE / "dist/devstack-mcp", configure=None, *, runtime=True, desktop=False
):
    root = Path(tempfile.mkdtemp(prefix="cradle-catalog-", dir="/private/tmp"))
    print("Private test directory", root)
    paths = fixture(root)
    exe = root / "devstack-mcp"
    state = root / "state"
    shutil.copy2(binary, exe)
    env = daemon_env = None
    daemon_command = [exe, "--daemon"]
    if desktop:
        # A standalone installation may pair clients. Keep its listener on an
        # ephemeral loopback port without touching either normal host address.
        home = root / "profile"
        home.mkdir(mode=0o700)
        path = "/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        env = {"HOME": str(home), "PATH": path, "CRADLE_RUNNING_ONLY": "1"}
        # Only this separately supervised daemon needs the existing mkcert CA.
        daemon_env = {"HOME": os.environ["HOME"], "PATH": path}
        daemon_command = [
            "/usr/bin/sandbox-exec",
            "-p",
            '(version 1)(allow default)(deny network-bind (local ip "*:443") (local ip "*:18443"))',
            *daemon_command,
        ]
    else:
        (root / ".cradle-worktree").touch()
    (state / "cache").mkdir(parents=True)
    for name in ("lighter.tgz", "docker-buildx"):
        cached = binary.parent / "state/cache" / name
        if runtime and cached.is_file():
            shutil.copy2(cached, state / "cache" / name)
    if not desktop:
        for who in ["codex", "claude"]:
            grant = state / (who + ".grant")
            grant.touch(mode=0o600)
            grant.write_text("grant_" + secrets.token_hex(24))

    def bridge(*args, denied=False):
        out = sp.run(
            [exe, *args],
            capture_output=True,
            text=True,
            check=False,
            timeout=150,
            env=env,
        )
        if denied:
            assert out.returncode, args[0]
            return out.stderr
        assert not out.returncode, out.stderr
        reply = json.loads(out.stdout)
        assert reply.get("ok", True), reply.get("error")
        return reply.get("data", reply)

    def review(kind, path, proposal):
        before = bridge("--configuration", kind, path)
        params = ("--configuration", kind, path, before["revision"], proposal)
        view = bridge(*params)
        assert view["draft"] == proposal and not view.get("saved")
        bridge(*params, "invalid", denied=True)
        assert bridge("--configuration", kind, path) == before
        assert bridge(*params, view["approval"])["saved"]
        bridge(*params, view["approval"], denied=True)

    daemon = sp.Popen(daemon_command, env=daemon_env)
    run = Session(state, paths, bridge)
    try:
        for _ in range(200):
            if (state / "cradle.sock").exists():
                break
            time.sleep(0.1)
        if desktop:
            # The dashboard must perform every catalog and checkout approval.
            run.desktop_env = env
            run.daemon = daemon
            run.root = root
            setting = bridge("--agents", "off", "--confirmed-in-desktop")
            assert setting["agents_can_add"] is False
            yield run
            return
        bridge("--discover", paths[0], denied=True)
        policy = paths[0] / "cradle.toml"
        old = policy.read_bytes()
        machine = (BASE / "examples/machine.toml").read_text()
        if configure:
            machine = configure(machine, paths)
        review("machine", "", machine)
        assert policy.read_bytes() == old
        catalog = (state / "machine.toml").read_bytes()
        review("project", paths[0], old.decode() + "\n# Reviewed locally\n")
        assert (state / "machine.toml").read_bytes() == catalog
        print("Separate approvals, stale proposals and destination boundaries passed")
        for index, path in enumerate(paths):
            view = bridge("--discover", path)
            placement = {s["service"]: s["scope"] for s in view["compose"]}
            assert placement["pdf"] == ("worktree" if index == 2 else "machine")
            if index == 0:
                # The project's own database server and cache.
                separate = {s["service"]: s["separate"] for s in view["compose"]}
                assert placement["db"] == placement["cache"] == "project"
                assert separate["db"] == "setup" and separate["cache"] == "name"
            bridge("--approve", path, view["approval"])
            client = ("codex", "claude", "codex")[index]
            c = Client(
                {"command": str(exe), "args": ["--client", client]}, str(path), client
            )
            run.clients.append(c)
            assert c.call("inspect")["policy"] == "approved"
        print("All three approvals matched")
        yield run
    finally:
        while run.held:
            path = run.held[-1][2]
            try:
                run.sleep_last()
            except (sp.SubprocessError, AssertionError, OSError, RuntimeError) as e:
                print("Check disposable cleanup", path.name, e)
        for client in run.clients:
            client.close()
        if daemon.poll() is None:
            bridge("--quit")
            daemon.wait(40)
        if not (state / "engine/docker.sock").exists() and daemon.returncode == 0:
            shutil.rmtree(root)
        else:
            print("Inspect disposable manager", root)
            raise RuntimeError("Disposable manager did not shut down")


def run():
    with session() as app:
        for _ in app.paths:
            app.start()
        urls = app.urls
        view = app.clients[2].call("inspect")
        scopes = {s["service"]: s["scope"] for s in view["services"]}
        assert scopes["ledger.db"] == scopes["ledger.cache"] == "project", scopes
        rows = app.resources()["services"]
        assert len(rows) == 10, len(rows)
        check_invoice(urls[0], "Thank you for your business")
        check_invoice(urls[2], "New invoice footer")
        assert b"Shared PDF renderer is ready" in visit(urls[1])
        print(
            "Ten containers, three verified handoffs, Letters stayed on the shared renderer"
        )
        app.sleep_last()
        assert len(app.resources()["services"]) == 7
        check_invoice(urls[0], "Thank you for your business")
        assert b"Shared PDF renderer is ready" in visit(urls[1])
    print("Ledger and Letters passed")


if __name__ == "__main__":
    run()
