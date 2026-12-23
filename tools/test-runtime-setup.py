"""Check setup with a preloaded runtime, temporary state and untouched Docker context."""

import json
import os
import shutil
import subprocess
import tempfile
import time
from argparse import ArgumentParser
from pathlib import Path

# Hide any installed CLIs from this subprocess only. The empty HOME has no
# mkcert root. No invocation in this test may grant or revoke system trust.
HIDE_TOOLS = """(version 1)(allow default)
(deny file-read* (subpath "/opt/homebrew/Cellar/docker")
  (subpath "/opt/homebrew/Cellar/mkcert") (subpath "/Applications/OrbStack.app")
  (literal "/opt/homebrew/bin/docker") (literal "/usr/local/bin/docker")
  (literal "/opt/homebrew/bin/mkcert") (literal "/usr/local/bin/mkcert"))
(deny network-bind (local ip "*:443") (local ip "*:18443"))
"""


def deny_https(root, command, env, call):
    # Run an actual enrollment through the manager after declining setup.
    # The fixture is a Git repository with one explicitly exposed service.
    app = root / "example"
    subprocess.run(["/usr/bin/git", "init", "-q", app], check=True)
    (app / "compose.yaml").write_text(
        json.dumps(
            {
                "services": {
                    "web": {"image": "node@sha256:" + "a" * 64, "ports": ["3000:3000"]}
                }
            }
        )
    )
    state = root / "state"
    daemon = subprocess.Popen([*command, "--daemon"], env=env)
    try:
        for _ in range(100):
            if (state / "cradle.sock").is_socket():
                break
            assert daemon.poll() is None
            time.sleep(0.05)
        assert (state / "cradle.sock").is_socket()
        assert call("--https-status")["trust"] == "setup"
        assert "Review HTTPS changes" in call("--trust", "declined", success=False)
        proposal = call("--discover", app)
        error = call("--approve", app, proposal["approval"], success=False)
        assert "Set up HTTPS" in error, error
        assert not call("--list")["data"]["projects"]
        assert call("--https-status")["trust"] == "setup"
        assert not (state / "authority").exists()
        assert not (state / "engine").exists()
        assert not list((state / "tls").rglob("*.pem"))
        print("Declined HTTPS left trust unchanged and blocked enrollment")
    finally:
        daemon.terminate()
        daemon.wait(15)


def run():
    parser = ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--binary", type=Path, default=Path("dist/devstack-mcp"))
    parser.add_argument(
        "--fresh",
        action="store_true",
        help="Hide system tools and exercise the pinned downloads",
    )
    args = parser.parse_args()
    if not __debug__:
        parser.error("Run with assertions enabled")
    with tempfile.TemporaryDirectory(prefix="rt-", dir="/private/tmp") as name:
        root = Path(name)
        exe = root / "devstack-mcp"
        shutil.copy2(args.binary, exe)
        docker = root / "docker"
        context = docker / "contexts/meta/foreign"
        context.mkdir(parents=True)
        config = docker / "config.json"
        config.write_text('{"currentContext":"other"}')
        (context / "meta.json").write_text(
            json.dumps(
                {
                    "Name": "other",
                    "Endpoints": {"docker": {"Host": "unix:///tmp/unused.sock"}},
                }
            )
        )
        env = dict(
            os.environ,
            HOME=name,
            DOCKER_CONFIG=str(docker),
            DOCKER_CONTEXT="other",
            DOCKER_HOST="unix:///tmp/unused.sock",
        )

        command = [exe]
        if args.fresh:
            command = ["/usr/bin/sandbox-exec", "-p", HIDE_TOOLS, exe]
            env["CRADLE_RUNNING_ONLY"] = "1"

        def call(*argv, success=True):
            response = subprocess.run(
                [*command, *argv], check=False, env=env, capture_output=True, text=True
            )
            assert (response.returncode == 0) == success, response.stderr
            if success:
                return json.loads(response.stdout)
            return response.stderr

        before = call("--https-status")["readiness"]
        if args.fresh:
            assert not before["docker"] and not before["mkcert"], before
        else:
            assert before["docker"] and before["mkcert"], "Requires both system CLIs"
        assert any(c["name"] == "other" for c in before["contexts"])
        call("--setup-runtime", "local", "declined", args.archive, success=False)
        target = root / "state/cache/lighter.tgz"
        assert not target.exists()
        if args.fresh:
            result = call("--setup-runtime", "download", "--confirmed-in-desktop")
        else:
            result = call(
                "--setup-runtime", "local", "--confirmed-in-desktop", args.archive
            )
        assert result["ok"] and result["version"]
        assert target.is_file() and target.stat().st_size == args.archive.stat().st_size
        (runtime,) = target.parent.glob("lighter-*")
        cli = runtime / "bin/lighter"
        image = runtime / "share/lighter/rootfs.ext4"
        kernel = runtime / "share/lighter/Image"
        original = (cli.stat().st_ino, image.stat().st_ino)
        # A fresh readiness VM must reuse the original installation. Deny
        # extraction in the child so re-extracting to a throwaway path fails too.
        original_command = command
        profile = HIDE_TOOLS if args.fresh else "(version 1)(allow default)"
        profile += '(deny process-exec (literal "/usr/bin/tar") (literal "/usr/bin/bsdtar"))'
        command = ["/usr/bin/sandbox-exec", "-p", profile, exe]
        blocked = subprocess.run(
            [*command[:-1], "/usr/bin/tar", "--version"], capture_output=True
        )
        assert blocked.returncode != 0, "Sandbox did not block extraction"
        checked = call("--setup-runtime", "check", "--confirmed-in-desktop")
        assert checked == result
        assert (cli.stat().st_ino, image.stat().st_ino) == original
        command = original_command
        print("Second readiness check reused the verified runtime without tar")
        # Change a guest file outside the signed app. Checking the CLI and
        # bundle alone would miss this. Repair from the original local archive.
        with kernel.open("r+b") as out:
            first = out.read(1)
            out.seek(0)
            out.write(bytes([first[0] ^ 1]))
        assert call("--setup-runtime", "check", "--confirmed-in-desktop") == result
        with kernel.open("rb") as repaired:
            assert repaired.read(1) == first
        assert image.stat().st_ino != original[1]
        print("Repaired a modified guest kernel from the cached release")
        after = call("--https-status")["readiness"]
        assert after["runtime_cached"] and after["last_checked"] == result["version"]
        assert not (root / "state/engine").exists()
        assert config.read_text() == '{"currentContext":"other"}'
        assert not (root / "state/authority").exists()
        if args.fresh:
            for name in ("docker", "mkcert"):
                path = target.parent / name
                assert after[name] == str(path) and path.stat().st_mode & 0o777 == 0o700
            deny_https(root, command, env, call)
        print(
            "Consent, installation, cached readiness and context preservation passed",
            checked,
        )


if __name__ == "__main__":
    run()
