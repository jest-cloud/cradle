"""Borrow authenticated MongoDB, Redis and Temporal in disposable Git repositories and a private VM.

Run after tools/build-mac.sh with the test requirements, a cached dmx archive
and trusted local HTTPS. All engine commands explicitly target the test socket.
"""

import dmx_test
import argparse
import json
import os
from pathlib import Path
import runpy
import secrets
import shutil
import subprocess as sp
import tempfile
import time

clients = runpy.run_path(str(Path(__file__).with_name("test-clients.py")))
Client, fresh = clients["Client"], clients["fresh"]

AUTH = """
const admin=db.getSiblingDB("admin"), e=process.env;
if (!admin.auth(e.MONGO_INITDB_ROOT_USERNAME,e.MONGO_INITDB_ROOT_PASSWORD).ok) quit(1);
// Wait for the official image to leave the temporary initialization server.
if (admin.runCommand({getCmdLineOpts:1}).parsed.security?.authorization !== "enabled") quit(1);
"""
OWNER = {
    "image": "mongo:8",
    "environment": {
        "MONGO_INITDB_ROOT_USERNAME": "${LOGIN}",
        "MONGO_INITDB_ROOT_PASSWORD": "${PASSWORD}",
    },
    "volumes": ["data:/data/db"],
    "healthcheck": {
        "test": ["CMD", "mongosh", "--quiet", "--eval", AUTH + "quit(0)"],
        "retries": 25,
        "timeout": "12s",
    },
    "x-cradle": {"share": "project"},
}
ALIAS = {
    "image": "mongo:8",
    "x-cradle": {"share": "existing", "from": "library.store", "isolation": "external"},
}
CACHE = {
    "image": "redis:7-alpine",
    "command": ["redis-server", "--appendonly", "yes"],
    "volumes": ["keys:/data"],
    "healthcheck": {"test": ["CMD", "redis-cli", "ping"]},
    "x-cradle": {"share": "project"},
}
JOBS = {
    "image": "temporalio/temporal@sha256:ab03d4a30532dab7c630599232e4c85b860e8bc874e0d3cb839855d7c373ac00",
    "user": "temporal",
    "command": [
        "server", "start-dev", "--headless", "--ip", "0.0.0.0",
        "--db-filename", "/home/temporal/temporal.db", "--log-level", "error",
    ],
    "volumes": ["workflows:/home/temporal"],
    "healthcheck": {
        "test": ["CMD", "temporal", "operator", "cluster", "health"],
        "retries": 30,
        "timeout": "10s",
    },
    "x-cradle": {
        "share": "project",
        "setup": """
t(){ temporal "$@" --namespace "$CRADLE_NAME" >/dev/null 2>&1; }
t operator namespace describe || t operator namespace create --retention 7d
t workflow list --limit 1
""",
    },
}
CLIENT = """
const e=process.env;
if (e.MONGO_INITDB_ROOT_USERNAME || e.MONGO_INITDB_ROOT_PASSWORD) quit(1);
const own=connect(e.STORE_URI);
if (own.getName()!==e.STORE_DB) quit(1);
const other=own.getSiblingDB('fixed').records;
try { other.findOne({}); quit(1); } catch(err) { if (err.code!==13) throw err; }
try { other.insertOne({_id:2}); quit(1); } catch(err) { if (err.code!==13) throw err; }
"""


def checkout(path, owner=False):
    path.mkdir()
    sp.run(["/usr/bin/git", "init", "-q", "-b", "main", path], check=True)
    web = {
        "image": "python:3.13-alpine",
        "command": ["python", "-m", "http.server", "8000"],
        "ports": ["8000"],
    }
    web["environment"] = {"TENANT": "${CRADLE_NAME}"}
    web["depends_on"] = ["cache", "jobs"]
    if owner:
        (path / ".env").write_text(
            f"LOGIN=u{secrets.token_hex(12)}\nPASSWORD={secrets.token_hex(24)}\n"
        )
        services = {"web": web, "store": OWNER}
    else:
        (path / ".env").write_text(f"CLIENT_PASS={secrets.token_hex(24)}\n")
        # Use the image's shell as a client. This service never runs mongod.
        services = {
            "web": web,
            "db": ALIAS,
            "reader": {
                "image": "mongo:8",
                "entrypoint": ["sleep", "infinity"],
                "depends_on": {"db": {"condition": "service_healthy"}},
                "environment": {
                    "STORE_DB": "${CRADLE_NAME}",
                    "STORE_URI": "mongodb://reader:${CLIENT_PASS}@db:27017/${CRADLE_NAME}?directConnection=true",
                },
            },
        }
    for name, provider in [("cache", CACHE), ("jobs", JOBS)]:
        services[name] = provider if owner else {
            "image": provider["image"],
            "x-cradle": {"share": "existing", "from": "library." + name},
        }
    volumes = {"data": {}, "keys": {}, "workflows": {}} if owner else {}
    (path / "compose.yaml").write_text(
        json.dumps({"services": services, "volumes": volumes})
    )


def run(review_only, with_worker=False):
    base = Path(__file__).resolve().parents[1]
    root = Path(tempfile.mkdtemp(dir=base / "target"))
    worker = root / "worker"
    if with_worker and not review_only:
        (root / "go.mod").write_text(
            "module example.test/worker\n\ngo 1.24.0\n\nrequire go.temporal.io/sdk v1.45.0\n"
        )
        sp.run(["go", "build", "-mod=mod", "-p", "1", "-o", worker,
                base / "tools/fixtures/temporal-worker.go"], check=True, cwd=root,
               env={**os.environ, "GOARCH": "arm64", "GOOS": "linux", "CGO_ENABLED": "0",
                    "GOWORK": "off", "GOMAXPROCS": "2"})
    exe, state = root / "devstack-mcp", root / "state"
    print("Disposable manager", root, flush=True)
    (root / ".cradle-worktree").touch()
    shutil.copy2(base / "dist/devstack-mcp", exe)
    (state / "cache").mkdir(parents=True)
    if not review_only:
        dmx_test.cache_runtime(base / "dist/state/cache/dmx.tgz", state)
    (state / "limits.json").write_text(
        json.dumps(dict(environments=4, workload_mib=2048, engine_mib=4096, engine_cpus=2))
    )
    grant = state / "codex.grant"
    grant.touch(mode=0o600)
    grant.write_text("grant_" + secrets.token_hex(24))
    owner, shop = root / "library", root / "shop"
    checkout(owner, True)
    checkout(shop)
    engine = state / "engine/docker.sock"

    def docker(*args):
        assert engine.is_socket()
        result = sp.run(
            ["docker", "--host", f"unix://{engine}", *args],
            env={"HOME": str(root), "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"},
            capture_output=True,
            text=True,
            timeout=60,
        )
        assert result.returncode == 0, f"Disposable engine check failed in {args[0]}"
        return result.stdout.strip()

    def query(container, script, client=False):
        extra = ["--nodb"] if client else []
        out = docker("exec", container, "mongosh", "--quiet", "--norc", *extra, "--eval",
                     (CLIENT if client else AUTH) + script + ';print("passed")')
        assert out == "passed"

    def bridge(*args):
        for _ in range(4):
            result = sp.run([exe, *args], capture_output=True, text=True)
            if not result.returncode or args[0] != "--list":
                break
            time.sleep(2)
        assert not result.returncode, result.stderr
        data = json.loads(result.stdout)
        assert data.get("ok", True), data.get("error")
        return data.get("data", data)

    def check_output(*objects):
        # Only disposable sentinels. Avoid echoing values even on failure.
        sentinels = [line.split("=", 1)[1].encode() for path in (owner, shop)
                     for line in (path / ".env").read_text().splitlines()]
        output = [json.dumps(objects).encode()]
        output.extend(p.read_bytes() for p in state.glob("env_*.json"))
        output.extend(p.read_bytes() for p in (state / ".cradle").rglob("*.yaml"))
        if any(secret in blob for secret in sentinels for blob in output):
            raise AssertionError("Fixture credential escaped its runtime environment")

    def row(path):
        return next(p for p in bridge("--list")["projects"] if p["root"] == str(path))

    def key(path, service):
        return next(s["key"] for s in row(path)["instances"] if s["name"] == service)

    def visit(path, prefetch=False):
        url = row(path)["wake_url"]
        flags = ["-H", "Sec-Purpose: prefetch"] if prefetch else ["-H", "Sec-Fetch-Mode: navigate"]
        response = sp.check_output(["/usr/bin/curl", "--noproxy", "*", "--max-time", "15",
                                    "--silent", "--show-error", "--output", "/dev/null",
                                    "--write-out", "%{http_code}", *flags, url], text=True)
        assert response == "503", response

    def start(path, expected="ready", browser=False):
        if browser:
            visit(path)
        else:
            bridge("--start", path)
        for _ in range(450):
            item = row(path)
            if item["state"] == expected:
                return
            assert item["state"] != "failed", item.get("events", [])[:3]
            time.sleep(1)
        raise RuntimeError("Timed out waiting for test environment")

    def daemon():
        child = sp.Popen([exe, "--daemon"])
        for _ in range(200):
            if (state / "cradle.sock").is_socket():
                return child
            time.sleep(0.1)
        raise RuntimeError("No disposable manager")

    def same_servers():
        seen = docker("ps", "-a", "--filter", "name=cradle-shared-", "--no-trunc",
                      "--format", "{{.ID}}")
        assert set(seen.splitlines()) == server_ids and len(server_ids) == 3

    def scoped(path, first=False):
        web = key(path, "web")
        tenant = docker("exec", web, "printenv", "TENANT")
        # Reach both providers through the caller's own checkout network.
        code = """
import os, socket, sys
socket.create_connection(("jobs", 7233), 4).close()
db=socket.create_connection(("cache", 6379), 4)
key=os.environ["TENANT"] + ":key"
def run(command):
    db.sendall((command + chr(13) + chr(10)).encode())
    return db.recv(1024)
if sys.argv[1] == "init":
    assert run("SET " + key + " " + sys.argv[2]).startswith(b"+OK")
assert run("GET " + key).splitlines()[-1].decode() == sys.argv[2]
"""
        docker("exec", web, "python", "-c", code, "init" if first else "check", path.name)
        def workflow(action, *extra):
            docker("exec", key(path, "jobs"), "temporal", "workflow", action,
                   "--workflow-id", "same-id", "--namespace", tenant, *extra)
        if first:
            workflow("start", "--type", "Visit", "--task-queue", "requests")
        workflow("describe")
        if with_worker:
            docker("cp", str(worker), web + ":/tmp/test-worker")
            out = docker("exec", web, "/tmp/test-worker", "init" if first else "check", path.name)
            assert "schedule verified" in out
            print("Worker schedule verified", path.name, "created" if first else "retained", flush=True)
        return tenant

    passed = False
    manager = daemon()
    try:
        assert sp.run([exe, "--discover", shop], capture_output=True).returncode != 0
        bridge("--save-project", owner, bridge("--discover-project", owner)["approval"])
        assert row(owner)["state"] == "sleeping"
        visit(owner, prefetch=True)
        assert row(owner)["state"] == "sleeping" and not engine.exists()
        print("Prefetch left the first address asleep", flush=True)
        agent = Client({"command": str(exe), "args": ["--client", "codex"]}, str(shop), "test")
        try:
            agent.call("inspect", denied="UNREGISTERED")
            added = agent.call("add", scope="project")
            assert added["added"] and added["worktree"] == str(shop)
            assert added["project_id"] == added["environment_id"] == agent.call("inspect")["environment_id"]
            assert row(shop)["state"] == "sleeping" and not engine.exists()
            view = row(shop)
            db = next(s for s in view["compose"] if s["service"] == "db")
            assert db["separate"] == "name" and db["existing_key"] == key(owner, "store")
            agent.call("plan", private_services=["shop.db"], denied="INVALID_POLICY")
            for alias, service in [("db", "store"), ("cache", "cache"), ("jobs", "jobs")]:
                assert key(shop, alias) == key(owner, service)
            assert len({key(shop, name) for name in ("db", "cache", "jobs")}) == 3
            check_output(view, bridge("--list"), agent.call("inspect"), agent.call("plan"))
            print("Three provider keys match. A private copy cannot override an existing connection.", flush=True)
            if review_only:
                passed = True
                return
            start(owner, browser=True)
            store = key(owner, "store")
            server_ids = {docker("inspect", "-f", "{{.Id}}", key(owner, name))
                          for name in ("store", "cache", "jobs")}
            primary = scoped(owner, first=True)
            query(store, "db.getSiblingDB('fixed').records.insertOne({_id:1})")
            # This test stands in for the developer, outside Cradle.
            # Send the fixture credential over stdin rather than in command arguments.
            password = (shop / ".env").read_text().strip().split("=", 1)[1]
            assert password not in json.dumps(view)
            database = db["namespace"]
            setup = AUTH + f"""
const target = db.getSiblingDB({json.dumps(database)});
target.createUser({{user:"reader",pwd:{json.dumps(password)},roles:["readWrite"]}});
"""
            result = sp.run(["docker", "--host", f"unix://{engine}", "exec", "-i", store,
                             "mongosh", "--quiet", "--norc", "--file", "/dev/stdin"],
                            input=setup, text=True, capture_output=True, timeout=60)
            assert result.returncode == 0, "Could not prepare disposable application access"
            plan = agent.call("plan")
            for name in ("db", "cache", "jobs"):
                placement = next(p for p in plan["placements"] if p["service"] == "shop." + name)
                assert placement["action"] == "reuse" and placement["additional_mib"] == 0
            job = agent.call("start", plan_id=plan["plan_id"], request_id=fresh())
            status = agent.poll(job)
            assert status["state"] == "ready" and status["urls"] == [row(shop)["url"]]
            assert agent.call("release", request_id=fresh(), lease_id=job["lease_id"])["released"]
            check_output(added, status)
        finally:
            agent.close()
        reader = key(shop, "reader")
        same_servers()
        secondary = scoped(shop, first=True)
        assert secondary != primary
        scoped(owner)
        # Both tenants can use the same logical queue and channel. Include a
        # negative control that demonstrates why unprefixed Pub/Sub is unsafe.
        docker("exec", key(shop, "web"), "python", "-c", """
import socket, sys
first, second = sys.argv[1:]
def client():
    return socket.create_connection(("cache", 6379), 5).makefile("rwb", buffering=0)
def command(stream, line):
    stream.write(line.encode() + bytes([13,10]))
    def read():
        data = stream.readline().strip()
        if data.startswith(b"*"):
            return [read() for _ in range(int(data[1:]))]
        if data.startswith(b"$"):
            return stream.readline().strip() if data != b"$-1" else None
        return data
    return read()
sender = client()
for name in (first, second):
    assert command(sender,"RPUSH "+name+":queue "+name) == b":1"
for name in (second, first):
    assert command(sender,"LPOP "+name+":queue") == name.encode()
listener = client()
assert command(listener,"SUBSCRIBE "+first+":events")[0] == b"subscribe"
assert command(sender,"PUBLISH "+second+":events sample") == b":0"
assert command(sender,"PUBLISH "+first+":events sample") == b":1"
raw = client()
assert command(raw, "SUBSCRIBE events")[0] == b"subscribe"
assert command(sender, "PUBLISH events foreign") == b":1"
""", primary, secondary)
        print("Redis queues and channels separated. Unprefixed negative control crossed tenants.", flush=True)
        query(reader, "own.records.insertOne({_id:1})", True)
        check = "if (!own.records.findOne({_id:1})) quit(1)"
        bridge("--sleep", owner)
        query(reader, check, True)
        start(owner, browser=True)
        same_servers()
        bridge("--sleep", owner)
        query(reader, check, True)
        bridge("--sleep", shop)
        print("Access scoped to one database and survived owner sleep", flush=True)
        bridge("--quit")
        manager.wait(90)
        manager = daemon()
        start(shop)
        same_servers()
        query(reader, check, True)
        scoped(shop)
        # Acquire the owner through MCP after cold and sleeping browser
        # starts. Desktop Start against this same worktree must reuse it.
        client = Client({"command": str(exe), "args": ["--client", "codex"]}, str(owner), "owner")
        try:
            inspected = client.call("inspect")
            plan = client.call("plan")
            request = dict(plan_id=plan["plan_id"], request_id=fresh())
            job = client.call("start", **request)
            assert client.call("start", **request) == job
            current = client.poll(job)
            assert current["state"] == "ready" and current["urls"] == [row(owner)["url"]]
            logs = client.call("logs", service="library.web", lines=10)
            check_output(inspected, plan, current, logs, bridge("--list"))
            assert client.call("release", request_id=fresh(), lease_id=job["lease_id"])["released"]
        finally:
            client.close()
        bridge("--sleep", owner)
        start(owner)
        print("Browser, MCP and desktop started the same address. Sentinel checks passed.", flush=True)
        scoped(owner)
        same_servers()
        query(store, "if(db.getSiblingDB('fixed').records.countDocuments({})!==1) quit(1)")
        print("Consumer woke all three original servers first and both kept their records", flush=True)
        # A project cannot disappear while its servers are still owned by
        # that project. Promotion changes ownership without changing IDs.
        source = row(owner)
        refused = sp.run([exe, "--remove-project", source["id"], source["family"]["revision"],
                          "--confirmed-in-desktop"], capture_output=True)
        assert refused.returncode or json.loads(refused.stdout)["ok"] is False
        for name in ("store", "cache", "jobs"):
            settings = row(owner)["service_settings"]
            assert bridge("--service-setting", owner, settings["revision"], name, "machine", "promote")["saved"]
        assert len(bridge("--list")["machine_services"]) == 3
        check_output(bridge("--list"))
        same_servers()
        source = row(owner)
        assert bridge("--remove-project", source["id"], source["family"]["revision"],
                      "--confirmed-in-desktop")["removed"] == 1
        assert len(bridge("--list")["projects"]) == 1
        query(reader, check, True)
        same_servers()
        unavailable = root / "disconnected"
        owner.rename(unavailable)
        bridge("--sleep", shop)
        bridge("--quit")
        manager.wait(90)
        # The three promoted providers belong to the disk, not its CPU or
        # memory limits. Resize while the source checkout is unavailable.
        bridge("--limits", "4", "2048", "5120", "3")
        manager = daemon()
        start(shop)
        same_servers()
        assert docker("info", "-f", "{{.NCPU}}") == "3"
        assert json.loads((state / "engine/config.json").read_text())["memory"] == "5120M"
        query(reader, check, True)
        scoped(shop)
        unavailable.rename(owner)
        bridge("--save-project", owner, bridge("--discover-project", owner)["approval"])
        start(owner)
        same_servers()
        scoped(owner)
        query(store, "if(!db.getSiblingDB('fixed').records.findOne({_id:1})) quit(1)")
        print("Three independent providers survived project removal, offline source, cold restart and re-add", flush=True)
        bridge("--sleep", shop)
        borrower = row(shop)
        bridge("--remove-project", borrower["id"], borrower["family"]["revision"], "--confirmed-in-desktop")
        for _ in range(60):
            if not any(p["root"] == str(shop) for p in bridge("--list")["projects"]):
                break
            time.sleep(0.5)
        else:
            raise AssertionError("Consumer did not retire")
        same_servers()
        query(store, "if(!db.getSiblingDB('fixed').records.findOne({_id:1})) quit(1)")
        print("Retiring the borrower preserved the running owner", flush=True)
        passed = True
    finally:
        if manager.poll() is None:
            try:
                if not review_only:
                    for path in [shop, owner]:
                        if any(p["root"] == str(path) and p["state"] == "ready"
                               for p in bridge("--list")["projects"]):
                            bridge("--sleep", path)
            finally:
                bridge("--quit")
                manager.wait(90)
        if passed and not engine.exists():
            shutil.rmtree(root)
        else:
            print("Kept test directory", root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--review-only", action="store_true", help="Check enrollment without a VM")
    parser.add_argument("--with-worker", action="store_true", help="Exercise real Temporal workers and schedules (requires Go)")
    options = parser.parse_args()
    run(options.review_only, options.with_worker)
