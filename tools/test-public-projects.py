"""Check Cradle against Docker's own collection of example projects.

Reads each project in github.com/docker/awesome-compose, at a fixed commit, exactly as it was
published. Without options, it only checks which ones Cradle accepts, which takes seconds and needs
no VM. With --start, it also runs them, two at a time, in a private manager. Run after
tools/build-mac.sh. Starting needs a trusted local certificate, and images come from Docker Hub.
"""

import argparse
import concurrent.futures as futures
import json
from pathlib import Path
import runpy
import shutil
import subprocess as sp
import tempfile
import time

SOURCE = "https://github.com/docker/awesome-compose"
COMMIT = "2fee7d3"
OPEN = "Add x-cradle: {open: true}"
OUTSIDE = "outside this checkout"
# These ask for the Mac itself, for another kind of processor, or for a choice.
REFUSED = {
    "aspnet-mssql": "linux/amd64",
    "elasticsearch-logstash-kibana": OPEN,
    "minecraft": OUTSIDE,
    "pihole-cloudflared-DoH": OUTSIDE,
    "plex": "network_mode",
    "portainer": OUTSIDE,
    "postgresql-pgadmin": OPEN,
    "prometheus-grafana": OPEN,
    "traefik-golang": OUTSIDE,
    "wasmedge-kafka-mysql": "wasi/wasm",
    "wasmedge-mysql-nginx": "wasi/wasm",
    "wireguard": "NET_ADMIN",
}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=Path("dist/devstack-mcp").resolve())
    parser.add_argument("--source", help="A local clone to use instead of GitHub")
    parser.add_argument("--start", nargs="*", metavar="PROJECT", help="Also run these, or all")
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(prefix="cradle-check-", dir="/private/tmp"))
    git = ["/usr/bin/git", "-c", "advice.detachedHead=false"]
    source, exe = root / "source", root / "devstack-mcp"
    sp.run([*git, "clone", "-q", args.source or SOURCE, source], check=True)
    sp.run([*git, "-C", source, "checkout", "-q", COMMIT], check=True)
    shutil.copy2(args.binary, exe)

    def discover(folder):
        path = root / folder.name
        shutil.copytree(folder, path)
        sp.run([*git, "-C", path, "init", "-q", "-b", "main"], check=True)
        sp.run([*git, "-C", path, "add", "-A", "-f"], check=True)
        out = sp.run([exe, "--discover", path], text=True, capture_output=True)
        return path, out.returncode, out.stderr or out.stdout

    names = ("compose.yaml", "compose.yml", "docker-compose.yml", "docker-compose.yaml")
    folders = [f for f in sorted(source.iterdir()) if any((f / n).is_file() for n in names)]
    with futures.ThreadPoolExecutor(8) as pool:
        results = list(pool.map(discover, folders))
    wrong = []
    for path, code, text in results:
        expected = REFUSED.get(path.name)
        if (code != 0) != bool(expected) or (expected and expected not in text):
            wrong.append(f"{path.name}: {text[:400]}")
    assert not wrong, "\n".join(wrong)
    accepted = [path for path, code, _ in results if code == 0]
    print(f"Accepted {len(accepted)} of {len(results)} projects, refused the rest for the right reason")
    if args.start is None:
        shutil.rmtree(root)
        return

    lab = runpy.run_path(str(Path(__file__).with_name("test-compose.py")))
    state = root / "state"
    # Leave port 443 to the Cradle that this Mac uses.
    (root / ".cradle-worktree").touch()
    (state / "cache").mkdir(parents=True)
    for name in ("lighter.tgz", "docker-buildx"):
        cached = args.binary.parent / "state/cache" / name
        if cached.is_file():
            shutil.copy2(cached, state / "cache" / name)
    daemon = sp.Popen([exe, "--daemon"])

    def bridge(*argv):
        out = sp.run([exe, *argv], text=True, capture_output=True)
        assert out.returncode == 0, out.stderr
        reply = json.loads(out.stdout)
        assert reply.get("ok", True), reply["error"]
        return reply.get("data", reply)

    def run(path):
        began = time.monotonic()
        try:
            bridge("--approve", path, bridge("--discover", path)["approval"])
            bridge("--start", path)
            while time.monotonic() - began < 900:
                now = next(p for p in bridge("--list")["projects"] if p["root"] == str(path))
                if now["state"] in ("ready", "failed"):
                    break
                time.sleep(1)
            if now["state"] != "ready":
                return path.name, f"FAILED: {now['events'][:3]}"
            body, code = lab["probe"](now["url"])
            return path.name, f"{code} in {time.monotonic() - began:.0f} s: {body[:60]!r}"
        except Exception as error:
            return path.name, f"FAILED: {error!r}"[:600]
        finally:
            # A project that failed is already stopped, so this may refuse.
            sp.run([exe, "--sleep", path], capture_output=True)

    chosen = [p for p in accepted if not args.start or p.name in args.start]
    failed = 0
    try:
        for _ in range(200):
            if (state / "cradle.sock").exists():
                break
            time.sleep(0.05)
        with futures.ThreadPoolExecutor(2) as pool:
            for name, result in pool.map(run, chosen):
                failed += result.startswith("FAILED")
                print(f"{name}: {result}", flush=True)
    finally:
        bridge("--quit")
        daemon.wait(90)
        print("Test directory", root)
    if not failed:
        shutil.rmtree(root)
    raise SystemExit(bool(failed))


if __name__ == "__main__":
    main()
