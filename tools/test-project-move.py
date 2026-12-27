"""Move a project with a linked worktree to another drive, then reconnect it.

Requires the normal Apple silicon runtime prerequisites, existing local HTTPS
trust and the validation venv. Pass the helper of an earlier version with
--previous to enroll the project there first and test the update too. The drive
is a disk image in a temporary folder. No real drive is written to.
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
Lab, wait, fixture, git = (disk[name] for name in ("Lab", "wait", "fixture", "git"))
Drive = runpy.run_path(str(BASE / "tools/test-storage-location.py"))["Drive"]


def exercise(lab, drive, current):
    home = lab.root / "home"
    home.mkdir()
    main, linked = home / "shop", home / "shop-returns"
    fixture(main)
    git(main, "commit", "-qm", "Base")
    # The linked worktree keeps its own database, and both keep their files.
    git(main, "worktree", "add", "-q", "-b", "returns", linked)
    seen = {}

    def row(path):
        return lab.listed()[str(path)]

    def settled(path):
        now = row(path)
        assert now["state"] != "failed", now["latest_event"]
        return now if now["state"] == "ready" and now["url"] and not now["job"] else None

    def visit(path):
        # The page counts in the project's database. Lost data starts over.
        lab.bridge("--start", path)
        now = wait(lambda: settled(path), 200)
        page = sp.check_output(
            ["/usr/bin/curl", "-qfsS", "--noproxy", "*", "--max-time", "30", now["url"]], text=True
        )
        count = int(page.split(":")[1])
        assert count > max(seen.values(), default=0), (count, seen)
        seen[path] = count

    def sleep(*paths):
        for path in paths:
            lab.bridge("--sleep", path)
            wait(lambda: row(path)["state"] == "sleeping" and not row(path)["job"], 60)

    def identity(path):
        now = row(path)
        assert not now["missing"], now
        shared = [s["key"] for s in now["instances"] if s["name"] == "db"]
        return now["id"], now["host"], now["branch"], shared

    def restart(binary=None):
        lab.bridge("--quit-all")
        lab.daemon.wait(30)
        if binary:
            shutil.copy2(binary, lab.root / "next")
            (lab.root / "next").replace(lab.exe)
        lab.launch()

    def move(folder, *confirm):
        result = sp.run(
            [lab.exe, "--move-project", before[0][0], folder, *confirm],
            check=False, capture_output=True, text=True, timeout=60,
        )
        return result.stdout + result.stderr

    review = lab.bridge("--discover-project", main)
    lab.bridge("--save-project", main, review["approval"])
    wait(lambda: str(linked) in lab.listed(), 60)
    for path in (main, linked):
        visit(path)
    before = [identity(main), identity(linked)]
    sleep(main, linked)
    if current:
        restart(current)
        assert [identity(main), identity(linked)] == before
        print("The update kept both environments.")

    # The usual way to move: copy everything, then leave a link behind.
    to = drive.folder / "home"
    sp.run(["/bin/cp", "-Rp", home, to], check=True)
    assert "still where" in move(to / "shop")
    home.rename(lab.root / "old")
    home.symlink_to(to)
    now = row(main)
    assert now["missing"] and now["leads_to"] == str(to / "shop"), now
    assert "worktree repair" in move(home / "shop")
    git(to / "shop", "worktree", "repair", to / "shop-returns")
    git(lab.root, "clone", "-q", to / "shop", drive.folder / "clone")
    assert "history doesn’t match" in move(drive.folder / "clone")
    found = lab.bridge("--move-project", before[0][0], home / "shop")
    assert (found["from"], found["to"]) == (str(main), str(to / "shop")), found
    assert len(found["worktrees"]) == 2 and row(main)["missing"], "Moved before anyone confirmed"
    assert '"ok":true' not in move(home / "shop", "0" * 64, "--confirmed-in-desktop")
    assert '"ok":true' not in move(home / "shop", found["token"], "yes")
    lab.bridge("--move-project", before[0][0], home / "shop", found["token"], "--confirmed-in-desktop")
    main, linked = to / "shop", to / "shop-returns"
    assert [identity(main), identity(linked)] == before
    assert len(lab.listed()) == 2
    for path in (main, linked):
        visit(path)
    # A session that still works in the old folder reaches the same place.
    agent = lab.client(home / "shop")
    assert agent.call("inspect")["environment_id"] == before[0][0]
    print("The move kept both environments, their addresses and the data.")

    sleep(main, linked)
    number = main.stat().st_dev
    drive.detach("-force")
    assert row(main)["missing"]
    others = []
    while not others or main.stat().st_dev == number:
        assert len(others) < 6, "The drive kept its device number"
        if others:
            drive.detach()
        others.append(Drive(lab.root, f"other-{len(others)}", "APFS", "40m"))
        drive.attach()
    try:
        assert [identity(main), identity(linked)] == before
        visit(main)
        sleep(main)
        restart()
        assert [identity(main), identity(linked)] == before
        visit(linked)
        assert not git(main, "status", "--porcelain")
        print("The drive came back with another device number, and nothing changed.")
        lab.bridge("--quit-all")
    finally:
        for other in others:
            other.detach("-force")


def run(binary, previous, cache):
    if not __debug__:
        raise RuntimeError("Run without -O so all assertions are enabled")
    root = Path(tempfile.mkdtemp(prefix="cr-project-", dir="/private/tmp"))
    print("Private manager", root, flush=True)
    drive, lab = None, None
    try:
        drive = Drive(root, "drive", "APFS", "200m")
        lab = Lab(root, previous or binary)
        (lab.state / "cache").mkdir(exist_ok=True)
        dmx_test.cache_runtime(cache, lab.state)
        exercise(lab, drive, binary if previous else None)
    except sp.CalledProcessError as error:
        print(error.stdout, error.stderr)
        raise
    finally:
        if lab:
            for client in lab.clients:
                client.close()
            sp.run([lab.exe, "--quit-all"], check=False, capture_output=True, timeout=90)
            sp.run(["/usr/bin/pkill", "-f", f"{lab.exe} --daemon"], check=False)
            time.sleep(1)
            assert not (lab.state / "engine/dmx.sock").exists(), f"A VM still runs in {root}"
        if drive and drive.folder.is_mount():
            drive.detach("-force")
        shutil.rmtree(root)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=BASE / "dist/devstack-mcp")
    parser.add_argument("--previous", type=Path)
    parser.add_argument("--cache", type=Path)
    args = parser.parse_args()
    run(args.binary, args.previous, args.cache or BASE / "dist/state/cache/dmx.tgz")
