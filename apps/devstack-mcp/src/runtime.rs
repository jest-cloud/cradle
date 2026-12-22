//! One private VM for the approved projects. A dependency image contains the
//! two package manifests and npm dependencies only. Source is copied per checkout.
use crate::{
    project::{Project, Snapshot},
    workspace::Workspace,
};
use anyhow::{Context, Result, ensure};
use cradle_engine::machine::Machine;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::Mutex;
#[path = "compose_runtime.rs"]
mod compose_runtime;
pub(crate) mod dependencies;
use dependencies::Build;
pub(crate) mod diagnostics;
mod grace;
mod provision;
mod restart;
use provision::Provision;
pub use provision::{Cancelled, Pending, StartJournal};
const NODE: &str = "node@sha256:deb5d6677935319519001805859a80efb24b45a7e9e291f574809f3b938eba6f";
const HOME: &str = "/home/node";
struct Runtime {
    grace: grace::Grace,
    compose: compose_runtime::Graph,
    vm: Machine,
    active: BTreeMap<String, String>,
    web_networks: BTreeMap<String, String>,
}
pub struct Pool {
    pub admission: crate::admission::Admission,
    cache: PathBuf,
    // A slow launch takes this turn before the runtime lock. Reclamation
    // never waits for the turn while holding a checkout state mutex.
    launch_turn: Mutex<()>,
    inner: Mutex<Option<Runtime>>,
}
pub struct Worker {
    pub port: u16,
    pub files: Snapshot,
    pub id: String,
}
impl Pool {
    pub fn new(root: &Path) -> Self {
        Self {
            admission: crate::admission::Admission::new(root),
            cache: root.join("cache/lighter.tgz"),
            launch_turn: Mutex::new(()),
            inner: Mutex::new(None),
        }
    }
    pub async fn start(
        &self,
        p: &Project,
        expected: &str,
        private: &[String],
        journal: &impl StartJournal,
    ) -> Result<Worker> {
        let _turn = self.launch_turn.lock().await;
        let mut runtime = self.inner.lock().await;
        // This request may have reserved capacity before a different
        // cancellation paused starts. Never lend an unverified provider.
        ensure!(!self.admission.recovery_required(), "Pending recovery");
        if runtime.is_none() {
            let root = self.cache.parent().unwrap().parent().unwrap();
            let storage = root.join("engine");
            crate::project::private_dir(&storage)?;
            ensure!(
                self.cache.is_file(),
                "Choose Lighter in Cradle Settings before starting an environment."
            );
            let memory_mib = crate::admission::Limits::read(root)?.engine_mib;
            let vm = Machine::managed_with_memory(Some(&self.cache), storage, memory_mib).await?;
            *runtime = Some(Runtime {
                grace: Default::default(),
                compose: Default::default(),
                vm,
                active: BTreeMap::new(),
                web_networks: BTreeMap::new(),
            });
        }
        let running = runtime.as_mut().unwrap();
        // Do not let another launch borrow a new provider until its first
        // binding is durable. Failed launches relinquish their references
        // under the same lock, before a waiting consumer can reuse them.
        let result = async {
            let build = self.admission.build(p).await;
            let worker = running
                .launch(p, expected, private, self.root(), journal, &build)
                .await?;
            let binding = running.binding(self.root(), p, &worker, private).await?;
            journal.bind(binding.clone()).await?;
            self.admission.bind(p, private, &binding.containers).await;
            running.promote(self.root(), &self.admission).await?;
            anyhow::Ok(worker)
        }
        .await;
        if let Err(error) = result {
            if let Some(pending) = journal.begin_rollback().await {
                return match running.cancel_start(self.root(), p, &pending).await {
                    Ok(()) => Err(error.context(Cancelled::Clean)),
                    Err(problem) => {
                        self.admission.pause_starts();
                        running.vm.defer_shutdown_to_recovery();
                        Err(problem.context(Cancelled::Unverified))
                    }
                };
            }
            running.remove(p).await?;
            return Err(error);
        }
        result
    }
    pub async fn stop(&self, p: &Project) -> Result<()> {
        let mut rt = self.inner.lock().await;
        if let Some(active) = rt.as_mut() {
            active.retain_last(p, self.root(), &self.admission).await?;
            active.remove(p).await?;
            if active.active.is_empty()
                && active.grace.providers.is_empty()
                && !self.admission.recovery_required()
            {
                let vm = rt.take().unwrap().vm;
                tokio::task::spawn_blocking(move || vm.finish()).await??;
            }
        }
        Ok(())
    }
    pub async fn sync(&self, p: &Project, worker: &Worker, new: &Snapshot) -> Result<()> {
        if &worker.files == new {
            return Ok(());
        }
        if p.compose.is_some() {
            return self.sync_compose(p, worker, new).await;
        }
        let temp = new.stage(p, Some(&worker.files))?;
        let guard = self.inner.lock().await;
        let rt = guard.as_ref().context("VM stopped")?;
        ensure!(rt.active.get(&p.env()) == Some(&worker.id));
        let removed = worker
            .files
            .0
            .keys()
            .filter(|s| !new.0.contains_key(*s))
            .map(|s| format!("{HOME}/{s}"))
            .collect::<Vec<_>>();
        if !removed.is_empty() {
            let mut args = vec![
                "exec",
                "--user",
                "0",
                &worker.id,
                "node",
                "-e",
                "for(const f of process.argv.slice(1))require('node:fs').rmSync(f,{force:true})",
                "--",
            ];
            args.extend(removed.iter().map(String::as_str));
            // Only permit removal inside the disposable guest source snapshot.
            rt.vm.engine(&args).await?;
        }
        if p.tanstack {
            upload_vite(&rt.vm, temp.path(), &worker.id).await?;
            rt.vm
                .engine(&[
                    "exec",
                    &worker.id,
                    "node",
                    "--input-type=module",
                    "-e",
                    VITE_SYNC,
                ])
                .await?;
            return Ok(());
        }
        copy(&rt.vm, temp.path(), &worker.id).await
    }
    pub async fn prepare_check(
        &self,
        p: &Project,
        binding: &Binding,
        test: bool,
        name: &str,
    ) -> Result<cradle_engine::docker::Exec> {
        self.confirm(p, binding).await?;
        // The timeout runs in the guest even if the manager disappears.
        if let Some(r) = &p.compose {
            let (_, key) = name.split_once('.').context("Missing check name")?;
            let check = r.rules.checks.get(key).context("Missing check")?;
            let duration = check.timeout_seconds.to_string();
            let mut command = vec!["timeout", "-s", "KILL", &duration];
            command.extend(check.argv.iter().map(String::as_str));
            return cradle_engine::docker::Exec::create(
                &self.root().join("engine"),
                binding.check_id(p, name)?,
                &command,
            )
            .await;
        }
        let command: &[&str] = if test {
            &["node", "-e", include_str!("check.js")]
        } else {
            &[
                "node",
                "-e",
                "fetch('http://127.0.0.1:3021/',{signal:AbortSignal.timeout(30000)}).then(async r=>{if(!r.ok||!(await r.text()).includes('<html'))process.exit(1)}).catch(()=>process.exit(1))",
            ]
        };
        cradle_engine::docker::Exec::create(
            &self.root().join("engine"),
            binding.primary_id()?,
            command,
        )
        .await
    }
}
const VITE_SYNC: &str = include_str!("vite-sync.mjs");
const VITE_START: &str = concat!(
    include_str!("vite-sync.mjs"),
    "\n",
    include_str!("vite-start.mjs")
);

async fn upload_vite(vm: &Machine, from: &Path, id: &str) -> Result<()> {
    upload_snapshot(vm, from, id, "/tmp").await
}
async fn copy(vm: &Machine, from: &Path, id: &str) -> Result<()> {
    upload_snapshot(vm, from, id, HOME).await
}
async fn upload_snapshot(vm: &Machine, from: &Path, id: &str, target: &str) -> Result<()> {
    vm.engine_timeout(
        &[
            "cp",
            &format!("{}/.", from.display()),
            &format!("{id}:{target}/"),
        ],
        300,
    )
    .await?;
    Ok(())
}
// Manifests only, so the dependency image holds no source. npm runs as an
// unprivileged user and needs to add node_modules inside a member folder.
fn manifest_tree(stage: &Path, files: &[String]) -> Result<tempfile::TempDir> {
    use std::{fs, os::unix::fs::PermissionsExt};
    let tree = tempfile::tempdir()?;
    for file in files {
        let target = tree.path().join(file);
        fs::create_dir_all(target.parent().context("bad path")?)?;
        for dir in target.ancestors().skip(1).take_while(|d| *d != tree.path()) {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o777))?;
        }
        fs::write(&target, fs::read(stage.join(file))?)?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
    }
    Ok(tree)
}
impl Runtime {
    async fn install(
        &self,
        stage: &Path,
        workspace: Option<(&Workspace, &str)>,
        build: &Build,
        create: impl AsyncFnOnce(&[&str]) -> Result<String>,
    ) -> Result<String> {
        let (image, files) = dependencies::image(&stage.canonicalize()?, workspace)?;
        let current = self
            .vm
            .engine(&["image", "inspect", "--format", "{{.Id}}", &image])
            .await
            .ok();
        if let Some(id) = build.resolve(&image, current)? {
            return Ok(id);
        }
        if self
            .vm
            .engine(&["image", "inspect", "--format", "{{.Id}}", NODE])
            .await
            .is_err()
        {
            self.vm
                .engine_timeout(&["pull", NODE], 150)
                .await
                .context("Could not fetch the pinned Node.js 24 image")?;
        }
        let mut args = vec![
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--tmpfs",
            "/tmp:rw,nosuid,size=700m",
            "--memory",
            "1400m",
            "--pids-limit",
            "180",
            "--user",
            "node",
            "--workdir",
            HOME,
            "--env",
            "npm_config_cache=/tmp/ncache",
            NODE,
            "npm",
            "ci",
            "--ignore-scripts",
            "--no-audit",
            "--no-fund",
            "--fetch-retries",
            "1",
        ];
        if let Some((w, app)) = workspace {
            // Install one app and the packages it links, not its neighbors.
            args.extend(["--workspace", app]);
            if w.legacy_peer_deps {
                args.push("--legacy-peer-deps");
            }
        }
        let id = create(&args).await?;
        let build = async {
            if workspace.is_some() {
                let tree = manifest_tree(stage, &files)?;
                copy(&self.vm, tree.path(), &id).await?;
            } else {
                for file in &files {
                    self.vm
                        .engine(&[
                            "cp",
                            stage.join(file).to_str().context("bad path")?,
                            &format!("{id}:{HOME}/{file}"),
                        ])
                        .await?;
                }
            }
            self.vm
                .engine_timeout(&["start", "-a", &id], 180)
                .await
                .context("Locked npm install failed")?;
            ensure!(
                self.vm
                    .engine(&["inspect", "-f", "{{.State.ExitCode}}", &id])
                    .await?
                    == "0",
                "Locked npm install failed"
            );
            self.vm.engine_timeout(&["commit", &id, &image], 90).await?;
            anyhow::Ok(())
        }
        .await;
        self.vm.engine(&["container", "rm", "--force", &id]).await?;
        build?;
        Ok(image)
    }
    async fn launch(
        &mut self,
        p: &Project,
        expected: &str,
        private: &[String],
        root: &Path,
        journal: &impl StartJournal,
        build: &Build,
    ) -> Result<Worker> {
        let files = p.sources()?;
        ensure!(files.key() == expected, "Source changed after planning");
        let mut provision = Provision::new(p, &self.vm, root, journal).await?;
        if p.compose.is_some() {
            return self
                .launch_compose(p, files, private, root, &mut provision)
                .await;
        }
        let stage = files.stage(p, None)?;
        let name = p.env();
        let app = p.app.to_str().context("Invalid app folder")?;
        let workspace = p.workspace.as_ref().map(|w| (w, app));
        // Read the values before creating anything that would need a rollback.
        let settings = crate::settings::env_file(root, p)?;
        let (workdir, next) = match workspace {
            Some((w, app)) => (
                format!("{HOME}/{app}"),
                format!("{HOME}/{}/dist/bin/next", w.next),
            ),
            None => (HOME.into(), "./node_modules/next/dist/bin/next".into()),
        };
        let image = self
            .install(stage.path(), workspace, build, async |args| {
                provision
                    .container(&self.vm, &format!("{name}-npm"), args)
                    .await
            })
            .await?;
        ensure!(
            !self.active.contains_key(&name),
            "Environment is already running"
        );
        let network = provision.network(&self.vm, &[]).await?;
        self.web_networks.insert(name.clone(), network.clone());
        let origin = p.url();
        let publication = cradle_engine::machine::publication(3021)?;
        let label = format!("cradle.environment={name}");
        let mut args = vec![
            "--pull=never",
            "--network",
            &network,
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            "--memory",
            "1400m",
            "--pids-limit",
            "180",
            "--user",
            "node",
            "--workdir",
            &workdir,
            "--publish",
            &publication,
            "--label",
            &label,
            "--env",
            "NODE_ENV=development",
        ];
        if let Some(file) = &settings {
            args.extend(["--env-file", file.path().to_str().context("bad path")?]);
        }
        let app_url = format!("CRADLE_PREVIEW_URL={origin}");
        args.extend(["--env", &app_url]);
        if p.tanstack {
            args.extend([&image, "node", "--input-type=module", "-e", VITE_START]);
        } else {
            args.extend([
                "--env",
                "NEXT_TELEMETRY_DISABLED=1",
                &image,
                "node",
                &next,
                "dev",
                "--hostname",
                "0.0.0.0",
                "--port",
                "3021",
            ]);
        }
        let id = provision.container(&self.vm, &name, &args).await?;
        self.active.insert(name, id.clone());
        if p.tanstack {
            upload_vite(&self.vm, stage.path(), &id).await?;
        } else {
            copy(&self.vm, stage.path(), &id).await?;
        }
        self.vm.engine(&["start", &id]).await?;
        let port = self.vm.published_port(&id, 3021).await?;
        let worker = Worker { id, port, files };
        for _ in 0..60 {
            ensure!(!provision.cancelled().await, "Start cancelled");
            if tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok()
            {
                return Ok(worker);
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        anyhow::bail!("Private web service did not open the expected port")
    }
    async fn remove(&mut self, p: &Project) -> Result<()> {
        if p.compose.is_some() {
            return self.stop_compose(p).await;
        }
        let name = p.env();
        if let Some(id) = self.active.get(&name) {
            self.vm.engine(&["stop", "-t", "5", id]).await?;
            self.vm.engine(&["container", "rm", id]).await?;
            self.active.remove(&name);
        }
        if let Some(network) = self.web_networks.get(&name) {
            self.vm.engine(&["network", "rm", network]).await?;
            self.web_networks.remove(&name);
        }
        Ok(())
    }
}

/// A binding is valid only in the original private VM. Mutable names and ports
/// are insufficient evidence to resume, sync or remove a service.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Binding {
    private: Vec<String>,
    network: String,
    pub(crate) pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proof: Option<restart::Proof>,
    engine: String,
    containers: BTreeMap<String, String>,
    primary: String,
    #[serde(alias = "ports", deserialize_with = "web_port")]
    port: u16,
    pub files: Snapshot,
}
// Earlier managers journaled a list. Its first entry is the web port.
fn web_port<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Port {
        One(u16),
        List([u16; 4]),
    }
    use serde::Deserialize;
    Ok(match Port::deserialize(d)? {
        Port::One(port) | Port::List([port, ..]) => port,
    })
}
impl Binding {
    // A missing socket alone can also mean a running VM
    // is unreachable. PID reuse or inaccessible metadata stays ambiguous.
    pub(super) fn original_vm_stopped(root: &Path, entries: &[(&Project, &Binding)]) -> bool {
        let engine = root.join("engine");
        let Some((_, first)) = entries.first() else {
            return false;
        };
        entries
            .iter()
            .all(|(_, b)| b.pid == first.pid && b.engine == first.engine)
            && Self::stopped(&engine, first.pid)
    }
    fn stopped(engine: &Path, pid: u32) -> bool {
        let Ok(pid) = i32::try_from(pid) else {
            return false;
        };
        let absent = |name: &str| {
            engine
                .join(name)
                .symlink_metadata()
                .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
        };
        pid > 1
            && engine.symlink_metadata().is_ok_and(|m| m.is_dir())
            && engine.join("data.img").symlink_metadata().is_ok_and(|m| m.is_file())
            && absent("lighter.pid") && absent("docker.sock")
            // SAFETY: signal zero probes a single positive PID without sending a signal.
            && unsafe { libc::kill(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    // Only dispatch to the exact container recorded in the verified binding.
    pub fn check_id(&self, p: &Project, name: &str) -> Result<&str> {
        if let Some(check) = p.compose.as_ref().and_then(|model| {
            model
                .rules
                .checks
                .get(name.split_once('.').map(|(_, key)| key).unwrap_or(""))
        }) {
            return self
                .containers
                .get(&format!("{}-{}", p.env(), check.service))
                .map(String::as_str)
                .context("Missing private check target");
        }
        self.primary_id()
    }
    pub fn primary_id(&self) -> Result<&str> {
        Ok(self
            .containers
            .get(&self.primary)
            .context("Missing bound service")?)
    }

    async fn verify(&self, vm: &Machine, p: &Project, root: &Path) -> Result<()> {
        ensure!(
            self.pid == lighter_pid(root)? && self.engine == engine_id(vm).await?,
            "Engine identity changed"
        );
        ensure!(
            self.containers == identities(vm, p, &self.primary, &self.private).await?,
            "Service identity changed"
        );
        ensure!(
            self.network
                == vm
                    .engine(&["network", "inspect", "--format", "{{.Id}}", &p.env()])
                    .await?
        );
        ensure!(
            self.port
                == vm
                    .published_port(&self.primary, p.compose.as_ref().map_or(3021, |r| r.port))
                    .await?
        );
        Ok(())
    }
}
fn lighter_pid(root: &Path) -> Result<u32> {
    Ok(std::fs::read_to_string(root.join("engine/lighter.pid"))?
        .trim()
        .parse()?)
}
async fn engine_id(vm: &Machine) -> Result<String> {
    let id = vm.engine(&["info", "--format", "{{.ID}}"]).await?;
    ensure!(!id.is_empty());
    Ok(id)
}
async fn identities(
    vm: &Machine,
    p: &Project,
    primary: &str,
    private: &[String],
) -> Result<BTreeMap<String, String>> {
    let names = if let Some(c) = &p.compose {
        c.plan(p, private).into_iter().map(|v| v.key).collect()
    } else {
        vec![primary.to_string()]
    };
    let mut args = vec!["container", "inspect", "-f", "{{.Id}} {{.State.Running}}"];
    args.extend(names.iter().map(String::as_str));
    let results = vm.engine(&args).await?;
    ensure!(results.lines().count() == names.len());
    names
        .into_iter()
        .zip(results.lines())
        .map(|(k, line)| {
            let id = line.strip_suffix(" true").context("Missing service")?;
            ensure!(id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit()));
            Ok((k, id.to_owned()))
        })
        .collect()
}
impl Runtime {
    async fn binding(
        &self,
        root: &Path,
        p: &Project,
        w: &Worker,
        private: &[String],
    ) -> Result<Binding> {
        ensure!(self.active.get(&p.env()) == Some(&w.id));
        let containers = identities(&self.vm, p, &w.id, private).await?;
        let proof = restart::Proof::record(root, &self.vm, containers.values(), &p.env()).await?;
        Ok(Binding {
            proof: Some(proof),
            private: private.to_vec(),
            network: self
                .vm
                .engine(&["network", "inspect", "--format", "{{.Id}}", &p.env()])
                .await?,
            pid: lighter_pid(root)?,
            engine: engine_id(&self.vm).await?,
            containers,
            primary: w.id.clone(),
            port: w.port,
            files: w.files.clone(),
        })
    }
}
impl Pool {
    fn root(&self) -> &Path {
        self.cache.parent().unwrap().parent().unwrap()
    }
    /// Why the container that people open is no longer running, if it isn't.
    pub async fn app_ended(&self, p: &Project) -> Option<&'static str> {
        let guard = self.inner.lock().await;
        let (Some(rt), env) = (guard.as_ref(), p.env()) else {
            return Some("App exited");
        };
        let Some(id) = rt.active.get(&env) else {
            return Some("App exited");
        };
        let state = rt
            .vm
            .engine(&[
                "inspect",
                "-f",
                "{{.State.Running}} {{.State.OOMKilled}} {{.State.ExitCode}}",
                id,
            ])
            .await
            .unwrap_or_default();
        match state.split(' ').collect::<Vec<_>>()[..] {
            ["true", ..] => None,
            [_, "true", _] | [_, _, "137"] => Some("App ran out of memory"),
            _ => Some("App exited"),
        }
    }
    pub async fn confirm(&self, p: &Project, binding: &Binding) -> Result<()> {
        let guard = self.inner.lock().await;
        let rt = guard.as_ref().context("Engine unavailable")?;
        ensure!(rt.active.get(&p.env()) == Some(&binding.primary));
        ensure!(
            binding.pid == lighter_pid(self.root())?
                && binding.containers
                    == identities(&rt.vm, p, &binding.primary, &binding.private).await?,
            "Service identity changed"
        );
        Ok(())
    }
    pub async fn recover(
        &self,
        entries: &[(&Project, &Binding)],
        pending: &[(&Project, &Pending)],
    ) -> Result<(BTreeMap<String, Worker>, Option<restart::Restart>)> {
        use std::collections::BTreeSet;
        let mut result = BTreeMap::new();
        let mut grace = grace::Grace::load(self.root())?;
        if entries.is_empty() && pending.is_empty() && grace.providers.is_empty() {
            return Ok((result, None));
        }
        let root = self.root();
        let storage = root.join("engine");
        let cold = pending.is_empty()
            && (Binding::original_vm_stopped(root, entries)
                || (entries.is_empty() && Binding::stopped(&storage, grace.pid)));
        let mut vm = if cold {
            self.resume(entries, &mut grace).await?
        } else {
            cradle_engine::usage::Meter::new(&storage)?;
            Machine::reconnect(self.cache.is_file().then_some(&self.cache), storage).await?
        };
        let restarted = if cold { Some(lighter_pid(root)?) } else { None };
        let expected: BTreeSet<_> = entries
            .iter()
            .flat_map(|(_, b)| b.containers.values().cloned())
            .chain(grace.providers.values().map(|p| p.id.clone()))
            .collect();
        let mut active = BTreeMap::new();
        let mut web_networks = BTreeMap::new();
        let mut compose = compose_runtime::Graph::default();
        for (p, b) in entries {
            let mut binding = (*b).clone();
            if let Some(pid) = restarted {
                binding.pid = pid;
            }
            binding.verify(&vm, p, root).await?;
            let name = p.env();
            if p.compose.is_some() {
                compose.restore(p, b, root)?;
            } else {
                web_networks.insert(name.clone(), b.network.clone());
            }
            active.insert(name.clone(), b.primary.clone());
            result.insert(
                name,
                Worker {
                    port: b.port,
                    id: b.primary.clone(),
                    files: b.files.clone(),
                },
            );
        }
        grace
            .restore(root, &vm, &mut compose, &self.admission)
            .await?;
        if !pending.is_empty() {
            let retained = grace
                .providers
                .iter()
                .map(|(k, p)| (k.clone(), p.id.clone()))
                .collect();
            provision::rollback(root, &vm, pending, entries, &expected, &retained).await?;
        }
        ensure!(
            expected == vm.awake().await?.into_iter().collect(),
            "Unaccounted containers in managed VM"
        );
        if entries.is_empty() && grace.providers.is_empty() {
            vm.confirm_ownership();
            tokio::task::spawn_blocking(move || vm.finish()).await??;
            return Ok((result, None));
        }
        for (p, b) in entries {
            self.admission.bind(p, &b.private, &b.containers).await;
        }
        let mut runtime = Runtime {
            grace,
            vm,
            active,
            web_networks,
            compose,
        };
        runtime.promote(root, &self.admission).await?;
        runtime.vm.confirm_ownership();
        let restart = restarted
            .map(|pid| restart::Restart::new(pid, &runtime.grace))
            .transpose()?;
        *self.inner.lock().await = Some(runtime);
        Ok((result, restart))
    }
}

#[cfg(test)]
mod tenant_test;
