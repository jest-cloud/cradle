//! Summarize raw host samples. The final window uses the last 30 seconds
//! of each two-minute trace. Values above baseline recovery remain in raw_rate.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::collections::BTreeSet;
fn median(samples: &[f64]) -> f64 {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let middle = sorted.len() / 2;
    (sorted[middle] + sorted[(sorted.len() - 1) / 2]) / 2.
}
fn rate(base: f64, loaded: f64, after: f64) -> Result<f64> {
    ensure!(
        loaded - base >= 750.,
        "Measured growth below 750 MiB. Retry on a quieter Mac."
    );
    Ok((loaded - after) * 100. / (loaded - base))
}
pub fn summarize(csv: &str) -> Result<Value> {
    let mut groups = vec![std::collections::BTreeMap::<&str, Vec<f64>>::new(); 6];
    let mut probes = 0;
    let mut levels = BTreeSet::new();
    let mut min_swap = f64::INFINITY;
    let mut max_swap = 0_f64;
    for line in csv.lines().skip(1) {
        let v = line.split(',').collect::<Vec<_>>();
        ensure!(
            v.len() == 7 && v[6] == "true",
            "Missing or failed steady-service probe"
        );
        let i = v[0].parse::<usize>()?;
        ensure!(i <= 5);
        ensure!(
            matches!(
                (i, v[1]),
                (0, "warm") | (1..=5, "base" | "loaded" | "stabilize" | "recovery" | "wake")
            ),
            "Unexpected measurement phase"
        );
        if v[1] == "wake" {
            ensure!(
                groups[i].get("recovery").map(Vec::len) == Some(61)
                    && !groups[i].contains_key("wake"),
                "Unexpected wake"
            );
        }
        let series = groups[i].entry(v[1]).or_default();
        let t = v[2].parse::<f64>()?;
        ensure!(
            (t - series.len() as f64 * 2.).abs() < 1.5,
            "Interrupted measurement interval"
        );
        series.push(v[3].parse::<u64>()? as f64 / 1048576.);
        levels.insert(v[4].parse::<usize>()?);
        let swap = v[5]
            .strip_suffix('M')
            .context("Missing swap usage")?
            .parse::<f64>()?;
        ensure!(swap.is_finite() && swap >= 0., "Invalid swap usage");
        min_swap = min_swap.min(swap);
        max_swap = max_swap.max(swap);
        probes += 1;
    }
    ensure!(
        levels.len() == 1 && (levels.contains(&1) || levels.contains(&2)),
        "Pressure changed. Retry on a quieter Mac."
    );
    ensure!(groups[0].get("warm").map(Vec::len) == Some(31));
    let mut trials = vec![];
    let mut rates = vec![];
    for (i, group) in groups.iter().enumerate().skip(1) {
        for (phase, n) in [
            ("base", 16),
            ("loaded", 16),
            ("stabilize", 6),
            ("recovery", 61),
        ] {
            ensure!(
                group.get(phase).map(Vec::len) == Some(n),
                "Incomplete trial {i} during {phase}"
            );
        }
        let base = median(&group["base"]);
        let loaded = median(&group["loaded"]);
        let curve = &group["recovery"];
        let after = median(&curve[45..]);
        let raw = rate(base, loaded, after)?;
        let recovery = raw.clamp(0., 100.);
        rates.push(recovery);
        trials.push(json!({"base":base,"loaded":loaded,"after":after,"curve":curve,"recovery":recovery,"raw_rate":raw}));
    }
    let level = if levels.contains(&2) {
        "warning"
    } else {
        "normal"
    };
    let recovery = median(&rates);
    let swap_range = max_swap - min_swap;
    let wakes = groups
        .iter()
        .skip(1)
        .filter(|g| g.contains_key("wake"))
        .count();
    let quiet = level == "normal" && swap_range <= 512.;
    let passed = quiet && wakes == 5 && recovery >= 80.;
    let status = if !quiet {
        "Preliminary result. Repeat on a quiet Mac."
    } else if wakes != 5 {
        "Preliminary result. Wake verification is incomplete."
    } else if passed {
        "Passed the memory recovery check."
    } else {
        "Median recovery fell below 80%."
    };
    let wake_note = if wakes == 0 {
        "This recording did not check data after wake.".to_owned()
    } else {
        format!("Verified data after wake in {wakes} of 5 trials.")
    };
    let note = format!(
        "{status} Memory pressure stayed at {level} level. Swap varied by {swap_range:.1} MiB. {wake_note} Each footprint is a 30-second median. Recovery is capped at 100%."
    );
    Ok(json!({
        "recovery": recovery, "trials": trials, "probes": probes, "seconds": 120, "note": note,
        "gate_passed": passed, "pressure": level, "swap_range_mib": (swap_range * 100.).round() / 100., "verified_wakes": wakes,
    }))
}

pub async fn collect(
    cached: Option<&std::path::Path>,
    quick: bool,
    progress: impl Fn(usize),
) -> Result<String> {
    use crate::machine::Machine;
    use anyhow::Context;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    let vm = Machine::boot(cached).await?;
    for name in ["cradle-bench-a", "cradle-bench-b"] {
        vm.engine(&["network", "create", name]).await?;
    }
    vm.engine(&[
        "run",
        "-d",
        "--name",
        "bench-pdf",
        "--network",
        "cradle-bench-a",
        "--network-alias",
        "pdf",
        "--read-only",
        "--cap-drop",
        "ALL",
        "--user",
        "65534:65534",
        "cradle-build:local",
        "/fixture",
        "pdf",
        "8",
    ])
    .await?;
    vm.engine(&[
        "network",
        "connect",
        "--alias",
        "pdf",
        "cradle-bench-b",
        "bench-pdf",
    ])
    .await?;
    vm.engine(&[
        "run",
        "-d",
        "--name",
        "bench-main",
        "--network",
        "cradle-bench-a",
        "--publish",
        &crate::machine::publication(8080)?,
        "--read-only",
        "--cap-drop",
        "ALL",
        "--user",
        "65534:65534",
        "cradle-build:local",
        "/fixture",
        "steady",
        "12",
        "pdf",
    ])
    .await?;
    vm.published_port("bench-main", 8080).await?;
    let mut child = vm
        .sampler_command(quick)?
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines =
        BufReader::new(child.stdout.take().context("measurement pipe missing")?).lines();
    let mut csv = String::new();
    let mut rows = 0;
    while let Some(line) = lines.next_line().await? {
        csv.push_str(&line);
        csv.push('\n');
        if rows % 3 == 0 {
            progress(rows);
        }
        rows += 1;
    }
    let result = child.wait().await?;
    vm.finish()?;
    ensure!(
        result.success(),
        "Measurement stopped. Check memory pressure and confirm the Docker CLI is available."
    );
    Ok(csv)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn robust_median_and_threshold() {
        assert_eq!(median(&[10., 200., 100., 90.]), 95.);
        assert_eq!(rate(400., 1400., 600.).unwrap(), 80.);
        assert!(rate(400., 1100., 400.).is_err());
        assert!(rate(400., 1400., 390.).unwrap() > 100.);
    }
    #[test]
    fn recovery_needs_normal_pressure_stable_swap_and_verified_wakes() -> Result<()> {
        let archived = include_str!("../../../results/footprint.csv");
        let historical = summarize(archived)?;
        assert_eq!(historical["probes"], 526);
        assert_eq!(historical["verified_wakes"], 0);
        assert_eq!(historical["gate_passed"], false);
        assert_eq!(historical["recovery"], 100.0);
        let sample = |pressure: usize, drift: &str, wake: bool| {
            let mut csv = String::from("header\n");
            let mut row = |i, phase, n, mib: u64| {
                for t in 0..n {
                    let swap = if i == 5 { drift } else { "0M" };
                    csv.push_str(&format!(
                        "{i},{phase},{},{},{pressure},{swap},true\n",
                        t * 2,
                        mib * 1048576
                    ));
                }
            };
            row(0, "warm", 31, 400);
            for i in 1..=5 {
                row(i, "base", 16, 400);
                row(i, "stabilize", 6, 1400);
                row(i, "loaded", 16, 1400);
                row(i, "recovery", 61, 600);
                if wake {
                    row(i, "wake", 1, 1400);
                }
            }
            summarize(&csv)
        };
        let valid = sample(1, "512M", true)?;
        assert_eq!(valid["verified_wakes"], 5);
        assert_eq!(valid["probes"], 531);
        assert_eq!(valid["gate_passed"], true);
        assert_eq!(sample(1, "513M", true)?["gate_passed"], false);
        assert_eq!(sample(2, "0M", true)?["gate_passed"], false);
        assert_eq!(sample(1, "0M", false)?["gate_passed"], false);
        for code in [0, 3, 4] {
            assert!(sample(code, "0M", true).is_err());
        }
        for swap in ["", "-1M", "NaNM", "infM"] {
            assert!(sample(1, swap, true).is_err());
        }
        Ok(())
    }
    #[test]
    fn reject_failed_probe() {
        assert!(summarize("header\n1,loaded,0,500,1,20M,false").is_err());
    }
}
