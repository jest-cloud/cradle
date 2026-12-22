//! Collect host footprint and availability samples on a private test engine.
use anyhow::{Context, Result, bail, ensure};
use cradle_engine::memory;
use std::{
    io::Write,
    process::Command,
    thread::sleep,
    time::{Duration, Instant},
};
fn cmd(name: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(name).args(args).output()?;
    ensure!(
        out.status.success(),
        "{name} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}
fn docker(args: &[&str]) -> Result<String> {
    cmd("docker", args)
}
fn probe(addr: &str) -> Result<String> {
    ensure!(addr.starts_with("127.0.0.1:"));
    cmd(
        "/usr/bin/curl",
        &[
            "--noproxy",
            "*",
            "-fsS",
            "--max-time",
            "2",
            &format!("http://{addr}/probe"),
        ],
    )
}
fn swap() -> Result<String> {
    Ok(cmd("/usr/sbin/sysctl", &["-n", "vm.swapusage"])?
        .split("used =")
        .nth(1)
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string())
}
struct Record {
    pids: Vec<u32>,
    addr: String,
    steady: String,
    trial: usize,
}
impl Record {
    fn measure(&self, phase: &str, secs: usize) -> Result<()> {
        let start = Instant::now();
        for s in (0..=secs).step_by(2) {
            sleep(Duration::from_secs(s as u64).saturating_sub(start.elapsed()));
            let mem: u64 = self
                .pids
                .iter()
                .map(|p| memory::footprint(*p))
                .collect::<Result<Vec<_>>>()?
                .iter()
                .sum();
            let pressure = cmd(
                "/usr/sbin/sysctl",
                &["-n", "kern.memorystatus_vm_pressure_level"],
            )?;
            let ok = probe(&self.addr).is_ok_and(|v| v == self.steady);
            println!(
                "{},{phase},{:.3},{mem},{pressure},{},{ok}",
                self.trial,
                start.elapsed().as_secs_f64(),
                swap()?
            );
            std::io::stdout().flush()?;
            if pressure == "4" {
                bail!("Critical pressure. Terminating the load.")
            }
        }
        Ok(())
    }
}
// Use a fresh volume per trial and a fresh container for each wake. The
// fixture reports the original marker when it can read the previous data.
fn with_load(
    data: &Record,
    pid: u32,
    first: &serde_json::Value,
    quick: bool,
    saved: Option<u64>,
) -> Result<u64> {
    let trial = data.trial;
    let id = docker(&[
        "run",
        "-d",
        "--network",
        "cradle-bench-b",
        "--publish",
        &crate::machine::publication(8080)?,
        "--read-only",
        "--cap-drop",
        "ALL",
        "--security-opt=no-new-privileges",
        "--pids-limit",
        "24",
        "--mount",
        &format!("type=volume,source=bench-data-{trial},target=/state"),
        "--memory",
        "1408m",
        "cradle-build:local",
        "/fixture",
        "tree/ledger/invoices/web",
        "1024",
        "pdf",
    ])?;
    let load = (|| -> Result<u64> {
        let heavy = docker(&["port", &id, "8080"])?;
        let port = heavy
            .strip_prefix("127.0.0.1:")
            .context("Expected a loopback port")?
            .parse()?;
        let started = Instant::now();
        let response = loop {
            if crate::machine::owns_forward(pid, port)?
                && let Ok(s) = probe(&heavy)
            {
                break s;
            }
            ensure!(
                started.elapsed().as_secs() < 15,
                "second environment did not start"
            );
            sleep(Duration::from_millis(120));
        };
        let witness: serde_json::Value = serde_json::from_str(&response)?;
        ensure!(
            witness["via"][0] == first["via"][0],
            "wrong shared provider"
        );
        let marker = witness["pid"].as_u64().context("missing fixture marker")?;
        let expected = match saved {
            None => format!("created {marker}"),
            Some(id) => format!("resumed {id}"),
        };
        ensure!(
            docker(&["logs", &id])?.lines().next() == Some(expected.as_str()),
            "Unexpected volume contents"
        );
        if saved.is_some() {
            data.measure("wake", 0)?;
            return Ok(marker);
        }
        data.measure("stabilize", if quick { 0 } else { 10 })?;
        eprintln!(
            "Trial {trial} loaded. {}",
            docker(&["stats", "--no-stream", "--format", "{{.MemUsage}}", &id])?
        );
        data.measure("loaded", if quick { 0 } else { 30 })?;
        ensure!(probe(&heavy)? == response);
        Ok(marker)
    })();
    docker(&["rm", "-f", &id])?;
    load
}
pub fn sample(quick: bool) -> Result<()> {
    let home = std::env::var("LIGHTER_HOME")?;
    ensure!(
        std::env::var("DOCKER_HOST")? == format!("unix://{home}/docker.sock")
            && !home.is_empty()
            && std::env::var_os("DOCKER_CONTEXT").is_none()
    );
    ensure!(
        docker(&["network", "inspect", "-f", "{{.Name}}", "cradle-bench-b"])? == "cradle-bench-b"
    );
    let pid = std::fs::read_to_string(format!("{home}/lighter.pid"))?
        .trim()
        .to_string();
    let mut ids = vec![pid.parse()?];
    for p in cmd("/usr/bin/pgrep", &["-P", &pid])?.lines() {
        ids.push(p.parse()?);
    }
    ids.sort();
    ids.dedup();
    let addr = docker(&["port", "bench-main", "8080"])?;
    let steady = probe(&addr)?;
    let first: serde_json::Value = serde_json::from_str(&steady)?;
    ensure!(first["via"][0]["key"] == "pdf");
    let mut data = Record {
        pids: ids,
        addr,
        steady,
        trial: 0,
    };
    eprintln!("Witness {}. Processes {:?}.", data.steady, data.pids);
    println!("trial,phase,elapsed_s,physical_bytes,pressure,swap_used,steady_unchanged");
    data.measure("warm", if quick { 0 } else { 60 })?;
    for trial in 1..=if quick { 1 } else { 5 } {
        data.trial = trial;
        eprintln!("Trial {trial} baseline");
        data.measure("base", if quick { 0 } else { 30 })?;
        let marker = with_load(&data, pid.parse()?, &first, quick, None)?;
        eprintln!("Trial {trial} recovering");
        data.measure("recovery", if quick { 12 } else { 120 })?;
        with_load(&data, pid.parse()?, &first, quick, Some(marker))?;
        eprintln!(
            "Survivors: {}",
            docker(&[
                "stats",
                "--no-stream",
                "--format",
                "{{.Name}} {{.MemUsage}}",
                "bench-main",
                "bench-pdf"
            ])?
        );
    }
    Ok(())
}
