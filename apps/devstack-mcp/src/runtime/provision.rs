//! Recovery for interrupted web and Compose starts. The runtime lock covers
//! provisioning through the durable binding, so an unbound provider cannot
//! have been adopted by another start.
use super::{Binding, Machine, Project, engine_id, lighter_pid};
use crate::tenants::{Access, Grant};
use anyhow::{Context, Result, ensure};
use cradle_engine::machine::KEPT;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const LABEL: &str = "cradle.provision";

pub trait StartJournal {
    async fn pending(&self, pending: &Pending) -> Result<()>;
    async fn bind(&self, binding: Binding) -> Result<()>;
    async fn cancelled(&self) -> bool {
        false
    }
    async fn begin_rollback(&self) -> Option<Pending> {
        None
    }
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
    // Only adapter type, database and account names. No passwords or URIs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    grants: BTreeMap<String, Grant>,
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
    pub(super) async fn new(
        p: &Project,
        vm: &Machine,
        root: &Path,
        journal: &'a T,
    ) -> Result<Self> {
        let pending = Pending {
            pid: lighter_pid(root)?,
            engine: engine_id(vm).await?,
            network: None,
            containers: Vec::new(),
            borrowed: BTreeMap::new(),
            grants: BTreeMap::new(),
        };
        journal.pending(&pending).await?;
        Ok(Self {
            env: p.env(),
            journal,
            pending,
        })
    }

    pub(super) async fn borrow(&mut self, key: &str, id: &str, grant: Option<Grant>) -> Result<()> {
        ensure!(!self.cancelled().await, "Start cancelled");
        ensure!(full_id(id));
        if let Some(grant) = grant {
            ensure!(self.pending.grants.insert(key.into(), grant).is_none());
        }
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
            return Ok(None);
        }
        let old: Asleep = serde_json::from_str(&found)?;
        ensure!(
            full_id(&old.id) && old.status == "exited" && !old.kept.is_empty(),
            "Unexpected container for a sleeping environment"
        );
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
        let id = vm.engine(&cmd).await?;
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
    revoke: Vec<(String, Grant)>,
    containers: Vec<String>,
    asleep: BTreeSet<String>,
    disconnect: Vec<String>,
    network: Option<String>,
}

impl Pending {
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

    // A failed launch may have granted access before it was interrupted,
    // even when a previous rollback disconnected or deleted its network.
    // Recompute only the pending consumer's role from its approved recipe.
    // expected contains verified surviving bindings and retained providers.
    fn revocations(
        &self,
        root: &Path,
        p: &Project,
        containers: &[Container],
        expected: &BTreeSet<String>,
    ) -> Result<Vec<(String, Grant)>> {
        if self.grants.is_empty() {
            return Ok(Vec::new());
        }
        ensure!(
            root.join("adapter.key").is_file(),
            "Missing adapter key during recovery"
        );
        let rows = p
            .compose
            .as_ref()
            .context("Missing adapter recipe")?
            .plan(p, &[]);
        let access = Access::new(root, p, &rows)?;
        let mut pending = vec![];
        for (key, grant) in &self.grants {
            let id = self
                .borrowed
                .get(key)
                .context("Missing borrowed provider")?;
            ensure!(
                full_id(id)
                    && expected.contains(id)
                    && containers
                        .iter()
                        .any(|c| c.id == *id && c.name == *key && c.status == "running"),
                "Borrowed provider identity changed"
            );
            let known = rows
                .iter()
                .find(|row| row.key == *key && row.scope != "worktree")
                .and_then(|row| access.account(&row.service))
                .and_then(|account| account.grant());
            ensure!(
                known.as_ref() == Some(grant),
                "Pending grant does not match its consumer"
            );
            pending.push((id.clone(), grant.clone()));
        }
        Ok(pending)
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
                    let borrowed = self.borrowed.iter().any(|(key, provider)| {
                        provider == id
                            && (retained.get(key) == Some(id)
                                || entries.iter().any(|(project, b)| {
                                    project.compose.is_some()
                                        && b.containers.get(key) == Some(id)
                                        && networks.iter().any(|live| {
                                            live.id == b.network && live.containers.contains_key(id)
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
        ensure!(pending.pid == lighter_pid(root)? && pending.engine == engine_id(&self.vm).await?);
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
        let network = if p.compose.is_some() {
            self.compose.networks.get(&env).map(|(id, _)| id)
        } else {
            owned.extend(self.active.get(&env).cloned());
            self.web_networks.get(&env)
        };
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

pub(super) async fn rollback(
    root: &Path,
    vm: &Machine,
    pending: &[(&Project, &Pending)],
    entries: &[(&Project, &Binding)],
    expected: &BTreeSet<String>,
    retained: &BTreeMap<String, String>,
) -> Result<()> {
    let engine = engine_id(vm).await?;
    let pid = lighter_pid(root)?;
    let (containers, networks) = inventory(vm).await?;
    let mut accounted = expected.clone();
    let mut plans = Vec::new();
    for (p, attempt) in pending {
        ensure!(
            attempt.pid == pid && attempt.engine == engine,
            "Engine identity changed"
        );
        let mut plan = attempt.plan(
            &p.env(),
            entries,
            &containers,
            &networks,
            &mut accounted,
            retained,
        )?;
        plan.revoke = attempt.revocations(root, p, &containers, expected)?;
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
        // Idempotent even if a prior recovery already removed the user.
        for (id, grant) in &plan.revoke {
            grant.revoke(vm, id).await?;
        }
        if let Some(network) = plan.network {
            for id in &plan.disconnect {
                vm.engine(&["network", "disconnect", &network, id]).await?;
            }
            vm.engine(&["network", "rm", &network]).await?;
        }
    }
    Ok(())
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
            grants: BTreeMap::new(),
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
}

#[cfg(test)]
mod grant_tests {
    use super::*;
    use crate::{compose::Recipe, journal::Journal, preview::testing::project};

    struct Save(Journal);
    impl StartJournal for Save {
        async fn pending(&self, p: &Pending) -> Result<()> {
            self.0.put("interrupted", p)
        }
        async fn bind(&self, _: Binding) -> Result<()> {
            anyhow::bail!("No live binding here")
        }
    }
    #[tokio::test]
    async fn interrupted_borrow_revokes_only_its_consumer_without_an_endpoint() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let mut guest = project("guest.localhost");
        guest.compose = Some(Recipe::isolated_recipe());
        let mut live = guest.clone();
        live.identity = "b".repeat(32);
        let account = |p: &Project| Access::new(root, p, &p.compose.as_ref().unwrap().plan(p, &[]));
        let guest_accounts = account(&guest)?;
        let live_accounts = account(&live)?;
        let journal = Save(Journal::open(root)?);
        let mut start = Provision {
            env: guest.env(),
            journal: &journal,
            pending: Pending {
                pid: 12,
                engine: "engine".into(),
                network: Some(Claim {
                    name: guest.env(),
                    token: "pending-network".into(),
                    id: Some("c".repeat(64)),
                    kept: false,
                }),
                containers: vec![],
                borrowed: BTreeMap::new(),
                grants: BTreeMap::new(),
            },
        };
        let mut active = vec![];
        let mut expected = BTreeSet::new();
        let mut containers = vec![];
        for (name, suffix) in [("mongo", "d"), ("cache", "e")] {
            let id = suffix.repeat(64);
            let key = format!("test-{name}");
            let next = guest_accounts.account(name).unwrap().grant().unwrap();
            let peer = live_accounts.account(name).unwrap().grant().unwrap();
            start.borrow(&key, &id, Some(next.clone())).await?;
            active.extend([(id.clone(), next), (id.clone(), peer)]);
            expected.insert(id.clone());
            containers.push(Container {
                id,
                name: key,
                status: "running".into(),
                token: "owner".into(),
                kept: String::new(),
            });
        }
        // Lose the entire start object, without ever attaching an endpoint.
        drop(start);
        drop(journal);
        let mut saved = Journal::open(root)?.read::<Pending>()?.pop().unwrap().1;
        let json = serde_json::to_string(&saved)?;
        ensure!(!json.contains("password") && !json.contains("://"));
        let revoke = saved.revocations(root, &guest, &containers, &expected)?;
        ensure!(revoke.len() == 2);
        active.retain(|pair| !revoke.contains(pair));
        ensure!(active.len() == 2);
        for (name, (id, grant)) in ["mongo", "cache"].iter().zip(&active) {
            ensure!(
                expected.contains(id)
                    && live_accounts.account(name).unwrap().grant().as_ref() == Some(grant)
            );
        }
        // Never use a peer's account, an unverified provider, or a replacement.
        ensure!(
            saved
                .revocations(root, &live, &containers, &expected)
                .is_err()
        );
        ensure!(
            saved
                .revocations(root, &guest, &containers, &BTreeSet::new())
                .is_err()
        );
        saved.borrowed.insert("test-cache".into(), "f".repeat(64));
        ensure!(
            saved
                .revocations(root, &guest, &containers, &expected)
                .is_err()
        );
        Ok(())
    }
}
