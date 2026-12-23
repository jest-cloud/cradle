//! Resume only a fully bound VM. Neither a free port nor an absent process is
//! sufficient authority to start a container. Inspect the entire stopped
//! inventory before starting the first service, then verify the live routes.
use super::{Binding, Machine, Pool, Project, dmx_pid, engine_id, grace};
use crate::project::hash;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
};

pub(crate) struct Restart {
    pub pid: u32,
    pub retained: Option<(String, Value)>,
}
impl Restart {
    pub(super) fn new(pid: u32, grace: &grace::Grace) -> Result<Self> {
        let retained = if grace.providers.is_empty() {
            None
        } else {
            Some((grace::RECORD.to_owned(), serde_json::to_value(grace)?))
        };
        Ok(Self { pid, retained })
    }
}

fn disk(engine: &Path) -> Result<String> {
    let private = |path: &Path| -> Result<fs::Metadata> {
        let m = path.symlink_metadata()?;
        ensure!(m.is_file() && m.nlink() == 1 && m.len() > 0 && m.mode() & 0o077 == 0);
        ensure!(m.uid() == unsafe { libc::geteuid() });
        Ok(m)
    };
    let read = |name: &str| -> Result<String> {
        let path = engine.join(name);
        ensure!(private(&path)?.len() < 65536);
        Ok(hash(fs::read(path)?))
    };
    let image = private(&engine.join("data.img"))?;
    Ok(hash(serde_json::to_vec(&(
        image.ino(),
        image.len(),
        image.created()?,
        read("guest/manifest.json")?,
        read("config.json")?,
    ))?))
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Proof {
    disk: String,
    services: BTreeMap<String, Service>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
struct Service {
    fixed: String,
    // Only the edges owned by this binding. Providers can join another
    // approved network after the first consumer has been journaled.
    networks: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Inspection {
    id: String,
    name: String,
    state: String,
    ports: Value,
    mounts: Option<Vec<Value>>,
    policy: String,
    networks: BTreeMap<String, Value>,
}

async fn inspect(
    vm: &Machine,
    ids: &BTreeSet<String>,
    state: &str,
) -> Result<BTreeMap<String, Service>> {
    // Select fields explicitly. Never read a container's environment or command.
    let format = r#"{"id":{{json .Id}},"name":{{json .Name}},"state":{{json .State.Status}},"ports":{{json .HostConfig.PortBindings}},"mounts":{{json .Mounts}},"policy":{{json .HostConfig.RestartPolicy.Name}},"networks":{{json .NetworkSettings.Networks}}}"#;
    let mut args = vec!["container", "inspect", "--format", format];
    args.extend(ids.iter().map(String::as_str));
    let output = vm.engine(&args).await?;
    let mut records = BTreeMap::new();
    for line in output.lines() {
        let row: Inspection = serde_json::from_str(line)?;
        ensure!(
            ids.contains(&row.id) && row.state == state && matches!(row.policy.as_str(), "no" | "")
        );
        let mut networks = BTreeMap::new();
        for (name, link) in row.networks {
            let id = link["NetworkID"]
                .as_str()
                .context("Missing network identity")?;
            ensure!(id.len() == 64);
            networks.insert(name, hash(serde_json::to_vec(&(id, &link["Aliases"]))?));
        }
        // The Docker container ID fixes its mounts. Include volume creation,
        // ownership and driver metadata, as well as the mount destinations.
        let mut mounts = row.mounts.unwrap_or_default();
        mounts.sort_by_key(|m| m["Destination"].to_string());
        let mut volumes = Vec::new();
        for mount in &mounts {
            ensure!(mount["Type"] == "volume" && mount["Driver"] == "local");
            let name = mount["Name"].as_str().context("Unnamed volume")?;
            let info = vm
                .engine(&[
                    "volume",
                    "inspect",
                    "-f",
                    r#"{{.CreatedAt}} {{.Driver}} {{json .Labels}} {{json .Options}}"#,
                    name,
                ])
                .await?;
            volumes.push(hash(info));
        }
        let fixed = hash(serde_json::to_vec(&(row.name, row.ports, mounts, volumes))?);
        ensure!(
            records
                .insert(row.id, Service { fixed, networks })
                .is_none()
        );
    }
    ensure!(records.len() == ids.len());
    Ok(records)
}

/// An independent service keeps only immutable resource identities. Its
/// startup environment stays with the original Docker container.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Server {
    pub id: String,
    disk: String,
    fixed: String,
}
impl Binding {
    pub(crate) fn server(&self, key: &str) -> Result<Server> {
        let id = self
            .containers
            .get(key)
            .context("Start the original shared service first.")?;
        let proof = self.proof.as_ref().context("Missing provider proof")?;
        ensure!(!self.inactive.contains(id), "Start the service first.");
        Ok(Server {
            id: id.clone(),
            disk: proof.disk.clone(),
            fixed: proof
                .services
                .get(id)
                .context("Missing provider identity")?
                .fixed
                .clone(),
        })
    }
}
impl Server {
    pub(super) async fn verify(&self, root: &Path, vm: &Machine, running: bool) -> Result<()> {
        ensure!(
            disk(&root.join("engine"))? == self.disk,
            "Shared service disk changed"
        );
        let ids = BTreeSet::from([self.id.clone()]);
        let rows = inspect(vm, &ids, if running { "running" } else { "exited" }).await?;
        let current = &rows[&self.id];
        ensure!(
            current.fixed == self.fixed && (running || current.networks.is_empty()),
            "Shared service storage or networks changed"
        );
        Ok(())
    }
}

impl Proof {
    pub(super) async fn record<'a>(
        root: &Path,
        vm: &Machine,
        containers: impl Iterator<Item = &'a String>,
        env: &str,
    ) -> Result<Self> {
        let ids = containers.cloned().collect();
        let mut services = inspect(vm, &ids, "running").await?;
        for service in services.values_mut() {
            service.networks.retain(|name, _| {
                if env.is_empty() {
                    name.starts_with("grace_")
                } else {
                    name == env
                }
            });
            ensure!(env.is_empty() || !service.networks.is_empty());
        }
        Ok(Self {
            disk: disk(&root.join("engine"))?,
            services,
        })
    }

    fn merge<'a>(
        &self,
        disk: &str,
        ids: impl Iterator<Item = &'a String>,
        all: &mut BTreeMap<String, Service>,
    ) -> Result<()> {
        ensure!(
            self.disk == disk,
            "Original VM disk or configuration changed"
        );
        for id in ids {
            let service = self.services.get(id).context("Missing saved container")?;
            let merged = all.entry(id.clone()).or_insert_with(|| service.clone());
            ensure!(
                merged.fixed == service.fixed,
                "Inconsistent provider identity"
            );
            for (name, signature) in &service.networks {
                ensure!(
                    merged
                        .networks
                        .entry(name.clone())
                        .or_insert_with(|| signature.clone())
                        == signature
                );
            }
        }
        Ok(())
    }
}

impl Pool {
    pub(crate) fn lost_vm(&self, pid: Option<u32>) -> bool {
        let Ok(guard) = self.inner.try_lock() else {
            return false;
        };
        let Some(rt) = guard.as_ref() else {
            return false;
        };
        let pid = pid.or_else(|| (!rt.grace.providers.is_empty()).then_some(rt.grace.pid));
        pid.is_some_and(|pid| Binding::stopped(&self.root().join("engine"), pid))
    }

    pub(super) async fn resume(
        &self,
        entries: &[(&Project, &Binding)],
        grace: &mut grace::Grace,
    ) -> Result<Machine> {
        let root = self.root();
        let storage = root.join("engine");
        let saved = disk(&storage)?;
        let (pid, engine) = entries
            .first()
            .map_or((grace.pid, &grace.engine), |(_, b)| (b.pid, &b.engine));
        let mut all = BTreeMap::new();
        for (p, b) in entries {
            ensure!(p.present(), "Checkout identity changed");
            p.verify()?;
            if p.compose.uses_existing() {
                p.compose.approved_owners(&crate::offers::sources(
                    root,
                    crate::project::registered(root)?,
                )?)?;
            }
            b.proof
                .as_ref()
                .context("No recorded disk identity")?
                .merge(&saved, b.containers.values(), &mut all)?;
        }
        if !grace.providers.is_empty() {
            ensure!(grace.pid == pid && &grace.engine == engine);
            grace
                .proof
                .as_ref()
                .context("Missing provider proof")?
                .merge(&saved, grace.endpoints(), &mut all)?;
        }
        ensure!(!all.is_empty() && Binding::stopped(&storage, pid));
        let vm = Machine::resume(&self.cache, storage.clone()).await?;
        ensure!(
            disk(&storage)? == saved && engine_id(&vm).await? == *engine,
            "Unexpected recovered VM"
        );
        let ids = all.keys().cloned().collect::<BTreeSet<_>>();
        // Everything is stopped here, so a sleeping container looks like one
        // of ours. Only containers that nobody marked as kept are unexpected.
        // The next check proves that each recorded container still exists.
        ensure!(
            vm.awake().await?.iter().all(|id| ids.contains(id)),
            "Unexpected VM inventory"
        );
        ensure!(
            inspect(&vm, &ids, "exited").await? == all,
            "Changed service, port, volume or network"
        );
        for (p, b) in entries {
            ensure!(
                vm.engine(&["network", "inspect", "-f", "{{.Id}}", &p.env()])
                    .await?
                    == b.network
            );
        }
        let mut started = BTreeSet::new();
        for (p, b) in entries {
            super::compose_runtime::restart(&vm, p, b, &mut started).await?;
        }
        // Grace-only providers can have edges to other retained providers.
        while started.len() < ids.len() {
            let item = grace
                .providers
                .values()
                .find(|item| {
                    !started.contains(&item.id)
                        && item.downstream.values().all(|dep| started.contains(dep))
                })
                .context("Unknown or cyclic provider")?;
            start(&vm, &mut started, &item.id).await?;
        }
        ensure!(started == ids && inspect(&vm, &ids, "running").await? == all);
        grace.pid = dmx_pid(root)?;
        Ok(vm)
    }
}

pub(super) async fn start(vm: &Machine, started: &mut BTreeSet<String>, id: &str) -> Result<bool> {
    if !started.insert(id.to_owned()) {
        return Ok(false);
    }
    ensure!(vm.engine(&["start", id]).await? == id);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn disk_requires_original_private_files() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        fs::create_dir(dir.join("guest"))?;
        for name in ["data.img", "guest/manifest.json", "config.json"] {
            let file = dir.join(name);
            fs::write(&file, b"fixture")?;
            fs::set_permissions(file, fs::Permissions::from_mode(0o600))?;
        }
        let first = disk(dir)?;
        let path = dir.join("data.img");
        let backup = dir.join("original");
        fs::rename(&path, &backup)?;
        fs::copy(&backup, &path)?;
        assert_ne!(disk(dir)?, first);
        fs::remove_file(&path)?;
        symlink(&backup, &path)?;
        assert!(disk(dir).is_err());
        fs::remove_file(&path)?;
        fs::rename(&backup, &path)?;
        assert_eq!(disk(dir)?, first);
        fs::write(dir.join("config.json"), b"changed")?;
        assert_ne!(disk(dir)?, first);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        assert!(disk(dir).is_err());
        Ok(())
    }

    #[test]
    fn shared_services_require_consistent_identity_and_edges() -> Result<()> {
        let id = "provider".to_owned();
        let proof = |fixed: &str, network: &str, signature: &str| Proof {
            disk: "disk".into(),
            services: BTreeMap::from([(
                id.clone(),
                Service {
                    fixed: fixed.into(),
                    networks: BTreeMap::from([(network.into(), signature.into())]),
                },
            )]),
        };
        let mut services = BTreeMap::new();
        let ids = || std::iter::once(&id);
        let a = proof("original", "a", "net-a");
        a.merge("disk", ids(), &mut services)?;
        proof("original", "b", "net-b").merge("disk", ids(), &mut services)?;
        assert_eq!(services.len(), 1);
        assert_eq!(services[&id].networks.len(), 2);
        assert!(a.merge("other", ids(), &mut services).is_err());
        assert!(
            proof("different", "b", "net-b")
                .merge("disk", ids(), &mut services)
                .is_err()
        );
        assert!(
            proof("original", "a", "net-b")
                .merge("disk", ids(), &mut services)
                .is_err()
        );
        Ok(())
    }
}
