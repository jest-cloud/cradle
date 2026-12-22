//! Only normalized, approved service placements reach the private engine. Host
//! paths, published Compose ports and project environment files are never used.
use super::diagnostics::ServiceFailure;
use super::{Machine, Project, Provision, Runtime, Snapshot, StartJournal, Worker};
use crate::{
    compose::{Health, Placement},
    tenants::Access,
};
use anyhow::{Context, Result, ensure};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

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
    let ready = tokio::time::timeout(*remaining, async {
        for attempt in 0..attempts {
            if attempt > 0 {
                tokio::time::sleep(interval).await;
            }
            if cancelled().await {
                return false;
            }
            if vm.engine_timeout(&cmd, timeout).await.is_ok() {
                return true;
            }
        }
        false
    })
    .await
    .unwrap_or(false);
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
                    return false;
                }
                if vm.engine_timeout(&command, 4).await.is_ok() {
                    return true;
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        false
    };
    ensure!(
        tokio::time::timeout(*remaining, probe)
            .await
            .unwrap_or(false),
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
    grants: BTreeMap<(String, String), crate::tenants::Grant>,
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
    pub(super) fn restore(
        &mut self,
        p: &Project,
        b: &super::Binding,
        root: &std::path::Path,
    ) -> Result<()> {
        let env = p.env();
        self.networks
            .insert(env.clone(), (b.network.clone(), vec![]));
        let rows = p.compose.as_ref().unwrap().plan(p, &b.private);
        let access = Access::new(root, p, &rows)?;
        for row in rows {
            if let Some(grant) = access
                .account(&row.service)
                .and_then(|account| account.grant())
            {
                self.grants.insert((env.clone(), row.key.clone()), grant);
            }
            self.add(&env, &row.key, &b.containers[&row.key])?;
        }
        Ok(())
    }
}
// The engine has forgotten volatile adapter credentials. Reinstall every
// consumer's scoped grant before bringing project processes back online.
pub(super) async fn restart(
    vm: &Machine,
    root: &std::path::Path,
    p: &Project,
    b: &super::Binding,
    started: &mut BTreeSet<String>,
) -> Result<()> {
    let r = p.compose.as_ref().unwrap();
    let mut rows = r.plan(p, &b.private);
    if !r.adapters.is_empty() {
        ensure!(root.join("adapter.key").is_file());
    }
    let access = Access::new(root, p, &rows)?;
    rows.sort_by_key(|r| access.account(&r.service).is_none());
    let mut remaining = Duration::from_secs(120);
    let mut pending = BTreeMap::new();
    for row in rows {
        for dep in r.health_dependencies(&row.service) {
            if let Some((id, health)) = pending.remove(dep) {
                check_health(
                    vm,
                    || std::future::ready(false),
                    dep,
                    id,
                    health,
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
        if let Some(account) = access.account(&row.service) {
            account.provision(vm, id).await?;
        }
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
        if let Some(health) = r.health(&row.service) {
            pending.insert(row.service, (id, health));
        }
    }
    for (name, (id, health)) in pending {
        check_health(
            vm,
            || std::future::ready(false),
            &name,
            id,
            health,
            &mut remaining,
        )
        .await?;
    }
    Ok(())
}
async fn create(
    vm: &Machine,
    p: &Project,
    row: &Placement,
    network: &str,
    access: &Access,
    provision: &mut Provision<'_, impl StartJournal>,
) -> Result<(String, bool)> {
    let recipe = p.compose.as_ref().unwrap();
    let source = recipe.image(&row.service);
    let launch = recipe.launch(p, &row.service);
    let built;
    let shared = recipe.catalog_image(row);
    let stage = if shared.is_some() {
        None
    } else {
        recipe.stage_build(&p.root, &row.service)?
    };
    let image = if let Some(stage) = stage {
        let folder = stage.path().to_str().context("Invalid staged directory")?;
        // Installing packages needs the internet, which every running service
        // has too. Like Docker Desktop, both can also reach servers on the Mac,
        // including ones on its loopback address. They can't reach its files.
        let options = recipe.build_options(&row.service, folder);
        let mut build = vec!["build", "--quiet"];
        build.extend(options.iter().map(String::as_str));
        build.push(folder);
        built = vm
            .engine_timeout(&build, 900)
            .await
            .context("Compose build failed")?;
        ensure!(
            built.starts_with("sha256:") && built.len() == 71,
            "Build did not return an image ID"
        );
        &built
    } else {
        let source = shared.unwrap_or(source);
        if vm
            .engine(&["image", "inspect", "--format", "{{.Id}}", source])
            .await
            .is_err()
        {
            vm.engine_timeout(&["pull", source], 180).await?;
        }
        source
    };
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
    let account = access.account(&row.service);
    let mut covered: BTreeSet<_> = recipe
        .mounts(&row.service)
        .map(|(_, target)| target)
        .collect();
    if let Some(tenant) = account {
        covered.extend(tenant.volumes());
    }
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
        .map(|(source, target)| {
            let (name, owner) = own(source);
            (name, target, owner)
        })
        .collect();
    for target in &undeclared {
        let name = crate::project::hash(format!("{}:{target}", row.service));
        let (volume, owner) = own(&format!("auto-{}", &name[..12]));
        storage.push((volume, target, owner));
    }
    if let Some(tenant) = account {
        for target in tenant.volumes() {
            let owner = crate::project::hash(format!("adapter-{}-{target}", row.key));
            storage.push((format!("cradle-data-{}", &owner[..32]), *target, owner));
        }
    }
    for (volume, target, identity) in storage {
        let owner = format!("cradle.owner={identity}");
        vm.engine(&["volume", "create", "--label", &owner, &volume])
            .await?;
        let info = vm
            .engine(&["volume", "inspect", "--format", "{{json .}}", &volume])
            .await?;
        ensure!(
            private_volume(&serde_json::from_str(&info)?, &identity),
            "Unexpected volume ownership, driver or options"
        );
        mounts.push(format!("type=volume,source={volume},target={target}"));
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
    ];
    // The official Mongo entrypoint execs mongod after its private bootstrap.
    // Keep that process as PID 1 so readiness cannot match the temporary daemon.
    if account.is_none_or(|a| a.adapter != crate::tenants::Adapter::MongoDatabase) {
        args.push("--init");
    }
    // Files outside a volume survive sleep, as they do when Compose stops a
    // service. Live reload and shared services have their own rules.
    let keep = (row.scope == "worktree" || shares_data)
        && account.is_none()
        && !recipe.live_reload.contains_key(&row.service);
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
        let id = vm
            .engine(&["image", "inspect", "--format", "{{.Id}}", image])
            .await?;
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
        ))?);
        if let Some(id) = provision.wake(vm, &row.key, &made_from).await? {
            return Ok((id, false));
        }
        kept = format!("{}={made_from}", cradle_engine::machine::KEPT);
        args.extend(["--label", &kept]);
    }
    let env = access.env(recipe, &row.service, launch.env)?;
    if let Some(env) = &env {
        args.extend([
            "--env-file",
            env.path().to_str().context("Invalid environment path")?,
        ]);
    }
    if let Some(account) = account {
        args.extend(account.options());
        args.push(image);
        args.extend(account.command());
    } else {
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
    }
    Ok((provision.container(vm, &row.key, &args).await?, true))
}
impl super::Pool {
    pub(super) async fn sync_compose(
        &self,
        p: &Project,
        worker: &Worker,
        new: &Snapshot,
    ) -> Result<()> {
        let recipe = p.compose.as_ref().unwrap();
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
        for row in recipe.plan(p, &[]) {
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
        let r = p.compose.as_ref().unwrap();
        let env = p.env();
        ensure!(
            !self.compose.networks.contains_key(&env),
            "Environment already present"
        );
        let mut rows = r.plan(p, private);
        let access = Access::new(root, p, &rows)?;
        // The fresh environment network has no clients during bootstrap.
        // Adapters are leaves. Authenticate them before starting *any* project
        // container, including unrelated services on this network.
        rows.sort_by_key(|row| access.account(&row.service).is_none());
        let network = provision
            .network(&self.vm, &["--label", "cradle=compose"])
            .await?;
        self.compose
            .networks
            .insert(env.clone(), (network.clone(), vec![]));
        let mut primary = None;
        let mut pending: BTreeMap<String, (String, &Health)> = BTreeMap::new();
        let mut remaining = Duration::from_secs(120);
        for row in rows {
            ensure!(!provision.cancelled().await, "Start cancelled");
            // A service_started dependency can require its consumer to be
            // running before it becomes healthy. Only service_healthy gates
            // the consumer. All other checks gate the completed environment.
            for dep in r.health_dependencies(&row.service) {
                if let Some((id, health)) = pending.remove(dep) {
                    check_health(
                        &self.vm,
                        || provision.cancelled(),
                        dep,
                        &id,
                        health,
                        &mut remaining,
                    )
                    .await?;
                }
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
                    // A grant can outlive this network. Record its identity and the
                    // exact borrowed container before making either change.
                    let account = access.account(&row.service);
                    let grant = account.and_then(|a| a.grant());
                    provision.borrow(&row.key, &id, grant.clone()).await?;
                    self.vm
                        .engine(&["network", "connect", "--alias", &row.service, &network, &id])
                        .await?;
                    self.compose.add(&env, &row.key, &id)?;
                    // Attachment alone does not grant access. No application has
                    // started. Arm local cleanup even if provisioning later fails
                    // after the server installed the user but before verification.
                    if let Some(grant) = grant {
                        self.compose
                            .grants
                            .insert((env.clone(), row.key.clone()), grant);
                    }
                    if let Some(account) = account {
                        account.provision(&self.vm, &id).await?;
                    }
                    id
                } else {
                    let (id, fresh) =
                        create(&self.vm, p, &row, &network, &access, provision).await?;
                    self.compose.add(&env, &row.key, &id)?;
                    if fresh {
                        self.compose.fresh.insert(id.clone());
                    }
                    let bridged = row.scope != "worktree"
                        || access.account(&row.service).is_none()
                            && !r.live_reload.contains_key(&row.service);
                    if bridged {
                        self.vm
                            .engine(&["network", "connect", "--alias", &row.service, &network, &id])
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
                    self.vm.engine(&["start", &id]).await?;
                    if let Some(upload) = &upload {
                        self.clear_mounts(root, &row, &id, upload, &gone).await?;
                    }
                    if let Some(account) = access.account(&row.service) {
                        account.provision(&self.vm, &id).await?;
                        if let Some(grant) = account.grant() {
                            self.compose
                                .grants
                                .insert((env.clone(), row.key.clone()), grant);
                        }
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
                    if let Some(health) = r.health(&row.service) {
                        check_health(
                            &self.vm,
                            || provision.cancelled(),
                            &row.service,
                            &id,
                            health,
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

            if let Some(health) = r.health(&row.service) {
                pending.insert(row.service.clone(), (id.clone(), health));
            }
            if row.service == r.web {
                primary = Some(id);
            }
        }
        for (name, (id, health)) in pending {
            check_health(
                &self.vm,
                || provision.cancelled(),
                &name,
                &id,
                health,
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
        self.active.insert(env, id.clone());
        Ok(Worker { id, files, port })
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
            // Consumer containers leave first. Revoke this identity before
            // relinquishing a provider that might stay live for another user.
            let member = (env.clone(), key.clone());
            if let Some(grant) = self.compose.grants.get(&member) {
                grant.revoke(&self.vm, id).await?;
                self.compose.grants.remove(&member);
            }
            if users.len() == 1 && !self.grace.providers.contains_key(key) {
                self.vm.engine(&["stop", "-t", "8", id]).await?;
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
    use super::private_volume;
    use serde_json::json;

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
