//! One serialized owner. The lab advances a logical clock so the entire
//! 30-minute review scenario is reproducible in seconds.
use crate::{
    plan,
    process::{self, Instance, Marker},
};
use anyhow::{Context, Result, anyhow, ensure};
use serde::Deserialize;
use std::collections::{BTreeMap as Map, BTreeSet as Set};

pub const HOSTS: [&str; 3] = [
    "web-ledger-main.localhost",
    "web-letters-main.localhost",
    "web-ledger-invoices.localhost",
];
pub const MAIN: usize = 0;
pub const LETTERS: usize = 1;
pub const INVOICES: usize = 2;
#[derive(Deserialize)]
struct Timers {
    idle_seconds: u64,
    last_consumer_seconds: u64,
    lease_seconds: u64,
    review_seconds: u64,
}
#[derive(Deserialize)]
struct Catalog {
    time: Timers,
}
struct Node {
    key: String,
    alias: String,
    deps: Vec<String>,
    mib: usize,
}
struct Route {
    ordered: Vec<Node>,
    web: String,
    active: bool,
    starts: usize,
    last: u64,
    review_until: u64,
}
impl Route {
    fn new(project: &str, tree: &str, paths: &[&str]) -> Result<Self> {
        let (config, compose) = plan::read(project);
        let placements = plan::plan(&config, &compose, tree, paths).map_err(|e| anyhow!(e))?;
        let mut ordered = vec![];
        let mut done = Set::new();
        while done.len() < placements.len() {
            let before = done.len();
            for (name, key) in &placements {
                if done.contains(key) {
                    continue;
                }
                let mut deps = vec![];
                if let Some(required) = compose["services"][name]["depends_on"].as_object() {
                    for d in required.keys() {
                        deps.push(placements.get(d).context("Missing dependency")?.clone());
                    }
                }
                if deps.iter().all(|d| done.contains(d)) {
                    let mib = if tree == "invoices" && name == "web" {
                        64
                    } else {
                        0
                    };
                    ordered.push(Node {
                        key: key.clone(),
                        alias: name.clone(),
                        deps,
                        mib,
                    });
                    done.insert(key.clone());
                }
            }
            ensure!(done.len() > before, "cycle in fixture");
        }
        Ok(Self {
            ordered,
            web: placements["web"].clone(),
            active: false,
            starts: 0,
            last: 0,
            review_until: 0,
        })
    }
}
#[derive(Clone)]
struct Lease {
    env: usize,
    expires: u64,
    owner: String,
}
pub struct Supervisor {
    timers: Timers,
    vm: Option<std::sync::Arc<crate::machine::Machine>>,
    bindings: Map<String, (String, Vec<usize>)>,
    now: u64,
    routes: [Route; 3],
    live: Map<String, Instance>,
    issued: Map<(String, String), (usize, usize)>,
    holders: Map<usize, Lease>,
    pub spawned: usize,
    pub stopped: usize,
}
impl Supervisor {
    pub fn new() -> Result<Self> {
        let config: Catalog = toml::from_str(include_str!("../../../examples/machine.toml"))?;
        Ok(Self {
            timers: config.time,
            vm: None,
            bindings: Map::new(),
            now: 0,
            routes: [
                Route::new("ledger", "main", &[])?,
                Route::new("letters", "main", &[])?,
                Route::new("ledger", "invoices", &["pdf/footer.rs"])?,
            ],
            live: Map::new(),
            issued: Map::new(),
            holders: Map::new(),
            spawned: 0,
            stopped: 0,
        })
    }
    pub fn on_vm(vm: std::sync::Arc<crate::machine::Machine>) -> Result<Self> {
        let mut s = Self::new()?;
        s.vm = Some(vm);
        for (index, route) in s.routes.iter().enumerate() {
            for node in &route.ordered {
                let item = s
                    .bindings
                    .entry(node.key.clone())
                    .or_insert_with(|| (node.alias.clone(), vec![]));
                ensure!(item.0 == node.alias, "conflicting aliases");
                item.1.push(index);
            }
        }
        Ok(s)
    }
    pub fn native(&self) -> bool {
        self.vm.is_none()
    }
    pub fn count(&self) -> usize {
        self.live.len()
    }
    pub fn leases(&self) -> usize {
        self.holders.len()
    }
    pub fn starts(&self, env: usize) -> usize {
        self.routes[env].starts
    }
    pub fn snapshot(&self) -> Map<String, u32> {
        self.live
            .iter()
            .map(|(k, v)| (k.clone(), v.pid()))
            .collect()
    }
    pub fn bytes(&self) -> Result<u64> {
        ensure!(self.native(), "VM memory is sampled externally");
        self.live
            .values()
            .map(|v| process::footprint(v.pid()))
            .sum()
    }
    async fn wake(&mut self, env: usize) -> Result<()> {
        let route = &mut self.routes[env];
        if !route.active {
            // The staged set owns new children until the entire graph is ready.
            // Dropping an unsuccessful stage closes only its own control pipes.
            let mut staged: Map<String, Instance> = Map::new();
            for n in &route.ordered {
                if let Some(instance) = self.live.get(&n.key) {
                    ensure!(
                        instance.dependencies == n.deps,
                        "shared service would change dependency"
                    );
                    continue;
                }
                let ports = n
                    .deps
                    .iter()
                    .map(|k| {
                        staged
                            .get(k)
                            .or_else(|| self.live.get(k))
                            .map(|s| s.port)
                            .context("unsatisfied dependency")
                    })
                    .collect::<Result<Vec<_>>>()?;
                let instance = match &self.vm {
                    Some(vm) => {
                        let aliases = n
                            .deps
                            .iter()
                            .map(|d| self.bindings[d].0.clone())
                            .collect::<Vec<_>>();
                        let c = crate::machine::Container::create(
                            vm.clone(),
                            &n.key,
                            &n.alias,
                            &self.bindings[&n.key].1,
                            &aliases,
                            n.mib,
                        )
                        .await?;
                        Instance::guest(c, n.deps.clone())
                    }
                    None => Instance::start(&n.key, n.deps.clone(), ports, n.mib).await?,
                };
                staged.insert(n.key.clone(), instance);
            }
            self.spawned += staged.len();
            self.live.extend(staged);
            for node in &route.ordered {
                self.live.get_mut(&node.key).unwrap().orphaned = None;
            }
            route.active = true;
            route.starts += 1;
        }
        route.last = self.now;
        Ok(())
    }
    pub async fn acquire(&mut self, env: usize, who: &str, req: &str) -> Result<usize> {
        let k = (who.to_owned(), req.to_owned());
        if let Some(&(original, id)) = self.issued.get(&k) {
            ensure!(original == env, "request already used for another checkout");
            return Ok(id);
        }
        self.wake(env).await?;
        let id = self.issued.len() + 1;
        self.issued.insert(k, (env, id));
        self.holders.insert(
            id,
            Lease {
                env,
                expires: self.now + self.timers.lease_seconds,
                owner: who.into(),
            },
        );
        Ok(id)
    }
    pub fn release(&mut self, who: &str, id: usize) -> Result<()> {
        ensure!(
            self.holders.get(&id).is_some_and(|h| h.owner == who),
            "unknown or foreign lease"
        );
        self.holders.remove(&id);
        Ok(())
    }
    pub fn review(&mut self, who: &str, id: usize) -> Result<()> {
        let lease = self
            .holders
            .get(&id)
            .filter(|h| h.owner == who)
            .context("lease required")?;
        let route = &mut self.routes[lease.env];
        route.review_until = self.now + self.timers.review_seconds;
        Ok(())
    }
    pub async fn reload_port(&mut self, env: usize) -> Result<u16> {
        self.wake(env).await?;
        Ok(self.live[&self.routes[env].web].port)
    }
    pub async fn preview(&mut self, env: usize) -> Result<Marker> {
        self.wake(env).await?;
        let node = &self.live[&self.routes[env].web];
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(3), process::fetch(node.port))
                .await??;
        ensure!(
            result.pid == node.pid() && result.key == self.routes[env].web,
            "wrong upstream"
        );
        Ok(result)
    }
    pub fn active(&self, index: usize) -> bool {
        self.routes[index].active
    }
    pub async fn sleep_now(&mut self, index: usize) -> Result<()> {
        ensure!(
            !self.holders.values().any(|l| l.env == index)
                && self.routes[index].review_until <= self.now,
            "This environment is protected"
        );
        self.routes[index].active = false;
        self.advance(0).await
    }
    pub async fn advance(&mut self, seconds: u64) -> Result<()> {
        self.now += seconds;
        self.holders.retain(|_, v| v.expires > self.now);
        let mut used = Set::new();
        for (index, route) in self.routes.iter_mut().enumerate() {
            if !route.active {
                continue;
            }
            if self.now - route.last >= self.timers.idle_seconds
                && route.review_until <= self.now
                && !self.holders.values().any(|h| h.env == index)
            {
                route.active = false;
            } else {
                used.extend(route.ordered.iter().map(|n| n.key.clone()));
            }
        }
        for (key, v) in &mut self.live {
            if !used.contains(key) {
                v.orphaned.get_or_insert(self.now);
            }
        }
        self.drain(false).await
    }
    // Remove callers before dependencies. A still-live consumer protects its provider.
    async fn drain(&mut self, all: bool) -> Result<()> {
        loop {
            let next = self
                .live
                .iter()
                .find(|(key, v)| {
                    let due = all
                        || v.orphaned.is_some_and(|t| {
                            key.starts_with("tree/")
                                || self.now - t >= self.timers.last_consumer_seconds
                        });
                    due && self
                        .live
                        .values()
                        .all(|other| !other.dependencies.contains(key))
                })
                .map(|(key, _)| key.clone());
            let Some(key) = next else { break };
            self.live.get_mut(&key).unwrap().stop().await?;
            self.live.remove(&key);
            self.stopped += 1;
        }
        Ok(())
    }
    pub async fn shutdown(&mut self) -> Result<()> {
        self.drain(true).await?;
        ensure!(self.live.is_empty(), "cycle while shutting down");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn graph_order_and_placement() {
        let supervisor = Supervisor::new().unwrap();
        let mut keys = Set::new();
        for route in &supervisor.routes {
            let mut reachable = Set::new();
            for node in &route.ordered {
                assert!(node.deps.iter().all(|d| reachable.contains(d)));
                reachable.insert(node.key.clone());
                keys.insert(node.key.clone());
            }
        }
        assert_eq!(keys.len(), 10);
    }
}
