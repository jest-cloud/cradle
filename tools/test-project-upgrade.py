"""Upgrade an external profile with a real named volume on a private manager.

Pass a previous preview helper or use the current helper for a fresh install.
Uses a temporary manager and engine, a pre-cached VM archive and trusted HTTPS.
"""

import dmx_test
import argparse
import json
import runpy
import secrets
import shutil
import subprocess as sp
import tempfile
import time
from pathlib import Path

base = Path(__file__).resolve().parents[1]
test = runpy.run_path(str(base / "tools/test-agent-add.py"))
clients = runpy.run_path(str(base / "tools/test-clients.py"))
git, repository, worktree = test["git"], test["repository"], test["worktree"]
profile = (
    test["SITE"]
    + """    environment: {TENANT: "${CRADLE_NAME}"}
    depends_on: [db]
  db:
    image: redis:7-alpine
    command: ["redis-server", "--appendonly", "yes"]
    volumes: ["records:/data"]
    x-cradle: {share: project}
    healthcheck: {test: ["CMD", "redis-cli", "ping"]}
volumes: {records: {}}
"""
)


def exercise(root, previous, current, lighter=None):
    state = root / "state"
    (root / ".cradle-worktree").touch()
    (state / "cache").mkdir(parents=True)
    if lighter:
        shutil.copyfile(lighter, state / "cache/lighter.tgz")
    else:
        dmx_test.cache_runtime(base / "dist/state/cache/dmx.tgz", state)
    (state / "limits.json").write_text(
        json.dumps(
            {
                "environments": 4,
                "workload_mib": 2048,
                "engine_mib": 4096,
                **({} if lighter else {"engine_cpus": 2}),
            }
        )
    )
    grant = state / "codex.grant"
    grant.touch(mode=0o600)
    grant.write_text("grant_" + secrets.token_hex(24))
    new, old = root / "devstack-mcp", root / "previous"
    shutil.copy2(current, new)
    if previous:
        shutil.copy2(previous, old)
    exe = old if previous else new
    main = root / "store"
    repository(main, compose=profile if lighter else None)
    feature = worktree(main, "feat/cart", root / "cart")
    for i in range(13):
        worktree(main, "branch-" + str(i))
    engine = state / "engine/docker.sock"

    def bridge(*args, deny=False):
        proc = sp.run(
            [exe, *args], check=False, capture_output=True, text=True, timeout=120
        )
        data = json.loads(proc.stdout) if proc.stdout else {}
        if deny:
            assert proc.returncode or data.get("ok") is False, args[0]
            return
        assert not proc.returncode and data.get("ok", True), (
            args[0],
            proc.stderr,
            data.get("error"),
        )
        return data.get("data", data)

    def rows():
        return {r["root"]: r for r in bridge("--list")["projects"]}

    def row(path=main):
        return rows()[str(path)]

    def wait(path, expected="ready"):
        for _ in range(210):
            r = row(path)
            if r["state"] == expected:
                return r
            assert r["state"] != "failed", r.get("events", [])[:2]
            time.sleep(1)
        raise AssertionError("Timed out waiting for worktree")

    def docker(*args):
        assert engine.is_socket()
        return sp.check_output(
            ["docker", "--host", f"unix://{engine}", *args],
            text=True,
            timeout=30,
            env={
                "HOME": str(root),
                "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin",
            },
        ).strip()

    def service(r):
        return next(s["key"] for s in r["instances"] if s["name"] == "db")

    def identity():
        r = row()
        key = service(r)
        desc = docker("inspect", "--format", "{{.Id}} {{json .Mounts}}", key)
        return (
            r["id"],
            r["host"],
            r["url"],
            key,
            desc,
            (state / "engine/data.img").stat().st_ino,
        )

    def stop():
        if (state / "cradle.sock").exists():
            for path, r in rows().items():
                if r["state"] == "ready":
                    bridge("--sleep", path)
            bridge("--quit")
            for _ in range(240):
                if not (state / "cradle.sock").exists() and not engine.exists():
                    return
                time.sleep(0.25)
            raise AssertionError("Private manager did not stop")

    def save():
        view = bridge("--discover-project", main)
        assert view["worktree_count"] == 15 and view["root"] == str(main)
        bridge("--save-project", main, view["approval"])
        for _ in range(180):
            if len(list(state.glob("env_*.json"))) == 15:
                break
            time.sleep(1)
        items = rows()
        assert len(items) == 15 and len({v["wake_url"] for v in items.values()}) == 15
        assert all(v["state"] == "sleeping" for v in items.values())
        assert row()["project_main"] == row()["id"]

    def visit(path):
        addr = row(path)["wake_url"]
        status = sp.check_output(
            [
                "/usr/bin/curl",
                "--noproxy",
                "*",
                "--silent",
                "--show-error",
                "--max-time",
                "15",
                "-H",
                "Sec-Fetch-Mode: navigate",
                "-o",
                "/dev/null",
                "-w",
                "%{http_code}",
                addr,
            ],
            text=True,
        )
        assert status == "503"
        assert wait(path)["url"] == addr
        assert (
            sp.check_output(
                [
                    "/usr/bin/curl",
                    "--noproxy",
                    "*",
                    "--silent",
                    "--fail",
                    addr.rstrip("/") + "/deep/index.html",
                ],
                text=True,
            )
            == "Site"
        )

    try:
        if lighter:
            # The released helper predates external profiles.
            folder = main
        else:
            folder = Path(sp.check_output([exe, "--profile-path", main], text=True).strip())
            assert folder.is_relative_to(state)
            folder.parent.mkdir(mode=0o700, exist_ok=True)
            folder.mkdir(mode=0o700)
            (folder / "compose.yaml").write_text(profile)
        original = git(main, "worktree", "list", "--porcelain")
        if previous:
            view = bridge("--discover", main)
            bridge("--approve", main, view["approval"])
            bridge("--start", main)
            wait(main)
        else:
            save()
            assert not (state / "engine").exists()
            print(
                "15 dormant HTTPS addresses, main selected and no VM disk", flush=True
            )
            visit(main)
        before = identity()
        key = before[3]
        assert docker("exec", key, "redis-cli", "SET", "record", "kept") == "OK"
        bridge("--sleep", main)
        if lighter:
            # Replacing a bundle must neither activate dmx over a live legacy
            # manager nor open its journal after it shuts down.
            exe = new
            assert bridge("--https-status")["readiness"]["lighter_storage"]
            bridge("--activate", deny=True)
            assert (state / "cradle.sock").is_socket()
            exe = old
            stop()
            intact = [state / name for name in ("manager.sqlite", "engine/data.img", "engine/config.json")]
            def fingerprints():
                return [(m.st_ino, m.st_size, m.st_mtime_ns) for m in map(Path.stat, intact)]
            # The previous runtime unlinks its Docker socket before it
            # finishes flushing the disk. Wait until both writers are gone.
            for _ in range(120):
                probe = sp.run(["/usr/sbin/lsof", "-nP", *intact], capture_output=True)
                if probe.returncode == 1 and not probe.stdout and not (state / "engine/lighter.pid").exists():
                    break
                time.sleep(0.25)
            else:
                raise AssertionError("Previous engine still in use")
            original_files = fingerprints()
            exe = new
            for action in ("--activate", "--list", "--daemon"):
                bridge(action, deny=True)
            bridge("--setup-runtime", "download", "--confirmed-in-desktop", deny=True)
            bridge("--uninstall", "delete", "--confirmed-in-desktop", deny=True)
            assert not (state / "cradle.sock").exists() and not (state / "engine/dmx.sock").exists()
            assert fingerprints() == original_files, (original_files, fingerprints())
            exe = old
            bridge("--start", main)
            wait(main)
            assert identity() == before
            assert docker("exec", key, "redis-cli", "GET", "record") == "kept"
            assert (folder / "compose.yaml").read_text() == profile
            assert git(main, "worktree", "list", "--porcelain") == original
            assert all(not git(p, "status", "--porcelain") for p in [main, feature])
            print("Lighter activation and setup refused. Previous helper recovered the original URL, disk, volume, container and record.")
            return
        if previous:
            exe = new
            assert bridge("--list")["update_required"]
            assert bridge("--activate")["active"]
            assert bridge("--activate")["active"]
            save()
            save()
        visit(main)
        assert identity() == before
        assert docker("exec", key, "redis-cli", "GET", "record") == "kept"
        bridge("--start", feature)
        active = wait(feature)
        assert service(active) == key
        cfg = active["service_settings"]
        agent = clients["Client"](
            {"command": str(exe), "args": ["--client", "codex"]}, str(feature), "codex"
        )
        try:
            change = {
                "scope": "worktree",
                "service": "db",
                "placement": "private",
                "revision": cfg["revision"],
            }
            preview = agent.call("configure", action="preview", **change)
            assert (
                not preview["saved"]
                and preview["affected"] == 1
                and preview["restart_required"] == 1
            )
            agent.call("configure", action="save", **change)
            active = row(feature)
            assert (
                active["restart_needed"]
                and service(active) == key
                and service(row()) == key
            )
            bridge("--sleep", feature)
            bridge("--start", feature)
            private = wait(feature)
            assert service(private) != key and service(row()) == key
            assert not docker("exec", service(private), "redis-cli", "GET", "record")
            bridge("--sleep", feature)
            bridge(
                "--service-setting",
                feature,
                row(feature)["service_settings"]["revision"],
                "db",
                "worktree",
                "inherit",
            )
            visit(feature)
            assert service(row(feature)) == key and identity() == before
            assert docker("exec", key, "redis-cli", "GET", "record") == "kept"
            print(
                "Running placement stayed fixed. Targeted restart, private copy, reset and browser wake passed.",
                flush=True,
            )
        finally:
            agent.close()
        if not previous:
            bridge("--sleep", feature)
            bridge("--sleep", main)
            stop()
            # Sleeping worktrees lack an active binding. Even then a missing
            # disk must never create an empty replacement on the next start.
            disk = engine.parent / "data.img"
            backup = disk.rename(root / "offline.img")
            try:
                launch = sp.run([exe, "--start", main], capture_output=True, timeout=60)
                for _ in range(60):
                    failed = row()
                    if failed["state"] == "failed":
                        break
                    time.sleep(0.25)
                assert failed["state"] == "failed" and not failed.get("url")
                assert "disk" in (launch.stderr.decode() + str(failed.get("events"))).lower()
                assert not disk.exists() and not engine.exists()
            finally:
                assert not disk.exists()
                backup.rename(disk)
            bridge("--start", main)
            wait(main)
            assert identity() == before and docker("exec", key, "redis-cli", "GET", "record") == "kept"
            bridge("--sleep", main)
            stop()
            print("Sleeping project refused a missing disk. Restoring it recovered the same record.")
            setup = bridge("--list")
            bridge(
                "--shared-setting",
                setup["machine_revision"],
                "queue",
                "create_shared",
                "redis:7-alpine",
            )
            shared = bridge("--list")["machine_services"][0]
            pair = [root / "north", root / "south"]
            agents = []

            def agent_for(path):
                return clients["Client"](
                    {"command": str(exe), "args": ["--client", "codex"]},
                    str(path),
                    path.name,
                )

            try:
                for path in pair:
                    repository(
                        path,
                        test["SITE"] + '    environment: {TENANT: "${CRADLE_NAME}"}\n',
                    )
                    bridge(
                        "--save-project",
                        path,
                        bridge("--discover-project", path)["approval"],
                    )
                    c = agent_for(path)
                    agents.append(c)
                    cfg = c.call("inspect")["settings"]
                    c.call(
                        "configure",
                        scope="project",
                        action="save",
                        placement="connect",
                        service="queue",
                        image=shared["image"],
                        revision=cfg["revision"],
                        **{"from": shared["from"]},
                    )
                fresh = clients["fresh"]
                bridge("--limits", "1", "2048")
                first, second = agents
                plan = first.call("plan")
                lease = first.call("start", plan_id=plan["plan_id"], request_id=fresh())
                blocked = second.call("plan")
                assert blocked["blockers"][0]["code"] == "CAPACITY"
                second.call(
                    "start",
                    plan_id=blocked["plan_id"],
                    request_id=fresh(),
                    denied="CAPACITY",
                )
                bridge("--limits", "4", "2048")
                retry = second.call(
                    "start", plan_id=second.call("plan")["plan_id"], request_id=fresh()
                )
                assert (
                    first.poll(lease)["state"] == second.poll(retry)["state"] == "ready"
                )
                identity0 = docker("inspect", "-f", "{{.Id}}", shared["key"])
                assert (
                    docker("exec", identity0, "redis-cli", "SET", "test", "intact")
                    == "OK"
                )
                for c, job in [(first, lease), (second, retry)]:
                    assert c.call(
                        "release", lease_id=job["lease_id"], request_id=fresh()
                    )["released"]
                for path in pair:
                    bridge("--sleep", path)
                    assert (
                        docker("exec", identity0, "redis-cli", "GET", "test")
                        == "intact"
                    )
                    visit(path)
                bridge("--sleep", pair[0])
                bridge("--sleep", pair[1])
                # Two simultaneous cold acquisitions must never replace a
                # retained server or reserve a second copy.
                stop()
                jobs = [
                    c.call(
                        "start", plan_id=c.call("plan")["plan_id"], request_id=fresh()
                    )
                    for c in agents
                ]
                for c, job in zip(agents, jobs):
                    assert c.poll(job)["state"] == "ready"
                    c.call("release", lease_id=job["lease_id"], request_id=fresh())
                assert docker("inspect", "-f", "{{.Id}}", shared["key"]) == identity0
                assert docker("exec", identity0, "redis-cli", "GET", "test") == "intact"
                print(
                    "Capacity refusal, retry, two acquisitions, release, alternating sleeps and cold reuse passed",
                    flush=True,
                )
            finally:
                for c in agents:
                    c.close()
            # Remove the original family and check its storage receipt.
            saved = row()
            assert (
                bridge(
                    "--remove-project",
                    saved["id"],
                    saved["family"]["revision"],
                    "--confirmed-in-desktop",
                )["removed"]
                == 15
            )
            retained = next(
                r for r in bridge("--list")["retained"] if r["root"] == str(main)
            )
            assert any(
                v["service"] == "db" and v["volumes"] == ["records"]
                for v in retained["storage"]
            )
            assert (
                docker("inspect", "--format", "{{.Id}} {{json .Mounts}}", key)
                == before[4]
            )
            assert docker("exec", identity0, "redis-cli", "GET", "test") == "intact"
            print(
                "Project removal kept attributed storage and the unrelated shared service",
                flush=True,
            )
        stop()
        if previous:
            exe = old
            bridge("--start", main)
            wait(main)
            assert identity() == before
            assert docker("exec", key, "redis-cli", "GET", "record") == "kept"
            print(
                "Repeated preview upgrade and rollback preserved disk, volume, container, address and record",
                flush=True,
            )
        assert (folder / "compose.yaml").read_text() == profile
        assert git(main, "worktree", "list", "--porcelain") == original
        assert all(not git(p, "status", "--porcelain") for p in [main, feature])
    finally:
        stop()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--previous", type=Path)
    parser.add_argument("--helper", type=Path, default=base / "dist/devstack-mcp")
    parser.add_argument("--lighter-archive", type=Path, help="Test refusal and rollback with a previous Lighter helper")
    options = parser.parse_args()
    if options.lighter_archive and not options.previous:
        parser.error("--lighter-archive requires --previous")
    directory = Path(tempfile.mkdtemp(dir=base / "target"))
    print("Disposable profile manager", directory, flush=True)
    try:
        exercise(directory, options.previous, options.helper, options.lighter_archive)
    finally:
        if (
            not (directory / "state/engine/docker.sock").exists()
            and not (directory / "state/cradle.sock").exists()
        ):
            shutil.rmtree(directory)
