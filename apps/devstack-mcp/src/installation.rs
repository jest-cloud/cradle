//! Only the desktop can request runtime setup. Discover local endpoint names
//! without executing project code, connecting to them or changing Docker config.
use crate::project::{atomic, private_dir};
use anyhow::{Context, Result, ensure};
use cradle_engine::machine::{self, Machine};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};
const DOCKER_ARCHIVE: &str =
    "https://download.docker.com/mac/static/stable/aarch64/docker-28.3.3.tgz";
const DOCKER_DIGEST: &str = "f247a62e69cc94b0c6d686c9d666ecf7645caa167e52e90864a6eb7a2ab08ec7";
// Docker keeps its builder's client separate from the CLI. Projects that only
// use ready-made images never need it, so fetch it with the first build.
const BUILDX: &str =
    "https://github.com/docker/buildx/releases/download/v0.39.1/buildx-v0.39.1.darwin-arm64";
const BUILDX_DIGEST: &str = "7a7f10602f0826d36b046e8db012b4cbfaa4ba56f9d2a5d374fe5bb7ae864fc4";
const MKCERT: &str =
    "https://github.com/FiloSottile/mkcert/releases/download/v1.4.4/mkcert-v1.4.4-darwin-arm64";
pub const MKCERT_DIGEST: &str = "c8af0df44bce04359794dad8ea28d750437411d632748049d08644ffb66a60c6";
pub fn system_mkcert() -> Option<PathBuf> {
    ["/opt/homebrew/bin/mkcert", "/usr/local/bin/mkcert"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}
fn endpoint(file: &Path) -> Option<Value> {
    let md = file.symlink_metadata().ok()?;
    if !md.is_file() || md.len() > 65536 {
        return None;
    }
    let obj: Value = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
    let name = obj["Name"].as_str()?;
    let host = obj["Endpoints"]["docker"]["Host"].as_str()?;
    if !host.starts_with("unix:///") || name.len() > 128 || host.len() > 256 {
        return None;
    }
    Some(json!({"name":name,"address":host}))
}
fn contexts(root: &Path) -> Vec<Value> {
    let mut rows = Vec::new();
    if Path::new("/var/run/docker.sock").exists() {
        rows.push(json!({"name":"default","address":"unix:///var/run/docker.sock"}))
    }
    if let Ok(entries) = fs::read_dir(root.join("contexts/meta")) {
        for item in entries.flatten().take(64) {
            if item.file_type().is_ok_and(|t| t.is_dir())
                && let Some(row) = endpoint(&item.path().join("meta.json"))
            {
                rows.push(row);
            }
        }
    }
    rows
}
pub fn readiness(state: &Path) -> Value {
    let config = std::env::var_os("DOCKER_CONFIG")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|p| Path::new(&p).join(".docker")));
    let engine = state.join("engine/docker.sock");
    let cached = state.join("cache/dmx.tgz").is_file()
        && state.join("cache").join(machine::GUEST_ARCHIVE).is_file();
    let docker = machine::system_docker()
        .or_else(|| Some(state.join("cache/docker")).filter(|path| path.is_file()));
    let last = fs::read_to_string(state.join("runtime-version")).ok();
    json!({"platform":cfg!(all(target_os="macos",target_arch="aarch64")),
      "docker":docker,"mkcert":crate::authority::mkcert(state).ok(),
      "contexts":config.map(|p|contexts(&p)).unwrap_or_default(),"address":format!("unix://{}",engine.display()),
      "lighter_storage":Machine::lighter_storage(&state.join("engine")).unwrap_or(false),
      "runtime_cached":cached, "last_checked":last.filter(|_|cached)})
}
pub fn verify(path: &Path, digest: &str) -> Result<()> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= 150_000_000 && machine::file_sha256(path)? == digest,
        "Unexpected runtime file. Use the original Apple silicon release."
    );
    Ok(())
}
fn download(url: &str, destination: &Path, digest: &str) -> Result<()> {
    let success = Command::new("/usr/bin/curl")
        .env_clear()
        .args([
            "-q",
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "15",
            "--max-time",
            "150",
            "--max-filesize",
            "150000000",
            "--output",
        ])
        .arg(destination)
        .arg(url)
        .status()?;
    ensure!(
        success.success(),
        "Runtime download failed. Check connectivity or select the local archive."
    );
    verify(destination, digest)
}
fn tool(path: &Path, digest: &str) -> Result<()> {
    verify(path, digest)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}
fn stage_tools(from: &Path, cache: &Path, install: bool) -> Result<Vec<&'static str>> {
    let mut staged = vec![];
    if machine::system_docker().is_none() {
        let docker = cache.join("docker");
        let source = from.join("docker");
        if verify(&source, machine::CLI_DIGEST).is_ok() {
            fs::copy(source, &docker)?;
        } else {
            ensure!(install, "Install the Docker CLI from Settings first.");
            let tgz = cache.join("docker.tgz");
            download(DOCKER_ARCHIVE, &tgz, DOCKER_DIGEST)?;
            let extraction = Command::new("/usr/bin/tar")
                .env_clear()
                .arg("-xOzf")
                .arg(tgz)
                .arg("docker/docker")
                .output()?;
            ensure!(
                extraction.status.success(),
                "Unable to read the Docker CLI archive."
            );
            fs::write(&docker, extraction.stdout)?;
        }
        tool(&docker, machine::CLI_DIGEST)?;
        staged.push("docker");
    }
    if system_mkcert().is_none() {
        let mkcert = cache.join("mkcert");
        let source = from.join("mkcert");
        if verify(&source, MKCERT_DIGEST).is_ok() {
            fs::copy(source, &mkcert)?;
        } else {
            ensure!(install, "Install the certificate tool from Settings first.");
            download(MKCERT, &mkcert, MKCERT_DIGEST)?;
        }
        tool(&mkcert, MKCERT_DIGEST)?;
        staged.push("mkcert");
    }
    Ok(staged)
}
/// The verified build client, if this manager already downloaded it.
pub fn saved_builder(state: &Path) -> Option<PathBuf> {
    let file = state.join("cache/docker-buildx");
    verify(&file, BUILDX_DIGEST).is_ok().then_some(file)
}
/// The same, downloaded when it is missing.
pub fn builder(state: &Path) -> Result<PathBuf> {
    if let Some(file) = saved_builder(state) {
        return Ok(file);
    }
    let cache = state.join("cache");
    let file = cache.join("docker-buildx");
    private_dir(&cache)?;
    let staging = tempfile::tempdir_in(&cache)?;
    let new = staging.path().join("docker-buildx");
    download(BUILDX, &new, BUILDX_DIGEST).context("Could not download Docker's build tool")?;
    tool(&new, BUILDX_DIGEST)?;
    fs::rename(new, &file)?;
    Ok(file)
}
pub async fn setup(state: &Path, mode: &str, archive: Option<&Path>) -> Result<Value> {
    ensure!(
        cfg!(all(target_os = "macos", target_arch = "aarch64")),
        "Requires Apple silicon and macOS."
    );
    let hv = Command::new("/usr/sbin/sysctl")
        .env_clear()
        .args(["-n", "kern.hv_support"])
        .output()?;
    ensure!(
        hv.status.success() && hv.stdout.trim_ascii() == b"1",
        "dmx requires hardware virtualization on this Mac."
    );
    Machine::check_storage(&state.join("engine"))?;
    let lock = fs::File::create(state.join("runtime-setup.lock"))?;
    lock.try_lock()
        .context("Another runtime check is in progress.")?;
    let cache = state.join("cache");
    private_dir(&cache)?;
    let staging = tempfile::tempdir_in(state)?;
    let temp = staging.path().join("cache");
    let engine = staging.path().join("engine");
    private_dir(&temp)?;
    private_dir(&engine)?;
    let files = if mode == "check" { &cache } else { &temp };
    let file = files.join("dmx.tgz");
    let guest = files.join(machine::GUEST_ARCHIVE);
    for (path, url, digest) in [
        (&file, machine::RELEASE, machine::DIGEST),
        (&guest, machine::GUEST_RELEASE, machine::GUEST_DIGEST),
    ] {
        match (mode, archive) {
            ("download", None) => download(url, path, digest)?,
            ("local", Some(source)) => {
                let source = if path == &file {
                    source.to_owned()
                } else {
                    source.with_file_name(machine::GUEST_ARCHIVE)
                };
                verify(&source, digest).with_context(|| {
                    format!(
                        "Choose the original dmx release and {} together",
                        machine::GUEST_ARCHIVE
                    )
                })?;
                fs::copy(source, path)?;
                verify(path, digest)?;
            }
            ("check", None) => verify(path, digest)?,
            _ => anyhow::bail!("Choose a supported runtime setup method."),
        }
    }
    let tools = stage_tools(&cache, &temp, mode != "check")?;
    // Managed checks the pinned digest, Apple signatures, guest settings and
    // inventory before returning. Its socket and disk exist only in staging.
    let limits = crate::admission::Limits::read(state)?;
    let vm = Machine::managed_in_cache(
        Some(&file),
        engine,
        limits.engine_mib,
        limits.engine_cpus,
        Some(&cache),
    )
    .await?;
    let version = vm
        .engine(&["version", "--format", "{{.Server.Version}}"])
        .await?;
    vm.finish()?;
    ensure!(
        !version.is_empty()
            && version.len() < 64
            && version
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-+".contains(&c)),
        "No engine version returned."
    );
    if mode != "check" {
        for name in tools {
            fs::rename(temp.join(name), cache.join(name))?;
        }
        fs::rename(guest, cache.join(machine::GUEST_ARCHIVE))?;
        fs::rename(file, cache.join("dmx.tgz"))?;
    }
    atomic(&state.join("runtime-version"), version.as_bytes())?;
    Ok(json!({"ok":true,"version":version}))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_endpoints_only_and_no_embedded_context_data() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("meta.json");
        fs::write(
            &file,
            r#"{"Name":"office","Endpoints":{"docker":{"Host":"ssh://remote"}}}"#,
        )?;
        assert_eq!(endpoint(&file), None);
        fs::write(
            &file,
            r#"{"Name":"local","Endpoints":{"docker":{"Host":"unix:///tmp/demo.sock"}},"secret":"omitted"}"#,
        )?;
        assert_eq!(
            endpoint(&file),
            Some(json!({"name":"local","address":"unix:///tmp/demo.sock"}))
        );
        Ok(())
    }
    #[tokio::test]
    async fn wrong_archive_cannot_replace_active_runtime() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path();
        private_dir(&state.join("cache"))?;
        fs::write(state.join("cache/dmx.tgz"), "original")?;
        let file = state.join("bogus.tgz");
        fs::write(&file, "unapproved")?;
        assert!(setup(state, "local", Some(&file)).await.is_err());
        assert_eq!(fs::read_to_string(state.join("cache/dmx.tgz"))?, "original");
        assert!(!state.join("engine").exists());
        Ok(())
    }
}
