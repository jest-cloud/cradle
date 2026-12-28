//! Resume only a fully bound VM. Neither a free port nor an absent process is
//! sufficient authority to start a container. Inspect the entire stopped
//! inventory before starting the first service, then verify the live routes.
use super::{Binding, Machine, Pending, Pool, Project, dmx_pid, engine_id, grace, provision};
use crate::{project::hash, storage::identity};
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

fn private(path: &Path) -> Result<fs::Metadata> {
    let m = path.symlink_metadata()?;
    ensure!(m.is_file() && m.nlink() == 1 && m.len() > 0 && m.mode() & 0o077 == 0);
    ensure!(m.uid() == unsafe { libc::geteuid() });
    Ok(m)
}

// dmx grows a disk in place, which keeps its inode and creation time. Identities
// that must outlast that use the size every disk had when they were first saved.
const IDENTITY_BYTES: u64 = cradle_engine::machine::FIRST_DISK_GIB << 30;

// A sleeping project has no live binding to check before its next boot.
// Keep the disk identity outside the VM folder so a missing folder or a
// substituted image cannot silently start a second, empty Docker engine.
pub(super) fn check_disk(root: &Path, booted: bool) -> Result<()> {
    let record = root.join("engine-disk");
    let image = root.join("engine/data.img");
    let saved = match record.symlink_metadata() {
        Ok(_) => {
            ensure!(private(&record)?.len() == 64, "Invalid engine disk record");
            Some(fs::read_to_string(&record)?)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if !booted && saved.is_none() && !image.try_exists()? {
        return Ok(());
    }
    let m = private(&image).context("Restore the original Cradle engine disk before starting.")?;
    let (ino, created) = identity(&root.join("engine"), &m)?;
    let id = hash(serde_json::to_vec(&(ino, IDENTITY_BYTES, created))?);
    if let Some(saved) = saved {
        ensure!(
            m.len() >= IDENTITY_BYTES,
            "The engine disk is incomplete. Restore the original disk before starting."
        );
        ensure!(
            saved == id,
            "The engine disk changed. Restore the original disk before starting."
        );
    } else {
        crate::project::atomic(&record, id.as_bytes())?;
    }
    Ok(())
}

// After an abrupt shutdown Unix socket files can outlive their listener.
// Only the manager holding the service lock calls this, before recovery or
// while it holds the pool's engine, so it can never race its own boot.
// A live dmx daemon holds daemon.lock for its lifetime. Any doubt about
// ownership, the original disk or either endpoint leaves both paths alone.
pub(crate) fn recover_sockets(root: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let engine = root.join("engine");
    if !root.join("engine-disk").try_exists()? || !Machine::active(&engine)? {
        return Ok(());
    }
    let dir = engine.metadata()?;
    ensure!(dir.is_dir() && dir.uid() == unsafe { libc::geteuid() } && dir.mode() & 0o077 == 0);
    let lock = fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(engine.join("daemon.lock"))?;
    let meta = lock.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.uid() == dir.uid() && meta.mode() & 0o077 == 0
    );
    if lock.try_lock().is_err() {
        return Ok(());
    }
    let result = clear_orphans(root, &engine, dir.uid());
    // Forked children can briefly retain an open descriptor until exec.
    // Release the lock explicitly before the manager tries to boot dmx.
    lock.unlock()?;
    result
}

fn clear_orphans(root: &Path, engine: &Path, uid: u32) -> Result<()> {
    use std::os::unix::{fs::FileTypeExt, net::UnixStream};
    check_disk(root, false)?;
    Machine::check_storage(engine)?;
    let mut stale = Vec::new();
    for name in ["dmx.sock", "docker.sock"] {
        let path = engine.join(name);
        let m = match path.symlink_metadata() {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        ensure!(m.file_type().is_socket() && m.uid() == uid && m.nlink() == 1);
        ensure!(
            UnixStream::connect(&path)
                .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused)
        );
        stale.push((path, m.ino()));
    }
    for (path, ino) in stale {
        ensure!(path.symlink_metadata()?.ino() == ino);
        fs::remove_file(path)?;
    }
    Ok(())
}

fn disk(engine: &Path) -> Result<String> {
    let read = |name: &str| -> Result<String> {
        let path = engine.join(name);
        ensure!(private(&path)?.len() < 65536);
        Ok(hash(fs::read(path)?))
    };
    let image = private(&engine.join("data.img"))?;
    let (ino, created) = identity(engine, &image)?;
    Ok(hash(serde_json::to_vec(&(
        ino,
        image.len(),
        created,
        read("guest/manifest.json")?,
        read("config.json")?,
    ))?))
}

// For a stopped shared service, the CPU count, memory ceiling and disk size can
// legitimately change. Keep the full configuration proof for crash recovery.
fn provider_disk(engine: &Path) -> Result<String> {
    Machine::check_storage(engine)?;
    let image = private(&engine.join("data.img"))?;
    let (ino, created) = identity(engine, &image)?;
    let guest = engine.join("guest/manifest.json");
    ensure!(private(&guest)?.len() < 65536);
    let config = engine.join("config.json");
    ensure!(private(&config)?.len() < 4096);
    let mut settings: Value = serde_json::from_slice(&fs::read(config)?)?;
    let object = settings
        .as_object_mut()
        .context("Invalid VM configuration")?;
    object.remove("cpus");
    object.remove("memory");
    object.insert(
        "disk_size".into(),
        format!("{}G", cradle_engine::machine::FIRST_DISK_GIB).into(),
    );
    Ok(hash(serde_json::to_vec(&(
        ino,
        IDENTITY_BYTES,
        created,
        hash(fs::read(guest)?),
        settings,
    ))?))
}

// Older dmx releases bound servers to the whole configuration. Upgrade
// that proof only while it still matches, before a cold resize rewrites it.
pub(super) fn prepare_resize(root: &Path, cpus: u64, memory: u64) -> Result<()> {
    let engine = root.join("engine");
    if !engine.join("data.img").try_exists()?
        || (Machine::configured_cpus(&engine)? == cpus
            && Machine::configured_memory(&engine)? == memory
            && !Machine::disk_will_grow(&engine)?)
    {
        return Ok(());
    }
    let old = disk(&engine)?;
    for (key, mut machine) in crate::offers::Directory::read(root)?.services(root)? {
        if let Some(server) = &mut machine.server
            && server.disk == old
        {
            server.disk = provider_disk(&engine)?;
            machine.save(root, &key)?;
        }
    }
    Ok(())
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
            disk(&root.join("engine"))? == self.disk
                || provider_disk(&root.join("engine"))? == self.disk,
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
    /// Remove the sockets of an engine that ended without cleaning up. A boot
    /// or shutdown holds the engine, and a live one is always left alone.
    pub(crate) fn clear_dead_engine(&self) {
        if let Ok(_engine) = self.inner.try_lock()
            && let Err(error) = recover_sockets(self.root())
        {
            eprintln!("Could not clear the sockets of a stopped engine: {error:#}");
        }
    }
    /// Without this, an engine whose drive was unplugged would live on without
    /// its disk, and pass for one that may still be using it.
    pub(crate) fn end_detached_engine(&self) {
        if let Ok(guard) = self.inner.try_lock()
            && let Some(pid) = guard.as_ref().and_then(|runtime| runtime.vm.daemon())
            && crate::storage::detached(self.root())
            && let Err(error) = Machine::end_detached(pid, &self.root().join("cache"))
        {
            eprintln!("Could not end an engine without its disk: {error:#}");
        }
    }
    pub(crate) fn lost_vm(&self, pid: Option<u32>) -> bool {
        let Ok(guard) = self.inner.try_lock() else {
            return false;
        };
        // A failed shutdown keeps the binding but no longer holds the engine.
        // An idle engine has neither a binding nor a retained service.
        let pid = pid.or_else(|| {
            let rt = guard.as_ref()?;
            if rt.grace.providers.is_empty() {
                rt.vm.daemon()
            } else {
                Some(rt.grace.pid)
            }
        });
        pid.is_some_and(|pid| Binding::stopped(&self.root().join("engine"), pid))
    }

    pub(super) async fn resume(
        &self,
        entries: &[(&Project, &Binding)],
        pending: &[(&Project, &Pending)],
        grace: &mut grace::Grace,
    ) -> Result<Machine> {
        let root = self.root();
        let storage = root.join("engine");
        // An unfinished start has no proof of its own. It still needs the disk
        // that every start checks, and below, the engine that it recorded.
        check_disk(root, false)?;
        let saved = disk(&storage)?;
        let (pid, engine) = last_engine(entries, pending, grace).context("Engines differ")?;
        let engine = engine.to_owned();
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
            grace
                .proof
                .as_ref()
                .context("Missing provider proof")?
                .merge(&saved, grace.endpoints(), &mut all)?;
        }
        ensure!((!all.is_empty() || !pending.is_empty()) && Binding::stopped(&storage, pid));
        let vm = Machine::resume(&self.cache, storage.clone()).await?;
        ensure!(
            disk(&storage)? == saved && engine_id(&vm).await? == engine,
            "Unexpected recovered VM"
        );
        let ids = all.keys().cloned().collect::<BTreeSet<_>>();
        vm.discard_unstarted(&ids).await?;
        // Undo unfinished starts while everything is still stopped. The checks
        // below then see only what the environments and shared services own.
        if !pending.is_empty() {
            let retained = grace.identities();
            provision::rollback(root, &vm, true, pending, entries, &ids, &retained).await?;
        }
        // Everything is stopped here, so a sleeping container looks like one
        // of ours. Only containers that nobody marked as kept are unexpected.
        // The next check proves that each recorded container still exists.
        ensure!(
            vm.awake().await?.iter().all(|id| ids.contains(id)),
            "Unexpected VM inventory"
        );
        if ids.is_empty() {
            return Ok(vm);
        }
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

/// The one engine that every record names. Records of different engines are
/// ambiguous, so they never lead to a boot.
pub(super) fn last_engine<'a>(
    entries: &'a [(&Project, &Binding)],
    pending: &'a [(&Project, &Pending)],
    grace: &'a grace::Grace,
) -> Option<(u32, &'a str)> {
    let retained = (!grace.providers.is_empty()).then_some((grace.pid, grace.engine.as_str()));
    let mut all = entries
        .iter()
        .map(|(_, b)| (b.pid, b.engine.as_str()))
        .chain(pending.iter().map(|(_, p)| (p.process(), p.engine())))
        .chain(retained);
    let first = all.next()?;
    all.all(|next| next == first).then_some(first)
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

    // Sparse, as dmx creates it.
    fn full_size(image: &Path) -> Result<()> {
        Ok(fs::File::options()
            .write(true)
            .open(image)?
            .set_len(IDENTITY_BYTES)?)
    }

    #[test]
    fn only_orphaned_sockets_of_the_original_engine_can_be_removed() -> Result<()> {
        use std::os::unix::net::UnixListener;
        let temp = tempfile::tempdir_in("/private/tmp")?;
        let root = temp.path();
        let engine = root.join("engine");
        crate::project::private_dir(&engine)?;
        crate::project::atomic(&engine.join("data.img"), b"disk")?;
        crate::project::atomic(
            &engine.join("config.json"),
            br#"{"cpus":2,"memory":"4096M","disk_size":"64G","idle_timeout":1200,"shares":[]}"#,
        )?;
        crate::project::atomic(&engine.join("daemon.lock"), b"")?;
        let lock = fs::File::open(engine.join("daemon.lock"))?;
        let control = engine.join("dmx.sock");
        let docker = engine.join("docker.sock");
        drop(UnixListener::bind(&control)?);
        let live = UnixListener::bind(&docker)?;
        full_size(&engine.join("data.img"))?;
        check_disk(root, true)?;
        assert!(recover_sockets(root).is_err());
        assert!(control.exists() && docker.exists());
        drop(live);
        // Other tests spawn processes concurrently. A fork can hold
        // a copy of a listener until exec even after we close our handle.
        for path in [&control, &docker] {
            let mut attempts = 0;
            loop {
                match std::os::unix::net::UnixStream::connect(path) {
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => break,
                    Err(e) => return Err(e.into()),
                    Ok(_) => {
                        attempts += 1;
                        ensure!(attempts < 50, "Fixture listener is still open");
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                }
            }
        }
        lock.try_lock()?;
        recover_sockets(root)?;
        assert!(control.exists() && docker.exists());
        lock.unlock()?;
        // The same leftovers must not outlive a running manager's next check.
        let pool = Pool::new(root);
        let pid = {
            let mut process = std::process::Command::new("/usr/bin/true").spawn()?;
            process.wait()?;
            process.id()
        };
        assert!(!pool.lost_vm(Some(pid)));
        let booting = pool.inner.try_lock()?;
        pool.clear_dead_engine();
        assert!(control.exists() && docker.exists());
        drop(booting);
        pool.clear_dead_engine();
        assert!(!control.exists() && !docker.exists());
        assert!(pool.lost_vm(Some(pid)));
        assert!(!pool.lost_vm(None));
        recover_sockets(root)?;
        fs::write(&docker, b"keep")?;
        symlink(&docker, &control)?;
        assert!(recover_sockets(root).is_err());
        assert!(control.is_symlink());
        assert_eq!(fs::read(docker)?, b"keep");
        Ok(())
    }

    #[test]
    fn unfinished_starts_recover_only_from_one_known_engine() -> Result<()> {
        let project = crate::preview::testing::project("web.localhost");
        let attempt = |pid: u32, engine: &str| -> Result<Pending> {
            Ok(serde_json::from_value(serde_json::json!({
                "pid":pid, "engine":engine, "network":null, "containers":[], "borrowed":{}
            }))?)
        };
        let (a, b) = (attempt(7, "vm")?, attempt(7, "vm")?);
        let (restarted, other) = (attempt(8, "vm")?, attempt(7, "other")?);
        let none = grace::Grace::default();
        assert_eq!(last_engine(&[], &[], &none), None);
        let same = [(&project, &a), (&project, &b)];
        assert_eq!(last_engine(&[], &same, &none), Some((7, "vm")));
        for changed in [&restarted, &other] {
            let mixed = [(&project, &a), (&project, changed)];
            assert_eq!(last_engine(&[], &mixed, &none), None);
        }
        Ok(())
    }

    #[test]
    fn cold_resize_preserves_provider_identity_but_replacement_does_not() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let engine = root.join("engine");
        fs::create_dir_all(engine.join("guest"))?;
        check_disk(root, false)?;
        let image = engine.join("data.img");
        let config = engine.join("config.json");
        crate::project::atomic(&image, b"disk")?;
        full_size(&image)?;
        crate::project::atomic(&engine.join("guest/manifest.json"), b"guest")?;
        let mut settings = serde_json::json!({"cpus":2,"memory":"4096M","disk_size":"64G","idle_timeout":1200,"shares":[]});
        crate::project::atomic(&config, &serde_json::to_vec(&settings)?)?;
        check_disk(root, true)?;
        let first = provider_disk(&engine)?;
        let recovery = disk(&engine)?;
        settings["cpus"] = 3.into();
        settings["memory"] = "5120M".into();
        fs::write(&config, serde_json::to_vec(&settings)?)?;
        assert_ne!(disk(&engine)?, recovery);
        assert_eq!(provider_disk(&engine)?, first);
        check_disk(root, false)?;
        // Growing it in place changes the size, but not which disk it is.
        settings["disk_size"] = "256G".into();
        fs::write(&config, serde_json::to_vec(&settings)?)?;
        let file = fs::File::options().write(true).open(&image)?;
        file.set_len(256 << 30)?;
        assert_eq!(provider_disk(&engine)?, first);
        check_disk(root, true)?;
        file.set_len(1 << 30)?;
        assert!(check_disk(root, false).is_err());
        file.set_len(256 << 30)?;
        settings["shares"] = serde_json::json!(["/Users"]);
        fs::write(&config, serde_json::to_vec(&settings)?)?;
        assert!(provider_disk(&engine).is_err());
        settings["shares"] = serde_json::json!([]);
        fs::write(&config, serde_json::to_vec(&settings)?)?;
        fs::rename(&image, root.join("original"))?;
        assert!(check_disk(root, false).is_err());
        crate::project::atomic(&image, b"disk")?;
        assert!(check_disk(root, false).is_err());
        assert_ne!(provider_disk(&engine)?, first);
        fs::rename(root.join("original"), image)?;
        check_disk(root, false)?;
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
