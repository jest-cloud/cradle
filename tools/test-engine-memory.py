"""Test VM resizing and starts that look short of memory, with disposable projects.

Requires the normal Apple silicon runtime prerequisites, existing local HTTPS
trust and the validation venv. No host Docker context or environment is used.
"""

import dmx_test
import argparse
import json
import os
import runpy
import shutil
import subprocess as sp
import tempfile
import time
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
agents = runpy.run_path(str(BASE / "tools/test-agent-add.py"))
Lab = agents["Lab"]
wait = runpy.run_path(str(BASE / "tools/test-check-recovery.py"))["wait_for"]
stop_vm = runpy.run_path(str(BASE / "tools/test-cold-recovery.py"))["stop_vm"]


def fixture(path):
    # Its estimate is far above what it uses, and it needs an image build.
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
    assert config["memory"] == f"{expected}M" and config["shares"] == []
    (launcher,) = (engine.parent / "cache").glob("dmx-*/dmx")
    assert launcher.resolve().is_relative_to(engine.parent / "cache")
    running = json.loads(sp.check_output(
        [launcher, "status", "--json"],
        env={"HOME": str(lab.root), "DMX_HOME": str(engine), "PATH": "/usr/bin:/bin"},
        timeout=20,
    ))
    assert running["state"] == "running" and running["cpus"] == cpus, running
    assert not running["launchd"] and running["docker_socket"] == str(socket)
    assert running["disk"]["path"] == str(engine / "data.img")
    assert not running.get("shares")
    assert running["max_memory"] == f"{expected / 1024:.1f}G", running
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
    # dmx plugs memory in on demand. Docker reports currently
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
    refuse(512, status()["max_engine_mib"] + 1, b"engine memory limit")
    first, second = lab.root / "first", lab.root / "second"
    for path in (first, second):
        fixture(path)
        lab.approve(path)
    cold = lab.listed()[str(first)]
    assert cold["additional_mib"] == 1400 + 512, cold["placements"]
    assert not status()["engine_active"], "Planning started the VM"

    # Start with a small project to exercise resizing on the same disk.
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
    lab.bridge("--pin", probe)

    def resize(*size):
        """Restart the engine under a running environment, as a person agreed to."""
        saved = lab.bridge("--limits", "4", *map(str, size), "--restart")
        assert [saved["workload_mib"], saved["engine_mib"], saved["engine_cpus"]] == list(size)
        assert start(probe, b"probe/") == url and lab.listed()[str(probe)]["pinned"]
        guest_memory(lab, size[1], size[2])
        assert disk.stat().st_ino == original

    largest = status()["max_engine_mib"]
    result = sp.run(
        [lab.exe, "--limits", "4", "4096", str(largest + 1), "4", "--restart"],
        check=False, capture_output=True, timeout=20,
    )
    assert result.returncode != 0 and lab.listed()[str(probe)]["url"] == url
    resize(4096, largest, 4)
    resize(6144, 8192, 4)
    print("Two restarts kept the original disk, app URL and pin.")

    assert lab.listed()[str(first)]["additional_mib"] == cold["additional_mib"]
    first_url = start(first)
    lab.bridge("--unpin", probe)
    lab.bridge("--sleep", probe)
    # Once it has run, a copy costs what the service uses and not its estimate.
    again = lab.listed()[str(second)]
    print("Second copy", again["additional_mib"], "MiB", again["placements"])
    assert 512 < again["additional_mib"] < 1400
    # A budget far below that is no reason to refuse the start.
    assert lab.bridge("--limits", "4", "256")["workload_mib"] == 256
    assert status()["limits"]["engine_cpus"] == 4
    assert status()["limits"]["engine_mib"] == 8192
    short = lab.listed()[str(second)]
    assert short["blocker"] is None and "Memory may be tight" in short["memory_note"], short
    plan = lab.client(second).call("plan")
    assert not plan["blockers"], plan
    assert any("Memory may be tight" in w for w in plan["warnings"]), plan
    assert start(second) != first_url
    row = lab.listed()[str(first)]
    assert row["url"] == first_url and row["state"] == "ready"
    print("Two environments run together, past a budget that estimates called too small.")
    for path in (second, first):
        lab.bridge("--sleep", path)
    # Both at once, with images to build again. The later one waits its turn.
    for path in (first, second):
        page = path / "Dockerfile"
        page.write_text(page.read_text().replace("built<", f"{path.name} again<"))
        lab.approve(path)
    began = time.monotonic()
    starts = [
        sp.Popen([lab.exe, "--start", path], stdout=sp.PIPE, stderr=sp.PIPE)
        for path in (first, second)
    ]
    for item in starts:
        out, err = item.communicate(timeout=400)
        assert item.returncode == 0 and json.loads(out).get("ok", True), (out, err)
    overlapped = {row["state"] for row in lab.listed().values()}
    for path in (first, second):
        start_again = f"<main>{path.name} again</main>".encode()
        assert start(path, start_again).startswith("https://")
    print(f"Two overlapping starts finished in {time.monotonic() - began:.0f}s.", overlapped)
    for path in (second, first):
        lab.bridge("--sleep", path)
    wait(lambda: not status()["engine_active"])
    lab.bridge("--quit")
    assert lab.daemon.wait(30) == 0


def run(binary, cache):
    if not __debug__:
        raise RuntimeError("Run without -O so all assertions are enabled")
    if not cache.is_file():
        raise RuntimeError("Provide the verified dmx archive with --cache")
    os.environ["CRADLE_RUNNING_ONLY"] = "1"
    root = Path(tempfile.mkdtemp(prefix="cr-ram-", dir="/private/tmp"))
    print("Private manager", root, flush=True)
    lab = Lab(root, binary)
    try:
        (lab.state / "cache").mkdir(exist_ok=True)
        dmx_test.cache_runtime(cache, lab.state)
        exercise(lab)
    finally:
        for client in lab.clients:
            client.close()
        if lab.daemon.poll() is None:
            lab.daemon.terminate()
            lab.daemon.wait(30)
        if (lab.state / "engine/docker.sock").is_socket():
            stop_vm(lab)
        assert not (lab.state / "engine/dmx.sock").exists()
        shutil.rmtree(root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=BASE / "dist/devstack-mcp")
    parser.add_argument("--cache", type=Path)
    args = parser.parse_args()
    run(args.binary, args.cache or args.binary.parent / "state/cache/dmx.tgz")
