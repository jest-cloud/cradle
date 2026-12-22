//! Calculations on verified samples. Keep physical footprint and container
//! working sets separate, including when calculating differences.
use anyhow::{Result, ensure};
use serde::Serialize;
use serde_json::{Value, json};

pub const MIB: f64 = 1_048_576.0;
const MAX_SWAP_RANGE_MIB: f64 = 512.;

pub fn cycle_count(smoke: bool) -> usize {
    if smoke { 2 } else { 10 }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Sample {
    pub elapsed_s: f64,
    pub host_bytes: u64,
    pub working_bytes: u64,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Window {
    pub containers: usize,
    pub host_mib: f64,
    pub working_mib: f64,
    pub peak_host_mib: f64,
    pub peak_working_mib: f64,
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    (values[values.len() / 2] + values[(values.len() - 1) / 2]) / 2.
}

pub fn window(samples: &[Sample], seconds: usize, containers: usize) -> Result<Window> {
    ensure!(samples.len() == seconds / 2 + 1, "incomplete window");
    for (i, s) in samples.iter().enumerate() {
        ensure!(
            (s.elapsed_s - (2 * i) as f64).abs() < 1.5 && s.host_bytes > 0 && s.working_bytes > 0,
            "interrupted measurement or missing counter"
        );
    }
    // Inclusive 90, 92, …, 120 in a two-minute phase.
    let tail = &samples[samples.len().saturating_sub(16)..];
    Ok(Window {
        containers,
        host_mib: median(tail.iter().map(|s| s.host_bytes as f64 / MIB).collect()),
        working_mib: median(tail.iter().map(|s| s.working_bytes as f64 / MIB).collect()),
        peak_host_mib: samples.iter().map(|s| s.host_bytes).max().unwrap() as f64 / MIB,
        peak_working_mib: samples.iter().map(|s| s.working_bytes).max().unwrap() as f64 / MIB,
    })
}

#[derive(Serialize, Debug)]
pub struct Monitor {
    pub probes: usize,
    pub peak_host_mib: f64,
    pub max_probe_ms: f64,
    pub pressure_codes: std::collections::BTreeSet<u8>,
    pub min_swap_mib: f64,
    pub max_swap_mib: f64,
}

#[derive(Clone, Copy)]
pub struct Cycle {
    pub asleep: Window,
    pub awake: Window,
    pub wake_s: f64,
}

pub struct Arm {
    pub warm: Window,
    pub single: Window,
    pub loaded: Window,
    pub cycles: Vec<Cycle>,
    pub monitor: Monitor,
}

impl Arm {
    fn peak(&self) -> f64 {
        self.windows()
            .map(|w| w.peak_host_mib)
            .fold(self.monitor.peak_host_mib, f64::max)
    }

    fn windows(&self) -> impl Iterator<Item = Window> + '_ {
        [self.warm, self.single, self.loaded]
            .into_iter()
            .chain(self.cycles.iter().flat_map(|c| [c.asleep, c.awake]))
    }

    fn summarize(&self, duplicated: bool, smoke: bool) -> Result<Value> {
        let mut base = self.single;
        let mut before = self.loaded;
        let mut trials = Vec::new();
        let mut rates = Vec::new();
        let mut noise = Vec::new();
        let copies = if duplicated { 4 } else { 3 };
        ensure!(self.monitor.probes > 0 && !self.monitor.pressure_codes.is_empty());
        ensure!(self.cycles.len() == cycle_count(smoke), "incomplete arm");
        ensure!(self.warm.containers == 2 && base.containers == 2 && before.containers == copies);
        if self.monitor.pressure_codes.iter().any(|&code| code != 1) {
            noise.push("macOS pressure outside normal".to_owned());
        }
        if self.monitor.max_swap_mib - self.monitor.min_swap_mib > MAX_SWAP_RANGE_MIB {
            noise.push("system swap range exceeded 512 MiB".to_owned());
        }
        for (
            i,
            &Cycle {
                asleep,
                awake,
                wake_s,
            },
        ) in self.cycles.iter().enumerate()
        {
            ensure!(
                asleep.containers == 2 && awake.containers == copies,
                "unexpected service count"
            );
            let growth = before.host_mib - base.host_mib;
            let released = before.host_mib - asleep.host_mib;
            let rate = if smoke {
                None
            } else if growth < 750. {
                noise.push(format!("cycle {} grew by less than 750 MiB", i + 1));
                None
            } else {
                let raw = 100. * released / growth;
                rates.push(raw.clamp(0., 100.));
                Some(raw)
            };
            trials.push(json!({
                "cycle":i+1, "base_host_mib":base.host_mib, "before_host_mib":before.host_mib,
                "growth_mib":growth, "released_mib":released, "raw_recovery_pct":rate,
                "asleep":asleep, "awake":awake, "wake_s":wake_s,
                "awake_vs_initial_load_mib":awake.host_mib - self.loaded.host_mib
            }));
            // Each later trial starts from its own preceding single-tree window.
            base = asleep;
            before = awake;
        }
        let recovery = (!smoke && noise.is_empty()).then(|| median(rates));
        Ok(json!({
            "monitor":self.monitor, "noise":noise,
            "warm":self.warm, "single":self.single, "loaded":self.loaded, "cycles":trials,
            "peak_host_mib":self.peak(),
            "peak_working_mib":self.windows().map(|w| w.peak_working_mib).fold(0.,f64::max),
            "last_minus_first_wake_mib":before.host_mib - self.cycles[0].awake.host_mib,
            "median_wake_s":median(self.cycles.iter().map(|c| c.wake_s).collect()),
            "median_recovery_pct":recovery, "fixture_recovery_at_least_80_pct":recovery.map(|r| r >= 80.)
        }))
    }
}

pub fn compare(shared: &Arm, duplicated: &Arm, smoke: bool) -> Result<Value> {
    let a = shared.summarize(false, smoke)?;
    let b = duplicated.summarize(true, smoke)?;
    let peak_diff = duplicated.peak() - shared.peak();
    let baseline_diff = duplicated.single.host_mib - shared.single.host_mib;
    let swap_range = shared
        .monitor
        .max_swap_mib
        .max(duplicated.monitor.max_swap_mib)
        - shared
            .monitor
            .min_swap_mib
            .min(duplicated.monitor.min_swap_mib);
    let usable = !smoke
        && !a["median_recovery_pct"].is_null()
        && !b["median_recovery_pct"].is_null()
        && swap_range <= MAX_SWAP_RANGE_MIB;
    Ok(json!({
        "smoke":smoke, "shared":a, "duplicated":b,
        "pair_swap_range_mib":swap_range, "clean_soak":usable,
        "duplicated_minus_shared":{
            "loaded_containers":duplicated.loaded.containers - shared.loaded.containers,
            "single_host_mib":baseline_diff, "peak_host_mib":peak_diff,
            "peak_above_single_mib":peak_diff - baseline_diff,
            "loaded_host_mib":duplicated.loaded.host_mib - shared.loaded.host_mib,
            "loaded_working_mib":duplicated.loaded.working_mib - shared.loaded.working_mib,
            "median_paired_wake_host_mib":median(shared.cycles.iter().zip(&duplicated.cycles)
                .map(|(s,d)| d.awake.host_mib - s.awake.host_mib).collect())
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(copies: usize, baseline: f64) -> Arm {
        let single = Window {
            containers: 2,
            host_mib: baseline,
            working_mib: 100.,
            peak_host_mib: baseline,
            peak_working_mib: 100.,
        };
        let loaded = Window {
            containers: copies,
            host_mib: baseline + 1000.,
            working_mib: 1100.,
            peak_host_mib: baseline + 1010.,
            peak_working_mib: 1110.,
        };
        Arm {
            warm: single,
            single,
            loaded,
            cycles: vec![
                Cycle {
                    asleep: single,
                    awake: loaded,
                    wake_s: 1.
                };
                10
            ],
            monitor: Monitor {
                probes: 2600,
                peak_host_mib: loaded.peak_host_mib,
                max_probe_ms: 8.,
                pressure_codes: [1].into(),
                min_swap_mib: 10.,
                max_swap_mib: 15.,
            },
        }
    }

    #[test]
    fn median_uses_final_30_seconds_but_peak_includes_early_samples() {
        let mut samples = (0..=60)
            .map(|i| Sample {
                elapsed_s: 2. * i as f64,
                host_bytes: (100 + i) << 20,
                working_bytes: (10 + i) << 20,
            })
            .collect::<Vec<_>>();
        samples[44].host_bytes = 2000 << 20;
        let w = window(&samples, 120, 3).unwrap();
        assert_eq!(w.host_mib, 152.5);
        assert_eq!(w.working_mib, 62.5);
        assert_eq!(w.peak_host_mib, 2000.);
        assert_eq!(w.peak_working_mib, 70.);
        assert!(window(&samples[..60], 120, 3).is_err());
        samples[9].elapsed_s += 2.;
        assert!(window(&samples, 120, 3).is_err());
    }

    #[test]
    fn pair_reports_signed_differences_without_double_counting() {
        let mut shared = fixture(3, 400.);
        let mut duplicated = fixture(4, 380.);
        shared.warm.peak_host_mib = 1500.;
        duplicated.monitor.peak_host_mib = 1550.;
        duplicated.loaded.working_mib += 96.;
        duplicated.cycles[9].awake.host_mib += 30.;
        let report = compare(&shared, &duplicated, false).unwrap();
        assert_eq!(report["clean_soak"], true);
        assert_eq!(report["duplicated"]["last_minus_first_wake_mib"], 30.);
        let diff = &report["duplicated_minus_shared"];
        assert_eq!(diff["loaded_containers"], 1);
        assert_eq!(diff["peak_host_mib"], 50.);
        assert_eq!(diff["peak_above_single_mib"], 70.);
        assert_eq!(diff["loaded_working_mib"], 96.);
        assert_eq!(diff["median_paired_wake_host_mib"], -20.);
    }

    #[test]
    fn recovery_uses_preceding_base_and_loaded_windows_and_preserves_raw_ratios() {
        let mut arm = fixture(3, 400.);
        for (i, Cycle { asleep, awake, .. }) in arm.cycles.iter_mut().enumerate() {
            asleep.host_mib += (i + 1) as f64 * 200.;
            awake.host_mib += (i + 1) as f64 * 200.;
        }
        let summary = arm.summarize(false, false).unwrap();
        assert_eq!(summary["cycles"][1]["base_host_mib"], 600.);
        assert_eq!(summary["cycles"][1]["before_host_mib"], 1600.);
        assert_eq!(summary["median_recovery_pct"], 80.);
        assert_eq!(summary["fixture_recovery_at_least_80_pct"], true);
        arm.cycles[9].asleep.host_mib = 2100.;
        assert_eq!(
            arm.summarize(false, false).unwrap()["cycles"][9]["raw_recovery_pct"],
            110.
        );
    }

    #[test]
    fn incomplete_or_wrong_inventory_never_scores() {
        let mut arm = fixture(3, 400.);
        assert!(arm.summarize(true, false).is_err());
        arm.cycles[2].asleep.containers = 3;
        assert!(arm.summarize(false, false).is_err());
        arm.cycles.truncate(1);
        assert!(arm.summarize(false, true).is_err());
    }

    #[test]
    fn smoke_low_growth_pressure_and_swap_noise_withhold_results() {
        let mut a = fixture(3, 400.);
        let mut b = fixture(4, 400.);
        b.monitor.max_swap_mib = 700.;
        b.monitor.min_swap_mib = 650.;
        assert_eq!(compare(&a, &b, false).unwrap()["clean_soak"], false);
        a.loaded.host_mib = 1149.;
        assert!(a.summarize(false, false).unwrap()["median_recovery_pct"].is_null());
        a.loaded.host_mib = 1150.;
        assert!(a.summarize(false, false).unwrap()["median_recovery_pct"].is_number());
        a.monitor.pressure_codes.insert(2);
        assert!(a.summarize(false, false).unwrap()["median_recovery_pct"].is_null());
        a.monitor.pressure_codes.remove(&2);
        a.monitor.max_swap_mib = 600.;
        assert!(a.summarize(false, false).unwrap()["median_recovery_pct"].is_null());
        a.monitor.max_swap_mib = 15.;
        a.cycles.truncate(2);
        b.cycles.truncate(2);
        let result = compare(&a, &b, true).unwrap();
        assert_eq!(result["clean_soak"], false);
        assert!(result["shared"]["fixture_recovery_at_least_80_pct"].is_null());
        assert!(result["duplicated"]["cycles"][0]["raw_recovery_pct"].is_null());
    }
}
