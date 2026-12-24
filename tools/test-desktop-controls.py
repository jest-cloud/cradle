"""Exercise a private manager on a Mac with existing trust. No trust or desktop client edits."""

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

compose = runpy.run_path(str(Path(__file__).with_name("test-compose.py")))


def inventory_test():
    # Compile before starting the VM. Cargo's binary path includes a build hash.
    artifacts = sp.check_output(
        [
            "cargo", "test", "--release", "--locked", "-p", "cradle-build",
            "--bin", "cradle-build", "--no-run", "--message-format=json",
        ],
        cwd=Path(__file__).resolve().parents[1],
        text=True,
    )
    (binary,) = [
        v["executable"]
        for v in map(json.loads, artifacts.splitlines())
        if v.get("executable") and v["target"]["name"] == "cradle-build"
    ]
    return binary


def exercise(binary, archive, inventory=None):
    root = Path(tempfile.mkdtemp(prefix="cradle-ui-", dir="/private/tmp"))
    print("Disposable test root", root, flush=True)
    exe = root / "devstack-mcp"
    shutil.copy2(binary, exe)
    state = root / "state"
    (state / "cache").mkdir(parents=True)
    dmx_test.cache_runtime(archive, state)
    (root / ".cradle-worktree").touch()
    daemon = sp.Popen([exe, "--daemon"])
    ids = []
    success = False

    def bridge(*argv, refused=False):
        response = json.loads(sp.check_output([exe, *argv], text=True))
        assert bool(response.get("ok", True)) != refused, (
            argv[0],
            response.get("error"),
        )
        return response.get("data", response)

    def row(key):
        return next(v for v in bridge("--list")["projects"] if v["id"] == key)

    def wait(key, expected="ready"):
        end = time.monotonic() + 380
        while time.monotonic() < end:
            item = row(key)
            if (
                item["state"] == expected
                and not item.get("job")
                and (expected != "ready" or item.get("url"))
            ):
                return item
            assert item["state"] != "failed", item.get("latest_event")
            time.sleep(1)
        raise RuntimeError("Timed out waiting for " + expected)

    try:
        for _ in range(200):
            if (state / "cradle.sock").exists():
                break
            time.sleep(0.05)
        assert daemon.poll() is None and (state / "cradle.sock").exists()
        for name in ("ledger", "letters", "broken", "limited"):
            path = root / name
            compose["fixture"](path)
            spec = path / "compose.yaml"
            doc = json.loads(spec.read_text())
            web = doc["services"]["web"]
            web["command"][2] = (
                "console.log('ready credential=secret-marker');" + web["command"][2]
            )
            if name == "limited":
                # Touch more memory than this private service may use. The
                # engine's OOM flag must take precedence over a failed probe.
                web["mem_limit"] = "64m"
                web["command"][2] = "globalThis.load=Buffer.alloc(192*1024*1024,7);" + web["command"][2]
            web["healthcheck"] = {
                "test": [
                    "CMD",
                    "node",
                    "-e",
                    "process.exit(1)" if name == "broken" else "process.exit(0)",
                ],
                "retries": 1,
            }
            spec.write_text(json.dumps(doc))
            view = bridge("--discover", path)
            bridge("--approve", path, view["approval"])
            key = view["id"]
            ids.append(key)
            bridge("--start", path)
            failure = name in ("broken", "limited")
            entry = wait(key, "failed" if failure else "ready")
            if name == "limited":
                assert "ran out of memory" in entry["latest_event"] and not entry.get("url")
            print(
                "Expected startup failure" if failure else "Started",
                name,
                flush=True,
            )
        selected, peer, broken, limited = ids
        if inventory:
            result = sp.check_output(
                [
                    inventory, "--ignored", "--nocapture", "--exact",
                    "projects::inventory::tests::installed_dashboard_lists_the_active_environment_and_its_containers",
                ],
                env=dict(os.environ, CRADLE_TEST_BRIDGE=str(exe)),
                text=True,
                timeout=90,
            )
            assert "1 passed" in result, result
            print(result, flush=True)
        for key in (broken, limited):
            check = bridge("--diagnose", key)
            assert check["first"] == "web" and check["rolled_back"], check
        first, second = row(selected)["url"], row(peer)["url"]
        original = compose["probe"](first)[0]
        other = compose["probe"](second)[0]
        assert other.split("/")[1] == original.split("/")[1]
        data = bridge("--diagnose", selected)
        assert [r["service"] for r in data["rows"]] == ["pdf", "web"]
        assert data["rows"][1]["depends_on"] == ["ledger.pdf"]
        assert "logs" not in data["rows"][0] and data["rows"][1]["logs"]
        assert "secret-marker" not in json.dumps(data) and "[redacted]" in json.dumps(
            data
        )
        result = bridge("--retry-service", selected, "web", "--confirmed-in-desktop")
        assert result["rows"][1]["status"] == "Readiness passed"
        bridge(
            "--retry-service", selected, "pdf", "--confirmed-in-desktop", refused=True
        )
        bridge("--timed-pin", selected, "30")
        protected = row(selected)
        assert protected["held"] and protected["pinned"] and protected["pin_until"]
        bridge("--quit", refused=True)
        assert daemon.poll() is None and compose["probe"](second)[0] == other
        blocked = bridge("--impact", selected, "pdf")
        assert blocked["blocked"]
        bridge(
            "--apply-private",
            selected,
            "pdf",
            blocked["token"],
            "--confirmed-in-desktop",
            refused=True,
        )
        bridge("--unpin", selected)
        preview = bridge("--impact", selected, "pdf")
        assert preview["callers"] == ["web"] and set(preview["restart"]) == {
            "web",
            "pdf",
        }
        assert preview["additional_mib"] >= 128 and not preview["blocked"], preview
        bridge(
            "--apply-private",
            selected,
            "pdf",
            "stale",
            "--confirmed-in-desktop",
            refused=True,
        )
        assert compose["probe"](first)[0] == original
        bridge(
            "--apply-private",
            selected,
            "pdf",
            preview["token"],
            "--confirmed-in-desktop",
        )
        changed = wait(selected)
        assert changed["url"] == first and not changed["private_options"]
        assert compose["probe"](first)[0] != original
        assert compose["probe"](second)[0] == other
        print(
            "Quit refusal, timed pin, redaction, failed dependency, targeted health retry and private replacement passed"
        )
        bridge("--timed-pin", selected, "30")
        assert bridge("--quit-all")["stopped"]
        assert daemon.wait(30) == 0
        for socket in ("cradle.sock", "engine/docker.sock", "engine/dmx.sock"):
            assert not (state / socket).exists(), socket
        assert (state / "engine-disk").exists()
        daemon = sp.Popen([exe, "--daemon"])
        for _ in range(200):
            if (state / "cradle.sock").exists():
                break
            time.sleep(0.05)
        assert daemon.poll() is None and (state / "cradle.sock").exists()
        for key in (selected, peer):
            item = row(key)
            assert item["state"] == "sleeping" and not item["held"] and not item["pinned"]
        assert not (state / "engine/docker.sock").exists()
        print("Quit stopped both environments, the shared provider and VM. Reopen kept the disk and cleared holds.")
        success = True
    finally:
        for key in ids if daemon.poll() is None else []:
            entry = row(key)
            if entry.get("pinned"):
                bridge("--unpin", key)
            if entry["state"] == "ready":
                bridge("--sleep", key)
        if daemon.poll() is None:
            bridge("--quit")
            daemon.wait(30)
        if success and not (state / "engine/docker.sock").exists():
            shutil.rmtree(root)
        else:
            print("Retained private test state", root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--binary", type=Path, default=Path("dist/devstack-mcp"))
    parser.add_argument("--inventory", action="store_true", help="Also test live dashboard attribution")
    options = parser.parse_args()
    exercise(options.binary, options.archive, inventory_test() if options.inventory else None)
