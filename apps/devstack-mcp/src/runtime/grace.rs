//! The runtime mutex covers attach, detach and expiry. A shared node has one
//! identity even when its last worktree has detached. Its remaining edges are
//! held on an isolated bridge, so the old checkout network can be removed.
use super::{Machine, Pool, Runtime, dmx_pid, engine_id};
use crate::{
    admission::Admission,
    journal::Journal,
    preview::now,
    project::{Project, id},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const DELAY: i64 = 300;
pub(super) const RECORD: &str = "#provider-grace";

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Grace {
    pub(super) engine: String,
    pub(super) pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) proof: Option<super::restart::Proof>,
    pub(super) providers: BTreeMap<String, Provider>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Provider {
    pub(super) id: String,
    cost: u64,
    pub(super) downstream: BTreeMap<String, String>, // placement -> exact ID
    pub(super) bridge: Option<String>,
    until: Option<i64>,
}

impl Grace {
    pub(super) fn load(root: &Path) -> Result<Self> {
        let journal = Journal::open(root)?;
        Ok(journal.grace(RECORD)?.unwrap_or_default())
    }
    fn save(&self, root: &Path) -> Result<()> {
        let journal = Journal::open(root)?;
        if self.providers.is_empty() {
            journal.delete(RECORD)
        } else {
            journal.put(RECORD, self)
        }
    }
    pub(super) fn identities(&self) -> BTreeMap<String, String> {
        self.providers
            .iter()
            .map(|(key, p)| (key.clone(), p.id.clone()))
            .collect()
    }
    // A retained bridge may point to a still active provider. Capture both
    // endpoints, and discard old edges as callers are promoted or expire.
    pub(super) fn endpoints(&self) -> impl Iterator<Item = &String> {
        self.providers
            .values()
            .flat_map(|p| std::iter::once(&p.id).chain(p.downstream.values()))
    }
    async fn snapshot(&mut self, root: &Path, vm: &Machine) -> Result<()> {
        self.proof = if self.providers.is_empty() {
            None
        } else {
            Some(super::restart::Proof::record(root, vm, self.endpoints(), "").await?)
        };
        Ok(())
    }
    fn refresh(&mut self, at: i64) {
        let referenced = self
            .providers
            .values()
            .flat_map(|p| p.downstream.keys().cloned())
            .collect::<BTreeSet<_>>();
        for (key, p) in &mut self.providers {
            if referenced.contains(key) {
                p.until = None;
            } else {
                p.until.get_or_insert(at + DELAY);
            }
        }
    }
    fn eligible(
        &self,
        at: i64,
        shutdown: bool,
        policies: &crate::offers::Directory,
    ) -> Vec<String> {
        self.providers
            .iter()
            .filter(|(key, p)| {
                p.until
                    .is_some_and(|end| shutdown || (end <= at && !policies.always(key)))
            })
            .map(|(k, _)| k.clone())
            .collect()
    }
    fn verify_attachments(&self, key: &str, container: &str, networks: &str) -> Result<()> {
        #[derive(Deserialize)]
        struct Endpoint {
            #[serde(rename = "NetworkID")]
            id: String,
        }
        let held = self
            .providers
            .get(key)
            .context("Missing retained provider")?;
        ensure!(held.id == container, "Retained identity changed");
        let mut allowed = held.bridge.iter().collect::<BTreeSet<_>>();
        // A downstream provider can remain on several retained callers'
        // bridges. No worktree or unmanaged network is allowed while idle.
        for caller in self.providers.values() {
            if let Some(id) = caller.downstream.get(key) {
                ensure!(id == container, "Retained dependency changed");
                allowed.insert(caller.bridge.as_ref().context("Missing caller bridge")?);
            }
        }
        let attached = serde_json::from_str::<BTreeMap<String, Endpoint>>(networks)?;
        ensure!(
            attached.len() == allowed.len()
                && attached.values().all(|e| allowed.remove(&e.id))
                && allowed.is_empty(),
            "Unexpected retained provider network"
        );
        Ok(())
    }

    pub(super) async fn restore(
        &self,
        root: &Path,
        vm: &Machine,
        graph: &mut super::compose_runtime::Graph,
        admission: &Admission,
    ) -> Result<()> {
        if self.providers.is_empty() {
            return Ok(());
        }
        ensure!(
            self.pid == dmx_pid(root)? && self.engine == engine_id(vm).await?,
            "Provider VM changed"
        );
        for (key, provider) in &self.providers {
            provider.verify(vm, key).await?;
            if let Some((id, _)) = graph.nodes.get(key) {
                ensure!(id == &provider.id);
            } else {
                graph
                    .nodes
                    .insert(key.clone(), (provider.id.clone(), BTreeSet::new()));
            }
            admission.hold(key, &provider.id, provider.cost).await;
        }
        for provider in self.providers.values() {
            for (dep, id) in &provider.downstream {
                ensure!(
                    graph.nodes.get(dep).is_some_and(|(owned, _)| owned == id),
                    "Unverified retained dependency"
                );
            }
        }
        Ok(())
    }
}

impl Provider {
    async fn verify(&self, vm: &Machine, key: &str) -> Result<()> {
        let format = r#"{{.Id}} {{.State.Running}} {{index .Config.Labels "cradle.placement"}}"#;
        ensure!(
            vm.engine(&["container", "inspect", "-f", format, key])
                .await?
                == format!("{} true {key}", self.id),
            "Provider identity changed"
        );
        if let Some(bridge) = &self.bridge {
            let owned = vm
                .engine(&["network", "inspect", "-f", "{{json .Containers}}", bridge])
                .await?;
            let linked = serde_json::from_str::<BTreeMap<String, serde::de::IgnoredAny>>(&owned)?;
            ensure!(
                linked.len() == self.downstream.len() + 1
                    && linked.contains_key(&self.id)
                    && self.downstream.values().all(|id| linked.contains_key(id)),
                "Provider bridge membership changed"
            );
        }
        Ok(())
    }
    async fn detach(&self, vm: &Machine) -> Result<()> {
        if let Some(bridge) = &self.bridge {
            for endpoint in self.downstream.values().chain([&self.id]) {
                vm.engine(&["network", "disconnect", bridge, endpoint])
                    .await?;
            }
            vm.engine(&["network", "rm", bridge]).await?;
        }
        Ok(())
    }
}

impl Runtime {
    pub(super) async fn verify_dormant(&self, key: &str, id: &str) -> Result<()> {
        let Some(provider) = self.grace.providers.get(key) else {
            return Ok(());
        };
        let (current, users) = self
            .compose
            .nodes
            .get(key)
            .context("Missing retained provider")?;
        ensure!(
            current == id && provider.id == id && users.is_empty(),
            "Retained provider is in use"
        );
        provider.verify(&self.vm, key).await?;
        let networks = self
            .vm
            .engine(&[
                "container",
                "inspect",
                "-f",
                "{{json .NetworkSettings.Networks}}",
                id,
            ])
            .await?;
        self.grace.verify_attachments(key, id, &networks)
    }

    pub(super) async fn retain_last(
        &mut self,
        p: &Project,
        root: &Path,
        admission: &Admission,
    ) -> Result<()> {
        let env = p.env();
        let recipe = &p.compose;
        let Some((_, keys)) = self.compose.networks.get(&env) else {
            return Ok(());
        };
        let rows = recipe.plan(p, &[]);
        let mut staged = self.grace.clone();
        let mut changed = false;
        let mut ended = BTreeSet::new();
        for row in &rows {
            if row.scope == "worktree" || !keys.contains(&row.key) {
                continue;
            }
            let (container, users) = &self.compose.nodes[&row.key];
            ensure!(users.contains(&env));
            if users.len() != 1 || staged.providers.contains_key(&row.key) {
                continue;
            }
            // Only a running service can wait for its next user. One that ended
            // by itself, or needs one that did, stops with its last user.
            let state = ["inspect", "-f", "{{.State.Running}}", container];
            let needs = recipe.dependencies(&row.service);
            if self.vm.engine(&state).await? != "true"
                || needs.iter().any(|name| ended.contains(name.as_str()))
            {
                ended.insert(row.service.as_str());
                continue;
            }
            let mut downstream = BTreeMap::new();
            let mut endpoints = Vec::new();
            for dependency in recipe.dependencies(&row.service) {
                let dep = rows
                    .iter()
                    .find(|r| r.service == *dependency)
                    .context("Missing dependency")?;
                ensure!(
                    dep.scope != "worktree" && keys.contains(&dep.key),
                    "A retained provider cannot depend on a private placement"
                );
                let id = &self.compose.nodes[&dep.key].0;
                endpoints.push((dependency, id));
                downstream.insert(dep.key.clone(), id.clone());
            }
            let bridge = if !endpoints.is_empty() {
                let network = self
                    .vm
                    .engine(&[
                        "network",
                        "create",
                        "--internal",
                        "--label",
                        "cradle=grace",
                        &id("grace"),
                    ])
                    .await?;
                for (name, id) in endpoints {
                    self.vm
                        .engine(&["network", "connect", "--alias", name, &network, id])
                        .await?;
                }
                self.vm
                    .engine(&["network", "connect", &network, container])
                    .await?;
                Some(network)
            } else {
                None
            };
            staged.providers.insert(
                row.key.clone(),
                Provider {
                    id: container.clone(),
                    cost: row.cost,
                    downstream,
                    bridge,
                    until: None,
                },
            );
            changed = true;
        }
        if changed {
            staged.pid = dmx_pid(root)?;
            staged.engine = engine_id(&self.vm).await?;
            staged.refresh(now());
            staged.snapshot(root, &self.vm).await?;
            staged.save(root)?;
            self.grace = staged;
            for (key, provider) in &self.grace.providers {
                admission.hold(key, &provider.id, provider.cost).await;
            }
        }
        Ok(())
    }

    // Wait for the active binding to be durable before cancelling a timer.
    // A failed start must leave the previous deadline and bridge intact.
    pub(super) async fn promote(&mut self, root: &Path, admission: &Admission) -> Result<()> {
        let active = self
            .grace
            .providers
            .keys()
            .filter(|k| !self.compose.nodes[*k].1.is_empty())
            .cloned()
            .collect::<Vec<_>>();
        for key in active {
            self.grace.providers[&key].verify(&self.vm, &key).await?;
            self.forget(root, &key).await?;
            admission.unhold(&key).await;
        }
        Ok(())
    }
    async fn forget(&mut self, root: &Path, key: &str) -> Result<()> {
        self.grace.providers[key].detach(&self.vm).await?;
        let mut next = self.grace.clone();
        next.providers.remove(key);
        next.refresh(now());
        next.snapshot(root, &self.vm).await?;
        next.save(root)?;
        self.grace = next;
        Ok(())
    }
    async fn expire(&mut self, root: &Path, key: &str) -> Result<()> {
        let provider = &self.grace.providers[key];
        let (id, users) = &self.compose.nodes[key];
        ensure!(id == &provider.id && users.is_empty() && provider.until.is_some());
        ensure!(
            self.grace.pid == dmx_pid(root)? && self.grace.engine == engine_id(&self.vm).await?
        );
        self.verify_dormant(key, id).await?;
        let id = id.clone();
        // No force removal on timeout. Keep the record if exit is uncertain.
        self.vm
            .engine_timeout(&["stop", "-t", "-1", &id], 30)
            .await?;
        self.put_away(key).await?;
        self.record_grace(root).await
    }
    /// Services that ended by themselves, or just after their stop timed out.
    /// A service that a retained caller still needs stays on the list.
    async fn ended(&self) -> Result<Vec<String>> {
        let format = r#"{{.Id}} {{.State.Status}} {{index .Config.Labels "cradle.placement"}}"#;
        let mut keys = Vec::new();
        for (key, provider) in &self.grace.providers {
            let idle = self
                .compose
                .nodes
                .get(key)
                .is_some_and(|(id, users)| id == &provider.id && users.is_empty());
            if provider.until.is_some()
                && idle
                && self
                    .vm
                    .engine(&["container", "inspect", "-f", format, key])
                    .await?
                    == format!("{} exited {key}", provider.id)
            {
                keys.push(key.clone());
            }
        }
        Ok(keys)
    }
    async fn record_grace(&mut self, root: &Path) -> Result<()> {
        self.grace.refresh(now());
        self.grace.snapshot(root, &self.vm).await?;
        self.grace.save(root)
    }
    /// Leave a stopped service as its next start expects it.
    async fn put_away(&mut self, key: &str) -> Result<()> {
        let provider = &self.grace.providers[key];
        let id = provider.id.clone();
        let kept = super::provision::keeps_files(&self.vm, &id).await?;
        if kept {
            super::provision::leave_networks(&self.vm, &id).await?;
        }
        if let Some(bridge) = &provider.bridge {
            for endpoint in provider.downstream.values() {
                self.vm
                    .engine(&["network", "disconnect", bridge, endpoint])
                    .await?;
            }
            self.vm.engine(&["network", "rm", bridge]).await?;
        }
        if !kept {
            self.vm.engine(&["container", "rm", &id]).await?;
        }
        self.compose.nodes.remove(key);
        self.grace.providers.remove(key);
        Ok(())
    }
}

impl Pool {
    // A pending start that gives up also counts as a consumer. Rearm only
    // the providers this request had claimed, preserving every other timer.
    pub async fn release(&self, p: &Project) {
        let mut rt = self.inner.lock().await;
        let keys = self.admission.release(p).await;
        if let Some(runtime) = rt.as_mut()
            && !keys.is_empty()
        {
            for key in keys {
                if let Some(provider) = runtime.grace.providers.get_mut(&key) {
                    provider.until = None;
                }
            }
            runtime.grace.refresh(now());
            if let Err(err) = runtime.grace.save(self.root()) {
                eprintln!("Could not persist updated provider countdown: {err}");
            }
        }
    }

    pub fn has_grace(&self) -> bool {
        Grace::load(self.root()).is_ok_and(|g| !g.providers.is_empty())
    }
    pub async fn try_reclaim(&self) -> Result<Option<tokio::sync::MutexGuard<'_, ()>>> {
        let Ok(turn) = self.launch_turn.try_lock() else {
            return Ok(None);
        };
        let Ok(mut rt) = self.inner.try_lock() else {
            return Ok(None);
        };
        self.reap_locked(&mut rt, false).await?;
        Ok(Some(turn))
    }
    pub async fn reap(&self, shutdown: bool) -> Result<bool> {
        let mut rt = self.inner.lock().await;
        self.reap_locked(&mut rt, shutdown).await
    }
    async fn reap_locked(&self, rt: &mut Option<Runtime>, shutdown: bool) -> Result<bool> {
        if self.admission.recovery_required() {
            return Ok(false);
        }
        let Some(runtime) = rt.as_mut() else {
            return Ok(false);
        };
        if shutdown {
            // It has to be running to prove that it's the original.
            runtime.revive().await;
        }
        let mut changed = false;
        // The proof below covers running services. One that ended has nothing
        // left to stop, and must not keep the others from stopping.
        for key in runtime.ended().await? {
            changed |= self
                .admission
                .retire_provider(&key, async || runtime.put_away(&key).await)
                .await?;
        }
        if changed {
            runtime.record_grace(self.root()).await?;
        }
        loop {
            let mut progress = false;
            let policies = if shutdown {
                Default::default()
            } else {
                crate::offers::Directory::read(self.root())?
            };
            for key in runtime.grace.eligible(now(), shutdown, &policies) {
                let removed = self
                    .admission
                    .retire_provider(&key, async || runtime.expire(self.root(), &key).await)
                    .await?;
                progress |= removed;
            }
            changed |= progress;
            if !shutdown || !progress {
                break;
            }
        }
        if shutdown {
            ensure!(runtime.grace.providers.is_empty(), "Pending provider use");
        }
        if changed && runtime.active.is_empty() && runtime.grace.providers.is_empty() {
            let vm = rt.take().unwrap().vm;
            tokio::task::spawn_blocking(move || vm.finish()).await??;
        }
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dormant_reuse_accepts_only_exact_grace_bridges() -> Result<()> {
        let mut grace = Grace::default();
        let leaf = Provider {
            id: "a".into(),
            cost: 128,
            downstream: BTreeMap::new(),
            bridge: None,
            until: Some(1200),
        };
        grace.providers.insert("cache".into(), leaf.clone());
        grace.verify_attachments("cache", "a", "{}")?;
        let foreign = r#"{"external":{"NetworkID":"other"}}"#;
        assert!(grace.verify_attachments("cache", "a", foreign).is_err());
        assert!(grace.verify_attachments("cache", "b", "{}").is_err());
        for name in ["web", "api"] {
            grace.providers.insert(
                name.into(),
                Provider {
                    id: name.into(),
                    bridge: Some(name.into()),
                    downstream: BTreeMap::from([("cache".into(), "a".into())]),
                    ..leaf.clone()
                },
            );
        }
        let peers = r#"{"one":{"NetworkID":"api"},"two":{"NetworkID":"web"}}"#;
        grace.verify_attachments("cache", "a", peers)?;
        assert!(grace.verify_attachments("cache", "a", "{}").is_err());
        assert!(
            grace
                .verify_attachments("cache", "a", &peers.replace("api", "external"))
                .is_err()
        );
        assert!(
            grace
                .verify_attachments("cache", "a", &peers.replace("api", "web"))
                .is_err()
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_locked_runtime_does_not_block_reclamation() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path());
        let _busy = pool.inner.lock().await;
        let result = tokio::time::timeout(std::time::Duration::from_millis(10), pool.try_reclaim())
            .await
            .unwrap()
            .unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn always_preserves_the_last_provider_until_explicit_shutdown_or_auto() -> Result<()> {
        let mut policies = crate::offers::Directory::default();
        let (key, _) = policies.create("events", "redis:7-alpine")?;
        let mut grace = Grace::default();
        grace.providers.insert(
            key.clone(),
            Provider {
                id: "id".into(),
                cost: 256,
                downstream: Default::default(),
                bridge: None,
                until: None,
            },
        );
        grace.refresh(0);
        policies.run_policy("shared.events", true)?;
        assert!(grace.eligible(4000, false, &policies).is_empty());
        assert_eq!(
            grace.eligible(0, true, &policies),
            std::slice::from_ref(&key)
        );
        policies.run_policy("shared.events", false)?;
        assert_eq!(grace.eligible(4000, false, &policies), [key]);
        Ok(())
    }
    #[test]
    fn grace_survives_restart_and_downstream_clock_starts_on_final_release() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut grace = Grace::default();
        for name in ["api", "renderer", "worker"] {
            let downstream = if name == "renderer" {
                BTreeMap::new()
            } else {
                BTreeMap::from([("renderer".into(), "renderer".into())])
            };
            grace.providers.insert(
                name.into(),
                Provider {
                    id: name.into(),
                    cost: 256,
                    downstream,
                    bridge: None,
                    until: None,
                },
            );
        }
        grace.refresh(1000);
        grace.save(root.path())?;
        let journal = Journal::open(root.path())?;
        assert!(journal.read::<crate::project::Project>()?.is_empty());
        let mut loaded = Grace::load(root.path())?;
        assert!(loaded.eligible(1299, false, &Default::default()).is_empty());
        assert_eq!(
            loaded.eligible(1300, false, &Default::default()),
            ["api", "worker"]
        );
        loaded.providers.remove("worker");
        loaded.refresh(1301);
        assert_eq!(loaded.eligible(1400, false, &Default::default()), ["api"]);
        loaded.providers.remove("api");
        loaded.refresh(1400);
        assert!(loaded.eligible(1699, false, &Default::default()).is_empty());
        assert_eq!(
            loaded.eligible(1700, false, &Default::default()),
            ["renderer"]
        );
        loaded.providers.clear();
        loaded.save(root.path())?;
        assert!(Grace::load(root.path())?.providers.is_empty());
        Ok(())
    }
}
