"""Exercise an isolated Cradle manager and Lighter VM. No client config changes.

Run after tools/build-mac.sh. Uses a pre-trusted local mkcert authority and two
synthetic desktop grants. Optional --crash kills only this test's own manager.
"""

import argparse
import csv
import statistics
import concurrent.futures
import json
from pathlib import Path
import runpy
import secrets
import shutil
import subprocess as sp
import tempfile
import time

client_lib = runpy.run_path(str(Path(__file__).with_name("test-clients.py")))
Client, fresh = client_lib["Client"], client_lib["fresh"]
NODE = "node@sha256:deb5d6677935319519001805859a80efb24b45a7e9e291f574809f3b938eba6f"


def fixture(path):
    path.mkdir()
    sp.run(["/usr/bin/git", "init", "-q", "-b", "main", str(path)], check=True)
    # The web response proves which checkout answered and which renderer it used.
    shared = """globalThis.fixed=Buffer.alloc(64*1024*1024,7);const http=require('node:http');http.createServer((q,s)=>s.end(require('node:os').hostname())).listen(3000)"""
    web = """const http=require('node:http');http.createServer(async(q,s)=>{
    try {s.end('LABEL/'+await (await fetch('http://pdf:3000')).text())}
    catch {s.statusCode=503;s.end()}}).listen(3000)""".replace("LABEL", path.name)
    (path / "compose.yaml").write_text(
        json.dumps(
            {
                "services": {
                    "web": {
                        "image": NODE,
                        "depends_on": ["pdf"],
                        "command": ["node", "-e", web],
                        "ports": ["3000:3000"],
                    },
                    "pdf": {"image": NODE, "command": ["node", "-e", shared]},
                }
            }
        )
    )
    (path / "cradle.toml").write_text(f"""version = 1
project = "{path.name}"
entrypoints = ["web"]
compose = ["compose.yaml"]
[services.pdf]
scope = "machine"
provider = "pdf-v1"
state = "stateless"
estimate_mib = 128
""")


def probe(url, method="GET", headers=()):
    return sp.check_output(
        [
            "/usr/bin/curl",
            "-q",
            "-sS",
            "--noproxy",
            "*",
            "--max-time",
            "6",
            "-X",
            method,
            *(arg for header in headers for arg in ("-H", header)),
            "-w",
            " %{http_code}",
            url,
        ],
        text=True,
    ).rsplit(" ", 1)


def run(args):
    root = Path(tempfile.mkdtemp(prefix="cradle-check-", dir="/private/tmp"))
    print("Private test directory", root)
    exe = root / "devstack-mcp"
    shutil.copy2(args.binary, exe)
    state = root / "state"
    (state / "cache").mkdir(parents=True)
    cache = args.binary.parent / "state/cache/lighter.tgz"
    if cache.is_file():
        shutil.copyfile(cache, state / "cache/lighter.tgz")
    for who in ("codex", "claude"):
        (state / (who + ".grant")).touch(mode=0o600, exist_ok=False)
        (state / (who + ".grant")).write_text("grant_" + secrets.token_hex(24))
    daemon = sp.Popen([exe, "--daemon"])
    clients, leases = [], {}
    success = False
    paths = [root / name for name in ["ledger", "letters", "invoices"]]

    def bridge(*argv):
        reply = json.loads(sp.check_output([exe, *argv], text=True))
        assert reply.get("ok", True), reply.get("error")
        return reply.get("data", reply)

    def inventory():
        return bridge("--list", "--resources")["resources"]["services"]

    def wait_for_socket():
        for _ in range(200):
            if (state / "cradle.sock").exists() and daemon.poll() is None:
                return
            time.sleep(0.05)
        raise RuntimeError("No test manager")

    try:
        wait_for_socket()
        for i, path in enumerate(paths):
            fixture(path)
            view = bridge("--discover", path)
            assert view["compose"]
            bridge("--approve", path, view["approval"])
            client = ("codex", "claude", "codex")[i]
            c = Client(
                {"command": str(exe), "args": ["--client", client]}, str(path), client
            )
            clients.append(c)
            assert c.call("inspect")["policy"] == "approved"
        plans, urls = [], []
        for i, c in enumerate(clients):
            if i == 0:
                stale = c.call("plan")
                src = paths[i] / "compose.yaml"
                original = src.read_text()
                src.write_text(original + "\n")
                c.call(
                    "start",
                    plan_id=stale["plan_id"],
                    request_id=fresh(),
                    denied="APPROVAL_REQUIRED",
                )
                src.write_text(original)
            plan = c.call("plan", private_services=["invoices.pdf"] if i == 2 else [])
            assert not plan["blockers"], plan["blockers"]
            assert plan["additional_mib"] == [384, 256, 384][i]
            params = dict(plan_id=plan["plan_id"], request_id=fresh())
            if i == 0:

                def join(index):
                    peer = Client(
                        {"command": str(exe), "args": ["--client", "codex"]},
                        str(paths[0]),
                        "race",
                    )
                    try:
                        return peer.call(
                            "start",
                            **(
                                params
                                if index == 0
                                else dict(params, request_id=fresh())
                            ),
                        )
                    finally:
                        peer.close()

                with concurrent.futures.ThreadPoolExecutor(10) as pool:
                    jobs = list(pool.map(join, range(10)))
                assert len({job["lease_id"] for job in jobs}) == 10
                assert sum(p["leases"] for p in bridge("--list")["projects"]) == 10
                for extra in jobs[1:]:
                    c.call("release", lease_id=extra["lease_id"], request_id=fresh())
                job = jobs[0]
                print("Ten concurrent starts accepted, nine released during launch")
            else:
                job = c.call("start", **params)
            plans.append((params, job))
            leases[i] = job["lease_id"]
            assert c.call("start", **params) == job
            urls.append(c.poll(job)["urls"][0])
            c.poll(
                c.call(
                    "check",
                    lease_id=leases[i],
                    check=paths[i].name + ".smoke",
                    request_id=fresh(),
                )
            )
        assert len({url.split(".localhost", 1)[1] for url in urls}) == 1
        assert len(inventory()) == 5
        replies = [probe(url) for url in urls]
        assert all(
            code == "200" and text.startswith(path.name + "/")
            for (text, code), path in zip(replies, paths)
        )
        a, b, c = [r[0].split("/", 1)[1] for r in replies]
        assert a == b and a != c
        print(
            "Three routes, same listener, one shared renderer and one private override verified"
        )
        bridge("--pin", paths[0])
        clients[1].call("handoff", lease_id=leases[1], request_id=fresh())
        if args.crash:
            daemon.kill()
            daemon.wait()
            daemon = sp.Popen([exe, "--daemon"])
            time.sleep(0.4)
            wait_for_socket()
            rows = bridge("--list")["projects"]
            assert all(p["leases"] == 1 and p["state"] == "ready" for p in rows)
            assert (
                sum(bool(p.get("review_until")) for p in rows) == 1
                and sum(p["pinned"] for p in rows) == 1
            )
            for client, (params, job), url, old in zip(clients, plans, urls, replies):
                assert client.call("start", **params) == job
                assert client.poll(job)["urls"] == [url] and probe(url) == old
            print(
                "SIGKILL recovery preserved all five instances, routes, leases, receipts, pin and review"
            )
        for i, c in enumerate(clients):
            c.call("release", lease_id=leases[i], request_id=fresh())
            del leases[i]
        bridge("--end-review", paths[1])
        bridge("--sleep", paths[1])
        assert len(inventory()) == 4 and probe(urls[0]) == replies[0]
        # A tab left open may retry its socket, fetch data and reload itself.
        # Check the actual HTTPS gateway before deliberately waking the page.
        origin = urls[1].rstrip("/")
        page = origin + "/orders?page=2"
        reconnect = ("Connection: Upgrade", "Upgrade: websocket", f"Origin: {origin}")
        reload_headers = (
            "Sec-Fetch-Mode: navigate",
            "Sec-Fetch-Dest: document",
            "Sec-Fetch-Site: same-origin",
            f"Referer: {page}",
        )
        assert probe(urls[1], "POST")[1] == "503"
        for headers in (
            reconnect,
            ("Sec-Fetch-Mode: cors",),
            ("Sec-Purpose: prefetch",),
        ):
            body, code = probe(page, headers=headers)
            assert code == "503" and body == "Environment is asleep"
        body, code = probe(page, headers=reload_headers)
        assert code == "503" and "Wake it" in body
        assert clients[1].call("status")["state"] == "sleeping"
        assert len(inventory()) == 4
        clicked = (*reload_headers, "Sec-Fetch-User: ?1")
        with concurrent.futures.ThreadPoolExecutor(2) as pool:
            opens = list(pool.map(lambda _: probe(page, headers=clicked), range(2)))
        assert all(code in ("503", "200") for _, code in opens)
        assert any(
            code == "503" and "starting your environment" in body for body, code in opens
        )
        for _ in range(100):
            if clients[1].call("status")["state"] == "ready":
                break
            time.sleep(0.5)
        assert probe(urls[1]) == replies[1] and len(inventory()) == 5
        # Remove only our own disposable leaf. Repair must issue a fresh
        # identity and replace it on the existing listener without URL drift.
        name = next(
            r["host"]
            for r in bridge("--list")["projects"]
            if r["root"] == str(paths[1])
        )
        cert = state / "tls" / name / "cert.pem"
        before = cert.read_bytes()
        cert.unlink()
        bridge("--repair", paths[1])
        assert cert.read_bytes() != before and probe(urls[1]) == replies[1]
        bridge("--review", paths[1])
        bridge("--end-review", paths[1])
        bridge("--check", paths[1], "letters.smoke")
        for _ in range(50):
            row = next(
                p for p in bridge("--list")["projects"] if p["root"] == str(paths[1])
            )
            if not row["job"]:
                break
            time.sleep(0.25)
        assert "verified HTTPS" in row["latest_event"]
        print(
            "Sleep, blocked background requests, deliberate wake and trusted repair passed"
        )
        if args.compare:
            bridge("--unpin", paths[0])
            with args.compare.open("x", newline="") as out:
                writer = csv.writer(out, lineterminator="\n")
                writer.writerow(
                    [
                        "mode",
                        "stage",
                        "elapsed_seconds",
                        "containers",
                        "macos_mib",
                        "container_mib",
                    ]
                )
                for split in (True, False):
                    for path in reversed(paths):
                        bridge("--sleep", path)
                    # Reset the VM between arms, including shared providers
                    # retained for the five-minute final-consumer grace.
                    bridge("--quit")
                    daemon.wait(30)
                    assert not (state / "engine/docker.sock").exists()
                    daemon = sp.Popen([exe, "--daemon"])
                    wait_for_socket()
                    mode = "private" if split else "shared"
                    start = time.monotonic()

                    def measure(stage):
                        view = bridge("--list", "--resources")["resources"]
                        assert view and not view["excluded"] and view["host_bytes"]
                        row = [
                            mode,
                            stage,
                            round(time.monotonic() - start, 2),
                            len(view["services"]),
                            round(view["host_bytes"] / 2**20, 2),
                            round(view["container_bytes"] / 2**20, 2),
                        ]
                        writer.writerow(row)
                        out.flush()
                        return row

                    for i, client in enumerate(clients):
                        plan = client.call(
                            "plan",
                            private_services=[paths[i].name + ".pdf"] if split else [],
                        )
                        assert not plan["blockers"]
                        job = client.call(
                            "start", plan_id=plan["plan_id"], request_id=fresh()
                        )
                        leases[i] = job["lease_id"]
                        assert client.poll(job)["urls"] == [urls[i]]
                        measure("after-start")
                    print(mode, "ready after", round(time.monotonic() - start, 2), "s")
                    samples = []
                    steady = time.monotonic()
                    for tick in range(31):
                        time.sleep(max(0, steady + tick - time.monotonic()))
                        replies = [probe(url) for url in urls]
                        assert all(
                            code == "200" and text.startswith(path.name + "/")
                            for (text, code), path in zip(replies, paths)
                        )
                        assert len({r[0].split("/", 1)[1] for r in replies}) == (
                            3 if split else 1
                        )
                        row = measure("steady")
                        assert row[3] == (6 if split else 4)
                        samples.append(row)
                    print(
                        mode,
                        "median MiB over final 15 samples",
                        *[
                            statistics.median(r[k] for r in samples[-15:])
                            for k in [4, 5]
                        ],
                    )
                    for i, client in enumerate(clients):
                        client.call("release", lease_id=leases[i], request_id=fresh())
                        del leases[i]
        success = True
    finally:
        for i, c in enumerate(clients):
            try:
                if i in leases:
                    c.call("release", lease_id=leases[i], request_id=fresh())
                bridge("--unpin", paths[i])
                bridge("--end-review", paths[i])
                bridge("--sleep", paths[i])
            except Exception as exc:
                print("Inspect unfinished test checkout", paths[i], exc)
            c.close()
        if daemon.poll() is None:
            bridge("--quit")
            daemon.wait(15)
        if not (state / "engine/docker.sock").exists() and success:
            shutil.rmtree(root)
        else:
            print("Retained private test state for inspection", root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--binary", type=Path, default=Path("dist/devstack-mcp").resolve()
    )
    parser.add_argument("--crash", action="store_true")
    parser.add_argument(
        "--compare",
        type=Path,
        help="Record separate warm-image launches of three private versus one shared renderer",
    )
    run(parser.parse_args())
