"""Launch a previously unregistered worktree with one desktop command in a disposable VM."""

import argparse
import json
from pathlib import Path
import runpy
import subprocess as sp
import time

import dmx_test

fixtures = runpy.run_path(str(Path(__file__).with_name("test-agent-add.py")))
base = fixtures["base"]


def launch(lab):
    dmx_test.cache_runtime(base / "dist/state/cache/dmx.tgz", lab.state)
    (lab.state / "limits.json").write_text(
        json.dumps(dict(environments=4, workload_mib=2048, engine_mib=4096, engine_cpus=2))
    )
    main = lab.root / "site"
    source = fixtures["SITE"].replace("image: python:3.13-alpine", "build: .")
    fixtures["repository"](main, source + """    depends_on: [one, two]
  one:
    image: python:3.13-alpine
    command: ["sleep", "360"]
  two:
    image: python:3.13-alpine
    command: ["sleep", "360"]
""")
    (main / "Dockerfile").write_text("FROM python:3.13-alpine\nCOPY deps.txt /deps.txt\n")
    (main / "deps.txt").write_text("first")
    (main / ".dockerignore").write_text("src/\n")
    fixtures["git"](main, "add", "Dockerfile", ".dockerignore", "deps.txt")
    fixtures["git"](main, "commit", "-qm", "Build from the dependency file")
    member = fixtures["worktree"](main, "feature")
    (member / "src/deep/index.html").write_text("Worktree only")
    lab.approve(main)
    assert str(member) not in lab.listed()

    def wait_for(state):
        end = time.monotonic() + 200
        while time.monotonic() < end:
            rows = lab.listed()
            assert rows[str(main)]["state"] == "stopped"
            row = rows[str(member)]
            assert row["state"] != "failed", row["events"]
            if row["state"] == state and not row.get("job"):
                return row
            time.sleep(1)
        raise RuntimeError(f"Timed out waiting for {state}")

    try:
        lab.bridge("--start-worktree", member, "feature", main)
        ready = wait_for("ready")
        url = ready["url"]
        assert not ready.get("leases") and url.startswith("https://")
        response = sp.check_output(
            ["/usr/bin/curl", "-q", "--noproxy", "*", "--fail", "--max-time", "8",
             "--silent", "--show-error", url.rstrip("/") + "/deep/index.html"], text=True
        )
        assert response == "Worktree only"
        print("First Start served the selected worktree over trusted HTTPS")
        record, = lab.state.glob("image-*.json")
        previous = (record.stat().st_mtime_ns, record.read_bytes())
        lab.bridge("--sleep", member)
        assert wait_for("sleeping")["wake_url"] == url
        (member / "src/deep/index.html").write_text("Mounted edit")
        lab.bridge("--start", member)
        assert wait_for("ready")["url"] == url
        assert previous == (record.stat().st_mtime_ns, record.read_bytes())
        assert sp.check_output(
            ["/usr/bin/curl", "-q", "--noproxy", "*", "--fail", "--max-time", "8",
             "--silent", "--show-error", url.rstrip("/") + "/deep/index.html"], text=True
        ) == "Mounted edit"
        print("Start reused the local image, served the edit and restored the URL")
        lab.bridge("--sleep", member)
        wait_for("sleeping")
        (member / "deps.txt").write_text("second")
        lab.bridge("--start", member)
        assert wait_for("ready")["url"] == url
        assert previous[1] != record.read_bytes()
        print("Changing a dependency rebuilt the worktree image")

        # Reuse the warm image so elapsed time measures the health check,
        # not a download or initial VM boot.
        blocked = lab.root / "blocked"
        fixtures["repository"](blocked, "x-cradle-health-timeout-seconds: 3\n" +
                               fixtures["SITE"] +
                               "    healthcheck: {test: [CMD, 'false'], retries: 200, interval: 3s}\n")
        lab.approve(blocked)
        started = time.monotonic()
        lab.bridge("--start", blocked)
        while time.monotonic() - started < 30:
            state = lab.listed()[str(blocked)]
            if state["state"] == "failed":
                assert state["first_failure"] == "web"
                assert not state.get("held") and not state.get("leases")
                break
            time.sleep(1)
        else:
            raise AssertionError("A failing health check ignored the configured time limit")
        print("A 200-attempt health check failed promptly without interrupting its peer")
        assert lab.listed()[str(member)]["url"] == url
    except sp.CalledProcessError as error:
        raise RuntimeError(error.stderr) from error
    finally:
        lab.bridge("--quit-all")
        lab.daemon.wait(90)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=base / "dist/devstack-mcp")
    fixtures["run"](launch, parser.parse_args().binary)
