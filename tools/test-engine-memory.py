"""Test VM resizing and the memory that a build reserves, with disposable projects.

Requires the normal Apple silicon runtime prerequisites, existing local HTTPS
trust and the validation venv. No host Docker context or environment is used.
"""

import argparse
import json
import os
import re
import runpy
import shutil
import subprocess as sp
import tempfile
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
agents = runpy.run_path(str(BASE / "tools/test-agent-add.py"))
Lab = agents["Lab"]
wait = runpy.run_path(str(BASE / "tools/test-check-recovery.py"))["wait_for"]
stop_vm = runpy.run_path(str(BASE / "tools/test-cold-recovery.py"))["stop_vm"]


def fixture(path):
    # Its estimate fills most of the budget, and it needs an image build.
    path.mkdir()
    (path / "Dockerfile").write_text(
        "FROM python:3.13-alpine\n"
        "RUN mkdir /srv/www && echo '<main>built</main>' > /srv/www/index.html\n"
        'CMD ["python", "-m", "http.server", "8000", "-d", "/srv/www"]\n'
    )
    (path / "compose.yaml").write_text(
        'services:\n  web:\n    build: .\n    ports: ["8000:8000"]\n'
    )
    (path / "cradle.toml").write_text(f"""version = 1
project = "{path.name}"
compose = ["compose.yaml"]
entrypoints = ["web"]
[services.web]
estimate_mib = 1400
""")
    agents["git"](path, "init", "-q", "-b", "main")
    agents["git"](path, "add", ".")


def guest_memory(lab, expected, cpus):
    engine = lab.state / "engine"
    socket = engine / "docker.sock"
    assert socket.resolve() == socket and socket.is_socket()
    config = json.loads((engine / "config.json").read_text())
    assert config["cpus"] == cpus
    assert config["memory_mib"] == expected and config["shares"] == []
    assert config["resources"] == "cooperative"
    launcher = next(engine.glob("cradle-pilot-*/lighter-*/bin/lighter"))
    assert launcher.resolve().is_relative_to(engine)

    def lighter(action):
        return sp.check_output(
            [launcher, action],
            env={
                "HOME": str(lab.root),
                "LIGHTER_HOME": str(engine),
                "PATH": "/usr/bin:/bin",
            },
            text=True,
            timeout=20,
        )

    assert re.search(rf"memory\s+{expected} MiB \(limit\)", lighter("config"))
    running = lighter("status")
    assert re.search(
        rf"guest\s+\d+ of {expected} MiB plugged in \(cooperative resources\)", running
    ), running
    cli = next(
        path
        for path in ("/opt/homebrew/bin/docker", "/usr/local/bin/docker")
        if Path(path).is_file()
    )
    total = int(
        sp.check_output(
            [
                cli,
                "--host",
                "unix://" + str(socket),
                "info",
                "--format",
                "{{.MemTotal}}",
            ],
            env={
                "HOME": str(lab.root),
                "DOCKER_CONFIG": str(lab.root / "docker"),
                "PATH": "/usr/bin:/bin",
            },
            timeout=20,
            text=True,
        )
    )
    # Cooperative Lighter plugs memory in on demand. Docker reports currently
    # online RAM, which can be much smaller than the configured ceiling.
    usable = total // 1024**2
    assert 0 < usable <= expected, (expected, usable)
    print("VM configured at", expected, "MiB. Docker reports", usable, "MiB")


def exercise(lab):
    def status():
        return lab.bridge("--https-status")

    def refuse(workload, memory, reason):
        before = (lab.state / "limits.json").read_bytes()
        result = sp.run(
            [lab.exe, "--limits", "4", str(workload), str(memory)],
            check=False,
            capture_output=True,
            timeout=20,
        )
        assert result.returncode != 0 and reason in result.stderr, result
        assert (lab.state / "limits.json").read_bytes() == before

    def start(path, marker=b"<main>built</main>"):
        lab.bridge("--start", path)

        def ready():
            row = lab.listed()[str(path)]
            assert row["state"] != "failed", row["latest_event"]
            if row.get("url") and not row["job"]:
                return row["url"]
            return None

        url = wait(ready, 400)
        assert url.startswith("https://")
        assert marker in sp.check_output(
            ["/usr/bin/curl", "-qfsS", "--noproxy", "*", "--max-time", "30", url]
        )
        return url

    assert status()["limits"]["engine_mib"] == 7168 and not status()["engine_active"]
    small = lab.bridge("--limits", "4", "4096", "6144", "3")
    refuse(6145, 8192, b"MiB of workloads")
    refuse(512, 4095, b"engine memory limit")
    refuse(512, 16385, b"engine memory limit")
    first, second = lab.root / "first", lab.root / "second"
    for path in (first, second):
        fixture(path)
        lab.approve(path)
    cold = lab.listed()[str(first)]
    assert cold["additional_mib"] == 1400 + 512, cold["placements"]
    assert not status()["engine_active"], "Planning started the VM"

    # Resize with a small project first. Lighter needs free space to stage a
    # verified launcher on every cold boot.
    probe = lab.root / "probe"
    agents["compose"](probe)
    manifest = probe / "cradle.toml"
    manifest.write_text(manifest.read_text().split("[services.pdf]")[0])
    lab.approve(probe)
    url = start(probe, b"probe/")
    guest_memory(lab, 6144, 3)
    assert status()["engine_active"]
    refuse(6144, 8192, b"wait for the engine to stop")
    assert status()["limits"] == small
    disk = lab.state / "engine/data.img"
    original = disk.stat().st_ino
    lab.bridge("--sleep", probe)
    wait(lambda: not status()["engine_active"])
    big = lab.bridge("--limits", "4", "6144", "8192", "4")
    assert big == {"environments": 4, "workload_mib": 6144, "engine_mib": 8192, "engine_cpus": 4}
    assert start(probe, b"probe/") == url
    guest_memory(lab, 8192, 4)
    assert disk.stat().st_ino == original
    print("Resize kept the original disk and app URL.")

    assert lab.listed()[str(first)]["additional_mib"] == cold["additional_mib"]
    first_url = start(first)
    lab.bridge("--sleep", probe)
    assert status()["engine_active"]
    # The first build is over, so only the running service counts. Leave
    # exactly 54 MiB less than the second start and its build need.
    needed = 1400 + cold["additional_mib"]
    assert lab.bridge("--limits", "4", str(needed - 54))["workload_mib"] == needed - 54
    assert status()["limits"]["engine_cpus"] == 4
    assert status()["limits"]["engine_mib"] == 8192
    short = lab.listed()[str(second)]
    assert short["headroom_mib"] == cold["additional_mib"] - 54
    message = "Needs 1912 MiB with 1858 MiB available. Short by 54 MiB."
    assert short["additional_mib"] == 1912, short["placements"]
    assert message in short["blocker"], short["blocker"]
    client = lab.client(second)
    (blocker,) = client.call("plan")["blockers"]
    assert blocker["code"] == "CAPACITY" and message in blocker["message"], blocker
    lab.bridge("--limits", "4", str(needed))
    plan = client.call("plan")
    assert not plan["blockers"] and plan["additional_mib"] == 1912
    assert start(second) != first_url
    row = lab.listed()[str(first)]
    assert row["url"] == first_url and row["headroom_mib"] == needed - 2 * 1400
    print("A 512 MiB build allowance blocked a start, fitted exactly, then was returned.")
    for path in (second, first):
        lab.bridge("--sleep", path)
    wait(lambda: not status()["engine_active"])
    lab.bridge("--quit")
    assert lab.daemon.wait(30) == 0


def run(binary, cache):
    if not __debug__:
        raise RuntimeError("Run without -O so all assertions are enabled")
    if not cache.is_file():
        raise RuntimeError("Provide the verified Lighter archive with --cache")
    os.environ["CRADLE_RUNNING_ONLY"] = "1"
    root = Path(tempfile.mkdtemp(prefix="cr-ram-", dir="/private/tmp"))
    print("Private manager", root, flush=True)
    lab = Lab(root, binary)
    try:
        (lab.state / "cache").mkdir(exist_ok=True)
        sp.run(["/bin/cp", "-c", cache, lab.state / "cache/lighter.tgz"], check=True)
        builder = cache.with_name("docker-buildx")
        if builder.is_file():
            shutil.copy2(builder, lab.state / "cache/docker-buildx")
        exercise(lab)
    finally:
        for client in lab.clients:
            client.close()
        if lab.daemon.poll() is None:
            lab.daemon.terminate()
            lab.daemon.wait(30)
        if (lab.state / "engine/docker.sock").is_socket():
            stop_vm(lab)
        assert not (lab.state / "engine/lighter.pid").exists()
        shutil.rmtree(root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=BASE / "dist/devstack-mcp")
    parser.add_argument("--cache", type=Path)
    args = parser.parse_args()
    run(args.binary, args.cache or args.binary.parent / "state/cache/lighter.tgz")
