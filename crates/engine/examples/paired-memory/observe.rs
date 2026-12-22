use crate::report::{self, MIB, Monitor, Sample, Window};
use anyhow::{Context, Result, ensure};
use cradle_engine::{
    machine::Machine,
    usage::{Meter, lighter_footprint},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet, io::Write, os::unix::fs::PermissionsExt, path::PathBuf, time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    process::Command,
    sync::oneshot,
    time::{Instant, sleep_until, timeout},
};

pub fn emit(row: Value) -> Result<()> {
    writeln!(std::io::stdout().lock(), "{row}")?;
    Ok(())
}

pub async fn system(program: &str, args: &[&str]) -> Result<String> {
    let out = timeout(
        Duration::from_secs(2),
        Command::new(program).args(args).kill_on_drop(true).output(),
    )
    .await??;
    ensure!(out.status.success(), "{program} {args:?} failed");
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

pub async fn pressure() -> Result<u8> {
    Ok(system(
        "/usr/sbin/sysctl",
        &["-n", "kern.memorystatus_vm_pressure_level"],
    )
    .await?
    .parse()?)
}

fn swap_mib(value: &str) -> Result<f64> {
    let used = value
        .split_once("used =")
        .and_then(|(_, s)| s.split_whitespace().next())
        .and_then(|s| s.strip_suffix('M'))
        .context("invalid vm.swapusage")?
        .parse::<f64>()?;
    ensure!(used.is_finite() && used >= 0.);
    Ok(used)
}

pub async fn probe(port: u16) -> Result<Value> {
    timeout(Duration::from_secs(1), async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        stream
            .write_all(b"GET /probe HTTP/1.0\r\nHost: localhost\r\n\r\n")
            .await?;
        let mut response = String::new();
        stream.take(8192).read_to_string(&mut response).await?;
        let (headers, body) = response
            .split_once("\r\n\r\n")
            .context("missing HTTP response")?;
        ensure!(headers.starts_with("HTTP/1.1 200 "));
        Ok(serde_json::from_str(body)?)
    })
    .await
    .context("probe timeout")?
}

pub struct Recorder {
    home: PathBuf,
    meter: Meter,
    pid: String,
    start: Instant,
}

impl Recorder {
    pub fn new(vm: &Machine) -> Result<Self> {
        // Obtain only the sampler environment generated for this disposable VM.
        // Never read ambient LIGHTER_HOME, DOCKER_HOST or a manager directory.
        let home = vm
            .sampler_command(false)?
            .as_std()
            .get_envs()
            .find_map(|(k, v)| v.filter(|_| k == "LIGHTER_HOME").map(PathBuf::from))
            .context("missing private sampler home")?;
        ensure!(home.symlink_metadata()?.is_dir() && home.ends_with("vm"));
        // Machine::boot creates vm/ inside an owner-only tempdir. Meter checks
        // the immediate parent of the socket as well.
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700))?;
        let pid = std::fs::read_to_string(home.join("lighter.pid"))?;
        let meter = Meter::new(&home)?;
        emit(json!({"vm_pid":pid.trim()}))?;
        Ok(Self {
            home,
            meter,
            pid,
            start: Instant::now(),
        })
    }

    async fn host(&self) -> Result<u64> {
        ensure!(
            std::fs::read_to_string(self.home.join("lighter.pid"))? == self.pid,
            "VM changed"
        );
        lighter_footprint(&self.home)
            .await
            .context("incomplete Lighter footprint")
    }

    async fn inventory(&self, ids: &[String]) -> Result<()> {
        let running = self.meter.inventory().await?;
        ensure!(
            running.len() == ids.len()
                && ids
                    .iter()
                    .all(|id| running.iter().any(|c| c.state == "running" && &c.id == id)),
            "running containers changed"
        );
        Ok(())
    }

    pub async fn measure(
        &self,
        phase: &str,
        cycle: usize,
        seconds: usize,
        ids: &[String],
    ) -> Result<Window> {
        let start = Instant::now();
        eprintln!("Cycle {cycle} · {phase} ({seconds}s)");
        let mut samples = Vec::new();
        for s in (0..=seconds).step_by(2) {
            sleep_until(start + Duration::from_secs(s as u64)).await;
            let now = Instant::now();
            let elapsed_s = (now - start).as_secs_f64();
            let counters = timeout(Duration::from_secs(2), async {
                self.inventory(ids).await?;
                let values = self.meter.memory(ids).await?;
                self.inventory(ids).await?;
                anyhow::Ok(values)
            });
            let (host, working) = tokio::join!(self.host(), counters);
            let working = working.context("container stats timed out")??;
            let sample = Sample {
                elapsed_s,
                host_bytes: host?,
                working_bytes: working.values().try_fold(0u64, |total, &v| {
                    ensure!(v > 0, "empty working set");
                    total.checked_add(v).context("working set overflow")
                })?,
            };
            emit(
                json!({"phase":phase,"cycle":cycle,"t_s":(now - self.start).as_secs_f64(),
                        "sample":sample,"working_bytes_by_id":working}),
            )?;
            samples.push(sample);
        }
        report::window(&samples, seconds, ids.len())
    }

    // Independent of Docker operations, including removal and port allocation.
    // Finish an in-flight probe even if the final window has just completed.
    pub async fn monitor(
        &self,
        port: u16,
        expected: &Value,
        mut done: oneshot::Receiver<()>,
    ) -> Result<Monitor> {
        let mut data = Monitor {
            probes: 0,
            peak_host_mib: 0.,
            max_probe_ms: 0.,
            pressure_codes: BTreeSet::new(),
            min_swap_mib: f64::INFINITY,
            max_swap_mib: 0.,
        };
        let start = Instant::now();
        loop {
            let tick = start + Duration::from_secs(data.probes as u64);
            tokio::select! {
                _ = &mut done => return Ok(data),
                _ = sleep_until(tick) => {}
            }
            ensure!(
                tick.elapsed() < Duration::from_millis(750),
                "interrupted survivor monitoring"
            );
            let now = Instant::now();
            let (witness, host, level, swap) = tokio::join!(
                async {
                    let reply = probe(port).await;
                    (reply, now.elapsed().as_secs_f64() * 1000.)
                },
                self.host(),
                pressure(),
                system("/usr/sbin/sysctl", &["-n", "vm.swapusage"])
            );
            let (host, level, swap) = (host?, level?, swap_mib(&swap?)?);
            let ok = witness.0.as_ref().is_ok_and(|r| r == expected);
            emit(
                json!({"t_s":(now - self.start).as_secs_f64(),"survivor_ok":ok,"latency_ms":witness.1,
                        "host_bytes":host,"pressure":level,"swap_mib":swap}),
            )?;
            ensure!(
                matches!(level, 1 | 2),
                "critical or unknown memory pressure {level}"
            );
            ensure!(witness.0? == *expected, "survivor or its provider changed");
            data.probes += 1;
            data.peak_host_mib = data.peak_host_mib.max(host as f64 / MIB);
            data.max_probe_ms = data.max_probe_ms.max(witness.1);
            data.pressure_codes.insert(level);
            data.min_swap_mib = data.min_swap_mib.min(swap);
            data.max_swap_mib = data.max_swap_mib.max(swap);
        }
    }
}

#[test]
fn swap_uses_only_reported_usage_in_mib() {
    assert_eq!(
        swap_mib("total = 500M  used = 41.25M  free = 458.75M  (encrypted)").unwrap(),
        41.25
    );
    for v in ["total = 0M", "used = NaNM", "used = 1G", "used = -1M"] {
        assert!(swap_mib(v).is_err());
    }
}
