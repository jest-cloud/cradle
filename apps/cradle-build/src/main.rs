use cradle_core::supervisor;
use cradle_engine::machine;
use cradle_engine::process;
use cradle_gateway::{gateway, tls};
mod desktop;
mod edited;
mod pilot;
mod projects;
mod qualification;
mod study;
mod update;
mod worktrees;

use anyhow::{Context, Result};
fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

async fn proof(supervisor: supervisor::Supervisor) -> Result<pilot::Report> {
    let test = pilot::Session::start(supervisor).await?;
    let report = test.run().await;
    test.owner.lock().await.shutdown().await?;
    report
}

async fn vm_proof(cached: Option<&std::path::Path>) -> Result<pilot::Report> {
    let vm = std::sync::Arc::new(machine::Machine::boot(cached).await?);
    let report = proof(supervisor::Supervisor::on_vm(vm.clone())?).await;
    if report.is_ok() {
        anyhow::ensure!(
            vm.engine(&["ps", "-aq"]).await?.is_empty(),
            "remaining test containers"
        );
    }
    tokio::task::yield_now().await;
    let machine =
        std::sync::Arc::try_unwrap(vm).map_err(|_| anyhow::anyhow!("pending VM reference"))?;
    machine.finish()?;
    report
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--worktree") => runtime()?.block_on(worktrees::cli(args)),
        Some("--worker") => {
            let key = args.next().context("missing key")?;
            let memory = args.next().context("missing size")?.parse()?;
            let deps = args
                .map(|v| v.parse())
                .collect::<std::result::Result<Vec<_>, _>>()?;
            runtime()?.block_on(process::worker(key, deps, memory))
        }
        Some("--sample") => qualification::sample(false),
        Some("--sample-smoke") => qualification::sample(true),
        Some(mode @ ("--study" | "--study-smoke")) => {
            let cached = args.next().map(std::path::PathBuf::from);
            let data = runtime()?.block_on(study::collect(
                cached.as_deref(),
                mode == "--study-smoke",
                |_| {},
            ))?;
            print!("{data}");
            Ok(())
        }
        Some("--summarize") => {
            let csv = std::io::read_to_string(std::io::stdin())?;
            println!(
                "{}",
                serde_json::to_string_pretty(&study::summarize(&csv)?)?
            );
            Ok(())
        }
        Some("--containers") => {
            let cached = args.next().map(std::path::PathBuf::from);
            let report = runtime()?.block_on(vm_proof(cached.as_deref()))?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Some("--test") => {
            let report = runtime()?.block_on(proof(supervisor::Supervisor::new()?))?;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        Some("--ui-test") => desktop::launch(true, false),
        Some("--updated") => desktop::launch(false, true),
        None => desktop::launch(false, false),
        Some(a) if a.starts_with("-psn_") => desktop::launch(false, false),
        _ => anyhow::bail!("Unknown option"),
    }
}
