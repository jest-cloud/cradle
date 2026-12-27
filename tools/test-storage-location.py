"""Move a disposable engine to another drive, unplug that drive and move back.

Requires the normal Apple silicon runtime prerequisites, existing local HTTPS
trust and the validation venv. The drives are disk images in a temporary
folder. No real drive is written to.
"""

import dmx_test
import argparse
import runpy
import shutil
import subprocess as sp
import tempfile
import time
from pathlib import Path

BASE = Path(__file__).resolve().parents[1]
disk = runpy.run_path(str(BASE / "tools/test-engine-disk.py"))
Lab, wait, fixture = disk["Lab"], disk["wait"], disk["fixture"]


class Drive:
    def __init__(self, root, name, kind, size):
        self.image, self.folder = root / f"{name}.sparseimage", root / name
        self.folder.mkdir()
        sp.run(
            ["/usr/bin/hdiutil", "create", "-quiet", "-size", size, "-type", "SPARSE",
             "-fs", kind, "-volname", name, self.image],
            check=True,
        )
        self.attach()

    def attach(self):
        sp.run(
            ["/usr/bin/hdiutil", "attach", "-quiet", "-nobrowse", "-mountpoint", self.folder, self.image],
            check=True,
        )

    def detach(self, *force):
        sp.run(["/usr/bin/hdiutil", "detach", "-quiet", self.folder, *force], check=True)


def exercise(lab, drive, other):
    site = lab.root / "site"
    engine = lab.state / "engine"
    seen = 0

    def visits():
        # The page counts in its database. Lost data would start over.
        nonlocal seen
        url = lab.listed()[str(site)]["url"]
        page = sp.check_output(
            ["/usr/bin/curl", "-qfsS", "--noproxy", "*", "--max-time", "30", url], text=True
        )
        count = int(page.split(":")[1])
        assert count > seen, (count, seen)
        seen = count

    def ready():
        row = lab.listed()[str(site)]
        assert row["state"] != "failed", row["latest_event"]
        return row["state"] == "ready" and row["url"] and not row["job"]

    def answers():
        # A manager that starts over refuses connections for a moment.
        try:
            visits()
        except (sp.CalledProcessError, KeyError, ValueError):
            return False
        return True

    def refused(*args):
        result = sp.run([lab.exe, *args], check=False, capture_output=True, text=True, timeout=30)
        said = result.stdout + result.stderr
        assert result.returncode or '"ok":false' in said, said
        return said

    def storage(choice):
        return "--storage", str(choice), "--confirmed-in-desktop"

    def move(choice):
        began = time.monotonic()
        lab.bridge(*storage(choice))

        def finished():
            state = lab.bridge("--list")["storage_move"]
            assert state["error"] is None, state
            return state["active"] is None

        wait(finished, 120)
        wait(ready, 120)
        visits()
        print(f"Moved to {choice} and answered again in {time.monotonic() - began:.0f}s.")
        return lab.bridge("--https-status")["storage"]

    fixture(site)
    lab.approve(site)
    lab.bridge("--start", site)
    wait(ready, 200)
    lab.bridge("--pin", site)
    for _ in range(5):
        visits()
    assert "APFS" in refused(*storage(other.folder))
    assert "already" in refused(*storage("default"))

    now = move(drive.folder)
    moved = drive.folder / "Cradle/engine"
    assert engine.is_symlink() and engine.resolve() == moved
    assert not now["default"] and now["folder"] == str(moved.parent)
    assert lab.listed()[str(site)]["pinned"]
    image = moved / "data.img"
    assert image.stat().st_size == 256 << 30 and image.stat().st_blocks * 512 < 8 << 30
    assert "old copy" in refused(*storage("default"))
    assert now["previous"]["available"]
    lab.bridge(*storage("delete-old"))
    assert not (lab.state / "engine-previous").exists() and image.exists()

    # The next manager starts without the drive.
    lab.bridge("--quit-all")
    lab.daemon.wait(30)
    drive.detach()
    said = refused("--start", site)
    assert "Cradle’s data" in said, said
    assert not any(drive.folder.iterdir())
    assert not lab.bridge("--https-status")["storage"]["available"]
    drive.attach()
    lab.bridge("--start", site)
    wait(ready, 120)
    visits()
    print("Refused to start without the drive, and kept the data when it came back.")

    def engine_ended():
        found = sp.run(["/usr/bin/pgrep", "-f", f"{lab.root.name}/state/cache/.*dmx daemon"], check=False, capture_output=True)
        return found.returncode == 1

    drive.detach("-force")
    wait(engine_ended, 30)
    drive.attach()
    wait(answers, 60)
    print("Restored the environment after its drive was unplugged and connected again.")
    # This one ends before it can notice, and leaves the engine behind.
    drive.detach("-force")
    sp.run(["/usr/bin/pkill", "-KILL", "-f", f"{lab.exe} --daemon"], check=True)
    assert not engine_ended()
    time.sleep(1)
    row = lab.listed()[str(site)]
    assert row["state"] == "failed" and "isn’t connected" in row["latest_event"], row
    drive.attach()
    wait(answers, 60)
    print("A manager that started without the drive restored it too.")
    # A drive that is back before anyone looked still means a new engine.
    drive.detach("-force")
    drive.attach()
    time.sleep(4)
    wait(answers, 60)

    now = move("default")
    assert now["default"] and not engine.is_symlink()
    lab.bridge(*storage("delete-old"))
    assert not moved.parent.exists()
    lab.bridge("--quit-all")


def run(binary, cache):
    if not __debug__:
        raise RuntimeError("Run without -O so all assertions are enabled")
    root = Path(tempfile.mkdtemp(prefix="cr-move-", dir="/private/tmp"))
    print("Private manager", root, flush=True)
    drives, lab = [], None
    try:
        drives.append(Drive(root, "drive", "APFS", "40g"))
        drives.append(Drive(root, "older", "HFS+", "100m"))
        lab = Lab(root, binary)
        (lab.state / "cache").mkdir(exist_ok=True)
        dmx_test.cache_runtime(cache, lab.state)
        exercise(lab, *drives)
    finally:
        if lab:
            sp.run([lab.exe, "--quit-all"], check=False, capture_output=True, timeout=90)
            sp.run(["/usr/bin/pkill", "-f", f"{lab.exe} --daemon"], check=False)
            time.sleep(1)
            assert not (lab.state / "engine/dmx.sock").exists(), f"A VM still runs in {root}"
        for drive in drives:
            if drive.folder.is_mount():
                drive.detach("-force")
        shutil.rmtree(root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=BASE / "dist/devstack-mcp")
    parser.add_argument("--cache", type=Path)
    args = parser.parse_args()
    run(args.binary, args.cache or BASE / "dist/state/cache/dmx.tgz")
