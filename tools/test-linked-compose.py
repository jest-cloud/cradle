"""Three concurrent local sessions per client on a disposable manager and VM."""

import concurrent.futures
import json
import os
import runpy
import shutil
import subprocess as sp
import tempfile
import time
import tomllib
from pathlib import Path

base = Path(__file__).resolve().parents[1]
fixture = runpy.run_path(str(base / "tools/test-retirement.py"))
git, compose, Client, fresh = (
    fixture[k] for k in ("git", "compose", "Client", "fresh")
)
node = compose["NODE"]


def web(root):
    # Record a marker in the private volume, and read the selected PDF endpoint.
    (root / "web").mkdir()
    (root / "web/Dockerfile").write_text(
        f'FROM {node}\nCOPY . /app\nRUN test ! -e /app/.env\nCMD ["node","/app/app.js"]\n'
    )
    (root / "web/app.js").write_text("""
const fs=require('node:fs'),file='/state/marker';
if(!fs.existsSync(file))fs.writeFileSync(file,require('node:crypto').randomUUID());
const marker=fs.readFileSync(file,'utf8');
require('node:http').createServer(async(q,r)=>{
 try{r.end(marker+'/'+await(await fetch('http://pdf:3000')).text())}
 catch(e){r.statusCode=503;r.end()}
}).listen(3000)
""")
    (root / "web/.env").write_text("EXCLUDED=1")
    doc = json.loads((root / "compose.yaml").read_text())
    doc["volumes"] = {"data": {}}
    doc["services"]["web"] = {
        "build": {"context": "./web"},
        "ports": ["3000:3000"],
        "depends_on": {"pdf": {"condition": "service_healthy"}},
        "volumes": ["data:/state"],
    }
    doc["services"]["pdf"]["healthcheck"] = health()
    (root / "compose.yaml").write_text(json.dumps(doc))
    git(root, "add", ".")
    git(root, "commit", "-qm", "Base")


def health():
    return {
        "test": [
            "CMD",
            "node",
            "-e",
            "fetch('http://127.0.0.1:3000').then(r=>process.exit(r.ok?0:1)).catch(()=>process.exit(1))",
        ],
        "interval": "1s",
        "retries": 8,
    }


def run(root):
    exe = root / "devstack-mcp"
    shutil.copy2(base / "dist/devstack-mcp", exe)
    state = root / "state"
    state.mkdir(mode=0o700)
    (state / "cache").mkdir()
    for name in ("lighter.tgz", "docker-buildx"):
        cached = base / "dist/state/cache" / name
        if cached.is_file():
            shutil.copy2(cached, state / "cache" / name)
    home = root / "clean-home"
    codex = home / ".codex/config.toml"
    claude = home / "Library/Application Support/Claude/claude_desktop_config.json"
    home.mkdir(mode=0o700)
    assert not codex.exists() and not claude.exists()

    def bridge(*args, profile=False):
        result = json.loads(
            sp.check_output(
                [exe, *args], env={**os.environ, "HOME": str(home)} if profile else None
            )
        )
        assert result.get("ok", True), result
        return result.get("data", result)

    for name in ("codex", "claude"):
        assert not bridge("--connection", name, profile=True)["connected"]
        assert bridge("--pair", name, profile=True)["connected"]
        assert bridge("--skills", name, profile=True)["files"]
    clients = {
        "codex": tomllib.loads(codex.read_text())["mcp_servers"]["devstack"],
        "claude": json.loads(claude.read_text())["mcpServers"]["devstack"],
    }
    print("Both client settings and skills installed in a disposable home")
    (root / ".cradle-worktree").touch()
    main = root / "ledger"
    feature = root / "feature/ledger"
    letters = root / "letters"
    for path in (main, letters):
        compose["fixture"](path)
    web(main)
    feature.parent.mkdir()
    git(main, "worktree", "add", "-q", "-b", "invoices", feature)
    doc = json.loads((letters / "compose.yaml").read_text())
    doc["services"]["pdf"]["healthcheck"] = health()
    doc["services"]["edited"] = {
        "image": node,
        "command": [
            "node",
            "-e",
            "require('node:http').createServer((q,r)=>r.end('edited')).listen(3000)",
        ],
        "healthcheck": health(),
    }
    (letters / "compose.yaml").write_text(json.dumps(doc))
    daemon = sp.Popen([exe, "--daemon"])
    socket = state / "engine/docker.sock"
    sessions = []
    try:
        for _ in range(100):
            if (state / "cradle.sock").exists():
                break
            time.sleep(0.05)

        def enroll(path, *mapping):
            info = bridge("--discover", path, *mapping)
            if path != letters:
                built = [r["service"] for r in info["compose"] if r["build"]]
                assert built == ["web"], info
            return bridge("--approve", path, info["approval"], *mapping)

        assert bridge("--limits", "3", "2048") == {
            "environments": 3,
            "workload_mib": 2048,
        }
        enroll(main)
        peer = enroll(letters)
        b = enroll(feature, "pdf", peer["id"], "edited")
        assert b["members"] == [str(feature), str(letters)]
        assert (
            next(v for v in b["compose"] if v["service"] == "pdf")["scope"]
            == "worktree"
        )
        paths = [main, letters, feature]

        def acquire(c):
            plan = c.call("plan")
            assert not plan["blockers"]
            start = c.call("start", plan_id=plan["plan_id"], request_id=fresh())
            status = c.poll(start)
            return status["urls"][0], start["lease_id"]

        responses = None
        for name, config in clients.items():
            group = []
            for path in paths:
                client = Client(config, str(path), name)
                group.append(client)
                sessions.append(client)
                assert client.call("inspect")["policy"] == "approved"
            if name == "codex":
                stale = group[2].call("plan")
                source = feature / "web/app.js"
                original = source.read_text()
                source.write_text(original + "\n")
                # New code in an image needs a new plan. How it's built needs a review.
                assert group[2].call("inspect")["policy"] == "approved"
                group[2].call(
                    "start",
                    plan_id=stale["plan_id"],
                    request_id=fresh(),
                    denied="STALE_PLAN",
                )
                source.write_text(original)
                stale = group[2].call("plan")
                source = feature / "web/Dockerfile"
                original = source.read_text()
                source.write_text(original + "\n")
                assert group[2].call("inspect")["policy"] == "changed"
                group[2].call(
                    "start",
                    plan_id=stale["plan_id"],
                    request_id=fresh(),
                    denied="APPROVAL_REQUIRED",
                )
                source.write_text(original)
                source = letters / "compose.yaml"
                original = source.read_text()
                source.write_text(original + "\n")
                assert group[2].call("inspect")["policy"] == "changed"
                source.write_text(original)
            with concurrent.futures.ThreadPoolExecutor(3) as pool:
                acquired = list(pool.map(acquire, group))
            urls = [v[0] for v in acquired]
            assert len(set(urls)) == 3
            for c, (url, lease), path in zip(group, acquired, paths):
                c.poll(
                    c.call(
                        "check",
                        check=path.name + ".smoke",
                        lease_id=lease,
                        request_id=fresh(),
                    )
                )
                handoff = c.call("handoff", lease_id=lease, request_id=fresh())
                assert handoff["urls"] == [url]
                c.call("release", lease_id=lease, request_id=fresh())
            desktop = {p["root"]: p["url"] for p in bridge("--list")["projects"]}
            assert [desktop[str(path)] for path in paths] == urls
            got = [compose["probe"](u) for u in urls]
            assert all(code == "200" for _, code in got)
            assert got[0][0].split("/")[1] == got[1][0].split("/")[1]
            assert (
                got[2][0].endswith("/edited")
                and got[2][0].split("/")[0] != got[0][0].split("/")[0]
            )
            assert responses is None or got == responses
            responses = got
            for p in paths:
                bridge("--end-review", p)
            bridge("--sleep", feature)
            assert (
                compose["probe"](urls[0]) == got[0]
                and compose["probe"](urls[1]) == got[1]
            )
            if name == "codex":
                # Reapproval used to require sleeping the entire manager.
                enroll(feature)
                assert group[2].call("inspect")["members"] == [str(feature)]
                assert (
                    compose["probe"](urls[0]) == got[0]
                    and compose["probe"](urls[1]) == got[1]
                )
                enroll(feature, "pdf", peer["id"], "edited")
                assert group[2].call("inspect")["members"] == [
                    str(feature),
                    str(letters),
                ]
                assert (
                    compose["probe"](urls[0]) == got[0]
                    and compose["probe"](urls[1]) == got[1]
                )
                print(
                    "Unlink and relink left both peer routes and service identities intact"
                )
            print(
                name,
                "three concurrent sessions, named checks, private endpoint, HTTPS handoffs and survivor checks passed",
            )
        url, lease = acquire(group[2])
        assert compose["probe"](url) == responses[2]
        group[2].call("release", lease_id=lease, request_id=fresh())
        for path in reversed(paths):
            bridge("--sleep", path)
        print("Distinct volume contents persisted across both wakes")
        # The shared renderer keeps the VM up for five more minutes. Quitting
        # drains it at once.
        bridge("--quit")
        daemon.wait(30)
        assert not socket.exists()
    finally:
        for c in sessions:
            c.close()
        if daemon.poll() is None:
            daemon.terminate()
            daemon.wait(20)
        if socket.exists():
            launcher = next(socket.parent.glob("cradle-pilot-*/lighter-*/bin/lighter"))
            sp.run(
                [launcher, "stop"],
                cwd=root,
                timeout=60,
                check=True,
                env={
                    "HOME": str(root),
                    "LIGHTER_HOME": str(socket.parent),
                    "PATH": "/usr/bin:/bin",
                },
            )


if __name__ == "__main__":
    root = Path(tempfile.mkdtemp(dir="/private/tmp", prefix="cr-link-"))
    print("Test root", root)
    try:
        run(root)
    finally:
        if (
            not (root / "state/engine/docker.sock").exists()
            and not (root / "state/engine/lighter.pid").exists()
        ):
            shutil.rmtree(root)
