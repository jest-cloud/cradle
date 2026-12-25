//! Only normalized, approved service placements reach the private engine. Host
//! paths, published Compose ports and project environment files are never used.
use super::diagnostics::{LastOutput, ServiceFailure};
use super::{Machine, Project, Provision, Runtime, Snapshot, StartJournal, Worker};
use crate::compose::{Health, Placement, settings::Settings};
use anyhow::{Context, Result, ensure};
use futures_util::future::join_all;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

/// The longest that a start waits for health checks in all. Each service's own
/// interval and retries decide first.
const READY_WITHIN: Duration = Duration::from_secs(900);

// A stopped service cannot become ready. Only report a memory failure
// when the engine confirms it. An ordinary exit can have the same code.
async fn probe_stopped(vm: &Machine, id: &str) -> Result<bool> {
    let inspect = [
        "inspect",
        "-f",
        "{{.State.Running}} {{.State.OOMKilled}}",
        id,
    ];
    match vm.engine_timeout(&inspect, 4).await.as_deref() {
        Ok("false true") => anyhow::bail!("Service ran out of memory during startup"),
        Ok("false false") => Ok(true),
        _ => Ok(false),
    }
}

async fn check_health<F: Future<Output = bool>>(
    vm: &Machine,
    cancelled: impl Fn() -> F,
    service: &str,
    id: &str,
    health: &Health,
    remaining: &mut Duration,
) -> Result<()> {
    let timeout = Health::seconds(&health.timeout, 3)?;
    let interval = Duration::from_secs(Health::seconds(&health.interval, 1)?);
    let attempts = health.retries.unwrap_or(10);
    let mut cmd = vec!["exec", id];
    cmd.extend(health.test[1..].iter().map(String::as_str));
    let started = Instant::now();
    let budget = health
        .budget_seconds
        .map(Duration::from_secs)
        .unwrap_or(*remaining)
        .min(*remaining);
    let ready = tokio::time::timeout(budget, async {
        for attempt in 0..attempts {
            if attempt > 0 {
                tokio::time::sleep(interval).await;
            }
            if cancelled().await {
                return Ok(false);
            }
            if vm.engine_timeout(&cmd, timeout).await.is_ok() {
                return Ok(true);
            }
            if probe_stopped(vm, id).await? {
                return Ok(false);
            }
        }
        Ok::<_, anyhow::Error>(false)
    })
    .await
    .unwrap_or(Ok(false))
    .with_context(|| ServiceFailure(service.to_owned()))?;
    if !ready {
        return Err(anyhow::anyhow!("Compose healthcheck failed")
            .context(ServiceFailure(service.to_owned())));
    }
    *remaining = remaining.saturating_sub(started.elapsed());
    Ok(())
}

// Probe inside the container. Internal ports never need to be published.
// Arguments are passed as fixed argv. No project text enters a shell.
async fn http_ready<F: Future<Output = bool>>(
    vm: &Machine,
    cancelled: impl Fn() -> F,
    id: &str,
    name: &str,
    port: u16,
    path: &str,
    remaining: &mut Duration,
) -> Result<()> {
    let url = format!("http://127.0.0.1:{port}{path}");
    let started = Instant::now();
    let probe = async {
        for _ in 0..15 {
            for command in [
                vec![
                    "exec",
                    id,
                    "curl",
                    "-qfsS",
                    "--noproxy",
                    "*",
                    "--max-time",
                    "2",
                    "-o",
                    "/dev/null",
                    &url,
                ],
                vec!["exec", id, "wget", "-q", "-T", "2", "-O", "/dev/null", &url],
                vec![
                    "exec",
                    id,
                    "node",
                    "-e",
                    "fetch(process.argv[1],{redirect:'error',signal:AbortSignal.timeout(2000)}).then(r=>process.exit(r.ok?0:1)).catch(()=>process.exit(1))",
                    &url,
                ],
            ] {
                if cancelled().await {
                    return Ok(false);
                }
                if vm.engine_timeout(&command, 4).await.is_ok() {
                    return Ok(true);
                }
            }
            if probe_stopped(vm, id).await? {
                return Ok(false);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Ok::<_, anyhow::Error>(false)
    };
    ensure!(
        tokio::time::timeout(*remaining, probe)
            .await
            .unwrap_or(Ok(false))
            .with_context(|| ServiceFailure(name.to_owned()))?,
        "HTTP readiness failed for {name}. Verify the path and curl, wget or Node in the image."
    );
    *remaining = remaining.saturating_sub(started.elapsed());
    Ok(())
}
fn private_volume(info: &serde_json::Value, owner: &str) -> bool {
    info["Labels"]["cradle.owner"] == owner
        && info["Driver"] == "local"
        && info.get("Options").is_some_and(|opts| {
            opts.is_null() || opts.as_object().is_some_and(|map| map.is_empty())
        })
}

#[derive(Default)]
pub(super) struct Graph {
    // Made by a start that has not finished. They hold nothing worth keeping.
    fresh: BTreeSet<String>,
    // Exact container ID, then the active environment IDs using it.
    pub(super) nodes: BTreeMap<String, (String, BTreeSet<String>)>,
    pub(super) networks: BTreeMap<String, (String, Vec<String>)>,
}
impl Graph {
    fn add(&mut self, env: &str, key: &str, id: &str) -> Result<()> {
        let (existing, clients) = self
            .nodes
            .entry(key.into())
            .or_insert_with(|| (id.into(), BTreeSet::new()));
        ensure!(
            existing == id && clients.insert(env.into()),
            "Compose ownership conflict"
        );
        self.networks.get_mut(env).unwrap().1.push(key.into());
        Ok(())
    }
    pub(super) fn restore(&mut self, p: &Project, b: &super::Binding) -> Result<()> {
        let env = p.env();
        self.networks
            .insert(env.clone(), (b.network.clone(), vec![]));
        let rows = p.compose.plan(p, &b.private);
        for row in rows {
            self.add(&env, &row.key, &b.containers[&row.key])?;
        }
        Ok(())
    }
}
pub(super) async fn restart(
    vm: &Machine,
    p: &Project,
    b: &super::Binding,
    started: &mut BTreeSet<String>,
) -> Result<()> {
    let r = &p.compose;
    let rows = r.plan(p, &b.private);
    // An unreadable settings file must not stop everything from coming back.
    let values = Settings::of(p).ok();
    let mut remaining = READY_WITHIN;
    let mut pending = BTreeMap::new();
    for row in rows {
        for dep in r.health_dependencies(&row.service) {
            if let Some((id, health)) = pending.remove(dep) {
                check_health(
                    vm,
                    || std::future::ready(false),
                    dep,
                    id,
                    &health,
                    &mut remaining,
                )
                .await?;
            }
        }
        let id = b
            .containers
            .get(&row.key)
            .context("Missing service binding")?
            .as_str();
        super::restart::start(vm, started, id).await?;
        if let Some((port, path)) = r.probe(&row) {
            http_ready(
                vm,
                || std::future::ready(false),
                id,
                &row.service,
                *port,
                path,
                &mut remaining,
            )
            .await?;
        }
        if let Some(health) = values
            .as_ref()
            .and_then(|values| r.filled_health(&row.service, values).ok()?)
        {
            pending.insert(row.service, (id, health));
        }
    }
    for (name, (id, health)) in pending {
        check_health(
            vm,
            || std::future::ready(false),
            &name,
            id,
            &health,
            &mut remaining,
        )
        .await?;
    }
    Ok(())
}
// Values go through a private file, so they never show in the process list.
fn settings(env: &[(String, String)]) -> Result<Option<tempfile::NamedTempFile>> {
    use std::io::Write;
    if env.is_empty() {
        return Ok(None);
    }
    let mut file = tempfile::NamedTempFile::new()?;
    for (name, value) in env {
        ensure!(
            !value.contains(['\r', '\n', '\0']),
            "The value of {name} has more than one line"
        );
        writeln!(file, "{name}={value}")?;
    }
    Ok(Some(file))
}
const BUILT: &str = "cradle-built/";
/// The name of the image that a worktree last built for a service.
fn built(env: &str, service: &str) -> String {
    let service = crate::project::hash(service);
    format!("{BUILT}{env}:{}", &service[..16])
}
/// Names that no worktree needs: its service or the worktree itself is gone.
fn unneeded<'a>(
    names: &'a str,
    env: &str,
    current: &[String],
    registered: impl Fn(&str) -> bool,
) -> Vec<&'a str> {
    names
        .lines()
        .filter(|name| {
            let of = name.strip_prefix(BUILT).and_then(|v| v.split_once(':'));
            of.is_some_and(|(of, _)| {
                if of == env {
                    !current.iter().any(|v| v == name)
                } else {
                    !registered(of)
                }
            })
        })
        .collect()
}
/// A transient failure looking up a base image can otherwise abort a whole
/// wake. Match the builder's final diagnostic, never a project's RUN output.
fn metadata_timeout(message: &str) -> bool {
    message.lines().last().is_some_and(|line| {
        line.contains("failed to solve:")
            && line.contains("failed to resolve source metadata for ")
            && line.ends_with("TLS handshake timeout")
    })
}

// A BuildKit rebuild can change an index digest without changing what
// Docker runs. For a local build, compare the complete launch configuration,
// filesystem layers and platform. Keep using the original ID to run it.
fn runnable_image(info: &serde_json::Value) -> Result<String> {
    ensure!(
        info["Config"].is_object()
            && info["RootFS"]["Layers"].is_array()
            && info["Architecture"].is_string()
            && info["Os"].is_string(),
        "Incomplete image metadata"
    );
    Ok(crate::project::hash(serde_json::to_vec(&(
        &info["Config"],
        &info["RootFS"],
        &info["Os"],
        &info["Architecture"],
        &info["Variant"],
        &info["OsVersion"],
    ))?))
}

/// Images to build or download at once. BuildKit shares the steps they have in common.
const BUILDS: usize = 4;

fn valid_image(value: &str) -> bool {
    value
        .strip_prefix("sha256:")
        .is_some_and(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn previous_image(record: &std::path::Path, inputs: &str) -> Option<String> {
    let (saved, id): (String, String) =
        serde_json::from_slice(&std::fs::read(record).ok()?).ok()?;
    (saved == inputs && valid_image(&id)).then_some(id)
}

/// Use the reviewed dependency order. Never start a caller alongside a
/// dependency or allow two placements for the same provider to race.
fn batches<'a>(recipe: &crate::compose::Recipe, mut rows: &'a [Placement]) -> Vec<&'a [Placement]> {
    let mut groups = Vec::new();
    while !rows.is_empty() {
        let mut n = 1;
        while n < rows.len().min(3) && !recipe.runs_once(&rows[0].service) {
            let next = &rows[n];
            if recipe.runs_once(&next.service)
                || rows[..n].iter().any(|earlier| {
                    earlier.key == next.key
                        || recipe
                            .dependencies(&next.service)
                            .contains(&earlier.service)
                })
            {
                break;
            }
            n += 1;
        }
        groups.push(&rows[..n]);
        rows = &rows[n..];
    }
    groups
}

/// Build or download the image for a service.
async fn prepare(
    vm: &Machine,
    p: &Project,
    row: &Placement,
    values: &Settings,
    root: &std::path::Path,
    builder: &tokio::sync::OnceCell<()>,
    say: &(dyn Fn(&str) + Send + Sync),
) -> Result<String> {
    let recipe = &p.compose;
    let source = recipe.image(&row.service);
    let shared = recipe.catalog_image(row);
    let stage = if shared.is_some() {
        None
    } else {
        recipe.stage_build(&p.root, &row.service)?
    };
    if let Some(stage) = stage {
        let folder = stage.path().to_str().context("Invalid staged directory")?;
        // Installing packages needs the internet, which every running service
        // has too. Like Docker Desktop, both can also reach servers on the Mac,
        // including ones on its loopback address. They can't reach its files.
        let options = recipe.build_options(&row.service, folder, values)?;
        // Cache folders from RUN --mount stay with the repository they're for.
        let cache = format!("--build-arg=BUILDKIT_CACHE_MOUNT_NS={}", p.repository()?);
        let tag = built(&p.env(), &row.service);
        let record = root.join(format!("image-{}.json", crate::project::hash(&tag)));
        // The staging path is random. The Dockerfile and its relative path are
        // part of stage.digest. Resolve args but store only the input hash.
        let inputs =
            crate::project::hash(serde_json::to_vec(&(&stage.digest, &cache, &options[2..]))?);
        if let Some(expected) = previous_image(&record, &inputs)
            && vm
                .engine(&["image", "inspect", "--format", "{{.Id}}", &tag])
                .await
                .is_ok_and(|id| id == expected)
        {
            return Ok(expected);
        }
        say("Building its image");
        // A warm start needs no builder installation, download or prune.
        builder
            .get_or_try_init(|| async {
                let state = root.to_owned();
                let tool =
                    tokio::task::spawn_blocking(move || crate::installation::builder(&state))
                        .await??;
                vm.add_builder(&tool)
            })
            .await?;
        // The build's own messages are the only clue when a step fails, and
        // Docker leaves them out of a quiet build.
        let result = tempfile::NamedTempFile::new()?;
        let id = format!("--iidfile={}", result.path().display());
        let mut build = vec![
            "buildx",
            "build",
            "--progress=plain",
            "--load",
            &id,
            &cache,
            "--label",
            "cradle=built",
            "--tag",
            &tag,
        ];
        build.extend(options.iter().map(String::as_str));
        build.push(folder);
        let done = vm.engine_lines(&build, 900, say).await.map_err(|error| {
            let said = LastOutput::read(&error.to_string());
            error.context(said)
        });
        done.with_context(|| {
            let missing = recipe.left_out_of_build(&p.root, &row.service);
            if missing.is_empty() {
                "Compose build failed.".to_owned()
            } else {
                format!("Compose build failed. LEFT OUT: {}\n", missing.join(", "))
            }
        })?;
        let built = std::fs::read_to_string(result.path())?.trim().to_owned();
        ensure!(
            built.starts_with("sha256:") && built.len() == 71,
            "Build did not return an image ID"
        );
        // BuildKit may return an index digest. Record the engine's immutable
        // local ID only after the successful build and verify it on each hit.
        if let Ok(id) = vm
            .engine(&["image", "inspect", "--format", "{{.Id}}", &built])
            .await
            && valid_image(&id)
        {
            crate::project::atomic(&record, &serde_json::to_vec(&(inputs, id))?)?;
        }
        Ok(built)
    } else {
        let source = shared.unwrap_or(source);
        if vm
            .engine(&["image", "inspect", "--format", "{{.Id}}", source])
            .await
            .is_err()
        {
            say(&format!("Downloading {source}"));
            vm.engine_lines(&["pull", source], 600, say)
                .await
                .map_err(|error| {
                    let said = LastOutput::read(&error.to_string());
                    error.context(said).context("Image pull failed")
                })?;
        }
        Ok(source.to_owned())
    }
}
/// Less than this may not hold the images of one more large project.
const LOW_MIB: u64 = 10 * 1024;

// A consumer may only resume a matching kept container, never create its
// volumes, replace its image or write the owner's mounted files.
#[allow(clippy::too_many_arguments)]
async fn create(
    vm: &Machine,
    p: &Project,
    row: &Placement,
    image: &str,
    network: &str,
    values: &Settings,
    provision: &mut Provision<'_, impl StartJournal>,
    existing_only: bool,
) -> Result<(String, bool)> {
    let recipe = &p.compose;
    let launch = recipe.launch(&row.service, values)?;
    if let Some(live) = recipe.live_reload.get(&row.service) {
        let workdir = vm
            .engine(&["image", "inspect", "-f", "{{.Config.WorkingDir}}", image])
            .await?;
        ensure!(
            workdir == live.target,
            "Live reload target must match the image WORKDIR"
        );
    }
    let implicit: serde_json::Value = serde_json::from_str(
        &vm.engine(&[
            "image",
            "inspect",
            "--format",
            "{{json .Config.Volumes}}",
            image,
        ])
        .await?,
    )?;
    let covered: BTreeSet<_> = recipe
        .mounts(&row.service)
        .map(|(_, target, _)| target)
        .collect();
    // An image can declare folders that hold data. Compose gives those a new
    // volume each time. Keep one per worktree, so data survives sleep.
    let shares_data = recipe.sharing.contains_key(&row.service);
    let undeclared: Vec<String> = implicit
        .as_object()
        .into_iter()
        .flat_map(|obj| obj.keys())
        .filter(|target| !covered.contains(target.as_str()))
        .cloned()
        .collect();
    ensure!(
        undeclared.is_empty() || row.scope == "worktree" || shares_data,
        "Name a volume for each folder that the shared image keeps data in"
    );
    // A shared service's data belongs to its approved definition, not to the
    // worktree that happened to start it first.
    let own = |source: &str| {
        if row.scope == "worktree" {
            (format!("cradle-{}-{source}", p.env()), p.identity.clone())
        } else {
            let owner = crate::project::hash(format!("shared-{}-{source}", row.key));
            (format!("cradle-data-{}", &owner[..32]), owner)
        }
    };
    let mut mounts = Vec::new();
    let mut storage: Vec<_> = recipe
        .mounts(&row.service)
        .map(|(source, target, read_only)| {
            let (name, owner) = own(source);
            (name, target, owner, read_only)
        })
        .collect();
    for target in &undeclared {
        let name = crate::project::hash(format!("{}:{target}", row.service));
        let (volume, owner) = own(&format!("auto-{}", &name[..12]));
        storage.push((volume, target, owner, false));
    }
    for (volume, target, identity, read_only) in storage {
        let owner = format!("cradle.owner={identity}");
        if !existing_only {
            vm.engine(&["volume", "create", "--label", &owner, &volume])
                .await?;
        }
        let info = vm
            .engine(&["volume", "inspect", "--format", "{{json .}}", &volume])
            .await?;
        ensure!(
            private_volume(&serde_json::from_str(&info)?, &identity),
            "Unexpected volume ownership, driver or options"
        );
        let mode = if read_only { ",readonly" } else { "" };
        mounts.push(format!("type=volume,source={volume},target={target}{mode}"));
    }
    let limit = format!("{}m", recipe.memory_limit(&row.service));
    let label = format!("cradle.placement={}", row.key);
    let mut args = vec![
        "--label",
        &label,
        "--memory",
        &limit,
        "--pids-limit",
        "180",
        "--security-opt",
        "no-new-privileges",
        "--cap-drop",
        "ALL",
        "--init",
    ];
    // Files outside a volume survive sleep, as they do when Compose stops a
    // service. Live reload and shared services have their own rules.
    let keep =
        (row.scope == "worktree" || shares_data) && !recipe.live_reload.contains_key(&row.service);
    if row.scope == "worktree" && !keep {
        args.extend(["--network", network, "--network-alias", &row.service]);
    } else {
        // Docker resolves HostConfig.NetworkMode on every future attach.
        // A provider can outlive the first checkout's network. Use a stable
        // mode at create time, then detach the default network BEFORE start.
        args.extend(["--network", "bridge"]);
    }
    let publication;
    let kept;
    if row.service == recipe.web {
        publication = cradle_engine::machine::publication(recipe.port)?;
        args.extend(["--publish", &publication]);
    }
    for mount in &mounts {
        args.extend(["--mount", mount]);
    }
    if keep {
        let id = if recipe.builds_locally(&row.service) && recipe.catalog_image(row).is_none() {
            let raw = vm
                .engine(&["image", "inspect", "--format", "{{json .}}", image])
                .await?;
            runnable_image(&serde_json::from_str(&raw)?)?
        } else {
            vm.engine(&["image", "inspect", "--format", "{{.Id}}", image])
                .await?
        };
        // The published port is chosen for each new container.
        let settings: Vec<_> = args
            .iter()
            .filter(|arg| !arg.starts_with("127.0.0.1:"))
            .collect();
        let made_from = crate::project::hash(serde_json::to_vec(&(
            id,
            settings,
            &launch.options,
            &launch.arguments,
            &launch.env,
            recipe.checkout_mounts(&row.service),
            &launch.files,
        ))?);
        if let Some(id) = provision
            .wake(vm, &row.key, &made_from, existing_only)
            .await?
        {
            return Ok((id, false));
        }
        kept = format!("{}={made_from}", cradle_engine::machine::KEPT);
        args.extend(["--label", &kept]);
    }
    ensure!(
        !existing_only,
        "Existing provider cannot be created by a consumer"
    );
    let env = settings(&launch.env)?;
    if let Some(env) = &env {
        args.extend([
            "--env-file",
            env.path().to_str().context("Invalid environment path")?,
        ]);
    }
    // Official images often start as root, take ownership of their data
    // folder and then drop to their own user. These are fewer than
    // Docker's defaults, and nothing can gain more.
    for capability in [
        "CHOWN",
        "DAC_OVERRIDE",
        "FOWNER",
        "KILL",
        "NET_BIND_SERVICE",
        "SETGID",
        "SETUID",
    ] {
        args.extend(["--cap-add", capability]);
    }
    args.extend(launch.options.iter().map(String::as_str));
    args.push(image);
    args.extend(launch.arguments.iter().map(String::as_str));
    let id = provision.container(vm, &row.key, &args).await?;
    if !launch.files.is_empty() {
        let stage = tempfile::tempdir()?;
        for (target, data) in &launch.files {
            crate::compose::place(stage.path(), target, data)?;
        }
        super::upload_snapshot(vm, stage.path(), &id, "").await?;
    }
    Ok((id, true))
}
impl super::Pool {
    pub(super) async fn sync_compose(
        &self,
        p: &Project,
        worker: &Worker,
        new: &Snapshot,
        inactive: &BTreeSet<String>,
    ) -> Result<()> {
        let recipe = &p.compose;
        let env = p.env();
        let mut uploads = Vec::new();
        // Live reload is only allowed on permanent worktree placements.
        // Overrides and changes in catalog selection cannot opt a provider in.
        for row in recipe.plan(p, &[]) {
            if let Some(stage) =
                recipe.stage_live(&p.root, &row.service, new, Some(&worker.files))?
            {
                ensure!(row.scope == "worktree");
                uploads.push((row.key, &recipe.live_reload[&row.service].target, stage));
            }
        }
        let mut mounted = Vec::new();
        // A changed file in a shared service makes a new service instead.
        for row in recipe
            .plan(p, &[])
            .into_iter()
            .filter(|row| row.scope == "worktree")
        {
            if let Some(upload) =
                recipe.stage_mounts(&p.root, &row.service, new, Some(&worker.files))?
            {
                mounted.push((row, upload));
            }
        }
        ensure!(
            uploads.is_empty() && !mounted.is_empty() || &p.sources()? == new,
            "Source changed during staging"
        );
        let guard = self.inner.lock().await;
        let rt = guard.as_ref().context("VM stopped")?;
        ensure!(rt.active.get(&env) == Some(&worker.id));
        for (key, target, stage) in uploads {
            let (id, users) = rt
                .compose
                .nodes
                .get(&key)
                .context("Missing private container")?;
            if inactive.contains(id) {
                continue;
            }
            ensure!(
                users.len() == 1 && users.contains(&env),
                "Unexpected source recipient"
            );
            super::upload_snapshot(&rt.vm, stage.path(), id, target).await?;
        }
        for (row, upload) in mounted {
            let (id, users) = rt
                .compose
                .nodes
                .get(&row.key)
                .context("Missing private container")?;
            if inactive.contains(id) {
                continue;
            }
            ensure!(
                users.len() == 1 && users.contains(&env),
                "Unexpected source recipient"
            );
            let gone = rt.send_mounts(self.root(), &row, id, &upload).await?;
            rt.clear_mounts(self.root(), &row, id, &upload, &gone)
                .await?;
        }
        Ok(())
    }
}

impl Runtime {
    pub(super) async fn launch_compose(
        &mut self,
        p: &Project,
        files: Snapshot,
        private: &[String],
        root: &std::path::Path,
        provision: &mut Provision<'_, impl StartJournal>,
    ) -> Result<Worker> {
        let r = &p.compose;
        let env = p.env();
        ensure!(
            !self.compose.networks.contains_key(&env),
            "Environment already present"
        );
        let rows = r.steps(p, private);
        let machines = crate::offers::Directory::read(root)?.services(root)?;
        let mut registered = if r.uses_existing() {
            crate::project::registered(root)?
        } else {
            vec![]
        };
        registered.extend(machines.values().map(|v| v.owner.clone()));
        let owners = r
            .approved_owners(&registered)
            .context("Existing provider approval changed")?;
        let values = Settings::of(p)?;
        for row in &rows {
            if owners.contains_key(&row.service) {
                ensure!(
                    row.scope == "machine",
                    "Existing provider cannot be private"
                );
            }
        }
        // Get every image before anything runs, as Compose does. Otherwise the
        // services already running compete with the builds of the others, and
        // one may need another that its file doesn't mention.
        let builder = tokio::sync::OnceCell::new();
        let mut images = BTreeMap::new();
        {
            let turns = tokio::sync::Semaphore::new(BUILDS);
            let jobs = rows.iter().map(|row| async {
                let (owner, source) = if let Some(provider) = machines.get(&row.key) {
                    if let Some(server) = &provider.server {
                        if let Some((id, _)) = self.compose.nodes.get(&row.key) {
                            ensure!(id == &server.id, "Shared service identity changed.");
                        }
                        return Ok(None);
                    }
                    // A newly defined machine service is image-only. The source
                    // recipe contains no build, commands, mounts or host inputs.
                    let owner = &provider.owner;
                    (owner, owner.compose.plan(owner, &[]).remove(0))
                } else if self.compose.nodes.contains_key(&row.key)
                    || owners.contains_key(&row.service)
                {
                    return Ok(None);
                } else {
                    (p, row.clone())
                };
                let _turn = turns.acquire().await?;
                let say = |text: &str| provision.say(&row.service, text);
                ensure!(!provision.cancelled().await, "Start cancelled");
                let mut result =
                    prepare(&self.vm, owner, &source, &values, root, &builder, &say).await;
                if let Err(error) = &result
                    && metadata_timeout(&error.root_cause().to_string())
                {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    ensure!(!provision.cancelled().await, "Start cancelled");
                    result = prepare(&self.vm, owner, &source, &values, root, &builder, &say).await;
                }
                result.map(Some)
            });
            // Finish the builds that began before reporting a failure. None
            // can outlive the start.
            for (row, result) in rows.iter().zip(join_all(jobs).await) {
                if let Some(image) = result.with_context(|| ServiceFailure(row.service.clone()))? {
                    images.insert(row.service.clone(), image);
                }
            }
        }
        let network = provision
            .network(&self.vm, &["--label", "cradle=compose"])
            .await?;
        self.compose
            .networks
            .insert(env.clone(), (network.clone(), vec![]));
        let mut primary = None;
        let mut pending: BTreeMap<String, (String, Health)> = BTreeMap::new();
        let mut remaining = READY_WITHIN;
        for group in batches(r, &rows) {
            ensure!(!provision.cancelled().await, "Start cancelled");
            let mut starts = Vec::new();
            for row in group.iter().cloned() {
                ensure!(!provision.cancelled().await, "Start cancelled");
                // A service_started dependency can require its consumer to be
                // running before it becomes healthy. Only service_healthy gates
                // the consumer. All other checks gate the completed environment.
                for dep in r.health_dependencies(&row.service) {
                    if let Some((id, health)) = pending.remove(dep) {
                        provision.say(dep, "Waiting for its health check");
                        check_health(
                            &self.vm,
                            || provision.cancelled(),
                            dep,
                            &id,
                            &health,
                            &mut remaining,
                        )
                        .await?;
                    }
                }
                provision.say(&row.service, "Starting");
                if r.runs_once(&row.service) {
                    self.run_once(
                        p,
                        &row,
                        &images[&row.service],
                        &network,
                        &values,
                        &files,
                        root,
                        provision,
                    )
                    .await
                    .with_context(|| ServiceFailure(row.service.clone()))?;
                    continue;
                }
                let id = async {
                    let id = if let Some((id, _)) = self.compose.nodes.get(&row.key) {
                        let id = id.clone();
                        self.verify_dormant(&row.key, &id).await?;
                        ensure!(
                            self.vm
                                .engine(&["inspect", "-f", "{{.State.Running}}", &id])
                                .await?
                                == "true"
                        );
                        if let Some(server) = machines.get(&row.key).and_then(|m| m.server.as_ref())
                        {
                            ensure!(server.id == id, "Shared service identity changed.");
                            server.verify(root, &self.vm, true).await?;
                        }
                        if owners.contains_key(&row.service) {
                            let format = r#"{{.Id}} {{index .Config.Labels "cradle.placement"}}"#;
                            ensure!(
                                self.vm
                                    .engine(&["container", "inspect", "-f", format, &row.key])
                                    .await?
                                    == format!("{id} {}", row.key),
                                "Existing provider identity changed"
                            );
                        }
                        provision.borrow(&row.key, &id).await?;
                        self.vm
                            .engine(&["network", "connect", "--alias", &row.service, &network, &id])
                            .await?;
                        self.compose.add(&env, &row.key, &id)?;
                        id
                    } else {
                        let (id, fresh) = if let Some(machine) = machines.get(&row.key) {
                            if let Some(server) = &machine.server {
                                server.verify(root, &self.vm, false).await?;
                                let format = format!(
                                    "{{{{index .Config.Labels \"{}\"}}}}",
                                    cradle_engine::machine::KEPT
                                );
                                let stamp = self
                                    .vm
                                    .engine(&["container", "inspect", "-f", &format, &server.id])
                                    .await?;
                                ensure!(
                                    stamp.len() == 64
                                        && stamp.bytes().all(|c| c.is_ascii_hexdigit()),
                                    "Missing shared service settings."
                                );
                                let id = provision
                                    .wake(&self.vm, &row.key, &stamp, true)
                                    .await?
                                    .context("Original shared service unavailable.")?;
                                ensure!(id == server.id, "Original shared service was replaced.");
                                (id, false)
                            } else {
                                let owner = &machine.owner;
                                let source = owner.compose.plan(owner, &[]).remove(0);
                                create(
                                    &self.vm,
                                    owner,
                                    &source,
                                    &images[&row.service],
                                    &network,
                                    &values,
                                    provision,
                                    false,
                                )
                                .await?
                            }
                        } else if let Some(owner) = owners.get(&row.service) {
                            let original = owner
                                .compose
                                .plan(owner, &[])
                                .into_iter()
                                .find(|original| {
                                    original.key == row.key && original.scope == "project"
                                })
                                .context("Existing provider placement changed")?;
                            ensure!(owner.present(), "Existing provider checkout changed");
                            let settings = Settings::of(owner)
                                .context("Existing provider settings unavailable")?;
                            create(
                                &self.vm,
                                owner,
                                &original,
                                owner.compose.image(&original.service),
                                &network,
                                &settings,
                                provision,
                                true,
                            )
                            .await
                            .context("Existing provider could not be resumed")?
                        } else {
                            create(
                                &self.vm,
                                p,
                                &row,
                                &images[&row.service],
                                &network,
                                &values,
                                provision,
                                false,
                            )
                            .await?
                        };
                        self.compose.add(&env, &row.key, &id)?;
                        if fresh {
                            self.compose.fresh.insert(id.clone());
                        }
                        let bridged =
                            row.scope != "worktree" || !r.live_reload.contains_key(&row.service);
                        if bridged {
                            self.vm
                                .engine(&[
                                    "network",
                                    "connect",
                                    "--alias",
                                    &row.service,
                                    &network,
                                    &id,
                                ])
                                .await?;
                            if fresh {
                                self.vm
                                    .engine(&["network", "disconnect", "bridge", &id])
                                    .await?;
                            }
                            let nets = self
                                .vm
                                .engine(&[
                                    "container",
                                    "inspect",
                                    "-f",
                                    "{{json .NetworkSettings.Networks}}",
                                    &id,
                                ])
                                .await?;
                            let links: BTreeMap<String, serde::de::IgnoredAny> =
                                serde_json::from_str(&nets)?;
                            ensure!(
                                links.len() == 1 && links.contains_key(&env),
                                "Unexpected service network"
                            );
                        }
                        if let Some(stage) = r.stage_live(&p.root, &row.service, &files, None)? {
                            ensure!(
                                row.scope == "worktree" && p.sources()? == files,
                                "Source changed after planning"
                            );
                            super::upload_snapshot(
                                &self.vm,
                                stage.path(),
                                &id,
                                &r.live_reload[&row.service].target,
                            )
                            .await?;
                        }
                        let upload = r.stage_mounts(&p.root, &row.service, &files, None)?;
                        let gone = match &upload {
                            Some(upload) => self.send_mounts(root, &row, &id, upload).await?,
                            None => Vec::new(),
                        };
                        if r.probe(&row).is_none()
                            && r.sharing
                                .get(&row.service)
                                .is_none_or(|rules| rules.setup.is_empty())
                        {
                            starts.push((row.clone(), id.clone(), upload, gone));
                        } else {
                            self.start_prepared(root, &row, &id, upload.as_ref(), &gone)
                                .await?;
                        }
                        id
                    };
                    if let Some((port, path)) = r.probe(&row) {
                        http_ready(
                            &self.vm,
                            || provision.cancelled(),
                            &id,
                            &row.service,
                            *port,
                            path,
                            &mut remaining,
                        )
                        .await?;
                    }
                    if let Some(rules) = r.sharing.get(&row.service)
                        && !rules.setup.is_empty()
                    {
                        if let Some(health) = r.filled_health(&row.service, &values)? {
                            check_health(
                                &self.vm,
                                || provision.cancelled(),
                                &row.service,
                                &id,
                                &health,
                                &mut remaining,
                            )
                            .await?;
                        }
                        self.set_up(p, root, &row, &id, rules, provision, &mut remaining)
                            .await?;
                    }
                    anyhow::Ok(id)
                }
                .await
                .with_context(|| ServiceFailure(row.service.clone()))?;

                if let Some(health) = r.filled_health(&row.service, &values)? {
                    pending.insert(row.service.clone(), (id.clone(), health));
                }
                if row.service == r.web {
                    primary = Some(id);
                }
            }
            ensure!(!provision.cancelled().await, "Start cancelled");
            let jobs = starts.iter().map(|(row, id, upload, gone)| async {
                self.start_prepared(root, row, id, upload.as_ref(), gone)
                    .await
                    .with_context(|| ServiceFailure(row.service.clone()))
            });
            for result in join_all(jobs).await {
                result?;
            }
        }
        for (name, (id, health)) in pending {
            provision.say(&name, "Waiting for its health check");
            check_health(
                &self.vm,
                || provision.cancelled(),
                &name,
                &id,
                &health,
                &mut remaining,
            )
            .await?;
        }
        let id = primary.context("Missing app service")?;
        let port = self.vm.published_port(&id, r.port).await?;
        for (key, (id, _)) in &self.compose.nodes {
            if key.starts_with(&env) {
                self.compose.fresh.remove(id);
            }
        }
        if builder.initialized()
            && let Err(error) = self.tidy_images(p, root).await
        {
            eprintln!("Could not remove old images: {error:#}");
        }
        self.active.insert(env, id.clone());
        Ok(Worker { id, files, port })
    }
    async fn start_prepared(
        &self,
        root: &std::path::Path,
        row: &Placement,
        id: &str,
        upload: Option<&crate::compose::Upload>,
        gone: &[String],
    ) -> Result<()> {
        self.vm.engine(&["start", id]).await?;
        if let Some(upload) = upload {
            self.clear_mounts(root, row, id, upload, gone).await?;
        }
        Ok(())
    }
    /// Run a service that others wait for, such as a database migration. Its
    /// container stays for the next start, as it does in Compose.
    #[allow(clippy::too_many_arguments)]
    async fn run_once(
        &self,
        p: &Project,
        row: &Placement,
        image: &str,
        network: &str,
        values: &Settings,
        files: &Snapshot,
        root: &std::path::Path,
        provision: &mut Provision<'_, impl StartJournal>,
    ) -> Result<()> {
        let r = &p.compose;
        ensure!(
            row.scope == "worktree" && !r.live_reload.contains_key(&row.service),
            "A service that runs once is always private and can't use live reload"
        );
        let (id, fresh) =
            create(&self.vm, p, row, image, network, values, provision, false).await?;
        let ran = async {
            self.vm
                .engine(&["network", "connect", "--alias", &row.service, network, &id])
                .await?;
            if fresh {
                self.vm
                    .engine(&["network", "disconnect", "bridge", &id])
                    .await?;
            }
            if let Some(upload) = r.stage_mounts(&p.root, &row.service, files, None)? {
                let gone = self.send_mounts(root, row, &id, &upload).await?;
                ensure!(
                    gone.is_empty() || !fresh,
                    "Unexpected files in a new container"
                );
                // Files can only be removed while it runs, so begin again.
                if !gone.is_empty() {
                    self.forget_mounts(root, row, &id)?;
                    return Ok(None);
                }
            }
            self.vm.engine(&["start", &id]).await?;
            let wait = ["wait", id.as_str()];
            let mut done = std::pin::pin!(self.vm.engine_timeout(&wait, 900));
            loop {
                tokio::select! {
                    code = &mut done => break Ok(Some(code?)),
                    () = tokio::time::sleep(Duration::from_millis(500)) => {
                        ensure!(!provision.cancelled().await, "Start cancelled");
                    }
                }
            }
        }
        .await;
        match ran {
            Ok(Some(code)) if code == "0" => super::provision::leave_networks(&self.vm, &id).await,
            other => {
                let said = self.vm.last_output(&id, "40").await.unwrap_or_default();
                self.vm.engine(&["container", "rm", "-f", &id]).await?;
                match other? {
                    // The next container starts from the current files.
                    None => {
                        Box::pin(
                            self.run_once(p, row, image, network, values, files, root, provision),
                        )
                        .await
                    }
                    Some(code) => Err(anyhow::anyhow!(
                        "A service that runs once ended with {code}"
                    )
                    .context(LastOutput::read(&String::from_utf8_lossy(&said)))),
                }
            }
        }
    }
    fn forget_mounts(&self, root: &std::path::Path, row: &Placement, id: &str) -> Result<()> {
        match std::fs::remove_file(Self::mount_record(root, row, id)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
            _ => Ok(()),
        }
    }
    fn mount_record(root: &std::path::Path, row: &Placement, id: &str) -> std::path::PathBuf {
        let name = crate::project::hash(format!("{}:{id}", row.key));
        root.join(format!("mounts-{}.json", &name[..24]))
    }
    /// Copy changed files in, and list the ones that the checkout no longer
    /// has. The record covers edits made while the environment slept.
    async fn send_mounts(
        &self,
        root: &std::path::Path,
        row: &Placement,
        id: &str,
        upload: &crate::compose::Upload,
    ) -> Result<Vec<String>> {
        let record = Self::mount_record(root, row, id);
        let sent: BTreeSet<String> = match std::fs::read(&record) {
            Ok(saved) => serde_json::from_slice(&saved)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeSet::new(),
            Err(error) => return Err(error.into()),
        };
        if let Some(stage) = &upload.stage {
            let all: BTreeSet<_> = sent.union(&upload.paths).collect();
            crate::project::atomic(&record, &serde_json::to_vec(&all)?)?;
            super::upload_snapshot(&self.vm, stage.path(), id, "").await?;
        }
        Ok(sent.difference(&upload.paths).cloned().collect())
    }
    async fn clear_mounts(
        &self,
        root: &std::path::Path,
        row: &Placement,
        id: &str,
        upload: &crate::compose::Upload,
        gone: &[String],
    ) -> Result<()> {
        for part in gone.chunks(200) {
            let mut args = vec!["exec", "--user", "0", id, "rm", "-f", "--"];
            args.extend(part.iter().map(String::as_str));
            self.vm
                .engine(&args)
                .await
                .context("Could not remove deleted files from the container")?;
        }
        if !gone.is_empty() || upload.stage.is_some() {
            let record = Self::mount_record(root, row, id);
            crate::project::atomic(&record, &serde_json::to_vec(&upload.paths)?)?;
        }
        Ok(())
    }
    /// Run the project's own command for this worktree once. The record names
    /// the exact data it ran against, so new storage is set up again.
    #[allow(clippy::too_many_arguments)]
    async fn set_up(
        &self,
        p: &Project,
        root: &std::path::Path,
        row: &Placement,
        id: &str,
        rules: &crate::compose::Sharing,
        provision: &Provision<'_, impl StartJournal>,
        remaining: &mut Duration,
    ) -> Result<()> {
        let volumes = self
            .vm
            .engine(&[
                "container",
                "inspect",
                "-f",
                "{{range .Mounts}}{{.Name}} {{end}}",
                id,
            ])
            .await?;
        let mut storage = Vec::new();
        for name in volumes.split_whitespace() {
            let made = self
                .vm
                .engine(&["volume", "inspect", "-f", "{{.Name}} {{.CreatedAt}}", name])
                .await?;
            storage.push(made);
        }
        if storage.is_empty() {
            storage.push(id.to_owned());
        }
        let done = crate::project::hash(serde_json::to_vec(&(storage, &rules.setup))?);
        let place = crate::project::hash(&row.key);
        let record = root.join(format!("setup-{}-{}.done", p.env(), &place[..16]));
        let begun = format!("begun {done}");
        let saved = std::fs::read_to_string(&record).unwrap_or_default();
        if saved == done {
            return Ok(());
        }
        let name = format!("CRADLE_NAME={}", p.scoped_name());
        let run = |command: &[String]| {
            let mut args = vec!["exec".to_owned(), "--env".into(), name.clone(), id.into()];
            args.extend_from_slice(command);
            args
        };
        // Only a setup that Cradle itself saw interrupted is undone. Without
        // that proof the data could be real, so remove must never run.
        if saved == begun && !rules.remove.is_empty() {
            let undo = run(&rules.remove);
            let undo: Vec<_> = undo.iter().map(String::as_str).collect();
            let _ = self.vm.engine_timeout(&undo, 30).await;
        }
        crate::project::atomic(&record, begun.as_bytes())?;
        let started = Instant::now();
        loop {
            ensure!(!provision.cancelled().await, "Start cancelled");
            let setup = run(&rules.setup);
            let setup: Vec<_> = setup.iter().map(String::as_str).collect();
            if self.vm.engine_timeout(&setup, 60).await.is_ok() {
                break;
            }
            // A service without a health check may still be starting.
            if started.elapsed() >= (*remaining).min(Duration::from_secs(45)) {
                std::fs::remove_file(&record)?;
                anyhow::bail!(
                    "The setup command for {} failed. Run it in the service to see why, and check that it uses CRADLE_NAME.",
                    row.service
                );
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        *remaining = remaining.saturating_sub(started.elapsed());
        crate::project::atomic(&record, done.as_bytes())
    }
    /// Remove the images that a rebuild replaced, so they don't fill the disk.
    /// A sleeping worktree keeps its own. Docker keeps any that a container uses.
    pub(super) async fn tidy_images(&self, p: &Project, root: &std::path::Path) -> Result<()> {
        let env = p.env();
        let services = p.compose.steps(p, &[]);
        let current: Vec<_> = services
            .iter()
            .map(|row| built(&env, &row.service))
            .collect();
        if !services
            .iter()
            .any(|row| p.compose.builds_locally(&row.service))
        {
            return self.trim_cache(root).await;
        }
        let filter = format!("reference={BUILT}*");
        let names = self
            .vm
            .engine(&[
                "images",
                "--format",
                "{{.Repository}}:{{.Tag}}",
                "--filter",
                &filter,
            ])
            .await?;
        let registered = |env: &str| root.join(format!("{env}.json")).is_file();
        for name in unneeded(&names, &env, &current, registered) {
            // One that a container still uses goes after a later start.
            let _ = self.vm.engine(&["image", "rm", name]).await;
        }
        let filter = "label=cradle=built";
        self.vm
            .engine(&["image", "prune", "--force", "--filter", filter])
            .await?;
        self.trim_cache(root).await
    }
    /// The build cache still holds the files of removed images. What current
    /// images use stays, so an unchanged service doesn't build again.
    async fn trim_cache(&self, root: &std::path::Path) -> Result<()> {
        // A manager that hasn't built anything yet hasn't linked the tool.
        let state = root.to_owned();
        let tool =
            tokio::task::spawn_blocking(move || crate::installation::saved_builder(&state)).await?;
        let Some(tool) = tool else {
            return Ok(()); // It never built anything.
        };
        self.vm.add_builder(&tool)?;
        let cache = ["buildx", "prune", "--force", "--max-used-space", "2GB"];
        self.vm.engine_timeout(&cache, 180).await?;
        Ok(())
    }
    /// Remove unused build files when little space is left. Returns how much
    /// there was before.
    pub(super) async fn make_room(
        &self,
        p: &Project,
        root: &std::path::Path,
        journal: &impl super::StartJournal,
    ) -> Option<u64> {
        let free = match self.vm.free_mib().await {
            Ok(free) => free,
            Err(error) => {
                eprintln!("Could not read the engine's free space: {error:#}");
                return None;
            }
        };
        if free < LOW_MIB {
            journal.say("", "Little disk space is left. Removing unused build files");
            if let Err(error) = self.tidy_images(p, root).await {
                eprintln!("Could not free disk space: {error:#}");
            }
            if let Ok(now) = self.vm.free_mib().await {
                journal.say("", &format!("{:.1} GB is free", now as f64 / 1024.0));
            }
        }
        Some(free)
    }
    pub(super) async fn stop_compose(&mut self, p: &Project) -> Result<()> {
        let env = p.env();
        let Some((network, keys)) = self.compose.networks.get_mut(&env) else {
            return Ok(());
        };
        while let Some(key) = keys.last() {
            let (id, users) = self
                .compose
                .nodes
                .get_mut(key)
                .context("Missing provider")?;
            ensure!(users.contains(&env));
            if users.len() == 1 && !self.grace.providers.contains_key(key) {
                self.vm.engine_timeout(&["stop", "-t", "8", id], 90).await?;
                let kept = super::provision::keeps_files(&self.vm, id).await?;
                if !kept || self.compose.fresh.remove(id) {
                    self.vm.engine(&["container", "rm", id]).await?;
                } else {
                    super::provision::leave_networks(&self.vm, id).await?;
                }
                self.compose.nodes.remove(key);
            } else {
                self.vm
                    .engine(&["network", "disconnect", network, id])
                    .await?;
                users.remove(&env);
            }
            keys.pop();
        }
        self.vm.engine(&["network", "rm", network]).await?;
        self.compose.networks.remove(&env);
        self.active.remove(&env);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{built, private_volume, unneeded};
    use serde_json::json;

    #[test]
    fn only_retry_transient_base_image_lookups() {
        let error = "ERROR: failed to solve: failed to resolve source metadata for demo: net/http: TLS handshake timeout";
        assert!(super::metadata_timeout(error));
        assert!(!super::metadata_timeout(&format!("{error}\nstep failed")));
        assert!(!super::metadata_timeout("RUN curl: TLS handshake timeout"));
        assert!(!super::metadata_timeout(
            &error.replace("TLS handshake timeout", "denied")
        ));
    }

    #[test]
    fn only_images_that_no_worktree_needs_are_removed() {
        let env = "env_0123456789abcdef";
        let web = built(env, "web");
        assert_eq!(web, built(env, "web"));
        assert!(web.len() < 60 && web != built(env, "Web"));
        let (old, asleep, gone) = (
            built(env, "old"),
            built("env_asleep", "web"),
            built("env_gone", "web"),
        );
        let names = format!("{web}\n{old}\n{asleep}\n{gone}\nsomeone/else:1");
        let current = [web];
        let left = unneeded(&names, env, &current, |env| env == "env_asleep");
        assert_eq!(left, [&old, &gone]);
    }

    #[test]
    fn private_volumes_must_be_plain_local_storage() {
        let mut info =
            json!({"Labels": {"cradle.owner": "approved"}, "Driver": "local", "Options": null});
        assert!(private_volume(&info, "approved"));
        assert!(!private_volume(&info, "other"));
        info["Options"] = json!({"o": "bind", "device": "/tmp"});
        assert!(!private_volume(&info, "approved"));
        info["Options"] = json!({});
        assert!(private_volume(&info, "approved"));
        info["Driver"] = json!("plugin");
        assert!(!private_volume(&info, "approved"));
    }
}

#[cfg(test)]
mod image_tests {
    use super::*;
    #[test]
    fn independent_services_batch_but_dependencies_and_one_shots_are_barriers() -> Result<()> {
        let recipe = crate::compose::Recipe::parse("services:
  web:
    image: web
    ports: ['8000']
    depends_on: [api, jobs]
  api:
    image: api
    depends_on: {db: {condition: service_healthy}, init: {condition: service_completed_successfully}}
  jobs: {image: jobs}
  init: {image: init, depends_on: [db]}
  db: {image: db, healthcheck: {test: [CMD, check]}}
", None,"app","repo")?;
        let rows: Vec<_> = ["db", "init", "api", "jobs", "web"]
            .into_iter()
            .map(|name| Placement {
                key: name.into(),
                scope: "worktree".into(),
                service: name.into(),
                cost: 0,
            })
            .collect();
        let sizes = |rows: &[Placement]| {
            batches(&recipe, rows)
                .iter()
                .map(|g| g.len())
                .collect::<Vec<_>>()
        };
        assert_eq!(sizes(&rows), [1, 1, 2, 1]);
        let mut same = rows.clone();
        same[3].key = same[2].key.clone();
        assert_eq!(sizes(&same), [1, 1, 1, 1, 1]);
        assert_eq!(sizes(&[rows[0].clone(), rows[2].clone()]), [1, 1]);
        Ok(())
    }

    #[test]
    fn missing_changed_and_corrupt_image_records_miss_the_cache() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("image.json");
        assert_eq!(previous_image(&path, "a"), None);
        let id = format!("sha256:{}", "a".repeat(64));
        std::fs::write(&path, serde_json::to_vec(&("a", &id))?)?;
        assert_eq!(previous_image(&path, "a"), Some(id));
        assert_eq!(previous_image(&path, "b"), None);
        std::fs::write(&path, serde_json::to_vec(&("a", "tag:latest"))?)?;
        assert_eq!(previous_image(&path, "a"), None);
        std::fs::write(&path, "bad")?;
        assert_eq!(previous_image(&path, "a"), None);
        Ok(())
    }

    #[test]
    fn local_rebuild_reuses_only_the_same_runnable_image() -> Result<()> {
        let mut image = serde_json::json!({"Id":"one","Config":{"Cmd":["web"]},
            "RootFS":{"Layers":["base","app"]},"Os":"linux","Architecture":"arm64"});
        let first = runnable_image(&image)?;
        image["Id"] = "two".into();
        assert_eq!(first, runnable_image(&image)?);
        for (key, value) in [
            ("Architecture", serde_json::json!("amd64")),
            ("RootFS", serde_json::json!({"Layers":["base","edit"]})),
            ("Config", serde_json::json!({"Cmd":["worker"]})),
        ] {
            let mut changed = image.clone();
            changed[key] = value;
            assert_ne!(first, runnable_image(&changed)?);
        }
        assert!(runnable_image(&serde_json::json!({})).is_err());
        Ok(())
    }
}
