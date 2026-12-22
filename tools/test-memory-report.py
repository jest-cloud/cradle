"""No VM. Exercise the catalog comparison's scoring and isolation assumptions."""

import json
import runpy
import tempfile
import tomllib
import unittest
from pathlib import Path
from unittest.mock import patch

import yaml

study = runpy.run_path(str(Path(__file__).with_name("test-catalog-memory.py")))
MIB, describe, compare = study["MIB"], study["describe"], study["compare"]
# The saved run predates project databases. Its two apps shared one from the
# machine catalog, so the duplicated layout had one more container.
RECORDED = {"shared": [6, 6, 7, 10, 10], "duplicated": [6, 6, 9, 15, 15]}


def records(layout="shared"):
    samples = []
    desktop = []
    for phase, duration, mib in (
        ("cold", 5, 1500),
        ("warm", 60, 950),
        ("single", 30, 900),
        ("second", 5, 1000),
        ("settle", 10, 1300),
        ("loaded", 30, 1200),
    ):
        peers = 3 if phase in {"loaded", "settle"} else 2 if phase == "second" else 1
        for _ in range(duration):
            samples.append(
                {
                    "layout": layout,
                    "phase": phase,
                    "host_bytes": mib * MIB,
                    "pressure": 1,
                    "swap_mib": 100,
                    "probes": peers,
                }
            )
        if phase != "cold":
            counts = [6, 7, 10] if layout == "shared" else [6, 8, 14]
            desktop.append(
                {
                    "phase": phase,
                    "containers": counts[peers - 1],
                    "container_bytes": 888 * MIB,
                }
            )
    return samples, desktop


class Comparison(unittest.TestCase):
    def test_recorded_smoke_is_reproducible(self):
        path = study["BASE"] / "results/catalog-smoke.jsonl"
        rows = [json.loads(s) for s in path.read_text().splitlines()]
        arms = {}
        for name in ("shared", "duplicated"):
            data = [r for r in rows if r.get("layout") == name]
            durations = {r["phase"]: r["duration"] for r in data if "duration" in r}
            arms[name] = describe(
                [r for r in data if "probes" in r],
                [r for r in data if "containers" in r],
                durations["cold"],
                durations["warm"],
                smoke=True,
                containers=RECORDED,
            )
        result = compare(arms)
        self.assertEqual(
            result.pop("withheld_for"),
            ["Short smoke windows", "Non-normal macOS memory pressure"],
        )
        final = rows[-1]
        del final["seconds"]
        self.assertEqual(result, final)

    def test_peak_includes_cold_launch_and_transitions(self):
        a = describe(*records(), 12, 60)
        self.assertEqual(a["peak_mib"], 1500)
        self.assertEqual(a["loaded_mib"], 1200)
        self.assertEqual(a["loaded_container_mib"], 888)
        self.assertEqual(a["probes"], [140, 45, 40])
        samples, desktop = records("duplicated")
        samples[105]["host_bytes"] = 1800 * MIB
        b = describe(samples, desktop, 10, 60)
        summary = compare({"duplicated": b, "shared": a})
        self.assertEqual(summary["peak_saved_mib"], 300)
        self.assertEqual(summary["loaded_containers_saved"], 4)
        self.assertTrue(summary["lower_peak"])

    def test_pair_swap_screen(self):
        arms = {
            layout: describe(*records(layout), 15, 60)
            for layout in ("shared", "duplicated")
        }
        arms["shared"]["max_swap_mib"] = 612
        self.assertIs(compare(arms)["lower_peak"], False)
        arms["shared"]["max_swap_mib"] += 0.01
        self.assertIsNone(compare(arms)["lower_peak"])

    def test_missing_data_and_warning_pressure(self):
        for field, value in [("pressure", 2), ("probes", 2), ("containers", 9)]:
            samples, desktop = records()
            (desktop if field == "containers" else samples)[-1][field] = value
            with self.assertRaises(AssertionError):
                describe(samples, desktop, 12, 60)
        samples, desktop = records()
        with self.assertRaises(AssertionError):
            describe(samples[:-7], desktop, 12, 60)

    def test_smoke_never_qualifies(self):
        arms = {
            layout: describe(*records(layout), 15, 60, smoke=True)
            for layout in ("shared", "duplicated")
        }
        self.assertFalse(compare(arms)["clean"])
        self.assertIsNone(compare(arms)["lower_peak"])
        self.assertEqual(compare(arms)["withheld_for"], ["Short smoke windows"])
        samples, desktop = records()
        samples[-1]["pressure"] = 2
        self.assertEqual(
            describe(samples, desktop, 15, 60, smoke=True)["pressure"], [1, 2]
        )
        samples[-1]["pressure"] = 4
        with self.assertRaises(AssertionError):
            describe(samples, desktop, 15, 60, smoke=True)

    def test_preflight_refuses_critical_or_low_disk_even_for_smoke(self):
        with (
            patch("subprocess.check_output", return_value="4\nused = 512M") as reading,
            patch("shutil.disk_usage") as disk,
        ):
            disk.return_value.free = 17 * 1024**3
            with self.assertRaises(RuntimeError):
                study["preflight"](17, smoke=True)
            reading.return_value = "2\nused = 512M"
            with self.assertRaises(RuntimeError):
                study["preflight"](17)
            self.assertEqual(study["preflight"](17, smoke=True)["pressure"], 2)
            disk.return_value.free -= 1
            with self.assertRaises(RuntimeError):
                study["preflight"](17, smoke=True)

    def test_reject_unknown_readings(self):
        for sample in ["9\nused = 100M", "1\nused = unknown"]:
            with (
                patch("subprocess.check_output", return_value=sample),
                self.assertRaises(RuntimeError),
            ):
                study["host"]()

    def test_duplication_preserves_images_and_application_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            paths = study["catalog"]["fixture"](Path(tmp))
            original = (study["BASE"] / "examples/machine.toml").read_text()
            clone = study["duplicate"](original, paths)
            providers = tomllib.loads(clone)["providers"]
            self.assertEqual(providers["letters-pdf-v8"], providers["pdf-v8"])
            compose = [
                yaml.safe_load((path / "compose.yaml").read_text())["services"]
                for path in (paths[0], paths[2])
            ]
            self.assertEqual(
                [name for name, row in compose[0].items() if row.pop("x-cradle", None)],
                ["db", "cache"],
            )
            self.assertEqual(compose[0], compose[1])
            for path, edited in [
                (paths[1], [":!cradle.toml"]),
                (paths[2], [":!cradle.toml", ":!compose.yaml"]),
            ]:
                study["catalog"]["git"](
                    path, "diff", "--quiet", "HEAD~", "HEAD", "--", ".", *edited
                )


if __name__ == "__main__":
    unittest.main()
