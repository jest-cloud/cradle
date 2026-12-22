//! A disposable instance of Lighter, isolated even from the user's Docker
//! configuration. A fresh VM per container test is intentional for the lab.
use anyhow::{Context, Result, bail, ensure};
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};

const GUEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/fixture.tar"));
pub const RELEASE: &str = "https://github.com/fieldwork-ai/lighter/releases/download/v0.13.11/lighter-0.13.11-arm64.tar.gz";
pub const DIGEST: &str = "8e0113ebd97ee8c8cbdcfd7bc5993a3cf7f4eadd6d683116c35270f4d07bd9ef";
const LIGHTER: &str = "lighter-0.13.11/bin/lighter";
pub const DEFAULT_MANAGED_MIB: u64 = 7168;
pub const DEFAULT_MANAGED_CPUS: u64 = 5;

pub fn max_managed_cpus() -> u64 {
    std::thread::available_parallelism()
        .map(|count| count.get() as u64)
        .unwrap_or(DEFAULT_MANAGED_CPUS)
}

/// The most that images, volumes and the build cache may use together. The file
/// takes only the space that they need, and an older, smaller one grows.
const DISK_GIB: u64 = 64;
pub const MIN_MANAGED_MIB: u64 = 4096;
pub const MAX_MANAGED_MIB: u64 = 16384;
const BUNDLE: &str = "lighter-0.13.11/share/lighter/lighter.app";
const DOCKER: &str = "/opt/homebrew/bin/docker";
const PREFIX: &str = "cradle-pilot";

/// Docker's automatic port allocator only sees other containers in its own VM.
/// Pick on macOS, then verify the actual listener before trusting the mapping.
/// Marks a container that keeps its files while its environment sleeps. The
/// value identifies the exact image and settings it was made from.
pub const KEPT: &str = "cradle.kept";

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
    pub volume: std::sync::Mutex<Option<u32>>,
    started: bool,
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
        let pid = std::fs::read_to_string(self.storage().join("lighter.pid"))?
            .trim()
            .parse()?;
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
            .env("LIGHTER_HOME", self.storage())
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
    fn lighter(&self, args: &[&str]) -> Result<String> {
        use std::os::unix::process::CommandExt;
        let mut command = self.command(&self.base().join(LIGHTER));
        // Scope disk and configuration permissions to the launching child.
        // Engine callers outside the daemon may have a permissive umask.
        // SAFETY: umask is async-signal-safe and touches only the child.
        unsafe {
            command.pre_exec(|| {
                libc::umask(0o077);
                Ok(())
            });
        }
        checked(command.args(args).output()?, "Lighter")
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
    /// Set the VM's clock from the Mac's. It stands still while the Mac sleeps,
    /// which breaks live reload, sign-in tokens and certificates.
    pub async fn set_clock(&self) -> Result<()> {
        let mut cmd = tokio::process::Command::from(self.command(&self.base().join(LIGHTER)));
        let run = cmd.kill_on_drop(true).arg("resync").output();
        let out = timeout(Duration::from_secs(10), run)
            .await
            .context("Setting the clock timed out")??;
        checked(out, "Lighter").map(|_| ())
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
    async fn prepare(
        &mut self,
        cached: Option<&Path>,
        lab: bool,
        resources: Option<(u64, u64)>,
    ) -> Result<()> {
        for folder in ["home", "tmp", "docker", "vm"] {
            std::fs::create_dir(self.base().join(folder))?;
        }
        let archive = self.base().join("release.tar.gz");
        match cached {
            Some(local) => {
                std::fs::copy(local, &archive)?;
            }
            None => {
                self.run(
                    "/usr/bin/curl",
                    &[
                        "-q",
                        "-fsSL",
                        "--proto",
                        "=https",
                        "--proto-redir",
                        "=https",
                        "--max-time",
                        "150",
                        "--connect-timeout",
                        "15",
                        "--max-filesize",
                        "150000000",
                        "--output",
                        "release.tar.gz",
                        RELEASE,
                    ],
                )?;
            }
        }
        let digest = self.run("/usr/bin/shasum", &["-a", "256", "release.tar.gz"])?;
        ensure!(
            digest.split_whitespace().next() == Some(DIGEST),
            "Unexpected release checksum"
        );
        // The signed release includes a mostly empty 2 GiB guest filesystem.
        // Preserve holes in zero-filled regions, including during reconnect
        // when the previous image is still on disk.
        self.run("/usr/bin/tar", &["-xSzf", "release.tar.gz"])?;
        std::fs::remove_file(archive)?;
        for (item, identifier) in [(LIGHTER, "lighter"), (BUNDLE, "dev.lighter.machine")] {
            let policy = format!(
                "=anchor apple generic and identifier \"{identifier}\" and certificate leaf[subject.OU] = \"N7N6BNF95K\" and certificate leaf[field.1.2.840.113635.100.6.1.13] exists"
            );
            self.run(
                "/usr/bin/codesign",
                &["--verify", "--deep", "--strict", "-R", &policy, item],
            )?;
        }
        // Reconnection only verifies the existing configuration. In particular,
        // never rewrite a live VM's memory ceiling or synthesize lost settings.
        let Some((memory_mib, cpus)) = resources else {
            Self::configured_memory(&self.storage())?;
            return Ok(());
        };
        let storage = self.storage();
        let memory = memory_mib.to_string();
        let cpu_count = cpus.to_string();
        let disk = DISK_GIB.to_string();
        if !storage.join("config.json").try_exists()? {
            self.lighter(&[
                "config",
                "--resources",
                "cooperative",
                "--cpus",
                &cpu_count,
                "--memory",
                &memory,
                "--disk",
                if self.storage.is_some() { &disk } else { "8" },
                "--publish",
                "localhost",
                "--gpu",
                "off",
                "--ane",
                "off",
                "--metal",
                "off",
                "--mps",
                "off",
                "--video",
                "off",
                "--unshare",
                "/Users",
                "--unshare",
                "/Volumes",
                "--unshare",
                "/var/folders",
            ])?;
        } else {
            // Lighter persists the configuration alongside the existing disk.
            // Update only these fields, on the next cold boot.
            let mut change = vec!["config"];
            if Self::configured_cpus(&storage)? != cpus {
                change.extend(["--cpus", &cpu_count]);
            }
            if Self::configured_memory(&storage)? != memory_mib {
                change.extend(["--memory", &memory]);
            }
            if Self::configured_disk(&storage)? < DISK_GIB {
                change.extend(["--disk", &disk]);
            }
            if change.len() > 1 {
                ensure!(!Self::active(&storage)?, "Managed VM already active");
                self.lighter(&change)?;
            }
        }
        ensure!(
            Self::configured_memory(&storage)? == memory_mib,
            "Lighter did not apply the requested memory ceiling"
        );
        ensure!(
            Self::configured_cpus(&storage)? == cpus,
            "Lighter did not apply the requested CPU count"
        );
        self.started = true;
        self.lighter(&["start", "--timeout", "65"])?;
        ensure!(
            self.storage().join("docker.sock").exists(),
            "Missing isolated engine socket"
        );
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
        Self::launch(cached, true, None, Some((4096, 3))).await
    }
    /// Production source is never mounted. The caller supplies a filtered snapshot.
    pub async fn project(cached: Option<&Path>) -> Result<Self> {
        Self::launch(cached, false, None, Some((4096, 3))).await
    }
    /// The runtime retains locked images and project-scoped volumes on disk.
    /// Lighter and the temporary tools still exit after the last consumer sleeps.
    pub async fn managed(cached: Option<&Path>, storage: PathBuf) -> Result<Self> {
        Self::managed_with_memory(cached, storage, DEFAULT_MANAGED_MIB).await
    }
    pub fn active(storage: &Path) -> Result<bool> {
        Ok(
            storage.join("docker.sock").try_exists()?
                || storage.join("lighter.pid").try_exists()?,
        )
    }
    fn configured_disk(storage: &Path) -> Result<u64> {
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(storage.join("config.json"))?)?;
        config["disk_gib"].as_u64().context("Missing VM disk size")
    }
    pub fn configured_cpus(storage: &Path) -> Result<u64> {
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(storage.join("config.json"))?)?;
        config["cpus"].as_u64().context("Missing VM CPU count")
    }
    pub fn configured_memory(storage: &Path) -> Result<u64> {
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(storage.join("config.json"))?)?;
        ensure!(
            config["shares"] == serde_json::json!([])
                && config["publish"] == "localhost"
                && config["lan"] == false
                && config["direct"] == false
                && config["resources"] == "cooperative",
            "Unsafe VM settings"
        );
        config["memory_mib"]
            .as_u64()
            .context("Missing VM memory ceiling")
    }
    pub async fn managed_with_memory(
        cached: Option<&Path>,
        storage: PathBuf,
        memory_mib: u64,
    ) -> Result<Self> {
        Self::managed_with_resources(cached, storage, memory_mib, DEFAULT_MANAGED_CPUS).await
    }
    pub async fn managed_with_resources(
        cached: Option<&Path>,
        storage: PathBuf,
        memory_mib: u64,
        cpus: u64,
    ) -> Result<Self> {
        ensure!(
            (1..=max_managed_cpus()).contains(&cpus),
            "Invalid engine CPU count"
        );
        ensure!(
            (MIN_MANAGED_MIB..=MAX_MANAGED_MIB).contains(&memory_mib),
            "Choose an engine memory limit of {MIN_MANAGED_MIB}–{MAX_MANAGED_MIB} MiB."
        );
        ensure!(!Self::active(&storage)?, "Managed VM already active");
        Self::launch(cached, false, Some(storage), Some((memory_mib, cpus))).await
    }
    /// Prepare the verified CLI without starting or taking ownership of a VM.
    /// Only the manager can authorize shutdown after checking its complete inventory.
    pub async fn reconnect(cached: Option<&Path>, storage: PathBuf) -> Result<Self> {
        ensure!(storage.join("config.json").is_file() && storage.join("docker.sock").exists());
        Self::launch(cached, false, Some(storage), None).await
    }
    /// Boot a known disk for inspection, without changing its configuration or
    /// requiring an empty Docker inventory. Only the manager with a matching
    /// journal may authorize an existing container to run.
    pub async fn resume(cached: &Path, storage: PathBuf) -> Result<Self> {
        ensure!(!Self::active(&storage)? && storage.join("data.img").symlink_metadata()?.is_file());
        let mut vm = Self::launch(Some(cached), false, Some(storage), None).await?;
        let dir = vm.storage();
        ensure!(!Self::active(&dir)? && dir.join("data.img").symlink_metadata()?.is_file());
        vm.lighter(&["start", "--timeout", "65"])?;
        vm.started = true;
        ensure!(
            dir.join("docker.sock").exists(),
            "Missing recovered engine socket"
        );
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
            started: false,
            volume: std::sync::Mutex::new(None),
        };
        if vm.storage.is_some() {
            std::fs::write(vm.base().join(".cradle-launcher"), DIGEST)?;
        }
        vm.prepare(cached, lab, resources).await?;
        Ok(vm)
    }
    fn stop_vm(&mut self) -> Result<()> {
        if self.started {
            self.lighter(&["stop"])?;
            self.started = false;
            // An abrupt manager exit skips TempDir::drop. Reap only marked
            // launcher directories in this private engine after the VM exits.
            if let Some(storage) = &self.storage
                && !storage.join("lighter.pid").exists()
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
            && self.storage().join("lighter.pid").exists()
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
        for mib in [4095, 16385, u64::MAX] {
            let error = Machine::managed_with_memory(None, storage.clone(), mib)
                .await
                .unwrap_err();
            assert!(error.to_string().contains("engine memory limit"));
        }
        for marker in ["lighter.pid", "docker.sock"] {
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
    fn read_memory_checks_isolation_before_a_cold_resize_or_reconnect() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.json");
        let mut config = serde_json::json!({
            "resources":"cooperative","memory_mib":8192,
            "shares":[],"publish":"localhost","lan":false,"direct":false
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

#[cfg(test)]
#[tokio::test]
#[ignore = "requires the Linux fixture and a disposable Lighter VM"]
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
