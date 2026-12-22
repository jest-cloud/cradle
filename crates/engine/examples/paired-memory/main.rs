//! Compare two disposable Cradle Build topologies. See results/Paired-memory.md.
mod observe;
mod report;

use anyhow::{Context, Result, bail, ensure};
use cradle_engine::machine::{Container, Machine, publication};
use observe::{Recorder, emit, pressure, probe, system};
use report::{Arm, Cycle, cycle_count};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime},
};
use tokio::{
    sync::oneshot,
    time::{Instant, sleep, timeout},
};

const FEATURE: &str = "tree/ledger/invoices/web";

#[derive(Clone, Copy)]
struct Plan {
    smoke: bool,
    duplicated: bool,
}

impl Plan {
    fn provider_mib(self) -> usize {
        if self.smoke { 8 } else { 96 }
    }
    fn feature_mib(self) -> usize {
        if self.smoke { 32 } else { 1024 }
    }
    fn seconds(self, full: usize) -> usize {
        if self.smoke { 2 } else { full }
    }
}

async fn provider(vm: &Arc<Machine>, plan: Plan, nets: &[usize]) -> Result<Container> {
    Container::create(vm.clone(), "pdf", "pdf", nets, &[], plan.provider_mib()).await
}

async fn ready(port: u16) -> Result<Value> {
    timeout(Duration::from_secs(10), async {
        loop {
            if let Ok(reply) = probe(port).await {
                return reply;
            }
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .context("fixture did not start")
}

struct Feature {
    id: String,
    port: u16,
    reply: Value,
    private_pdf: Option<Container>,
    saved_marker: u32,
}

impl Feature {
    async fn start(
        vm: &Arc<Machine>,
        plan: Plan,
        pdf: &Container,
        saved: Option<u32>,
    ) -> Result<Self> {
        let private_pdf = if plan.duplicated {
            Some(provider(vm, plan, &[1]).await?)
        } else {
            None
        };
        let expected = private_pdf.as_ref().unwrap_or(pdf);
        if plan.duplicated {
            ensure!(expected.marker != pdf.marker, "provider markers collide");
        }
        // The lab's ordinary Container::create has a 160 MiB ceiling. Use the
        // same fixture, privilege restrictions and volume with a study limit.
        let id = vm
            .engine(&[
                "run",
                "-d",
                "--network",
                "cradle-pilot-1",
                "--publish",
                &publication(8080)?,
                "--read-only",
                "--cap-drop",
                "ALL",
                "--security-opt=no-new-privileges",
                "--pids-limit",
                "24",
                "--memory",
                "1408m",
                "--label",
                "cradle.build=fixture",
                "--mount",
                "type=volume,source=invoice-data,target=/state",
                "cradle-build:local",
                "/fixture",
                FEATURE,
                &plan.feature_mib().to_string(),
                "pdf",
            ])
            .await?;
        let port = vm.published_port(&id, 8080).await?;
        let reply = ready(port).await?;
        let marker = u32::try_from(reply["pid"].as_u64().context("missing feature marker")?)?;
        ensure!(
            reply
                == json!({"key":FEATURE,"pid":marker,"via":[{"key":"pdf","pid":expected.marker,"via":[]}]}),
            "unexpected feature route"
        );
        let log = vm.engine(&["logs", &id]).await?;
        let volume = match saved {
            None => format!("created {marker}"),
            Some(first) => format!("resumed {first}"),
        };
        ensure!(
            log.lines().next() == Some(&volume),
            "volume witness missing"
        );
        emit(json!({"feature":reply,"id":id,"volume":volume,"provider_id":expected.id}))?;
        Ok(Self {
            id,
            port,
            reply,
            private_pdf,
            saved_marker: saved.unwrap_or(marker),
        })
    }

    fn ids(&self, survivors: &[String]) -> Vec<String> {
        let mut ids = survivors.to_vec();
        ids.push(self.id.clone());
        if let Some(pdf) = &self.private_pdf {
            ids.push(pdf.id.clone());
        }
        ids
    }

    async fn stop(self, vm: &Machine) -> Result<()> {
        ensure!(
            probe(self.port).await? == self.reply,
            "feature route changed before sleep"
        );
        ensure!(vm.engine(&["rm", "-f", &self.id]).await? == self.id);
        if let Some(pdf) = self.private_pdf {
            pdf.stop().await?;
        }
        Ok(())
    }
}

async fn run(vm: &Arc<Machine>, plan: Plan) -> Result<Arm> {
    let recorder = Recorder::new(vm)?;
    let pdf = provider(vm, plan, if plan.duplicated { &[0] } else { &[0, 1] }).await?;
    let main =
        Container::create(vm.clone(), "steady", "web", &[0], &["pdf".to_owned()], 12).await?;
    let expected =
        json!({"key":"steady","pid":main.marker,"via":[{"key":"pdf","pid":pdf.marker,"via":[]}]});
    ensure!(
        ready(main.port).await? == expected,
        "unexpected steady route"
    );
    let survivors = [main.id.clone(), pdf.id.clone()];
    emit(json!({"steady":expected,"id":main.id,"provider_id":pdf.id}))?;
    let (done, rx) = oneshot::channel();
    let phases = async {
        let warm = recorder
            .measure("warm", 0, plan.seconds(60), &survivors)
            .await?;
        let single = recorder
            .measure("single", 0, plan.seconds(30), &survivors)
            .await?;
        let mut feature = Feature::start(vm, plan, &pdf, None).await?;
        let saved = feature.saved_marker;
        // The last 30 s follow 10 s of stabilization after readiness.
        let loaded = recorder
            .measure("loaded", 0, plan.seconds(40), &feature.ids(&survivors))
            .await?;
        let mut cycles = Vec::new();
        for cycle in 1..=cycle_count(plan.smoke) {
            feature.stop(vm).await?;
            let asleep = recorder
                .measure("asleep", cycle, plan.seconds(120), &survivors)
                .await?;
            let wake = Instant::now();
            feature = Feature::start(vm, plan, &pdf, Some(saved)).await?;
            let wake_s = wake.elapsed().as_secs_f64();
            emit(json!({"cycle":cycle, "wake_s":wake_s}))?;
            let awake = recorder
                .measure("awake", cycle, plan.seconds(120), &feature.ids(&survivors))
                .await?;
            cycles.push(Cycle {
                asleep,
                awake,
                wake_s,
            });
        }
        ensure!(
            probe(feature.port).await? == feature.reply,
            "feature changed after last wake"
        );
        let _ = done.send(());
        anyhow::Ok((warm, single, loaded, cycles))
    };
    let (monitor, (warm, single, loaded, cycles)) =
        tokio::try_join!(recorder.monitor(main.port, &expected, rx), phases)?;
    Ok(Arm {
        warm,
        single,
        loaded,
        cycles,
        monitor,
    })
}

async fn collect(plan: Plan, archive: Option<&Path>) -> Result<Arm> {
    let label = if plan.duplicated {
        "duplicated"
    } else {
        "shared"
    };
    eprintln!("Starting {label} fixture");
    ensure!(
        matches!(pressure().await?, 1 | 2),
        "critical or unknown pressure before boot"
    );
    let vm = Arc::new(Machine::boot(archive).await?);
    emit(
        json!({"layout":label,"docker":vm.engine(&["version","--format","{{.Server.Version}}"]).await?,
                "provider_mib":plan.provider_mib(),"feature_mib":plan.feature_mib(),"steady_mib":12}),
    )?;
    let limit = if plan.smoke { 120 } else { 3600 };
    let result = timeout(Duration::from_secs(limit), run(&vm, plan)).await;
    Arc::try_unwrap(vm)
        .map_err(|_| anyhow::anyhow!("pending VM reference"))?
        .finish()?;
    result.context("arm exceeded its time limit")?
}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

async fn interrupted() -> Result<()> {
    while !INTERRUPTED.load(Ordering::Relaxed) {
        sleep(Duration::from_millis(250)).await;
    }
    bail!("interrupted, discarding incomplete comparison")
}

async fn compare() -> Result<()> {
    let mut args = std::env::args().skip(1).peekable();
    let smoke = match args.next().as_deref() {
        Some("--smoke") => true,
        Some("--soak") => false,
        _ => bail!("expected --smoke or --soak, then optional --duplicated-first and archive path"),
    };
    let reversed = args.next_if(|v| v == "--duplicated-first").is_some();
    let archive = args.next();
    let archive = archive.as_deref().map(Path::new);
    ensure!(
        args.next().is_none() && archive.is_none_or(Path::is_file),
        "expected one optional Lighter archive"
    );
    emit(json!({"smoke":smoke, "duplicated_first":reversed,
        "unix_s":SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_secs(),
        "macos":system("/usr/bin/sw_vers",&["-productVersion"]).await?,
        "ram_bytes":system("/usr/sbin/sysctl",&["-n","hw.memsize"]).await?,
        "lighter":"0.13.11","vm_mib":4096,"vcpus":3}))?;
    let first = collect(
        Plan {
            smoke,
            duplicated: reversed,
        },
        archive,
    )
    .await?;
    let second = collect(
        Plan {
            smoke,
            duplicated: !reversed,
        },
        archive,
    )
    .await?;
    let (shared, duplicated) = if reversed {
        (&second, &first)
    } else {
        (&first, &second)
    };
    emit(json!({"comparison":report::compare(shared,duplicated,smoke)?}))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    // SAFETY: the handler only sets a lock-free flag. Let Machine drop on
    // cancellation so Ctrl-C also stops this example's own temporary VM.
    unsafe {
        for signal in [libc::SIGINT, libc::SIGTERM] {
            ensure!(
                libc::signal(signal, interrupt as *const () as libc::sighandler_t) != libc::SIG_ERR
            );
        }
    }
    tokio::select! { result = compare() => result, result = interrupted() => result }
}
