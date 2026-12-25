"""Test a growing, a nearly full and a full engine disk, and crashed services.

Requires the normal Apple silicon runtime prerequisites, existing local HTTPS
trust and the validation venv. Pass the helper of a version whose disk held
64 GB with --previous to test the upgrade too. Space is reserved, not written,
so this needs little room on the Mac.
"""

import dmx_test
import argparse
import json
import os
import runpy
import shutil
import signal
import subprocess as sp
import tempfile
import time
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
memory = runpy.run_path(str(BASE / "tools/test-engine-memory.py"))
Lab, wait, git = memory["Lab"], memory["wait"], memory["agents"]["git"]
GIB = 1024**3


def fixture(path):
    # The page counts its own visits in a shared, saved database.
    path.mkdir()
    (path / "app.py").write_text("""import http.server, socket
class Page(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        with socket.create_connection(("db", 6379), 5) as db:
            db.sendall(b"INCR visits\\r\\n")
            answer = db.recv(200)
        self.send_response(200 if answer.startswith(b":") else 500)
        self.end_headers()
        self.wfile.write(b"visits " + answer)
    def log_message(self, *args): pass
http.server.ThreadingHTTPServer(("", 8000), Page).serve_forever()
""")
    (path / "Dockerfile").write_text(
        'FROM python:3.13-alpine\nCOPY app.py /\nCMD ["python", "/app.py"]\n'
    )
    (path / "compose.yaml").write_text("""services:
  web:
    build: .
    ports: ["8000:8000"]
    depends_on: [db]
  db:
    image: redis:7-alpine
    command: ["redis-server", "--appendonly", "yes", "--appendfsync", "always"]
    volumes: ["records:/data"]
    x-cradle: {share: project}
    healthcheck: {test: ["CMD", "redis-cli", "ping"]}
volumes: {records: {}}
""")
    git(path, "init", "-q", "-b", "main")
    git(path, "add", ".")


def exercise(lab, previous, current):
    image = lab.state / "engine/data.img"
    site = lab.root / "site"
    clean = {"HOME": str(lab.root), "PATH": "/usr/bin:/bin"}

    def guest(script):
        (dmx,) = (lab.state / "cache").glob("dmx-*/dmx")
        env = {**clean, "DMX_HOME": str(lab.state / "engine")}
        return sp.check_output([dmx, "exec", "--", "sh", "-c", script], env=env, text=True, timeout=40)

    def docker(*args):
        cli = next(p for p in ("/opt/homebrew/bin/docker", "/usr/local/bin/docker") if Path(p).is_file())
        host = "unix://" + str(lab.state / "engine/docker.sock")
        return sp.check_output([cli, "--host", host, *args], env=clean, text=True, timeout=40).strip()

    def row():
        return lab.listed()[str(site)]

    def settled():
        # A manager that is taking over refuses connections for a moment.
        try:
            now = row()
        except (sp.CalledProcessError, KeyError):
            return None
        return None if now["job"] or now["state"] in ("starting", "waking") else now

    def start():
        lab.bridge("--start", site)
        return wait(settled, 200)

    seen = 0

    def visits(url):
        # Cradle's own check of the page counts too. Lost data starts over.
        nonlocal seen
        page = sp.check_output(["/usr/bin/curl", "-qfsS", "--noproxy", "*", "--max-time", "30", url], text=True)
        count = int(page.split(":")[1])
        assert count > seen, (count, seen)
        seen = count

    def free():
        return int(guest("df -Pk /var/lib/docker | tail -1").split()[3]) * 1024

    fixture(site)
    lab.approve(site)
    now = start()
    assert now["state"] == "ready", now["latest_event"]
    url = now["url"]
    for _ in range(20):
        visits(url)
    if previous:
        before = image.stat()
        assert before.st_size == 64 * GIB
        # The state that a full disk left: the database died, so the old
        # manager could neither stop nor verify the environment.
        docker("kill", docker("ps", "-q", "--filter", "name=cradle-shared-"))
        sp.run([lab.exe, "--sleep", site], check=False, capture_output=True)
        assert wait(settled, 60)["state"] == "failed"
        shutil.copy2(current, lab.root / "next")
        os.replace(lab.root / "next", lab.exe)
        assert lab.bridge("--activate")["stopped"] == 0
        lab.daemon.wait(30)
        now = wait(settled, 120)
        assert now["state"] == "ready" and now["url"] == url, now["latest_event"]
        visits(url)
        print("The new version restored what the old one could not stop.")
        lab.bridge("--quit-all")
        now = start()
        assert now["state"] == "ready" and now["url"] == url, now["latest_event"]
        after = image.stat()
        assert after.st_ino == before.st_ino
        extra = (after.st_blocks - before.st_blocks) * 512 / 1024**2
        print(f"The original disk grew in place, for {extra:.0f} MiB on the Mac.")
        assert extra < 1024
        visits(url)
    assert image.stat().st_size == 256 * GIB
    assert free() > 230 * GIB
    print("The engine has", free() // GIB, "GiB free, and the data is still there.")

    # A database that dies must not keep the rest from stopping or starting.
    db = docker("ps", "-q", "--no-trunc", "--filter", "name=cradle-shared-")
    assert len(db) == 64
    docker("kill", db)
    lab.bridge("--sleep", site)
    assert wait(settled, 60)["state"] == "sleeping", row()["latest_event"]
    now = start()
    assert now["state"] == "ready", now["latest_event"]
    visits(url)
    print("Slept and started again after the shared database had died.")
    docker("kill", docker("ps", "-q", "--filter", "name=cradle-shared-"))
    (manager,) = [
        int(pid)
        for pid in sp.check_output(["/usr/bin/pgrep", "-f", f"{lab.exe} --daemon"], text=True).split()
    ]
    os.kill(manager, signal.SIGKILL)
    now = wait(settled, 60)
    assert now["state"] == "ready", now["latest_event"]
    visits(url)
    print("A new manager took over and brought the database back.")
    lab.bridge("--sleep", site)
    wait(settled, 60)

    def fill(left):
        # Reserved space takes nothing from the Mac.
        guest("rm -f /var/lib/fill")
        # Count the part that Linux keeps for the engine itself.
        blocks, size = map(int, guest("stat -f -c '%f %S' /var/lib/docker").split())
        guest(f"fallocate -l {blocks * size - left} /var/lib/fill")

    # The engine stops with its last environment, so another one keeps it up.
    other = lab.root / "other"
    memory["fixture"](other)
    lab.approve(other)
    lab.bridge("--start", other)
    wait(lambda: lab.listed()[str(other)]["state"] == "ready", 200)
    fill(18 * GIB)
    left = free()
    assert GIB < left < 10 * GIB, left
    began = time.monotonic()
    now = start()
    assert now["state"] == "ready", now["latest_event"]
    print(f"Started with {left / GIB:.1f} GiB left, after a cleanup, in {time.monotonic() - began:.0f}s.")
    lab.bridge("--sleep", site)
    wait(settled, 60)
    page = site / "app.py"
    page.write_text(page.read_text() + "# changed\n")
    recipe = site / "Dockerfile"
    recipe.write_text(recipe.read_text() + "RUN head -c 300000000 /dev/urandom > /big\n")
    lab.approve(site)
    fill(100 * 1024**2)
    now = start()
    assert now["state"] == "failed" and "ran out of disk space" in now["latest_event"], now
    print("Full disk:", now["latest_event"].split(" ", 1)[1])
    guest("rm -f /var/lib/fill")
    now = start()
    assert now["state"] == "ready", now["latest_event"]
    visits(url)
    print("The next start works once there is room, and the data is still there.")
    for path in (site, other):
        lab.bridge("--sleep", path)
    lab.bridge("--quit-all")


def run(binary, previous, cache):
    if not __debug__:
        raise RuntimeError("Run without -O so all assertions are enabled")
    root = Path(tempfile.mkdtemp(prefix="cr-disk-", dir="/private/tmp"))
    print("Private manager", root, flush=True)
    lab = Lab(root, previous or binary)
    try:
        (lab.state / "cache").mkdir(exist_ok=True)
        dmx_test.cache_runtime(cache, lab.state)
        exercise(lab, previous, binary)
    finally:
        sp.run([lab.exe, "--quit-all"], check=False, capture_output=True, timeout=90)
        sp.run(["/usr/bin/pkill", "-f", f"{lab.exe} --daemon"], check=False)
        time.sleep(1)
        if (lab.state / "engine/docker.sock").is_socket():
            memory["stop_vm"](lab)
        assert not (lab.state / "engine/dmx.sock").exists()
        shutil.rmtree(root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=BASE / "dist/devstack-mcp")
    parser.add_argument("--previous", type=Path)
    parser.add_argument("--cache", type=Path)
    args = parser.parse_args()
    run(args.binary, args.previous, args.cache or BASE / "dist/state/cache/dmx.tgz")
