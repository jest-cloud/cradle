//! Managed VMs reuse a verified dmx installation. Each launcher still
//! has private temporary tools and an isolated Docker configuration.
mod control;
mod release;
use anyhow::{Context, Result, bail, ensure};
pub use release::{GUEST_ARCHIVE, GUEST_DIGEST, GUEST_RELEASE, file_sha256};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};

const GUEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/fixture.tar"));
/// Memory that a VM with a large limit takes at boot, mostly for file cache.
const CACHED_MIB: u64 = 8192;
const GROW: &str = include_str!("machine/grow.sh");
pub const RELEASE: &str =
    "https://github.com/cothis/dmx/releases/download/v0.5.0/dmx-0.5.0-darwin-arm64.tar.gz";
pub const DIGEST: &str = "4c0a6d590161e1fe626a43534b6415babb649c0018026c13980ebbb4e2058d88";

pub const DEFAULT_MANAGED_MIB: u64 = 7168;
pub const DEFAULT_MANAGED_CPUS: u64 = 5;

/// The default must be a valid request even on a host with fewer than five CPUs.
pub fn default_managed_cpus() -> u64 {
    DEFAULT_MANAGED_CPUS.min(max_managed_cpus())
}

pub fn max_managed_cpus() -> u64 {
    std::thread::available_parallelism()
        .map(|count| count.get() as u64)
        .unwrap_or(DEFAULT_MANAGED_CPUS)
}

/// The most that images, volumes and the build cache may use together. The file
/// takes only the space that they need, and an older, smaller one grows.
/// The most the engine's disk can hold. The file on the Mac is sparse, so it
/// takes only what is stored. dmx grows a smaller disk in place when it boots.
pub const DISK_GIB: u64 = 256;
/// The size that every engine had before.
pub const FIRST_DISK_GIB: u64 = 64;
pub const MIN_MANAGED_MIB: u64 = 4096;

/// Leave a quarter of the Mac's memory to macOS. The VM's limit is a ceiling
/// that it grows towards, so every Mac may choose at least 16 GiB.
pub fn max_managed_mib() -> u64 {
    let (pages, size) = unsafe {
        (
            libc::sysconf(libc::_SC_PHYS_PAGES),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    let mac = u64::try_from(pages).unwrap_or(0) * u64::try_from(size).unwrap_or(0);
    largest_engine(mac)
}
fn largest_engine(mac: u64) -> u64 {
    ((mac >> 30) * 3 / 4 * 1024).max(16384)
}
const DOCKER: &str = "/opt/homebrew/bin/docker";
const PREFIX: &str = "cradle-pilot";

/// Docker's automatic port allocator only sees other containers in its own VM.
/// Pick on macOS, then verify the actual listener before trusting the mapping.
/// Marks a container that keeps its files while its environment sleeps. The
/// value identifies the exact image and settings it was made from.
pub const KEPT: &str = "cradle.kept";
/// Marks each container that a start creates, before Docker returns its ID.
pub const PROVISION: &str = "cradle.provision";

pub fn publication(guest: u16) -> Result<String> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    Ok(format!("{}:{guest}", listener.local_addr()?))
}

pub fn owns_forward(pid: u32, port: u16) -> Result<bool> {
    let expected = format!("127.0.0.1:{port}");
    let output = Command::new("/usr/sbin/lsof")
        .args([
            "-nP",
            "-a",
            "-p",
            &pid.to_string(),
            &format!("-iTCP@{expected}"),
            "-sTCP:LISTEN",
            "-Fn",
        ])
        .output()?;
    Ok(output.status.success()
        && String::from_utf8(output.stdout)?
            .lines()
            .any(|line| line.strip_prefix('n') == Some(&expected)))
}

#[derive(Debug)]
pub struct Machine {
    dir: Option<TempDir>,
    storage: Option<PathBuf>,
    docker: PathBuf,
    dmx: PathBuf,
    pub volume: std::sync::Mutex<Option<u32>>,
    pid: Option<u32>,
    started: bool,
}
async fn follow(
    stream: impl tokio::io::AsyncRead + Unpin,
    line: &(dyn Fn(&str) + Send + Sync),
) -> std::io::Result<Vec<u8>> {
    use tokio::io::AsyncBufReadExt;
    let mut reader = tokio::io::BufReader::new(stream);
    let mut all = Vec::new();
    loop {
        let start = all.len();
        if reader.read_until(b'\n', &mut all).await? == 0 {
            return Ok(all);
        }
        line(String::from_utf8_lossy(&all[start..]).trim_end());
    }
}
fn checked(out: std::process::Output, name: &str) -> Result<String> {
    if !out.status.success() {
        // The reason comes last, for example after a long build.
        let text = String::from_utf8_lossy(&out.stderr);
        let text = text.trim();
        let skip = text.chars().count().saturating_sub(4000);
        bail!(
            "{name} failed. {}",
            text.chars().skip(skip).collect::<String>()
        );
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}
// Use the desktop-approved fallback only under this manager's private cache.
// Reverify it on every launch, before any Docker command is executed.
pub const CLI_DIGEST: &str = "74bec5c5e71593fdd44ca3ba4679d6043b3429118ff1096f75223aaf62ed6449";
pub fn system_docker() -> Option<PathBuf> {
    [DOCKER, "/usr/local/bin/docker"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}
fn docker_cli(storage: Option<&Path>) -> Result<PathBuf> {
    if let Some(cli) = system_docker() {
        return Ok(cli);
    }
    let cli = storage
        .and_then(Path::parent)
        .context("Install Docker CLI for VM tests.")?
        .join("cache/docker");
    ensure!(cli.symlink_metadata()?.is_file());
    let digest = checked(
        Command::new("/usr/bin/shasum")
            .env_clear()
            .args(["-a", "256"])
            .arg(&cli)
            .output()?,
        "Docker checksum",
    )?;
    ensure!(
        digest.split_whitespace().next() == Some(CLI_DIGEST),
        "Verify Docker CLI in Settings."
    );
    Ok(cli)
}
impl Machine {
    pub async fn published_port(&self, container: &str, guest: u16) -> Result<u16> {
        let addr = self
            .engine(&["port", container, &guest.to_string()])
            .await?;
        let port = addr
            .strip_prefix("127.0.0.1:")
            .context("Expected a single loopback mapping")?
            .parse()?;
        let pid = self.pid.context("Missing dmx daemon")?;
        ensure!(Self::pid(&self.storage())? == pid, "dmx daemon changed");
        for _ in 0..25 {
            if tokio::task::spawn_blocking(move || owns_forward(pid, port)).await?? {
                return Ok(port);
            }
            sleep(Duration::from_millis(120)).await;
        }
        bail!("This VM could not claim its loopback port")
    }

    fn base(&self) -> &Path {
        self.dir.as_ref().unwrap().path()
    }
    fn storage(&self) -> PathBuf {
        self.storage
            .clone()
            .unwrap_or_else(|| self.base().join("vm"))
    }
    fn command(&self, exe: &Path) -> Command {
        let root = self.base();
        let mut command = Command::new(exe);
        command
            .current_dir(root)
            .env_clear()
            .env("HOME", root.join("home"))
            .env("TMPDIR", root.join("tmp"))
            .env("COPYFILE_DISABLE", "1")
            .env("DOCKER_CONFIG", root.join("docker"))
            .env("DMX_HOME", self.storage())
            .env(
                "DOCKER_HOST",
                format!("unix://{}/docker.sock", self.storage().display()),
            )
            .env(
                "PATH",
                "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
            );
        command
    }
    fn run(&self, exe: &str, args: &[&str]) -> Result<String> {
        checked(
            self.command(Path::new(exe))
                .args(args)
                .output()
                .with_context(|| format!("starting {exe}"))?,
            exe,
        )
    }
    pub fn sampler_command(&self, quick: bool) -> Result<tokio::process::Command> {
        let mut c = tokio::process::Command::from(self.command(&std::env::current_exe()?));
        c.arg(if quick { "--sample-smoke" } else { "--sample" });
        Ok(c)
    }
    /// Bound both streams from untrusted applications. The caller redacts
    /// this data before exposing it to the dashboard.
    pub async fn recent_output(&self, id: &str) -> Result<Vec<u8>> {
        self.last_output(id, "12").await
    }
    pub async fn last_output(&self, id: &str, lines: &str) -> Result<Vec<u8>> {
        use std::process::Stdio;
        use tokio::io::AsyncReadExt;
        let mut cmd = tokio::process::Command::from(self.command(&self.docker));
        let mut child = cmd
            .kill_on_drop(true)
            .args(["logs", "--tail", lines, id])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdout = child.stdout.take().unwrap().take(8192);
        let mut stderr = child.stderr.take().unwrap().take(8192);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        timeout(Duration::from_secs(2), async {
            tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))
        })
        .await??;
        if out.len() == 8192 || err.len() == 8192 {
            child.kill().await?;
        } else {
            ensure!(
                timeout(Duration::from_secs(2), child.wait())
                    .await??
                    .success()
            );
        }
        out.push(b'\n');
        if !err.is_empty() {
            out.extend(err);
        }
        Ok(out)
    }
    /// Let this VM's Docker CLI find the program that talks to BuildKit.
    pub fn add_builder(&self, buildx: &Path) -> Result<()> {
        let folder = self.base().join("docker/cli-plugins");
        std::fs::create_dir_all(&folder)?;
        let link = folder.join("docker-buildx");
        if std::fs::read_link(&link).ok().as_deref() != Some(buildx) {
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(buildx, link)?;
        }
        Ok(())
    }
    pub async fn engine(&self, args: &[&str]) -> Result<String> {
        self.engine_timeout(args, 25).await
    }
    pub async fn engine_timeout(&self, args: &[&str], seconds: u64) -> Result<String> {
        let mut cmd = tokio::process::Command::from(self.command(&self.docker));
        let out = timeout(
            Duration::from_secs(seconds),
            cmd.kill_on_drop(true).args(args).output(),
        )
        .await
        .context("private engine timed out")??;
        checked(out, "Docker CLI")
    }
    /// The same, passing on each line as soon as the command prints it.
    pub async fn engine_lines(
        &self,
        args: &[&str],
        seconds: u64,
        line: &(dyn Fn(&str) + Send + Sync),
    ) -> Result<String> {
        use std::process::Stdio;
        let mut child = tokio::process::Command::from(self.command(&self.docker))
            .kill_on_drop(true)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = follow(child.stdout.take().unwrap(), line);
        let stderr = follow(child.stderr.take().unwrap(), line);
        let (stdout, stderr, status) = timeout(Duration::from_secs(seconds), async {
            tokio::try_join!(stdout, stderr, child.wait())
        })
        .await
        .context("private engine timed out")??;
        checked(
            std::process::Output {
                status,
                stdout,
                stderr,
            },
            "Docker CLI",
        )
    }
    /// Detect the previous engine before the new helper can take over its
    /// socket, change the journal or present an empty replacement engine.
    pub fn lighter_storage(home: &Path) -> Result<bool> {
        for name in ["rootfs.ext4.from", "lighter.pid"] {
            match home.join(name).symlink_metadata() {
                Ok(_) => return Ok(true),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        let config = home.join("config.json");
        if config
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() < 65536)
            && let Ok(settings) =
                serde_json::from_slice::<serde_json::Value>(&std::fs::read(config)?)
        {
            return Ok(
                settings.get("memory_mib").is_some() || settings["resources"] == "cooperative"
            );
        }
        Ok(false)
    }

    /// Never hand dmx an old backend's disk or a redirected data file.
    pub fn check_storage(home: &Path) -> Result<()> {
        let incompatible =
            "Incompatible engine disk. Restore the original Cradle version and its data together.";
        ensure!(!Self::lighter_storage(home)?, "{incompatible}");
        let configured = home.join("config.json").try_exists()?;
        match home.join("data.img").symlink_metadata() {
            Ok(meta) => ensure!(configured && meta.is_file(), "{incompatible}"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        if configured {
            Self::configured_memory(home)?;
        }
        Ok(())
    }

    fn configure(&self, resources: Option<(u64, u64)>) -> Result<()> {
        use std::io::Write;
        let home = self.storage();
        Self::check_storage(&home)?;
        let path = home.join("config.json");
        let exists = path.try_exists()?;
        if let Some((memory, cpus)) = resources {
            ensure!(!Self::active(&home)?, "Managed VM already active");
            let disk = if self.storage.is_some() { DISK_GIB } else { 8 };
            let config = serde_json::json!({
                "cpus":cpus, "memory":format!("{memory}M"), "disk_size":format!("{disk}G"),
                "idle_timeout":1200, "shares":[]
            });
            if !exists || Self::config(&home)? != config {
                let mut temp = tempfile::NamedTempFile::new_in(&home)?;
                temp.write_all(&serde_json::to_vec(&config)?)?;
                temp.persist(&path)?;
            }
            ensure!(
                Self::configured_memory(&home)? == memory && Self::configured_cpus(&home)? == cpus
            );
        } else {
            ensure!(exists, "Missing dmx configuration");
        }
        self.prepare_guest(resources.is_some())
    }

    async fn start_vm(&mut self) -> Result<()> {
        use std::os::unix::process::CommandExt;
        let mut cmd = self.command(&self.dmx);
        // SAFETY: umask is async-signal-safe and affects only the child.
        unsafe {
            cmd.pre_exec(|| {
                libc::umask(0o077);
                Ok(())
            });
        }
        let mut cmd = tokio::process::Command::from(cmd);
        let output = timeout(
            Duration::from_secs(65),
            cmd.kill_on_drop(true).args(["start", "--json"]).output(),
        )
        .await
        .context("dmx startup timed out")??;
        checked(output, "dmx")?;
        self.check_daemon(true)?;
        // The guest agent can answer before dockerd accepts connections.
        timeout(Duration::from_secs(30), async {
            loop {
                if self
                    .engine(&["info", "--format", "{{.ID}}"])
                    .await
                    .is_ok_and(|id| !id.is_empty())
                {
                    break;
                }
                sleep(Duration::from_millis(150)).await;
            }
        })
        .await
        .context("Docker did not start in the private dmx VM")?;
        // Without this the stack is slow, not broken.
        if let Err(error) = self.keep_cache().await {
            eprintln!("The VM may reread files from disk: {error:#}");
        }
        Ok(())
    }

    /// dmx boots a new engine for any command that finds none. Never let that
    /// hide the loss of ours, whose containers would all be stopped.
    fn guest_command(&self) -> Result<tokio::process::Command> {
        let pid = self.pid.context("Missing dmx daemon")?;
        ensure!(Self::pid(&self.storage())? == pid, "dmx daemon changed");
        Ok(tokio::process::Command::from(self.command(&self.dmx)))
    }

    /// Let Linux use most of the VM's memory limit for file cache.
    async fn keep_cache(&self) -> Result<()> {
        let most = Self::configured_memory(&self.storage())? * 3 / 4;
        let first = most.min(CACHED_MIB);
        // It stays in the VM and ends with it.
        let detach = r#"setsid sh -c "$1" grow "$2" "$3" </dev/null >/dev/null 2>&1 &"#;
        let mut cmd = self.guest_command()?;
        let output = timeout(
            Duration::from_secs(10),
            cmd.kill_on_drop(true)
                .args(["exec", "--", "sh", "-c", detach, "sh", GROW])
                .args([first.to_string(), most.to_string()])
                .output(),
        )
        .await
        .context("The VM did not answer")??;
        checked(output, "dmx exec").map(drop)
    }

    async fn prepare(&mut self, lab: bool, resources: Option<(u64, u64)>) -> Result<()> {
        if resources.is_none() {
            if Self::active(&self.storage())? {
                self.check_daemon(false)?;
            }
            return Ok(());
        }
        self.start_vm().await?;
        // Nothing is starting yet, so no record can name one of these.
        self.discard_unstarted(&BTreeSet::new()).await?;
        ensure!(self.awake().await?.is_empty(), "Engine was not empty");
        if !lab {
            return Ok(());
        }
        std::fs::write(self.base().join("guest.tar"), GUEST)?;
        self.engine(&[
            "import",
            "--platform",
            "linux/arm64",
            "guest.tar",
            "cradle-build:local",
        ])
        .await?;
        for index in 0..3 {
            self.engine(&["network", "create", &format!("{PREFIX}-{index}")])
                .await?;
        }
        Ok(())
    }
    pub async fn boot(cached: Option<&Path>) -> Result<Self> {
        ensure!(
            GUEST.len() >= 1024,
            "The Linux fixture is missing. Use the packaged Cradle Build app."
        );
        Self::launch(cached, None, true, None, Some((4096, 3))).await
    }
    /// Production source is never mounted. The caller supplies a filtered snapshot.
    pub async fn project(cached: Option<&Path>) -> Result<Self> {
        Self::launch(cached, None, false, None, Some((4096, 3))).await
    }
    /// The runtime retains locked images and project-scoped volumes on disk.
    /// dmx and the temporary tools still exit after the last consumer sleeps.
    pub async fn managed(cached: Option<&Path>, storage: PathBuf) -> Result<Self> {
        Self::managed_with_memory(cached, storage, DEFAULT_MANAGED_MIB).await
    }
    pub fn active(storage: &Path) -> Result<bool> {
        Ok(storage.join("docker.sock").try_exists()? || storage.join("dmx.sock").try_exists()?)
    }
    fn config(storage: &Path) -> Result<serde_json::Value> {
        let path = storage.join("config.json");
        let meta = path.symlink_metadata()?;
        ensure!(
            meta.is_file() && meta.len() < 4096,
            "Invalid dmx configuration"
        );
        let config: serde_json::Value = serde_json::from_slice(&std::fs::read(path)?)?;
        // Only accept the exact private configuration Cradle writes. dmx
        // otherwise defaults to sharing host directories and supports URL overrides.
        ensure!(
            config.as_object().is_some_and(|values| values.len() == 5)
                && config["shares"] == serde_json::json!([])
                && config["idle_timeout"] == 1200
                && matches!(config["disk_size"].as_str(), Some("256G" | "64G" | "8G"))
                && config["cpus"].as_u64().is_some_and(|n| n > 0)
                && config["memory"].is_string(),
            "Unsafe or incompatible VM settings. Use a new Cradle manager for dmx."
        );
        Ok(config)
    }
    /// Whether the next managed boot gives this engine a larger disk.
    pub fn disk_will_grow(storage: &Path) -> Result<bool> {
        Ok(Self::config(storage)?["disk_size"] != format!("{DISK_GIB}G"))
    }
    /// The space left for images and volumes: in the VM's disk, or on the Mac
    /// if that has less.
    pub async fn free_mib(&self) -> Result<u64> {
        let mut cmd = self.guest_command()?;
        let output = timeout(
            Duration::from_secs(10),
            cmd.kill_on_drop(true)
                .args(["exec", "--", "df", "-Pk", "/var/lib/docker"])
                .output(),
        )
        .await
        .context("The VM did not answer")??;
        let inside = free_kib(&checked(output, "dmx exec")?).context("Unreadable disk size")?;
        Ok((inside / 1024).min(mac_free_mib(&self.storage())?))
    }
    pub fn configured_cpus(storage: &Path) -> Result<u64> {
        Self::config(storage)?["cpus"]
            .as_u64()
            .context("Missing VM CPU count")
    }
    pub fn configured_memory(storage: &Path) -> Result<u64> {
        let config = Self::config(storage)?;
        let mib = config["memory"]
            .as_str()
            .and_then(|s| s.strip_suffix('M'))
            .and_then(|n| n.parse().ok())
            .context("Missing VM memory ceiling")?;
        ensure!(
            (MIN_MANAGED_MIB..=max_managed_mib()).contains(&mib),
            "Invalid dmx memory ceiling"
        );
        Ok(mib)
    }
    pub async fn managed_with_memory(
        cached: Option<&Path>,
        storage: PathBuf,
        memory_mib: u64,
    ) -> Result<Self> {
        Self::managed_with_resources(cached, storage, memory_mib, default_managed_cpus()).await
    }
    pub async fn managed_with_resources(
        cached: Option<&Path>,
        storage: PathBuf,
        memory_mib: u64,
        cpus: u64,
    ) -> Result<Self> {
        Self::managed_in_cache(cached, storage, memory_mib, cpus, None).await
    }

    /// Setup tests a disposable disk and staged tools against the same
    /// installation that the manager will use after the check succeeds.
    pub async fn managed_in_cache(
        cached: Option<&Path>,
        storage: PathBuf,
        memory_mib: u64,
        cpus: u64,
        install_cache: Option<&Path>,
    ) -> Result<Self> {
        ensure!(
            (1..=max_managed_cpus()).contains(&cpus),
            "Invalid engine CPU count"
        );
        ensure!(
            (MIN_MANAGED_MIB..=max_managed_mib()).contains(&memory_mib),
            "Choose an engine memory limit of {MIN_MANAGED_MIB}–{} MiB.",
            max_managed_mib()
        );
        ensure!(!Self::active(&storage)?, "Managed VM already active");
        Self::launch(
            cached,
            install_cache,
            false,
            Some(storage),
            Some((memory_mib, cpus)),
        )
        .await
    }
    /// Prepare the verified CLI without starting or taking ownership of a VM.
    /// Only the manager can authorize shutdown after checking its complete inventory.
    pub async fn reconnect(cached: Option<&Path>, storage: PathBuf) -> Result<Self> {
        ensure!(storage.join("config.json").is_file() && storage.join("docker.sock").exists());
        Self::launch(cached, None, false, Some(storage), None).await
    }
    /// Boot a known disk for inspection, without changing its configuration or
    /// requiring an empty Docker inventory. Only the manager with a matching
    /// journal may authorize an existing container to run.
    pub async fn resume(cached: &Path, storage: PathBuf) -> Result<Self> {
        ensure!(!Self::active(&storage)? && storage.join("data.img").symlink_metadata()?.is_file());
        let mut vm = Self::launch(Some(cached), None, false, Some(storage), None).await?;
        let dir = vm.storage();
        ensure!(!Self::active(&dir)? && dir.join("data.img").symlink_metadata()?.is_file());
        vm.start_vm().await?;
        Ok(vm)
    }
    /// Every container except those that belong to a sleeping environment.
    pub async fn awake(&self) -> Result<Vec<String>> {
        let format = format!("{{{{.ID}}}} {{{{.State}}}} {{{{.Label \"{KEPT}\"}}}}");
        let list = self
            .engine(&["ps", "-a", "--no-trunc", "--format", &format])
            .await?;
        Ok(list
            .lines()
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                let id = words.next()?;
                let asleep = words.next() == Some("exited") && words.next().is_some();
                (!asleep).then(|| id.to_owned())
            })
            .collect())
    }
    /// Remove containers that a failed start left behind and that never ran.
    /// Docker can finish a create after Cradle stopped waiting for it, so no
    /// record names the result. It would look like a running service. The
    /// caller must rule out a start in progress and pass every ID it knows.
    pub async fn discard_unstarted(&self, known: &BTreeSet<String>) -> Result<()> {
        // A dead container is one whose removal was interrupted.
        let label = format!("label={PROVISION}");
        let list = self
            .engine(&[
                "ps",
                "-a",
                "--no-trunc",
                "--filter",
                &label,
                "--filter",
                "status=created",
                "--filter",
                "status=dead",
                "--format",
                "{{.ID}}",
            ])
            .await?;
        for id in list.lines().filter(|id| !known.contains(*id)) {
            // Without --force this fails if it started in the meantime.
            self.engine(&["container", "rm", id])
                .await
                .context("Could not remove a container that never started")?;
        }
        Ok(())
    }
    /// The process that held this VM when it was last verified.
    pub fn daemon(&self) -> Option<u32> {
        self.pid
    }
    /// End a VM that lost its disk because someone unplugged the drive. It
    /// can't write to that disk again, even after the drive is back. Only this
    /// manager starts the dmx in its private cache.
    pub fn end_detached(pid: u32, cache: &Path) -> Result<()> {
        let running = |pid: i32| -> Option<PathBuf> {
            use std::os::unix::ffi::OsStrExt;
            let mut path = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            // SAFETY: the buffer is as large as the size passed with it.
            let length =
                unsafe { libc::proc_pidpath(pid, path.as_mut_ptr().cast(), path.len() as u32) };
            let length = usize::try_from(length).ok().filter(|n| *n > 0)?;
            Path::new(std::ffi::OsStr::from_bytes(&path[..length]))
                .canonicalize()
                .ok()
        };
        let pid = i32::try_from(pid)?;
        let cache = cache.canonicalize()?;
        // The process ID may already belong to something else.
        let ours = || {
            pid > 1
                && running(pid).is_some_and(|exe| exe.starts_with(&cache) && exe.ends_with("dmx"))
        };
        if ours() {
            // SAFETY: this signals the one process that was just identified.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        for _ in 0..40 {
            if !ours() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        bail!("The engine without a disk did not end")
    }
    pub fn confirm_ownership(&mut self) {
        self.started = true;
    }
    /// Leave a managed VM and its launcher intact when a pending resource
    /// cannot be verified. A later reconnect must establish ownership first.
    pub fn defer_shutdown_to_recovery(&mut self) {
        if self.storage.is_some() {
            self.started = false;
            if let Some(dir) = self.dir.as_mut() {
                dir.disable_cleanup(true);
            }
        }
    }
    async fn launch(
        cached: Option<&Path>,
        install_cache: Option<&Path>,
        lab: bool,
        storage: Option<PathBuf>,
        resources: Option<(u64, u64)>,
    ) -> Result<Self> {
        let docker = docker_cli(storage.as_deref())?;
        let dir = tempfile::Builder::new()
            .prefix("cradle-pilot-")
            .tempdir_in(storage.as_deref().unwrap_or(Path::new("/private/tmp")))?;
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let mut vm = Self {
            dir: Some(dir),
            storage,
            docker,
            dmx: PathBuf::new(),
            pid: None,
            started: false,
            volume: std::sync::Mutex::new(None),
        };
        if vm.storage.is_some() {
            std::fs::write(vm.base().join(".cradle-launcher"), DIGEST)?;
        }
        for folder in ["home", "tmp", "docker", "vm"] {
            std::fs::create_dir(vm.base().join(folder))?;
        }
        // Installation, signature checks and reading the guest image must
        // leave the async workers free to serve requests for other projects.
        let archive = cached.map(Path::to_owned);
        let cache = install_cache.map(Path::to_owned);
        let mut vm = tokio::task::spawn_blocking(move || {
            vm.dmx = vm.release(archive.as_deref(), cache.as_deref())?;
            vm.configure(resources)?;
            anyhow::Ok(vm)
        })
        .await??;
        vm.prepare(lab, resources).await?;
        Ok(vm)
    }
    fn stop_vm(&mut self) -> Result<()> {
        if self.started {
            self.quit()?;
            self.started = false;
            // An abrupt manager exit skips TempDir::drop. Reap only marked
            // launcher directories in this private engine after the VM exits.
            if let Some(storage) = &self.storage
                && !storage.join("dmx.sock").exists()
                && let Ok(entries) = std::fs::read_dir(storage)
            {
                for e in entries.flatten() {
                    let path = e.path();
                    if path != self.base()
                        && e.file_type().is_ok_and(|t| t.is_dir())
                        && e.file_name().to_string_lossy().starts_with("cradle-pilot-")
                        && std::fs::read_to_string(path.join(".cradle-launcher"))
                            .is_ok_and(|s| s == DIGEST)
                    {
                        let _ = std::fs::remove_dir_all(path);
                    }
                }
            }
        }
        Ok(())
    }
    pub fn finish(mut self) -> Result<()> {
        self.stop_vm()?;
        self.dir.take().unwrap().close()?;
        Ok(())
    }
}
impl Drop for Machine {
    fn drop(&mut self) {
        if let Err(e) = self.stop_vm()
            && Self::active(&self.storage()).unwrap_or(true)
        {
            let retained = self.dir.take().unwrap().keep();
            eprintln!("Stop failed. Preserved VM at {}. {e:#}", retained.display());
        }
    }
}
pub struct Container {
    pub machine: Arc<Machine>,
    pub id: String,
    pub marker: u32,
    pub port: u16,
}
impl Container {
    pub async fn create(
        machine: Arc<Machine>,
        key: &str,
        alias: &str,
        networks: &[usize],
        deps: &[String],
        memory: usize,
    ) -> Result<Self> {
        let network = format!("{PREFIX}-{}", networks[0]);
        let private_web = key == "tree/ledger/invoices/web";
        let mem = memory.to_string();
        let mut args = vec![
            "run",
            "-d",
            "--network",
            &network,
            "--network-alias",
            alias,
            "--read-only",
            "--cap-drop",
            "ALL",
            "--security-opt=no-new-privileges",
            "--pids-limit",
            "24",
            "--memory",
            "160m",
            "--label",
            "cradle.build=fixture",
        ];
        let mapping;
        if alias == "web" {
            mapping = publication(8080)?;
            args.extend(["--publish", &mapping]);
        }
        if private_web {
            args.extend(["--mount", "type=volume,source=invoice-data,target=/state"]);
        } else {
            args.extend(["--user", "65534:65534"]);
        }
        args.extend(["cradle-build:local", "/fixture", key, &mem]);
        args.extend(deps.iter().map(String::as_str));
        let id = machine.engine(&args).await?;
        ensure!(
            id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
            "Missing container ID"
        );
        for other in networks.iter().skip(1) {
            machine
                .engine(&[
                    "network",
                    "connect",
                    "--alias",
                    alias,
                    &format!("{PREFIX}-{other}"),
                    &id,
                ])
                .await?;
        }
        let port = if alias == "web" {
            machine.published_port(&id, 8080).await?
        } else {
            0
        };
        for _ in 0..24 {
            let log = machine.engine(&["logs", &id]).await?;
            if let Some(value) = log.lines().find_map(|l| l.strip_prefix("ready ")) {
                let marker = value.parse::<u32>()?;
                if private_web {
                    let mut saved = machine.volume.lock().unwrap();
                    match *saved {
                        Some(first) => ensure!(
                            log.lines().next() == Some(format!("resumed {first}").as_str()),
                            "lost invoice volume"
                        ),
                        None => {
                            ensure!(
                                log.lines().next() == Some(format!("created {marker}").as_str())
                            );
                            *saved = Some(marker);
                        }
                    }
                }
                return Ok(Self {
                    machine,
                    id,
                    marker,
                    port,
                });
            }
            sleep(Duration::from_millis(100)).await;
        }
        bail!("Guest service {key} did not start")
    }
    pub async fn stop(&self) -> Result<()> {
        // Only the lab's in-memory fixtures run here. The named volume is kept
        // across replacement and destroyed with the disposable guest disk.
        let id = self.machine.engine(&["rm", "-f", &self.id]).await?;
        ensure!(id == self.id, "unexpected stop result");
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn managed_boot_rejects_unsafe_sizes_and_active_machines_before_preparation() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().to_path_buf();
        assert!((1..=max_managed_cpus()).contains(&default_managed_cpus()));
        for cpus in [0, max_managed_cpus() + 1] {
            let error = Machine::managed_with_resources(None, storage.clone(), 8192, cpus)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("CPU count"), "{error}");
        }
        for mib in [4095, max_managed_mib() + 1, u64::MAX] {
            let error = Machine::managed_with_memory(None, storage.clone(), mib)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("engine memory limit"), "{error}");
        }
        for marker in ["dmx.sock", "docker.sock"] {
            std::fs::write(storage.join(marker), "")?;
            let error = Machine::managed_with_memory(None, storage.clone(), 8192)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("already active"));
            std::fs::remove_file(storage.join(marker))?;
        }
        assert!(!Machine::active(&storage)?);
        assert_eq!(std::fs::read_dir(storage)?.count(), 0);
        Ok(())
    }

    #[test]
    fn the_largest_engine_leaves_a_quarter_of_the_mac() {
        for (gib, mib) in [
            (8, 16384),
            (16, 16384),
            (32, 24576),
            (36, 27648),
            (64, 49152),
        ] {
            assert_eq!(largest_engine(gib << 30), mib);
        }
    }

    #[test]
    fn read_memory_checks_isolation_before_a_cold_resize_or_reconnect() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.json");
        let mut config = serde_json::json!({
            "cpus":5,"memory":"8192M","shares":[],"disk_size":"64G","idle_timeout":1200
        });
        std::fs::write(&path, config.to_string())?;
        assert_eq!(Machine::configured_memory(dir.path())?, 8192);
        config["shares"] = serde_json::json!(["/Users"]);
        std::fs::write(&path, config.to_string())?;
        assert!(Machine::configured_memory(dir.path()).is_err());
        assert_eq!(std::fs::read_to_string(path)?, config.to_string());
        Ok(())
    }

    #[test]
    fn reads_free_space_and_knows_when_a_disk_grows() -> Result<()> {
        let table = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/vda 65871404 60451344 2048236 97% /var/lib";
        assert_eq!(free_kib(table), Some(2048236));
        assert_eq!(free_kib("df: no such folder"), None);
        let dir = tempfile::tempdir()?;
        assert!(mac_free_mib(dir.path())? > 0);
        for (size, grows) in [("64G", true), ("256G", false)] {
            let config = serde_json::json!({"cpus":5,"memory":"8192M","shares":[],"disk_size":size,"idle_timeout":1200});
            std::fs::write(dir.path().join("config.json"), config.to_string())?;
            assert_eq!(Machine::disk_will_grow(dir.path())?, grows);
        }
        Ok(())
    }

    #[test]
    fn rejects_foreign_disks_and_download_overrides_without_changes() -> Result<()> {
        use std::fs;
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let disk = root.join("data.img");
        let config = root.join("config.json");
        fs::write(&disk, b"keep")?;
        assert!(Machine::check_storage(root).is_err());
        fs::write(
            &config,
            r#"{"resources":"cooperative","shares":[],"memory_mib":7168}"#,
        )?;
        assert!(Machine::check_storage(root).is_err());
        let mut safe = serde_json::json!({"cpus":5,"memory":"7168M","disk_size":"64G","idle_timeout":1200,"shares":[]});
        fs::write(&config, safe.to_string())?;
        Machine::check_storage(root)?;
        fs::write(root.join("rootfs.ext4.from"), "prior runtime")?;
        assert!(Machine::check_storage(root).is_err());
        fs::remove_file(root.join("rootfs.ext4.from"))?;
        safe["release_url"] = "https://example.invalid".into();
        fs::write(&config, safe.to_string())?;
        assert!(Machine::check_storage(root).is_err());
        assert_eq!(fs::read_to_string(config)?, safe.to_string());
        assert_eq!(fs::read_to_string(disk)?, "keep");
        Ok(())
    }

    #[test]
    fn forwarding_respects_mac_listeners_and_owner() -> Result<()> {
        let occupied = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let port = occupied.local_addr()?.port();
        let mapping = publication(8080)?;
        let chosen: std::net::SocketAddr = mapping.strip_suffix(":8080").unwrap().parse()?;
        assert!(chosen.ip().is_loopback());
        assert_ne!(chosen.port(), port);
        assert!(owns_forward(std::process::id(), port)?);
        assert!(!owns_forward(unsafe { libc::getppid() } as u32, port)?);
        Ok(())
    }
}

/// The "Available" column of `df -Pk`.
fn free_kib(table: &str) -> Option<u64> {
    let row = table.lines().find(|line| line.starts_with('/'))?;
    row.split_whitespace().nth(3)?.parse().ok()
}
fn mac_free_mib(folder: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(folder.as_os_str().as_bytes())?;
    // SAFETY: the path ends with NUL and statvfs only fills this zeroed struct.
    let (code, info) = unsafe {
        let mut info: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(path.as_ptr(), &mut info), info)
    };
    ensure!(code == 0, std::io::Error::last_os_error());
    Ok(u64::from(info.f_bavail) * info.f_frsize / (1024 * 1024))
}

#[cfg(test)]
#[tokio::test]
#[ignore = "requires the Linux fixture and a disposable dmx VM"]
async fn desktop_container_lifecycle() -> Result<()> {
    use crate::{docker::Operation, usage::Meter};
    let cache = std::env::var_os("CRADLE_TEST_ARCHIVE").map(PathBuf::from);
    let vm = Machine::boot(cache.as_deref()).await?;
    let net = "env_0123456789abcdef";
    vm.engine(&["network", "create", net]).await?;
    let id = vm
        .engine(&[
            "run",
            "-d",
            "--network",
            net,
            "--name",
            "env_0123456789abcdef-worker",
            "--label",
            "cradle.placement=env_0123456789abcdef-worker",
            "cradle-build:local",
            "/fixture",
            "worker",
            "1",
        ])
        .await?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(vm.storage(), std::fs::Permissions::from_mode(0o700))?;
    let meter = Meter::new(&vm.storage())?;
    for op in [
        Operation::Pause,
        Operation::Resume,
        Operation::Restart,
        Operation::Stop,
        Operation::Start,
        Operation::Stop,
    ] {
        let before = meter.all_containers().await?;
        ensure!(
            before.len() == 1
                && before[0].id == id
                && before[0].exclusive_to(net)
                && op.accepts(&before[0].state)
        );
        op.run(&vm.storage(), &id).await?;
        let after = meter.all_containers().await?;
        println!("{op:?} -> {}", after[0].state);
        ensure!(after[0].id == id && after[0].state == op.expected());
    }
    vm.engine(&["rm", &id]).await?;
    vm.finish()
}
