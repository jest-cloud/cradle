"""E02/E07/E10. Exercise Compose start recovery and admission in a disposable manager.

Run with tools/requirements.txt, a built devstack-mcp, dmx prerequisites
and existing trusted HTTPS. No host enrollments, grants or Docker contexts.
"""

import dmx_test
import argparse
import functools
import json
import os
import runpy
import secrets
import shutil
import signal
import subprocess as sp
import tempfile
import time
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
compose = runpy.run_path(str(ROOT / "tools/test-compose.py"))
Client, fresh = compose["Client"], compose["fresh"]


def watch_pressure(seconds, host, client, bridge, check_live):
    """Compare real macOS readings around decisions in a disposable manager."""
    levels = []
    deadline = time.monotonic() + seconds
    while True:
        before = host()["pressure"]
        plan = client.call("plan", private_services=["letters.pdf"])
        after = host()["pressure"]
        assert 0 < plan["additional_mib"] <= 384
        if before == after:
            blockers = plan["blockers"]
            if after == 4:
                assert len(blockers) == 1 and blockers[0]["code"] == "CAPACITY"
                assert "critical memory pressure" in blockers[0]["message"]
            else:
                assert not blockers, blockers
            if not levels or levels[-1] != after:
                levels.append(after)
            print("Pressure", after, "plan", "deny" if blockers else "allow")
        else:
            print("Pressure changed during planning", before, after)

        # A budget below the estimate adds a note. Only real pressure refuses.
        bridge("--limits", "4", "256")
        try:
            before = host()["pressure"]
            tight = client.call("plan", private_services=["letters.pdf"])
            after = host()["pressure"]
            assert any("Memory may be tight" in w for w in tight["warnings"]), tight
            if before == after:
                assert bool(tight["blockers"]) == (after == 4), tight
            check_live()
        finally:
            bridge("--limits", "4", "5120")
        if time.monotonic() >= deadline:
            assert levels, "No stable pressure observations"
            assert host()["pressure"] != 4, "Critical pressure persists. Skip launch."
            print("Observed plan pressure levels", levels)
            return plan
        time.sleep(min(5, max(0, deadline - time.monotonic())))


def observe_idle_tick(rows, path, url, renderer):
    # The route sees a normal request immediately. Its five-second monitor
    # persists last_activity at the next tick. Observe that transition while
    # pinned so we can release the pin between ticks after the real timeout.
    previous = rows()[path]["last_activity"]
    time.sleep(1.1)
    lower = time.monotonic()
    reply = compose["probe"](url)
    assert reply == ["invoices/" + renderer, "200"]
    deadline = lower + 8
    while time.monotonic() < deadline:
        started = time.monotonic()
        row = rows()[path]
        if row["last_activity"] != previous:
            upper = time.monotonic()
            assert upper - lower < 1.5, "Could not establish monitor timing"
            idle_at = datetime.fromisoformat(row["idle_at"]).timestamp()
            assert (
                idle_at - datetime.fromisoformat(row["last_activity"]).timestamp()
                == 900
            )
            return lower, upper, idle_at
        lower = started
        time.sleep(0.1)
    raise TimeoutError("The monitor did not persist the last HTTPS request")


def check_reclaim_host(root, host, *, starting=False):
    # Leave 3 GiB for the small Compose VM above the 10 GiB runtime floor.
    minimum = 13 if starting else 10
    free = shutil.disk_usage(root).free / 1024**3
    if free < minimum:
        raise RuntimeError(
            f"Only {free:.2f} GiB free. Reclamation needs {minimum} GiB."
        )
    pressure = host()["pressure"]
    if pressure not in (1, 2):
        raise RuntimeError(f"Unsafe macOS pressure level {pressure}. Stopping test.")
    if starting:
        print(
            f"Reclamation preflight passed with {free:.2f} GiB free and pressure {pressure}."
        )
    return free, pressure


def reclaim_idle(
    client, idle, bridge, rows, inventory, check_live, renew, renderer, check_host
):
    path = Path(idle.worktree)
    shared = idle.call("plan")
    assert not shared["blockers"] and 0 < shared["additional_mib"] <= 256
    check_host()
    job = idle.call("start", plan_id=shared["plan_id"], request_id=fresh())
    url = idle.poll(job)["urls"][0]
    check_host()
    assert url.startswith("https://")
    bridge("--pin", path)
    idle.call("release", lease_id=job["lease_id"], request_id=fresh())
    ids = inventory()
    assert len(ids) == 3
    lower, upper, idle_at = observe_idle_tick(rows, path, url, renderer)
    print(
        f"Observed the idle monitor within {upper - lower:.2f} seconds. "
        "Waiting 15 real minutes with only a pin on the idle environment.",
        flush=True,
    )
    samples = []
    for elapsed in (300, 600, 901):
        while True:
            samples.append(check_host())
            remaining = upper + elapsed - time.monotonic()
            if remaining <= 0:
                break
            time.sleep(min(5, remaining))
        renew()
        check_live(joined=True)
        row = rows()[path]
        assert row["state"] == "ready" and row["pinned"] and row["url"] == url
        assert not row["leases"] and not row.get("review_until")
        assert datetime.fromisoformat(row["idle_at"]).timestamp() == idle_at
        print("Protected peer verified after", elapsed, "seconds", flush=True)
    free, levels = zip(*samples)
    print(
        f"During idle wait, {len(samples)} readings showed at least "
        f"{min(free):.2f} GiB free and pressure levels {sorted(set(levels))}."
    )
    assert time.time() >= idle_at

    # Two environments are active and neither may stop yet.
    bridge("--limits", "2", "5120")
    try:
        full = "The limit of 2 active environments was reached."
        plan = client.call("plan", private_services=["letters.pdf"])
        assert full in plan["blockers"][0]["message"], plan
        client.call(
            "start", plan_id=plan["plan_id"], request_id=fresh(), denied="CAPACITY"
        )
        check_live(joined=True)
        assert inventory() == ids and rows()[path]["state"] == "ready"

        # Keep the entire unpin/plan/start exchange between monitor ticks.
        # Fail an ambiguous run instead of counting automatic sleep as a pass.
        time.sleep((upper + 0.6 - time.monotonic()) % 5)
        started = time.monotonic()
        next_tick = started + 5 - (started - lower) % 5
        assert 2.5 < next_tick - started < 4.5, "Missed the gap between ticks"
        bridge("--unpin", path)
        plan = client.call("plan", private_services=["letters.pdf"])
        assert not plan["blockers"], plan
        summary = bridge("--summary")["projects"]
        row = next(r for r in summary if r["id"] == job["environment_id"])
        assert row["state"] == "ready" and not row["held"] and not row["requests"]
        other = client.call("start", plan_id=plan["plan_id"], request_id=fresh())
        finished = time.monotonic()
        assert finished < next_tick, "Automatic sleep could have intervened"
        print(
            f"Unpin, plan and start took {finished - started:.2f} seconds, "
            f"finishing {next_tick - finished:.2f} seconds before the next tick."
        )
        row = rows()[path]
        assert row["state"] == "sleeping" and not row["held"]
        print(
            "Reclaimed only the idle environment. Protected services and holds intact."
        )
    finally:
        bridge("--limits", "4", "5120")
    return other


def run(
    binary,
    cache,
    capacity=False,
    cancellation=False,
    pressure_seconds=None,
    reclaim=False,
    engine_loss=False,
    leftovers=False,
):
    cli = next(
        p
        for p in ("/opt/homebrew/bin/docker", "/usr/local/bin/docker")
        if Path(p).is_file()
    )
    root = Path(tempfile.mkdtemp(prefix="cradle-start-", dir="/private/tmp"))
    print("Disposable manager", root, flush=True)
    exe = root / "devstack-mcp"
    shutil.copy2(binary, exe)
    (root / ".cradle-worktree").touch()
    state = root / "state"
    state.mkdir(mode=0o700)
    if cache.is_file():
        (state / "cache").mkdir()
        dmx_test.cache_runtime(cache, state)
    (state / "codex.grant").touch(mode=0o600, exist_ok=False)
    (state / "codex.grant").write_text("grant_" + secrets.token_hex(24))
    live, joining = root / "ledger", root / "letters"
    for path in (live, joining):
        compose["fixture"](path)
    # Keep the next Docker create out of flight when killing the manager.
    # The normal Compose health dependency waits for a file inside stage1.
    # Only the successful retry signals readiness.
    manifest = joining / "compose.yaml"
    doc = json.loads(manifest.read_text())
    services = doc["services"]
    for name in ("stage1", "stage2", "stage3"):
        services[name] = {
            "image": compose["NODE"],
            "depends_on": ["pdf"],
            "command": ["node", "-e", "setInterval(()=>{},10000)"],
        }
        services["web"]["depends_on"].append(name)
    # Files outlive sleep, so every boot has to begin unready.
    services["stage1"]["command"][2] = (
        "require('fs').rmSync('/tmp/ready',{force:true});setInterval(()=>{},10000)"
    )
    services["stage1"]["healthcheck"] = {
        "test": ["CMD", "node", "-e", "require('fs').accessSync('/tmp/ready')"],
        "interval": "1s",
        "retries": 30 if cancellation else 10,
    }
    for name in ("stage2", "stage3"):
        services[name]["depends_on"] = {"stage1": {"condition": "service_healthy"}}
    if not (capacity or pressure_seconds or reclaim or leftovers):
        manifest.write_text(json.dumps(doc))
    daemon = None
    clients = []
    engine = state / "engine"
    socket = engine / "docker.sock"

    def launch():
        nonlocal daemon
        assert daemon is None or daemon.poll() is not None
        sock = state / "cradle.sock"
        sock.unlink(missing_ok=True)
        daemon = sp.Popen([exe, "--daemon"], cwd=root)
        for _ in range(200):
            assert daemon.poll() is None
            if sock.is_socket():
                return
            time.sleep(0.05)
        raise TimeoutError("No fixture manager")

    def crash():
        assert daemon.poll() is None
        daemon.kill()
        daemon.wait(10)

    def bridge(*args):
        assert daemon.poll() is None
        reply = json.loads(sp.check_output([exe, *args], cwd=root))
        assert reply.get("ok", True), reply
        return reply.get("data", reply)

    def rows():
        return {Path(row["root"]): row for row in bridge("--list")["projects"]}

    def docker(*args):
        assert socket.is_socket() and not socket.is_symlink()
        return sp.check_output(
            [cli, "--host", "unix://" + str(socket), *args],
            env={
                "HOME": str(root),
                "DOCKER_CONFIG": str(root / "docker"),
                "PATH": "/usr/bin:/bin",
            },
            cwd=root,
            text=True,
            timeout=30,
            stderr=sp.PIPE,
        ).strip()

    def inventory():
        return set(docker("ps", "-aq", "--no-trunc").splitlines())

    def asleep():
        # A sleeping environment keeps its stopped private containers.
        return set(
            docker(
                "ps",
                "-aq",
                "--no-trunc",
                "--filter",
                "status=exited",
                "--filter",
                "label=cradle.kept",
            ).splitlines()
        )

    def awake():
        return inventory() - asleep()

    def endpoints(network):
        return set(json.loads(docker("network", "inspect", network))[0]["Containers"])

    def wait_for_service(name):
        until = time.monotonic() + 75
        ready = False
        while time.monotonic() < until:
            if socket.is_socket():
                try:
                    running = docker("ps", "-q", "--filter", "name=" + name)
                except sp.CalledProcessError:
                    # dmx creates the Unix socket while Docker is booting.
                    if ready:
                        raise
                    time.sleep(0.2)
                    continue
                ready = True
                if running:
                    return
            time.sleep(0.05)
        raise TimeoutError("Did not observe partial provisioning")

    def enroll(path):
        bridge("--approve", path, bridge("--discover", path)["approval"])
        client = Client(
            {"command": str(exe), "args": ["--client", "codex"]},
            str(path),
            path.name,
        )
        clients.append(client)
        return client

    def kill_engine():
        # Like a crash or a power cut. The sockets stay behind.
        pid = dmx_test.daemon_pid(engine)
        os.kill(pid, signal.SIGKILL)
        assert socket.is_socket()
        return pid

    def settle(done, label):
        # The manager replaces itself during recovery, so a call can miss it.
        until = time.monotonic() + 40
        while time.monotonic() < until:
            try:
                current = rows()
                if done(current):
                    return current
            except sp.CalledProcessError:
                pass
            time.sleep(0.3)
        events = {path.name: (r["state"], r.get("events", [])[:4]) for path, r in current.items()}
        raise TimeoutError(f"{label}: {events}")

    def interrupted_starts(a, b):
        network = rows()[joining]["id"]
        stage = network + "-stage1"

        def networks():
            return docker("network", "ls", "--format", "{{.Name}}").splitlines()

        def undone(current):
            row = current[joining]
            return "Rolled back" in row["latest_event"] and not row["held"]

        # Nothing else was using the engine. Both processes end, as in a reboot.
        bridge("--start", joining)
        wait_for_service(stage)
        crash()
        kill_engine()
        launch()
        assert undone(rows()) and rows()[joining]["state"] == "sleeping"
        assert not socket.exists(), "An engine with nothing to run stayed on"
        print("An unfinished start alone in a dead engine was undone")

        first = a.call("start", plan_id=a.call("plan")["plan_id"], request_id=fresh())
        url = a.poll(first)["urls"][0]
        response = compose["probe"](url)
        bridge("--pin", live)
        a.call("release", lease_id=first["lease_id"], request_id=fresh())
        original = awake()
        assert len(original) == 2
        for ends in ("both", "engine"):
            bridge("--start", joining)
            wait_for_service(stage)
            assert len(endpoints(network) & original) == 1, "No shared service borrowed"
            if ends == "both":
                crash()
            old = kill_engine()
            if ends == "both":
                launch()
            after = settle(
                lambda now: now[live]["state"] == "ready"
                and "Rolled back" in now[joining]["latest_event"]
                and dmx_test.daemon_pid(engine) != old,
                ends,
            )
            assert after[live]["url"] == url and after[live]["pinned"]
            assert compose["probe"](url) == response
            assert awake() == original and network not in networks()
            if after[joining]["pinned"]:
                bridge("--unpin", joining)
            print(f"Lost {ends} during a start. The other environment came back")

        plan = b.call("plan")
        assert not plan["blockers"], plan["blockers"]
        job = b.call("start", plan_id=plan["plan_id"], request_id=fresh())
        wait_for_service(stage)
        write = "require('fs').writeFileSync('/tmp/ready', '')"
        docker("exec", stage, "node", "-e", write)
        peer = b.poll(job)["urls"][0]
        assert compose["probe"](peer)[1] == "200" and compose["probe"](url) == response
        b.call("release", lease_id=job["lease_id"], request_id=fresh())
        bridge("--sleep", joining)
        bridge("--unpin", live)
        bridge("--sleep", live)
        bridge("--quit")
        daemon.wait(30)
        assert not socket.exists()
        print("The interrupted environment then started normally")

    def abandoned_creates(a, b):
        def states():
            rows = docker("ps", "-a", "--format", "{{.Names}} {{.State}}").splitlines()
            return dict(row.split() for row in rows)

        def start(client):
            job = client.call(
                "start", plan_id=client.call("plan")["plan_id"], request_id=fresh()
            )
            url = client.poll(job)["urls"][0]
            assert compose["probe"](url)[1] == "200"
            client.call("release", lease_id=job["lease_id"], request_id=fresh())
            return url

        url = start(a)
        bridge("--pin", live)
        original = awake()
        # Docker fills a new volume from its image before a create answers.
        files = "mkdir /fill && cd /fill && seq 60000 | xargs touch"
        docker("run", "--name", "seed", compose["NODE"], "sh", "-c", files)
        docker("commit", "seed", "seeded")
        docker("rm", "seed")

        def shut_down():
            # A shared service would keep the engine on for five minutes.
            bridge("--quit")
            daemon.wait(30)
            assert not socket.exists()

        def abandon(name):
            """Stop waiting for a create, as Cradle does after its time limit."""
            args = [
                *(cli, "--host", "unix://" + str(socket), "create", "--name", name),
                *("--label", "cradle.provision=resource_" + secrets.token_hex(16)),
                *("--mount", f"type=volume,source=fill-{secrets.token_hex(4)},target=/fill"),
                *("seeded", "true"),
            ]
            waiting = sp.Popen(args, env={"HOME": str(root), "PATH": "/usr/bin:/bin"})
            time.sleep(0.4)
            assert waiting.poll() is None, "Docker answered before the client gave up"
            waiting.kill()
            waiting.wait()
            until = time.monotonic() + 60
            while states().get(name) != "created":
                assert time.monotonic() < until, "Docker dropped the unfinished create"
                time.sleep(0.2)

        abandon("unclaimed")
        crash()
        launch()
        current = settle(lambda now: now[live]["state"] == "ready", "manager restart")
        assert current[live]["url"] == url and awake() == original
        print("A restarted manager removed the leftover and kept the environment")

        name = rows()[joining]["id"] + "-web"
        abandon(name)
        start(b)
        assert states()[name] == "running" and original < awake()
        bridge("--sleep", joining)
        print("A start replaced a leftover that had its name")

        abandon("unclaimed")
        bridge("--unpin", live)
        bridge("--sleep", live)
        shut_down()
        launch()
        assert start(a) == url and "unclaimed" not in states()
        print("The engine booted with a leftover on its disk")

        # Cradle did not make this one, so it must stay.
        docker("create", "--name", "unknown", compose["NODE"], "true")
        start(b)
        assert states()["unknown"] == "created"
        for path in (joining, live):
            bridge("--sleep", path)
        shut_down()
        launch()
        try:
            start(a)
        except Exception as error:
            assert "can't match to an environment" in str(error), error
        else:
            raise AssertionError("Started beside an unknown container")
        shut_down()
        print("An unknown container was kept, and the start explained why it stopped")

    try:
        if engine_loss:
            # A call during recovery must not start a second manager.
            os.environ["CRADLE_RUNNING_ONLY"] = "1"
        launch()
        a, b = enroll(live), enroll(joining)
        if engine_loss:
            interrupted_starts(a, b)
            return
        if leftovers:
            abandoned_creates(a, b)
            return
        if pressure_seconds or reclaim:
            host = runpy.run_path(str(ROOT / "tools/test-catalog-memory.py"))["host"]
            assert cache.is_file(), "Use the local dmx cache"
        if reclaim:
            check_host = functools.partial(check_reclaim_host, root, host)
            check_host(starting=True)
        if pressure_seconds:
            assert shutil.disk_usage(root).free >= 16 * 1024**3
            assert host()["pressure"] != 4, "Critical macOS pressure. Skip launch."
        first = a.call("start", plan_id=a.call("plan")["plan_id"], request_id=fresh())
        url = a.poll(first)["urls"][0]
        if reclaim:
            check_host()
        response = compose["probe"](url)
        bridge("--pin", live)
        a.call("handoff", lease_id=first["lease_id"], request_id=fresh())
        before = rows()
        original = inventory()
        assert len(original) == 2
        if pressure_seconds or reclaim:
            assert url.startswith("https://") and response[1] == "200"
            assert response[0].startswith("ledger/")
            assert before[live]["pinned"] and before[live]["review_until"]
            assert before[live]["leases"] == 1 and len(before[live]["holders"]) == 1

            def starts():
                return docker(
                    "inspect", "-f", "{{.Id}} {{.State.StartedAt}}", *sorted(original)
                )

            initial = starts()

            def check_live(joined=False):
                current = rows()
                row = current[live]
                assert row["state"] == "ready" and row["held"]
                for field in ("url", "holders", "leases", "pinned", "review_until"):
                    assert row[field] == before[live][field], field
                if not joined:
                    assert awake() == original
                    assert (
                        not current[joining]["held"] and not current[joining]["leases"]
                    )
                assert starts() == initial and compose["probe"](url) == response
                return row

            if reclaim:

                def renew():
                    reply = a.call(
                        "renew", lease_id=first["lease_id"], request_id=fresh()
                    )
                    assert reply["lease_id"] == first["lease_id"]
                    before[live]["holders"][0]["until"] = reply["expires_at"]

                idle = root / "invoices"
                compose["fixture"](idle)
                other = reclaim_idle(
                    b,
                    enroll(idle),
                    bridge,
                    rows,
                    inventory,
                    check_live,
                    renew,
                    response[0].split("/")[1],
                    check_host,
                )
                check_host()
            else:
                plan = watch_pressure(pressure_seconds, host, b, bridge, check_live)
                other = b.call("start", plan_id=plan["plan_id"], request_id=fresh())
            peer = b.poll(other)["urls"][0]
            if reclaim:
                check_host()
            body, status = compose["probe"](peer)
            assert peer.startswith("https://") and status == "200"
            assert (
                body.startswith("letters/")
                and body.split("/")[1] != response[0].split("/")[1]
            )
            assert len(awake()) == 4
            check_live(joined=True)
            print(
                "Both HTTPS environments ready."
            )
            b.call("release", lease_id=other["lease_id"], request_id=fresh())
            bridge("--sleep", joining)
            check_live()
            a.call("release", lease_id=first["lease_id"], request_id=fresh())
            bridge("--unpin", live)
            bridge("--end-review", live)
            bridge("--sleep", live)
            bridge("--quit")
            daemon.wait(30)
            assert not socket.exists()
            return
        if capacity:
            # Use the smallest budget. Do not induce critical macOS pressure or
            # change system settings.
            limits = state / "limits.json"
            limits.write_text(json.dumps({"environments": 4, "workload_mib": 256}))
            plan = b.call("plan", private_services=["letters.pdf"])
            assert not plan["blockers"]
            pressure = docker(
                "run",
                "-d",
                "--init",
                "--network",
                "none",
                "--memory",
                "256m",
                "--pids-limit",
                "64",
                "--cap-drop",
                "ALL",
                "--pull",
                "never",
                compose["NODE"],
                "node",
                "-e",
                "globalThis.buffer=Buffer.alloc(128*1024*1024,1);setInterval(()=>{},5000)",
            )
            try:
                time.sleep(2)
                tight = b.call("plan", private_services=["letters.pdf"])
                assert not tight["blockers"], tight
                assert any("Memory may be tight" in w for w in tight["warnings"]), tight
                assert compose["probe"](url) == response and rows()[live]["held"]
                print("Other work in the engine leaves a note, not a refusal.")
            finally:
                docker("stop", pressure)
                docker("rm", pressure)
            other = b.call("start", plan_id=plan["plan_id"], request_id=fresh())
            peer = b.poll(other)["urls"][0]
            expected = compose["probe"](peer)
            assert (
                expected[1] == "200"
                and expected[0].split("/")[1] != response[0].split("/")[1]
            )
            a.call("release", lease_id=first["lease_id"], request_id=fresh())
            bridge("--unpin", live)
            bridge("--end-review", live)
            started = time.monotonic()
            bridge("--sleep", live)
            retained = awake() & original
            assert len(retained) == 1 and len(awake()) == 3
            print(
                "Waiting five real minutes for the shared provider while private peer stays live"
            )
            while time.monotonic() - started < 335:
                assert compose["probe"](peer) == expected
                elapsed = time.monotonic() - started
                if not retained & inventory():
                    assert elapsed >= 299 and len(awake()) == 2, elapsed
                    print(
                        f"Shared provider released after {elapsed:.1f}s. Private peer intact."
                    )
                    break
                time.sleep(5)
            else:
                raise AssertionError("Provider did not expire")
            b.call("release", lease_id=other["lease_id"], request_id=fresh())
            bridge("--sleep", joining)
            bridge("--quit")
            daemon.wait(30)
            assert not socket.exists()
            return
        network = before[joining]["id"]
        if cancellation:

            def reject(job):
                args = [exe, "--cancel-start", network, job, "--confirmed-in-desktop"]
                reply = json.loads(sp.check_output(args, cwd=root))
                assert reply["error"]["code"] == "CONFLICT", reply

            bridge("--start", joining)
            wait_for_service(network + "-stage1")
            creating = rows()[joining]
            job = creating["cancel_start"]
            assert creating["job"] == "start" and creating["leases"] == 0
            partial = inventory()
            assert partial > original and len(partial - original) == 1
            assert len(endpoints(network) & original) == 1
            assert compose["probe"](url) == response
            began = time.monotonic()
            result = bridge("--cancel-start", network, job, "--confirmed-in-desktop")
            assert result == {"state": "stopping", "job_id": job}
            checks = 0
            while time.monotonic() - began < 25:
                assert compose["probe"](url) == response
                checks += 1
                after = rows()
                if after[joining]["state"] == "stopped":
                    break
                assert after[joining]["state"] == "stopping", after[joining]
                time.sleep(0.2)
            else:
                raise AssertionError(
                    "Cancellation did not complete before the health timeout"
                )
            elapsed = time.monotonic() - began
            assert not after[joining]["held"] and not after[joining]["job"]
            assert "Startup cancelled" in after[joining]["latest_event"]
            assert inventory() == original
            assert (
                network
                not in docker("network", "ls", "--format", "{{.Name}}").splitlines()
            )
            for field in ("url", "holders", "pinned", "review_until"):
                assert after[live][field] == before[live][field]
            assert 0 < b.call("plan")["additional_mib"] <= 1024
            print(
                f"Cancelled in {elapsed:.1f}s. {checks} HTTPS peer probes passed. "
                "Original containers, pin, lease and review intact.",
                flush=True,
            )

            # Neither a stale confirmation nor releasing the last lease may
            # cancel a new startup that another caller has joined.
            bridge("--start", joining)
            wait_for_service(network + "-stage1")
            retry = rows()[joining]["cancel_start"]
            assert retry != job
            reject(job)
            claimed = b.call(
                "start", plan_id=b.call("plan")["plan_id"], request_id=fresh()
            )
            b.call("release", lease_id=claimed["lease_id"], request_id=fresh())
            assert not rows()[joining].get("cancel_start")
            reject(retry)
            docker(
                "exec",
                network + "-stage1",
                "node",
                "-e",
                "require('fs').writeFileSync('/tmp/ready', '')",
            )
            second_url = b.poll(claimed)["urls"][0]
            assert (
                compose["probe"](second_url)[0].split("/")[1]
                == response[0].split("/")[1]
            )
            reject(retry)
            bridge("--sleep", joining)
            assert awake() == original and compose["probe"](url) == response
            kept = asleep()
            assert len(kept) == 4
            print(
                "Stale, joined and completed starts refused cancellation. Fresh start succeeded."
            )

            # Attach an unexpected endpoint from this same disposable VM.
            # Verification must fail before even the first private stop.
            bridge("--start", joining)
            wait_for_service(network + "-stage1")
            uncertain = rows()[joining]["cancel_start"]
            partial = inventory()
            extra = (original - endpoints(network)).pop()
            docker("network", "connect", network, extra)
            links = endpoints(network)
            bridge("--cancel-start", network, uncertain, "--confirmed-in-desktop")
            end = time.monotonic() + 25
            while time.monotonic() < end:
                after = rows()
                if after[joining]["state"] == "failed":
                    break
                time.sleep(0.2)
            else:
                raise AssertionError(
                    "Missing recovery hold after ambiguous cancellation"
                )
            assert after[joining]["pinned"] and inventory() == partial
            assert endpoints(network) == links and compose["probe"](url) == response
            docker("network", "disconnect", network, extra)
            daemon.terminate()
            daemon.wait(20)
            assert socket.is_socket(), "Interrupted VM was lost before verification"
            launch()
            after = rows()
            # The rollback puts back the containers that had slept.
            assert awake() == original and asleep() == kept
            assert compose["probe"](url) == response
            for field in ("url", "holders", "pinned", "review_until"):
                assert after[live][field] == before[live][field]
            assert "Rolled back" in after[joining]["latest_event"]
            bridge("--unpin", joining)
            print("Ambiguous endpoint preserved both stacks until manager recovery.")
            a.call("release", lease_id=first["lease_id"], request_id=fresh())
            bridge("--unpin", live)
            bridge("--end-review", live)
            bridge("--sleep", live)
            bridge("--quit")
            daemon.wait(30)
            assert not socket.exists()
            return
        plan = b.call("plan")
        assert 0 < plan["additional_mib"] <= 1024
        params = {"plan_id": plan["plan_id"], "request_id": fresh()}
        job = b.call("start", **params)
        second = b.call("start", plan_id=params["plan_id"], request_id=fresh())
        assert b.call("start", **params) == job
        assert b.call("release", lease_id=second["lease_id"], request_id=fresh())[
            "protected"
        ]
        wait_for_service(network + "-stage1")
        crash()
        partial = inventory()
        attached = endpoints(network)
        assert partial > original and len(partial - original) == 1
        assert (
            len(original & attached) == 1 and attached - original == partial - original
        )
        print("Crashed after borrowing one provider and starting a private service")

        # An unexpected attachment from a live binding must block all cleanup.
        unrelated = (original - attached).pop()
        docker("network", "connect", network, unrelated)
        launch()
        assert "recovery paused" in rows()[joining]["blocker"].lower()
        assert inventory() == partial
        assert endpoints(network) == attached | {unrelated}
        b.call("start", **params, denied="ENGINE_DOWN")
        crash()
        docker("network", "disconnect", network, unrelated)
        print("Ambiguous ownership paused recovery without altering either environment")

        for attempt in range(2):
            launch()
            after = rows()
            assert inventory() == original
            assert (
                network
                not in docker("network", "ls", "--format", "{{.Name}}").splitlines()
            )
            for field in ("url", "holders", "pinned", "review_until"):
                assert after[live][field] == before[live][field]
            assert compose["probe"](url) == response
            assert after[joining]["state"] == "sleeping" and not after[joining]["held"]
            assert b.call("start", **params) == job
            for receipt in (job, second):
                status = b.call("status", job_id=receipt["job_id"])
                assert status["job"]["state"] == "failed"
                b.call(
                    "renew",
                    lease_id=receipt["lease_id"],
                    request_id=fresh(),
                    denied="LEASE_EXPIRED",
                )
            assert rows()[joining]["leases"] == 0
            if attempt == 0:
                crash()
        print(
            "Repeated recovery preserved the live binding, URL, holds and replay receipts"
        )
        retry = b.call("start", plan_id=b.call("plan")["plan_id"], request_id=fresh())
        wait_for_service(network + "-stage1")
        # The desktop also releases its sole lease immediately. A committed
        # startup job remains protected until its own terminal outcome.
        withdrawal = {"lease_id": retry["lease_id"], "request_id": fresh()}
        released = b.call("release", **withdrawal)
        assert released["released"] and released["protected"]
        assert released["state"] == "starting"
        assert b.call("release", **withdrawal) == released
        b.call(
            "renew",
            lease_id=retry["lease_id"],
            request_id=fresh(),
            denied="LEASE_EXPIRED",
        )
        assert b.call("status", job_id=retry["job_id"])["job"]["state"] == "running"
        assert compose["probe"](url) == response
        docker(
            "exec",
            network + "-stage1",
            "node",
            "-e",
            "require('fs').writeFileSync('/tmp/ready', '')",
        )
        second_url = b.poll(retry)["urls"][0]
        assert len(inventory()) == 6
        assert (
            compose["probe"](second_url)[0].split("/")[1] == response[0].split("/")[1]
        )
        assert rows()[joining]["leases"] == 0 and not rows()[joining]["held"]
        bridge("--sleep", joining)
        assert awake() == original and compose["probe"](url) == response
        assert len(asleep()) == 4
        print(
            "Final lease released during creation. Committed job finished and only its private services slept."
        )
        a.call("release", lease_id=first["lease_id"], request_id=fresh())
        bridge("--unpin", live)
        bridge("--end-review", live)
        bridge("--sleep", live)
        # The final shared provider has no checkout aliases during grace.
        retained = awake()
        assert len(retained) == 1 and retained < original
        provider = next(iter(retained))
        assert not json.loads(
            docker("inspect", "-f", "{{json .NetworkSettings.Networks}}", provider)
        )
        crash()
        launch()
        assert rows()[live]["state"] == "sleeping"
        plan = a.call("plan")
        assert 0 < plan["additional_mib"] <= 256
        resumed = a.call("start", plan_id=plan["plan_id"], request_id=fresh())
        assert a.poll(resumed)["urls"] == [url]
        assert compose["probe"](url) == response and provider in inventory()
        a.call("release", lease_id=resumed["lease_id"], request_id=fresh())
        bridge("--sleep", live)
        assert awake() == retained
        print("Sole retained provider, crash recovery and reuse at the same URL passed")

        # Explicit shutdown drains idle grace providers. Start a new manager
        # for the cold-boundary interruption below.
        bridge("--quit")
        daemon.wait(30)
        assert not socket.exists()
        launch()

        # No other binding can vouch for the VM or for this new provider.
        cold = b.call("start", plan_id=b.call("plan")["plan_id"], request_id=fresh())
        wait_for_service(network + "-stage1")
        crash()
        assert len(awake()) >= 2
        launch()
        status = b.call("status", job_id=cold["job_id"])
        assert status["state"] == "sleeping" and status["job"]["state"] == "failed"
        assert not socket.exists() and not rows()[joining]["held"]
        bridge("--quit")
        daemon.wait(15)
        print("Rolled back a cold start and closed its now-empty fixture VM")
    finally:
        for client in clients:
            client.close()
        if daemon and daemon.poll() is None:
            daemon.terminate()
            daemon.wait(20)
        if socket.exists():
            # Only this disposable test's verified launcher and engine.
            dmx_test.stop_engine(engine)
        if not socket.exists() and not (engine / "dmx.sock").exists():
            shutil.rmtree(root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=ROOT / "dist/devstack-mcp")
    parser.add_argument(
        "--cache", type=Path, default=ROOT / "dist/state/cache/dmx.tgz"
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--cancellation",
        action="store_true",
        help="Cancel one desktop start during creation with another environment live",
    )
    mode.add_argument(
        "--capacity",
        action="store_true",
        help="Exercise changing engine load and the five-minute provider timeout instead of the crash tests",
    )
    mode.add_argument(
        "--engine-loss",
        action="store_true",
        help="Kill the engine during unfinished starts, with and without its manager",
    )
    mode.add_argument(
        "--leftovers",
        action="store_true",
        help="Leave containers from abandoned creates behind, then recover, start and boot",
    )
    mode.add_argument(
        "--reclaim",
        action="store_true",
        help="Wait 15 real minutes and verify idle reclamation during a constrained start",
    )
    mode.add_argument(
        "--pressure-seconds",
        type=int,
        help="Observe real macOS pressure with one protected environment for this many seconds",
    )
    args = parser.parse_args()
    if not __debug__:
        parser.error("Run with Python assertions enabled")
    if args.pressure_seconds is not None and not 1 <= args.pressure_seconds <= 480:
        parser.error(
            "--pressure-seconds must be 1–480 to stay within the original lease"
        )
    run(
        args.binary,
        args.cache,
        args.capacity,
        args.cancellation,
        args.pressure_seconds,
        args.reclaim,
        args.engine_loss,
        args.leftovers,
    )
