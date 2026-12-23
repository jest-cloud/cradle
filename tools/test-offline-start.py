"""Preload a disposable environment, then start a fresh manager denied external IP access.

macOS only. The profile applies to the test child and its descendants, never
the session, desktop, network configuration or other running managers.
"""

import json
import os
import runpy
import select
import shutil
import socket
import subprocess as sp
import tempfile
import time
from argparse import ArgumentParser
from pathlib import Path

compose = runpy.run_path(str(Path(__file__).with_name("test-compose.py")))
OFFLINE = [
    "/usr/bin/sandbox-exec",
    "-p",
    """(version 1)
(allow default)
(deny network-outbound (remote ip "*:*"))
(deny process-exec (literal "/usr/bin/tar") (literal "/usr/bin/bsdtar"))
(allow network-outbound (remote ip "localhost:*"))""",
]


def run(binary, archive):
    root = Path(tempfile.mkdtemp(prefix="cradle-net-", dir="/private/tmp"))
    print("Disposable manager", root, flush=True)
    exe = root / "devstack-mcp"
    shutil.copy2(binary, exe)
    (root / ".cradle-worktree").touch()
    state = root / "state"
    (state / "cache").mkdir(parents=True)
    shutil.copyfile(archive, state / "cache/lighter.tgz")
    project = root / "ledger"
    compose["fixture"](project)
    foreign = root / "other.sock"
    sentinel = socket.socket(socket.AF_UNIX)
    sentinel.bind(str(foreign))
    sentinel.listen()
    docker = root / "docker"
    context = docker / "contexts/meta/other"
    context.mkdir(parents=True)
    config = docker / "config.json"
    config.write_text('{"currentContext":"other"}')
    address = "unix://" + str(foreign)
    (context / "meta.json").write_text(
        json.dumps({"Name": "other", "Endpoints": {"docker": {"Host": address}}})
    )
    env = dict(
        os.environ,
        DOCKER_CONFIG=str(docker),
        DOCKER_CONTEXT="other",
        DOCKER_HOST=address,
    )

    def command(*args):
        response = json.loads(sp.check_output([exe, *args], env=env, text=True))
        assert response.get("ok", True), response.get("error")
        return response.get("data", response)

    def preview():
        return command("--list")["projects"][0]

    def exercise(profile):
        if profile:
            # TEST-NET-1. The child must see an immediate local EPERM.
            sp.run(
                [
                    *profile,
                    "/usr/bin/python3",
                    "-c",
                    """import socket, errno
sock=socket.socket()
sock.settimeout(1)
assert sock.connect_ex(("192.0.2.1",59999))==errno.EPERM""",
                ],
                check=True,
            )
        daemon = sp.Popen([*profile, exe, "--daemon"], env=env)
        try:
            for _ in range(400):
                assert daemon.poll() is None
                if (state / "cradle.sock").is_socket():
                    break
                time.sleep(0.05)
            else:
                raise RuntimeError("Test manager unavailable")
            if not profile:
                approved = command("--discover", project)
                command("--approve", project, approved["approval"])
            assert not (state / "engine/docker.sock").exists()
            command("--start", project)
            end = time.monotonic() + 420
            while time.monotonic() < end:
                current = preview()
                assert current["state"] != "failed", current.get("latest_event")
                if current.get("url") and not current.get("job"):
                    break
                time.sleep(1)
            else:
                raise RuntimeError("Did not start")
            payload, code = compose["probe"](current["url"])
            assert code == "200" and payload.startswith("ledger/"), payload
            assert not select.select([sentinel], [], [], 0.1)[0]
            assert config.read_text() == '{"currentContext":"other"}'
            print("Offline" if profile else "Preload", current["url"], "OK", flush=True)
            return current["url"]
        finally:
            if daemon.poll() is None and (state / "cradle.sock").is_socket():
                for item in command("--list")["projects"]:
                    if item["state"] == "ready":
                        command("--sleep", item["id"])
                command("--quit")
                daemon.wait(30)

    try:
        # Older installations start with just the archive. Migrate on
        # first use and reuse the same files across a complete cold start.
        first = exercise([])
        (cli,) = (state / "cache").glob("lighter-*/bin/lighter")
        original = cli.stat().st_ino
        assert first == exercise(OFFLINE)
        assert cli.stat().st_ino == original
    finally:
        sentinel.close()
    assert not (state / "engine/docker.sock").exists()
    shutil.rmtree(root)
    print(
        "Cached environment started offline. Foreign socket and default context untouched."
    )


if __name__ == "__main__":
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--binary", type=Path, default=Path("dist/devstack-mcp"))
    opts = parser.parse_args()
    run(opts.binary, opts.archive)
