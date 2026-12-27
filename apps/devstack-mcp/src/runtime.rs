//! One private VM for the approved projects.
use crate::project::{Project, Snapshot};
use anyhow::{Context, Result, ensure};
use cradle_engine::machine::Machine;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
use tokio::sync::Mutex;
#[path = "compose_runtime.rs"]
mod compose_runtime;
mod containers;
pub(crate) mod diagnostics;
mod grace;
mod provision;
mod restart;
use provision::Provision;
pub use provision::{Cancelled, Pending, StartJournal};
pub(crate) use restart::Server;
pub(crate) use restart::recover_sockets;
struct Runtime {
    grace: grace::Grace,
    compose: compose_runtime::Graph,
    vm: Machine,
    active: BTreeMap<String, String>,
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
            cache: root.join("cache/dmx.tgz"),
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
        let _turn = match self.launch_turn.try_lock() {
            Ok(turn) => turn,
            Err(_) => {
                journal.say("", "Waiting for another start to finish");
                self.launch_turn.lock().await
            }
        };
        let mut runtime = self.inner.lock().await;
        // This request may have reserved capacity before a different
        // cancellation paused starts. Never lend an unverified provider.
        ensure!(!self.admission.recovery_required(), "Pending recovery");
        if runtime.is_none() {
            let root = self.cache.parent().unwrap().parent().unwrap();
            let storage = crate::storage::prepare(root)?;
            ensure!(
                self.cache.is_file(),
                "Choose dmx in Cradle Settings before starting an environment."
            );
            journal.say("", "Starting the engine");
            let limits = crate::admission::Limits::read(root)?;
            Machine::check_storage(&storage)?;
            restart::check_disk(root, false)?;
            restart::prepare_resize(root, limits.engine_cpus, limits.engine_mib)?;
            let vm = Machine::managed_with_resources(
                Some(&self.cache),
                storage,
                limits.engine_mib,
                limits.engine_cpus,
            )
            .await?;
            restart::check_disk(root, true)?;
            *runtime = Some(Runtime {
                grace: Default::default(),
                compose: Default::default(),
                vm,
                active: BTreeMap::new(),
            });
        }
        let running = runtime.as_mut().unwrap();
        running.revive().await;
        running.discard_leftovers().await;
        running.make_room(p, self.root(), journal).await;
        // Do not let another launch borrow a new provider until its first
        // binding is durable. Failed launches relinquish their references
        // under the same lock, before a waiting consumer can reuse them.
        let result = async {
            let worker = running
                .launch(p, expected, private, self.root(), journal)
                .await?;
            let binding = running.binding(self.root(), p, &worker, private).await?;
            journal.bind(binding.clone()).await?;
            for (key, mut machine) in
                crate::offers::Directory::read(self.root())?.services(self.root())?
            {
                if machine.server.is_none() && binding.containers.contains_key(&key) {
                    machine.server = Some(binding.server(&key)?);
                    machine.save(self.root(), &key)?;
                }
            }
            self.admission.bind(p, private, &binding.containers).await;
            running.promote(self.root(), &self.admission).await?;
            anyhow::Ok(worker)
        }
        .await;
        if let Err(mut error) = result {
            // Clean up here too. Otherwise a full disk would fail every start,
            // and only a successful one would ever free any space.
            if let Some(free) = running.make_room(p, self.root(), journal).await
                && free < FULL_MIB
            {
                error = error.context("Cradle storage is full");
            }
            let failed = error
                .downcast_ref::<diagnostics::ServiceFailure>()
                .map(|service| service.0.clone());
            if error.downcast_ref::<diagnostics::LastOutput>().is_none()
                && let Some(service) = failed
                && let Some(said) = running.said(p, private, &service).await
            {
                error = error.context(said);
            }
            let rollback = journal.begin_rollback(&error).await;
            // The steps below only know the containers that joined the graph.
            running.discard_leftovers().await;
            if let Some(pending) = rollback {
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
    pub async fn sync(
        &self,
        p: &Project,
        worker: &Worker,
        new: &Snapshot,
        inactive: &BTreeSet<String>,
    ) -> Result<()> {
        if &worker.files == new {
            return Ok(());
        }
        self.sync_compose(p, worker, new, inactive).await
    }
    pub async fn prepare_check(
        &self,
        p: &Project,
        binding: &Binding,
        name: &str,
    ) -> Result<cradle_engine::docker::Exec> {
        self.confirm(p, binding).await?;
        // The timeout runs in the guest even if the manager disappears.
        let (_, key) = name.split_once('.').context("Missing check name")?;
        let check = p.compose.rules.checks.get(key).context("Missing check")?;
        let duration = check.timeout_seconds.to_string();
        let mut command = vec!["timeout", "-s", "KILL", &duration];
        command.extend(check.argv.iter().map(String::as_str));
        cradle_engine::docker::Exec::create(
            &self.root().join("engine"),
            binding.check_id(p, name)?,
            &command,
        )
        .await
    }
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
impl Runtime {
    async fn launch(
        &mut self,
        p: &Project,
        expected: &str,
        private: &[String],
        root: &Path,
        journal: &impl StartJournal,
    ) -> Result<Worker> {
        let files = p.sources()?;
        ensure!(files.key() == expected, "Source changed after planning");
        let mut provision = Provision::new(p, &self.vm, root, journal).await?;
        self.launch_compose(p, files, private, root, &mut provision)
            .await
    }
    async fn remove(&mut self, p: &Project) -> Result<()> {
        self.stop_compose(p).await
    }
    /// The caller holds the runtime lock, so no other start is creating one.
    /// One that stays behind must not fail this start. The next boot retries.
    async fn discard_leftovers(&self) {
        let known = self.compose.nodes.values().map(|(id, _)| id.clone());
        if let Err(error) = self.vm.discard_unstarted(&known.collect()).await {
            eprintln!("Could not remove an unused container: {error:#}");
        }
    }
    /// A shared service that ended by itself comes back with the next start,
    /// in its original container. Its files and networks are still there.
    async fn revive(&self) {
        for (key, (id, _)) in &self.compose.nodes {
            revive(&self.vm, key, id).await;
        }
    }
}
async fn revive(vm: &Machine, key: &str, id: &str) {
    let state = ["inspect", "-f", "{{.State.Status}}", id];
    if key.starts_with(SHARED)
        && vm.engine(&state).await.is_ok_and(|s| s == "exited")
        && let Err(error) = vm.engine(&["start", id]).await
    {
        eprintln!("Could not restart a shared service: {error:#}");
    }
}
/// Placements that more than one worktree can use.
const SHARED: &str = "cradle-shared-";
/// Services fail to write long before the last block is used.
const FULL_MIB: u64 = 1024;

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
    // Immutable IDs for which a desktop stop or pause is intentional.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(crate) inactive: BTreeSet<String>,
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
            && engine.is_dir()
            && engine.join("data.img").symlink_metadata().is_ok_and(|m| m.is_file())
            && absent("dmx.sock") && absent("docker.sock")
            // SAFETY: signal zero probes a single positive PID without sending a signal.
            && unsafe { libc::kill(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    // Only dispatch to the exact container recorded in the verified binding.
    pub fn check_id(&self, p: &Project, name: &str) -> Result<&str> {
        let key = name.split_once('.').map_or("", |(_, key)| key);
        if let Some(check) = p.compose.rules.checks.get(key) {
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
            self.pid == dmx_pid(root)? && self.engine == engine_id(vm).await?,
            "Engine identity changed"
        );
        ensure!(
            self.containers == identities(vm, p, &self.private, &self.inactive).await?,
            "Service identity changed"
        );
        ensure!(
            self.network
                == vm
                    .engine(&["network", "inspect", "--format", "{{.Id}}", &p.env()])
                    .await?
        );
        ensure!(self.port == vm.published_port(&self.primary, p.compose.port).await?);
        Ok(())
    }
}
fn dmx_pid(root: &Path) -> Result<u32> {
    Machine::pid(&root.join("engine"))
}
async fn engine_id(vm: &Machine) -> Result<String> {
    let id = vm.engine(&["info", "--format", "{{.ID}}"]).await?;
    ensure!(!id.is_empty());
    Ok(id)
}
async fn identities(
    vm: &Machine,
    p: &Project,
    private: &[String],
    inactive: &BTreeSet<String>,
) -> Result<BTreeMap<String, String>> {
    let rows = p.compose.plan(p, private);
    let mut args = vec!["container", "inspect", "-f", "{{.Id}} {{.State.Running}}"];
    args.extend(rows.iter().map(|row| row.key.as_str()));
    let results = vm.engine(&args).await?;
    ensure!(results.lines().count() == rows.len());
    rows.into_iter()
        .zip(results.lines())
        .map(|(row, line)| {
            let k = row.key;
            let id = line
                .strip_suffix(" true")
                .or_else(|| {
                    let id = line.strip_suffix(" false")?;
                    inactive.contains(id).then_some(id)
                })
                .ok_or_else(|| {
                    anyhow::anyhow!("It ended by itself")
                        .context(diagnostics::ServiceFailure(row.service))
                })?;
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
        let containers = identities(&self.vm, p, private, &BTreeSet::new()).await?;
        let proof = restart::Proof::record(root, &self.vm, containers.values(), &p.env()).await?;
        Ok(Binding {
            inactive: BTreeSet::new(),
            proof: Some(proof),
            private: private.to_vec(),
            network: self
                .vm
                .engine(&["network", "inspect", "--format", "{{.Id}}", &p.env()])
                .await?,
            pid: dmx_pid(root)?,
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
    /// Hold the engine as a long start does.
    #[cfg(test)]
    pub async fn busy(&self) -> impl Drop + '_ {
        self.inner.lock().await
    }
    pub async fn confirm(&self, p: &Project, binding: &Binding) -> Result<()> {
        self.check(p, binding, false).await
    }
    /// Enough to stop these containers. One that already ended by itself, for
    /// example when the disk was full, must not keep the others running.
    pub async fn confirm_owned(&self, p: &Project, binding: &Binding) -> Result<()> {
        self.check(p, binding, true).await
    }
    async fn check(&self, p: &Project, binding: &Binding, ended: bool) -> Result<()> {
        let guard = self.inner.lock().await;
        let rt = guard.as_ref().context("Engine unavailable")?;
        ensure!(rt.active.get(&p.env()) == Some(&binding.primary));
        let ended: BTreeSet<_> = if ended {
            binding.containers.values().cloned().collect()
        } else {
            binding.inactive.clone()
        };
        ensure!(
            binding.pid == dmx_pid(self.root())?
                && binding.containers == identities(&rt.vm, p, &binding.private, &ended).await?,
            "Service identity changed"
        );
        Ok(())
    }
    // After an interrupted sleep the primary may already be stopped and
    // disconnected. Never publish its route or start it just to stop it.
    // Only resume teardown with the entire original inventory still present
    // and all shared providers already secured by the retention journal.
    pub async fn finish_interrupted_sleep(&self, p: &Project, b: &Binding) -> Result<()> {
        let root = self.root();
        let env = p.env();
        let storage = root.join("engine");
        let grace = grace::Grace::load(root)?;
        ensure!(!grace.providers.is_empty() && b.pid == dmx_pid(root)?);
        let meter = cradle_engine::usage::Meter::new(&storage)?;
        let vm = Machine::reconnect(Some(&self.cache), storage).await?;
        ensure!(engine_id(&vm).await? == b.engine);
        ensure!(
            vm.engine(&["network", "inspect", "-f", "{{.Id}}", &env])
                .await?
                == b.network
        );
        let all = tokio::time::timeout(std::time::Duration::from_secs(15), meter.all_containers())
            .await??;
        let plan = p.compose.plan(p, &b.private);
        ensure!(plan.len() == b.containers.len());
        let mut stopped = false;
        let mut shared = 0;
        for row in plan {
            let id = b
                .containers
                .get(&row.key)
                .context("Missing original placement")?;
            let c = all
                .iter()
                .find(|c| &c.id == id)
                .context("Missing original container")?;
            ensure!(
                c.labels.get("cradle.placement") == Some(&row.key)
                    && c.names
                        .iter()
                        .any(|n| n.strip_prefix('/') == Some(&row.key))
            );
            if row.scope == "worktree" {
                ensure!(row.key == format!("{env}-{}", row.service));
                if c.state == "exited" {
                    stopped = true;
                    let nets = vm
                        .engine(&[
                            "container",
                            "inspect",
                            "-f",
                            "{{len .NetworkSettings.Networks}}",
                            id,
                        ])
                        .await?;
                    ensure!(
                        c.exclusive_to(&env)
                            || (nets == "0" && c.labels.contains_key(cradle_engine::machine::KEPT))
                    );
                } else {
                    ensure!(c.state == "running" && c.exclusive_to(&env));
                }
            } else {
                shared += 1;
                ensure!(
                    grace.providers.get(&row.key).is_some_and(|r| &r.id == id)
                        && c.state == "running"
                        && c.attached(&env)
                );
            }
        }
        ensure!(stopped && shared == grace.providers.len());
        vm.discard_unstarted(&b.containers.values().cloned().collect())
            .await?;
        ensure!(
            vm.awake()
                .await?
                .iter()
                .all(|id| b.containers.values().any(|known| id == known))
        );
        let mut compose = compose_runtime::Graph::default();
        compose.restore(p, b)?;
        grace
            .restore(root, &vm, &mut compose, &self.admission)
            .await?;
        let mut runtime = Runtime {
            grace,
            compose,
            vm,
            active: BTreeMap::from([(env, b.primary.clone())]),
        };
        // The following normal recovery pass takes ownership of the retained
        // providers. A failed validation or exit leaves the private VM intact.
        runtime.remove(p).await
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
        // The last manager can have ended before it noticed an unplugged drive.
        if crate::storage::detached(root)
            && let Some((pid, _)) = restart::last_engine(entries, pending, &grace)
        {
            Machine::end_detached(pid, &root.join("cache"))?;
        }
        let cold = restart::last_engine(entries, pending, &grace)
            .is_some_and(|(pid, _)| Binding::stopped(&storage, pid));
        let mut vm = if cold {
            self.resume(entries, pending, &mut grace).await?
        } else {
            cradle_engine::usage::Meter::new(&storage)?;
            let vm =
                Machine::reconnect(self.cache.is_file().then_some(&self.cache), storage).await?;
            // One shared service that ended by itself must not hold back every
            // environment. The checks below still verify what comes back.
            if let Some((_, first)) = entries.first()
                && first.pid == dmx_pid(root)?
                && first.engine == engine_id(&vm).await?
            {
                for (key, id) in entries.iter().flat_map(|(_, b)| &b.containers) {
                    revive(&vm, key, id).await;
                }
            }
            vm
        };
        let restarted = if cold { Some(dmx_pid(root)?) } else { None };
        let expected: BTreeSet<_> = entries
            .iter()
            .flat_map(|(_, b)| b.containers.values().cloned())
            .chain(grace.providers.values().map(|p| p.id.clone()))
            .collect();
        let mut active = BTreeMap::new();
        let mut compose = compose_runtime::Graph::default();
        for (p, b) in entries {
            let mut binding = (*b).clone();
            if let Some(pid) = restarted {
                binding.pid = pid;
            }
            binding.verify(&vm, p, root).await?;
            let name = p.env();
            compose.restore(p, b)?;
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
        // A cold start has already undone these.
        if !pending.is_empty() && !cold {
            let retained = grace.identities();
            provision::rollback(root, &vm, false, pending, entries, &expected, &retained).await?;
        } else if !cold {
            vm.discard_unstarted(&expected).await?;
        }
        // awake() excludes exited kept containers. Each inactive ID must
        // already have matched its original name and ID in binding.verify.
        let mut accounted: BTreeSet<_> = vm.awake().await?.into_iter().collect();
        for (_, b) in entries {
            accounted.extend(b.inactive.iter().cloned());
        }
        ensure!(
            expected == accounted,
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
