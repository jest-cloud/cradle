"""Compare the example apps in disposable managers, or observe real plan decisions."""

import argparse
import ctypes
import hashlib
import json
import platform
import re
import runpy
import shutil
import subprocess as sp
import time
from concurrent.futures import ThreadPoolExecutor, wait
from pathlib import Path
from statistics import median
from threading import Event, Lock

BASE = Path(__file__).resolve().parents[1]
catalog = runpy.run_path(str(BASE / "tools/test-catalog.py"))


def duplicate(machine, paths):
    # Keep the actual health checks, images and workloads. Letters gets its own
    # catalog entry. Ledger invoices already has a private renderer, so only
    # what its project shares needs a second copy.
    letters, invoices = paths[1:]
    block = machine.split("[providers.pdf-v8]", 1)[1].split("[providers.", 1)[0]
    machine += f"\n[providers.letters-pdf-v8]{block}"
    for file, old, new, count in (
        (letters / "cradle.toml", r'"pdf-v8"', '"letters-pdf-v8"', 1),
        (invoices / "cradle.toml", r'scope = "project"', 'scope = "worktree"', 1),
        (invoices / "compose.yaml", r"    x-cradle:\n(      .*\n)+", "", 2),
    ):
        text, found = re.subn(old, new, file.read_text())
        assert found == count, (file, found)
        file.write_text(text)
    for checkout in (letters, invoices):
        catalog["git"](checkout, "commit", "-qam", "Use dedicated service instances")
    return machine


def host():
    pressure, swap = sp.check_output(
        [
            "/usr/sbin/sysctl",
            "-n",
            "kern.memorystatus_vm_pressure_level",
            "vm.swapusage",
        ],
        text=True,
        timeout=3,
    ).splitlines()
    match = re.search(r"\bused\s*=\s*(\d+(?:\.\d+)?)M\b", swap)
    if pressure not in {"1", "2", "4"} or not match:
        raise RuntimeError("Unknown macOS pressure or swap reading")
    return {"pressure": int(pressure), "swap_mib": float(match[1])}


def check_shortfall(app, plan, emit):
    # A plan is not a reservation. Lower the disposable manager's limit
    # before submitting it. The manager has no runtime to boot, even on a bug.
    assert not (app.state / "cache/lighter.tgz").exists()
    assert plan["additional_mib"] == 1920
    app.bridge("--limits", "4", "1024")
    try:
        before = host()
        denial = app.clients[0].call(
            "start",
            plan_id=plan["plan_id"],
            request_id=catalog["fresh"](),
            denied="CAPACITY",
        )
        after = host()
        assert (
            "Needs 1920 MiB with 1024 MiB available. Short by 896 MiB."
            in denial["message"]
        )
        assert not (app.state / "engine/docker.sock").exists()
        if before["pressure"] == after["pressure"]:
            assert ("critical memory pressure" in denial["message"]) == (
                after["pressure"] == 4
            )
            emit({"start": "deny", "limit_mib": 1024, "shortfall_mib": 896, **after})
        else:
            emit({"unstable": [before, after]})
    finally:
        app.bridge("--limits", "4", "5120")


def watch(binary, seconds, emit):
    # Compare only decisions bracketed by two matching pressure readings.
    levels = []
    with catalog["session"](binary, duplicate, runtime=False) as app:
        deadline = time.monotonic() + seconds
        while True:
            before = host()
            plan = app.clients[0].call("plan")
            after = host()
            assert not (app.state / "engine/docker.sock").exists()
            if before["pressure"] == after["pressure"]:
                level = after["pressure"]
                blockers = plan["blockers"]
                if level == 4:
                    assert len(blockers) == 1 and blockers[0]["code"] == "CAPACITY"
                    assert "critical memory pressure" in blockers[0]["message"]
                else:
                    assert not blockers, blockers
                emit(
                    {
                        "plan": "deny" if blockers else "allow",
                        **after,
                        "additional_mib": plan["additional_mib"],
                    }
                )
                if not levels or levels[-1] != level:
                    levels.append(level)
                    check_shortfall(app, plan, emit)
            else:
                emit({"unstable": [before, after]})
            if time.monotonic() >= deadline:
                break
            time.sleep(min(5, max(0, deadline - time.monotonic())))
    return {
        "observed_pressure": levels,
        "critical_then_plannable": 4 in levels
        and any(n != 4 for n in levels[levels.index(4) :]),
    }


MIB = 1024**2


class Usage(ctypes.Structure):
    # macOS sys/resource.h, rusage_info_v0. Request this exact version.
    _fields_ = [
        ("uuid", ctypes.c_uint8 * 16),
        ("counters", ctypes.c_uint64 * 7),
        ("phys_footprint", ctypes.c_uint64),
        ("times", ctypes.c_uint64 * 2),
    ]


def footprint(pid):
    record = Usage()
    if ctypes.CDLL(None).proc_pid_rusage(pid, 0, ctypes.byref(record)) != 0:
        raise RuntimeError("Cannot measure Lighter physical footprint")
    assert record.phys_footprint > 0
    return record.phys_footprint


def sample_vm(engine, previous):
    # The desktop resource API needs a ready checkout. Follow the same VM
    # directly so a slow pull, a build or a blocked manager cannot hide a peak.
    pid_file = engine / "lighter.pid"
    if previous is None and not pid_file.exists():
        return None, None
    pid = int(pid_file.read_text().strip())
    assert pid > 1 and previous in {None, pid}, "Lighter VM changed"
    name = sp.check_output(
        ["/bin/ps", "-p", str(pid), "-o", "comm="], text=True, timeout=2
    )
    assert name.strip().endswith("/lighter.app/Contents/MacOS/lighter")
    children = sp.run(
        ["/usr/bin/pgrep", "-P", str(pid), "-x", "lighter"],
        check=False,
        capture_output=True,
        text=True,
        timeout=2,
    )
    if children.returncode == 1 and previous is None:
        return None, None
    children.check_returncode()
    pids = {pid, *map(int, children.stdout.split())}
    assert len(pids) >= 2
    return pid, sum(map(footprint, pids))


def preflight(minimum, smoke=False):
    reading = host()
    reading["disk_gib"] = shutil.disk_usage("/private/tmp").free / (1024 * MIB)
    if reading["pressure"] > (2 if smoke else 1) or reading["disk_gib"] < minimum:
        raise RuntimeError(f"Outside pressure or disk limits for this run: {reading}")
    return reading


def probe(urls):
    markers = [
        b"<footer>Thank you for your business</footer>",
        b"Shared PDF renderer is ready",
        b"<footer>New invoice footer</footer>",
    ]
    for url, marker in zip(urls, markers):
        body = sp.check_output(
            ["/usr/bin/curl", "-qfsS", "--noproxy", "*", "--max-time", "3", url]
        )
        assert marker in body, "A live peer failed its identity check"


def measure(app, layout, emit, smoke):
    phase = "cold"
    samples, desktop = [], []
    stop = Event()

    def monitor():
        pid, last = None, time.monotonic()
        while not stop.is_set():
            now = time.monotonic()
            assert now - last < 4, "Monitoring gap"
            last = now
            current, urls = phase, list(app.urls)
            reading = preflight(10, smoke)
            pid, value = sample_vm(app.state / "engine", pid)
            assert value or current == "cold", "Missing Lighter footprint"
            probe(urls)
            row = dict(
                layout=layout,
                phase=current,
                host_bytes=value,
                probes=len(urls),
                **reading,
            )
            samples.append(row)
            emit(row)
            stop.wait(max(0, now + 1 - time.monotonic()))

    def checkpoint():
        if observer.done():
            observer.result()
        preflight(10 if app.urls else 17, smoke)

    def advance(name, start=False, seconds=0):
        nonlocal phase
        phase = name
        then = time.monotonic()
        print(layout, name, flush=True)
        checkpoint()
        if start:
            app.start(checkpoint)
        if seconds:
            check = catalog["check_invoice"]
            check(app.urls[0], "Thank you for your business")
            if len(app.urls) == 3:
                checkpoint()
                check(app.urls[2], "New invoice footer")
            for instant in range(0, seconds, 5):
                observer_wait(then + instant)
                resources = app.resources()
                count = len(resources["services"])
                assert resources["excluded"] == 0
                assert resources["host_bytes"] > 0 and resources["container_bytes"] > 0
                row = {
                    "layout": layout,
                    "phase": name,
                    "containers": count,
                    "desktop_host_bytes": resources["host_bytes"],
                    "container_bytes": resources["container_bytes"],
                }
                desktop.append(row)
                emit(row)
            observer_wait(then + seconds)
        duration = time.monotonic() - then
        emit({"layout": layout, "phase": name, "duration": duration})
        return duration

    def observer_wait(deadline):
        if wait([observer], timeout=max(0, deadline - time.monotonic())).done:
            observer.result()

    preflight(17, smoke)
    with ThreadPoolExecutor(max_workers=1) as pool:
        observer = pool.submit(monitor)
        try:
            cold = advance("cold", start=True)
            warm = advance("warm", seconds=10 if smoke else 60)
            advance("single", seconds=10 if smoke else 30)
            advance("letters", start=True)
            advance("second", seconds=5)
            advance("invoices", start=True)
            advance("settle", seconds=5 if smoke else 10)
            advance("loaded", seconds=10 if smoke else 30)
        finally:
            stop.set()
            observer.result()
    return describe(samples, desktop, cold, warm, smoke)


# Containers in each steady phase. Ledger runs six, Letters adds its own app and
# a duplicated layout repeats the renderer, then assets, database and cache.
CONTAINERS = {"shared": [6, 6, 7, 10, 10], "duplicated": [6, 6, 8, 14, 14]}


def describe(samples, desktop, cold, warm, smoke=False, containers=CONTAINERS):
    def values(phase):
        return [
            r["host_bytes"] / MIB
            for r in samples
            if r["phase"] == phase and r["host_bytes"]
        ]

    layout = samples[0]["layout"]
    expected = containers[layout]
    counts = {}
    for phase, count in zip(
        ("warm", "single", "second", "settle", "loaded"), expected, strict=True
    ):
        observed = {r["containers"] for r in desktop if r["phase"] == phase}
        assert observed == {count}, (phase, observed, count)
        counts[phase] = observed.pop()
    single, loaded = values("single"), values("loaded")
    assert min(len(single), len(loaded)) >= (7 if smoke else 25)
    assert len(values("warm")) >= (7 if smoke else 50)
    assert all(r["probes"] == 3 for r in samples if r["phase"] == "loaded")
    levels = sorted({r["pressure"] for r in samples})
    assert set(levels) <= ({1, 2} if smoke else {1})
    swap = [r["swap_mib"] for r in samples]
    return {
        "smoke": smoke,
        "pressure": levels,
        "containers": counts,
        "cold_start_s": cold,
        "warm_s": warm,
        "cold_peak_mib": max(values("cold")),
        "warm_peak_mib": max(values("warm")),
        "single_mib": median(single),
        "loaded_mib": median(loaded),
        "loaded_peak_mib": max(loaded),
        "loaded_container_mib": median(
            r["container_bytes"] / MIB for r in desktop if r["phase"] == "loaded"
        ),
        "peak_mib": max(r["host_bytes"] or 0 for r in samples) / MIB,
        "probes": [sum(r["probes"] > i for r in samples) for i in range(3)],
        "min_swap_mib": min(swap),
        "max_swap_mib": max(swap),
    }


def compare(arms):
    shared, duplicated = arms["shared"], arms["duplicated"]
    span = max(r["max_swap_mib"] for r in arms.values()) - min(
        r["min_swap_mib"] for r in arms.values()
    )
    reasons = []
    if any(arm["smoke"] for arm in arms.values()):
        reasons.append("Short smoke windows")
    if any(arm["pressure"] != [1] for arm in arms.values()):
        reasons.append("Non-normal macOS memory pressure")
    if span > 512:
        reasons.append("System swap range exceeded 512 MiB")
    delta = duplicated["peak_mib"] - shared["peak_mib"]
    return {
        "arms": arms,
        "swap_range_mib": span,
        "peak_saved_mib": delta,
        "loaded_containers_saved": duplicated["containers"]["loaded"]
        - shared["containers"]["loaded"],
        "above_single_saved_mib": delta
        - (duplicated["single_mib"] - shared["single_mib"]),
        "clean": not reasons,
        "withheld_for": reasons,
        "lower_peak": None if reasons else delta > 0,
    }


def study(binary, reverse, emit, smoke):
    order = ["shared", "duplicated"]
    if reverse:
        order.reverse()
    arms = {}
    for layout in order:
        emit({"begin": layout, "smoke": smoke, **preflight(17, smoke)})
        with catalog["session"](
            binary, duplicate if layout == "duplicated" else None
        ) as app:
            arms[layout] = measure(app, layout, emit, smoke)
        emit({"completed": layout, "result": arms[layout]})
    return compare(arms)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=BASE / "dist/devstack-mcp")
    parser.add_argument("--output", type=Path, required=True)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--watch",
        type=int,
        metavar="SECONDS",
        help="Observe capacity without starting a VM",
    )
    mode.add_argument(
        "--measure", action="store_true", help="Run both isolated VMs in sequence"
    )
    mode.add_argument(
        "--smoke",
        action="store_true",
        help="Short unscored pair allowing warning pressure",
    )
    parser.add_argument("--duplicated-first", action="store_true")
    args = parser.parse_args()
    if args.watch is not None and (args.watch < 0 or args.duplicated_first):
        parser.error("Use a nonnegative watch duration without a layout order")
    if not __debug__:
        parser.error("Tests require Python assertions")
    with args.output.open("x") as trace:
        start = time.monotonic()

        lock = Lock()

        def emit(event):
            with lock:
                print(
                    json.dumps(
                        {"seconds": round(time.monotonic() - start, 3), **event}
                    ),
                    file=trace,
                    flush=True,
                )

        emit(
            {
                "macos": platform.mac_ver()[0],
                "architecture": platform.machine(),
                "bridge_sha256": hashlib.sha256(args.binary.read_bytes()).hexdigest(),
                "revision": sp.check_output(
                    ["/usr/bin/git", "-C", BASE, "rev-parse", "HEAD"], text=True
                ).strip(),
            }
        )
        if args.measure or args.smoke:
            result = study(args.binary, args.duplicated_first, emit, args.smoke)
        else:
            result = watch(args.binary, args.watch, emit)
        emit(result)
        print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
