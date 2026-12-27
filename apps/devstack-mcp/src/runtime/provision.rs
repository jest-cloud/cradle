//! Recovery for interrupted web and Compose starts. The runtime lock covers
//! provisioning through the durable binding, so an unbound provider cannot
//! have been adopted by another start.
use super::{Binding, Machine, Project, dmx_pid, engine_id};
use anyhow::{Result, ensure};
use cradle_engine::machine::{KEPT, PROVISION as LABEL};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// Docker fills a new volume from the image before it answers. That can take
/// minutes for a large folder or on a busy disk.
const CREATE_SECONDS: u64 = 300;

pub trait StartJournal: Sync {
    async fn pending(&self, pending: &Pending) -> Result<()>;
    async fn bind(&self, binding: Binding) -> Result<()>;
    async fn cancelled(&self) -> bool {
        false
    }
    async fn begin_rollback(&self, _error: &anyhow::Error) -> Option<Pending> {
        None
    }
    /// Tell the person waiting what happens. An empty service means Cradle.
    fn say(&self, _service: &str, _text: &str) {}
}

#[derive(Debug)]
pub enum Cancelled {
    Clean,
    Unverified,
}
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Start cancelled ({self:?})")
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Pending {
    pid: u32,
    engine: String,
    network: Option<Claim>,
    containers: Vec<Claim>,
    borrowed: BTreeMap<String, String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Claim {
    name: String,
    token: String,
    id: Option<String>,
    // This container slept with its files. A failed start puts it back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    kept: bool,
}

#[derive(Deserialize)]
struct Asleep {
    id: String,
    status: String,
    token: String,
    kept: String,
}

pub(super) struct Provision<'a, T> {
    env: String,
    journal: &'a T,
    pending: Pending,
}

impl<'a, T: StartJournal> Provision<'a, T> {
    pub(super) async fn cancelled(&self) -> bool {
        self.journal.cancelled().await
    }
    pub(super) fn say(&self, service: &str, text: &str) {
        self.journal.say(service, text);
    }
    pub(super) async fn new(
        p: &Project,
        vm: &Machine,
        root: &Path,
        journal: &'a T,
    ) -> Result<Self> {
        let pending = Pending {
            pid: dmx_pid(root)?,
            engine: engine_id(vm).await?,
            network: None,
            containers: Vec::new(),
            borrowed: BTreeMap::new(),
        };
        journal.pending(&pending).await?;
        Ok(Self {
            env: p.env(),
            journal,
            pending,
        })
    }

    pub(super) async fn borrow(&mut self, key: &str, id: &str) -> Result<()> {
        ensure!(!self.cancelled().await, "Start cancelled");
        ensure!(full_id(id));
        ensure!(
            self.pending
                .borrowed
                .insert(key.into(), id.into())
                .is_none()
        );
        self.journal.pending(&self.pending).await
    }

    pub(super) async fn network(&mut self, vm: &Machine, options: &[&str]) -> Result<String> {
        self.create(vm, None, options).await
    }

    pub(super) async fn container(
        &mut self,
        vm: &Machine,
        name: &str,
        args: &[&str],
    ) -> Result<String> {
        self.create(vm, Some(name), args).await
    }

    /// Wake the container that slept under this name, if it was made from the
    /// same image and settings. Compose also replaces one that changed.
    pub(super) async fn wake(
        &mut self,
        vm: &Machine,
        name: &str,
        kept: &str,
        existing_only: bool,
    ) -> Result<Option<String>> {
        ensure!(!self.cancelled().await, "Start cancelled");
        let format = format!(
            r#"{{"id":{{{{json .ID}}}},"status":{{{{json .State}}}},"token":{{{{json (.Label "{LABEL}")}}}},"kept":{{{{json (.Label "{KEPT}")}}}}}}"#
        );
        let filter = format!("name=^/?{name}$");
        let found = vm
            .engine(&[
                "ps",
                "-a",
                "--no-trunc",
                "--filter",
                &filter,
                "--format",
                &format,
            ])
            .await?;
        if found.is_empty() {
            ensure!(!existing_only, "Existing provider has never been started");
            return Ok(None);
        }
        let old: Asleep = serde_json::from_str(&found)?;
        ensure!(
            full_id(&old.id) && old.status == "exited" && !old.kept.is_empty(),
            "Unexpected container for a sleeping environment"
        );
        if existing_only {
            ensure!(
                old.kept == kept && old.token.starts_with("resource_"),
                "Existing provider image or settings changed"
            );
            let ownership =
                r#"{{index .Config.Labels "cradle.placement"}} {{len .NetworkSettings.Networks}}"#;
            ensure!(
                vm.engine(&["inspect", "-f", ownership, &old.id]).await? == format!("{name} 0"),
                "Existing provider ownership changed"
            );
        }
        if old.kept != kept {
            vm.engine(&["container", "rm", &old.id]).await?;
            return Ok(None);
        }
        self.pending.containers.push(Claim {
            name: name.into(),
            token: old.token,
            id: Some(old.id.clone()),
            kept: true,
        });
        self.journal.pending(&self.pending).await?;
        Ok(Some(old.id))
    }

    // A fresh token per create closes the gap between Docker allocating the
    // object and returning its ID. Save the ID before starting or attaching.
    async fn create(
        &mut self,
        vm: &Machine,
        container: Option<&str>,
        args: &[&str],
    ) -> Result<String> {
        ensure!(!self.cancelled().await, "Start cancelled");
        let claim = Claim {
            name: container.unwrap_or(&self.env).into(),
            token: crate::project::id("resource"),
            id: None,
            kept: false,
        };
        let label = format!("{LABEL}={}", claim.token);
        let mut cmd = if let Some(name) = container {
            self.pending.containers.push(claim);
            vec!["create", "--name", name, "--label", &label]
        } else {
            self.pending.network = Some(claim);
            vec!["network", "create", "--label", &label]
        };
        cmd.extend_from_slice(args);
        if container.is_none() {
            cmd.push(&self.env);
        }
        self.journal.pending(&self.pending).await?;
        let id = vm.engine_timeout(&cmd, CREATE_SECONDS).await?;
        ensure!(full_id(&id));
        let record = if container.is_some() {
            self.pending.containers.last_mut().unwrap()
        } else {
            self.pending.network.as_mut().unwrap()
        };
        record.id = Some(id.clone());
        if let Err(err) = self.journal.pending(&self.pending).await {
            // The caller has not seen this ID yet. The object is still
            // unused, so undo this create before unwinding earlier steps.
            let kind = if container.is_some() {
                "container"
            } else {
                "network"
            };
            vm.engine(&[kind, "rm", &id]).await?;
            return Err(err);
        }
        Ok(id)
    }
}

fn full_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit())
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Network {
    id: String,
    name: String,
    labels: Option<BTreeMap<String, String>>,
    containers: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Deserialize)]
struct Container {
    id: String,
    name: String,
    token: String,
    status: String,
    #[serde(default)]
    kept: String,
}

impl Claim {
    fn matches(&self, name: &str, id: &str, token: &str) -> Result<bool> {
        let recorded = self.id.as_deref();
        if name != self.name && recorded != Some(id) && token != self.token {
            return Ok(false);
        }
        ensure!(
            name == self.name
                && full_id(id)
                && recorded.is_none_or(|v| v == id)
                && token == self.token,
            "Provisioning identity changed"
        );
        Ok(true)
    }
}

#[derive(Default)]
struct Rollback {
    containers: Vec<String>,
    asleep: BTreeSet<String>,
    // Shared services that this start woke and that are already retained.
    handed: BTreeSet<String>,
    disconnect: Vec<String>,
    network: Option<String>,
}

impl Pending {
    /// The engine process this start was using.
    pub(crate) fn process(&self) -> u32 {
        self.pid
    }
    pub(super) fn engine(&self) -> &str {
        &self.engine
    }
    pub(crate) fn created(&self) -> Option<(&str, &str)> {
        let claim = self.containers.last()?;
        Some((&claim.name, claim.id.as_deref()?))
    }

    // Binding resolves Compose names again. A replacement between create
    // and inspect must never become the durable owner of a placement.
    pub(crate) fn verify_binding(&self, binding: &Binding) -> Result<()> {
        ensure!(self.pid == binding.pid && self.engine == binding.engine);
        ensure!(self.network.as_ref().and_then(|n| n.id.as_ref()) == Some(&binding.network));
        for (key, id) in &self.borrowed {
            ensure!(
                binding.containers.get(key) == Some(id),
                "Borrowed provider missing from binding"
            );
        }
        for (key, id) in &binding.containers {
            ensure!(
                self.borrowed.get(key) == Some(id)
                    || self.containers.iter().any(|claim| {
                        claim.id.as_ref() == Some(id) && (key == id || key == &claim.name)
                    }),
                "Service replaced during launch"
            );
        }
        Ok(())
    }

    // Validate every endpoint before issuing even one stop or disconnect.
    // Missing objects are normal if a previous recovery itself crashed.
    fn plan(
        &self,
        env: &str,
        entries: &[(&Project, &Binding)],
        containers: &[Container],
        networks: &[Network],
        accounted: &mut BTreeSet<String>,
        retained: &BTreeMap<String, String>,
    ) -> Result<Rollback> {
        let mut plan = Rollback::default();
        for claim in &self.containers {
            for c in containers {
                if claim.matches(&c.name, &c.id, &c.token)? {
                    ensure!(claim.id.is_some() || c.status == "created");
                    // A failed start retains the shared services it woke before
                    // it stops the rest. If a later step fails, both records
                    // name them. The retained one decides when they stop.
                    if claim.id.is_some() && retained.get(&claim.name) == Some(&c.id) {
                        ensure!(accounted.contains(&c.id), "Unverified retained service");
                        plan.handed.insert(c.id.clone());
                        continue;
                    }
                    ensure!(
                        accounted.insert(c.id.clone()),
                        "Container also used by a live binding"
                    );
                    plan.containers.push(c.id.clone());
                    if claim.kept {
                        plan.asleep.insert(c.id.clone());
                    }
                }
            }
        }
        for n in networks {
            let owned = if let Some(claim) = &self.network {
                ensure!(claim.name == env);
                let token = n.labels.as_ref().and_then(|labels| labels.get(LABEL));
                claim.matches(&n.name, &n.id, token.map_or("", String::as_str))?
            } else {
                ensure!(n.name != env);
                false
            };
            if owned {
                ensure!(plan.network.is_none() && !entries.iter().any(|(_, b)| b.network == n.id));
                ensure!(self.network.as_ref().unwrap().id.is_some() || n.containers.is_empty());
                plan.network = Some(n.id.clone());
            }
            for id in n.containers.keys() {
                if plan.containers.contains(id) {
                    ensure!(
                        owned || (n.name == "bridge" && self.network.is_none()),
                        "Pending container has an unrelated network"
                    );
                } else if owned {
                    let borrowed = plan.handed.contains(id)
                        || self.borrowed.iter().any(|(key, provider)| {
                            provider == id
                                && (retained.get(key) == Some(id)
                                    || entries.iter().any(|(_, b)| {
                                        b.containers.get(key) == Some(id)
                                            && networks.iter().any(|live| {
                                                live.id == b.network
                                                    && live.containers.contains_key(id)
                                            })
                                    }))
                        });
                    ensure!(borrowed, "Unverified network endpoint");
                    plan.disconnect.push(id.clone());
                }
            }
        }
        Ok(plan)
    }
}

pub(super) async fn keeps_files(vm: &Machine, id: &str) -> Result<bool> {
    let label = format!("{{{{index .Config.Labels \"{KEPT}\"}}}}");
    Ok(!vm
        .engine(&["container", "inspect", "-f", &label, id])
        .await?
        .is_empty())
}

/// A stopped container still names its network. Once that network is gone the
/// container could never start again.
pub(super) async fn leave_networks(vm: &Machine, id: &str) -> Result<()> {
    let names = vm
        .engine(&[
            "container",
            "inspect",
            "-f",
            "{{range $name, $_ := .NetworkSettings.Networks}}{{$name}} {{end}}",
            id,
        ])
        .await?;
    for name in names.split_whitespace() {
        vm.engine(&["network", "disconnect", "--force", name, id])
            .await?;
    }
    Ok(())
}

async fn inventory(vm: &Machine) -> Result<(Vec<Container>, Vec<Network>)> {
    // Include stopped and never-started containers, without reading the
    // commands or environment of other environments.
    let format = r#"{"id":{{json .ID}},"name":{{json .Names}},"status":{{json .State}},"token":{{json (.Label "cradle.provision")}},"kept":{{json (.Label "cradle.kept")}}}"#;
    let list = vm
        .engine(&["ps", "-a", "--no-trunc", "--format", format])
        .await?;
    let containers: Vec<Container> = list
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let nets = vm.engine(&["network", "ls", "-q", "--no-trunc"]).await?;
    let mut args = vec!["network", "inspect"];
    args.extend(nets.lines());
    let networks: Vec<Network> = serde_json::from_str(&vm.engine(&args).await?)?;
    ensure!(networks.len() == nets.lines().count());
    Ok((containers, networks))
}

impl super::Runtime {
    // Reuse crash recovery's identity and endpoint checks before touching
    // the live graph. The runtime lock excludes other launches and detach.
    pub(super) async fn cancel_start(
        &mut self,
        root: &Path,
        p: &Project,
        pending: &Pending,
    ) -> Result<()> {
        ensure!(pending.pid == dmx_pid(root)? && pending.engine == engine_id(&self.vm).await?);
        let env = p.env();
        let (containers, networks) = inventory(&self.vm).await?;
        let mut providers = BTreeMap::new();
        let mut owned = BTreeSet::new();
        let mut attached = BTreeSet::new();
        for (key, (id, users)) in &self.compose.nodes {
            let shared = users.iter().any(|e| e != &env)
                || self.grace.providers.get(key).is_some_and(|g| g.id == *id);
            if shared {
                providers.insert(key.clone(), id.clone());
            }
            if users.contains(&env) {
                if shared {
                    attached.insert(id.clone());
                } else {
                    owned.insert(id.clone());
                }
            }
        }
        let network = self.compose.networks.get(&env).map(|(id, _)| id);
        let mut protected = providers.values().cloned().collect::<BTreeSet<_>>();
        protected.extend(
            self.active
                .iter()
                .filter(|(key, _)| *key != &env)
                .map(|(_, id)| id.clone()),
        );
        let plan = pending.plan(
            &env,
            &[],
            &containers,
            &networks,
            &mut protected,
            &providers,
        )?;
        ensure!(
            plan.network.as_ref() == network
                && owned == plan.containers.into_iter().collect()
                && attached == plan.disconnect.into_iter().collect(),
            "Pending startup no longer matches the live graph"
        );
        self.remove(p).await
    }
}

/// `cold` means the caller booted the original disk again and proved that every
/// attempt belongs to the process that ended. Nothing in it is running yet.
pub(super) async fn rollback(
    root: &Path,
    vm: &Machine,
    cold: bool,
    pending: &[(&Project, &Pending)],
    entries: &[(&Project, &Binding)],
    expected: &BTreeSet<String>,
    retained: &BTreeMap<String, String>,
) -> Result<()> {
    let engine = engine_id(vm).await?;
    let pid = dmx_pid(root)?;
    ensure!(
        pending
            .iter()
            .all(|(_, a)| (cold || a.pid == pid) && a.engine == engine),
        "Engine identity changed"
    );
    // An attempt may not know the ID of a container that it created.
    vm.discard_unstarted(expected).await?;
    let (containers, networks) = inventory(vm).await?;
    let mut accounted = expected.clone();
    let mut plans = Vec::new();
    for (p, attempt) in pending {
        let mut plan = attempt.plan(
            &p.env(),
            entries,
            &containers,
            &networks,
            &mut accounted,
            retained,
        )?;
        // A network lists only running containers. After a cold boot, ask each
        // shared service that this start borrowed or woke whether it had joined.
        if cold && let Some(network) = &plan.network {
            for id in attempt.borrowed.values().chain(&plan.handed) {
                ensure!(expected.contains(id), "Unverified borrowed service");
                if joined(vm, id, network).await? {
                    plan.disconnect.push(id.clone());
                }
            }
        }
        plans.push(plan);
    }
    ensure!(
        containers
            .iter()
            .all(|c| { accounted.contains(&c.id) || c.status == "exited" && !c.kept.is_empty() })
            && accounted
                .iter()
                .all(|id| containers.iter().any(|c| c.id == *id)),
        "Unaccounted containers in managed VM"
    );
    for plan in plans {
        for id in plan.containers.iter().rev() {
            vm.engine(&["stop", "-t", "8", id]).await?;
            if plan.asleep.contains(id) {
                leave_networks(vm, id).await?;
            } else {
                vm.engine(&["container", "rm", id]).await?;
            }
        }
        if let Some(network) = plan.network {
            for id in &plan.disconnect {
                let mut args = vec!["network", "disconnect"];
                if cold {
                    args.push("--force");
                }
                args.extend([network.as_str(), id]);
                vm.engine(&args).await?;
            }
            vm.engine(&["network", "rm", &network]).await?;
        }
    }
    Ok(())
}

async fn joined(vm: &Machine, id: &str, network: &str) -> Result<bool> {
    let format = "{{range .NetworkSettings.Networks}}{{.NetworkID}} {{end}}";
    Ok(vm
        .engine(&["container", "inspect", "-f", format, id])
        .await?
        .split_whitespace()
        .any(|joined| joined == network))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending() -> Pending {
        Pending {
            pid: 123,
            engine: "original".into(),
            network: Some(Claim {
                name: "env".into(),
                token: "network-token".into(),
                id: None,
                kept: false,
            }),
            containers: vec![],
            borrowed: BTreeMap::new(),
        }
    }

    fn network() -> Network {
        Network {
            id: "a".repeat(64),
            name: "env".into(),
            labels: Some(BTreeMap::from([(LABEL.into(), "network-token".into())])),
            containers: BTreeMap::new(),
        }
    }

    fn plan(p: &Pending, containers: &[Container], networks: &[Network]) -> Result<Rollback> {
        p.plan(
            "env",
            &[],
            containers,
            networks,
            &mut BTreeSet::new(),
            &BTreeMap::new(),
        )
    }

    #[test]
    fn crash_before_create_returns_requires_the_unique_token_and_no_use() -> Result<()> {
        let mut p = pending();
        let net = network();
        let rollback = plan(&p, &[], std::slice::from_ref(&net))?;
        assert_eq!(rollback.network.as_ref(), Some(&net.id));
        assert!(
            plan(
                &p,
                &[],
                &[Network {
                    labels: None,
                    ..network()
                }]
            )
            .is_err()
        );

        p.network.as_mut().unwrap().id = Some(net.id.clone());
        p.containers.push(Claim {
            name: "env-web".into(),
            token: "web-token".into(),
            id: None,
            kept: false,
        });
        let mut web = Container {
            id: "b".repeat(64),
            name: "env-web".into(),
            token: "web-token".into(),
            status: "created".into(),
            kept: String::new(),
        };
        let check = |c: &Container| plan(&p, std::slice::from_ref(c), std::slice::from_ref(&net));
        assert_eq!(check(&web)?.containers, [web.id.clone()]);
        web.status = "running".into();
        assert!(check(&web).is_err());
        web.status = "created".into();
        web.token = "other".into();
        assert!(check(&web).is_err());
        Ok(())
    }

    #[test]
    fn replay_after_partial_rollback_rejects_replacements_and_foreign_attachments() -> Result<()> {
        let mut p = pending();
        let net = network();
        p.network.as_mut().unwrap().id = Some(net.id.clone());
        let web = Container {
            id: "b".repeat(64),
            name: "env-web".into(),
            token: "web-token".into(),
            status: "running".into(),
            kept: String::new(),
        };
        p.containers.push(Claim {
            name: web.name.clone(),
            token: web.token.clone(),
            id: Some(web.id.clone()),
            kept: false,
        });
        let mut other = Network {
            id: "c".repeat(64),
            name: "unrelated".into(),
            labels: None,
            containers: BTreeMap::new(),
        };
        other
            .containers
            .insert(web.id.clone(), serde::de::IgnoredAny);
        assert!(plan(&p, std::slice::from_ref(&web), &[network(), other]).is_err());
        let mut protected = BTreeSet::from([web.id.clone()]);
        assert!(
            p.plan(
                "env",
                &[],
                std::slice::from_ref(&web),
                &[network()],
                &mut protected,
                &BTreeMap::new()
            )
            .is_err()
        );
        assert!(
            plan(
                &p,
                &[Container {
                    id: "d".repeat(64),
                    ..web
                }],
                &[network()]
            )
            .is_err()
        );
        assert!(
            plan(
                &p,
                &[],
                &[Network {
                    id: "e".repeat(64),
                    ..network()
                }]
            )
            .is_err()
        );

        // The first pass already removed the container, the second the network.
        let remaining = plan(&p, &[], &[net])?;
        assert!(remaining.containers.is_empty() && remaining.network.is_some());
        let empty = plan(&p, &[], &[])?;
        assert!(empty.containers.is_empty() && empty.network.is_none());
        Ok(())
    }

    #[test]
    fn a_shared_service_that_a_failed_start_already_retained_only_leaves_its_network() -> Result<()>
    {
        let mut p = pending();
        let mut net = network();
        p.network.as_mut().unwrap().id = Some(net.id.clone());
        let row = |name: &str, digit: &str| Container {
            id: digit.repeat(64),
            name: name.into(),
            token: format!("{name}-token"),
            status: "running".into(),
            kept: "recipe".into(),
        };
        let rows = [row("cradle-shared-db", "b"), row("env-web", "c")];
        for c in &rows {
            p.containers.push(Claim {
                name: c.name.clone(),
                token: c.token.clone(),
                id: Some(c.id.clone()),
                kept: true,
            });
            net.containers.insert(c.id.clone(), serde::de::IgnoredAny);
        }
        let [db, web] = &rows;
        let run = |retained: &[(&str, &str)], known: &[&String]| {
            let retained = retained
                .iter()
                .map(|(key, id)| ((*key).to_owned(), (*id).to_owned()))
                .collect();
            let mut known = known.iter().map(|id| (*id).clone()).collect();
            let nets = std::slice::from_ref(&net);
            p.plan("env", &[], &rows, nets, &mut known, &retained)
        };

        // Only the private service is put back to sleep.
        let plan = run(&[(&db.name, &db.id)], &[&db.id])?;
        assert_eq!(plan.containers, std::slice::from_ref(&web.id));
        assert_eq!(plan.disconnect, std::slice::from_ref(&db.id));
        assert_eq!(plan.handed, BTreeSet::from([db.id.clone()]));

        // Nobody retained it: the start still owns both.
        assert_eq!(run(&[], &[])?.containers.len(), 2);
        // A live environment uses it, or the retained record is for another
        // container, another service or was never verified.
        assert!(run(&[], &[&db.id]).is_err());
        assert!(run(&[(&db.name, &web.id)], &[&db.id]).is_err());
        assert!(run(&[("cradle-shared-cache", &db.id)], &[&db.id]).is_err());
        assert!(run(&[(&db.name, &db.id)], &[]).is_err());
        Ok(())
    }
}
