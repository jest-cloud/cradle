//! Install the immutable release once. The VM disk, socket and Docker
//! configuration never live here. A lab without managed storage stays disposable.
use super::{DIGEST, Machine, RELEASE};
use anyhow::{Context, Result, ensure};
use ring::digest;
use std::{
    fs::{self, File},
    io::Read,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const DIRECTORY: &str = "dmx-0.5.0";
const CLI: &str = "dmx";
const CLI_SHA: &str = "9e88c4454259ebf261b29d3ea5da6c3d4d1a90a19860c364635e6e5a3395b02a";
pub const GUEST_RELEASE: &str =
    "https://github.com/cothis/dmx/releases/download/v0.5.0/dmx-guest-0.5.0.tar.gz";
pub const GUEST_ARCHIVE: &str = "dmx-guest-0.5.0.tar.gz";
pub const GUEST_DIGEST: &str = "11b4b63b58488c3acac15c06e20c2b2fdafb4fd360b52ca6fdd75d8476e0af8f";
// Match the CLI's GuestPin.swift. dmx checks the manifest at boot. Verify
// the kernel, initramfs and Docker image as well before handing it the VM.
const BOOT_FILES: [(&str, &str); 4] = [
    (
        "Image",
        "fa487e1461eac6012fb5c43281b815e36cfea99d4f4ce4ed30498811f7650bf3",
    ),
    (
        "initramfs.gz",
        "d2ce5c3764ecf43f92c5ae1a5dd8be52eb5f52033b641b6c6ce53c5b05bb831e",
    ),
    (
        "docker.img",
        "84589344b5e025fb0a2841a215554ea18861ac26add7e5fb98ce9e67fb03097d",
    ),
    (
        "manifest.json",
        "5d67938b21c137a00b8c8c67c06f434a99c2fce69618ee99d48a8e6115e702a2",
    ),
];

/// Stream the file so checking a cached download or disk image never
/// requires loading the whole file into the manager's memory.
pub fn file_sha256(path: &Path) -> Result<String> {
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "Expected a regular file");
    let mut hash = digest::Context::new(&digest::SHA256);
    let mut buf = vec![0; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex(hash.finish()))
}

fn payload_sha256(path: &Path) -> Result<String> {
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.mode() & 0o022 == 0
            && meta.len() <= 2 * 1024 * 1024 * 1024,
        "Expected a private dmx file"
    );
    file_sha256(path)
}

fn hex(hash: digest::Digest) -> String {
    use std::fmt::Write;
    let mut text = String::with_capacity(hash.as_ref().len() * 2);
    for byte in hash.as_ref() {
        write!(text, "{byte:02x}").unwrap();
    }
    text
}

fn check_directory(dir: &Path) -> Result<()> {
    let meta = dir.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o022 == 0,
        "Expected a private dmx directory"
    );
    Ok(())
}

fn verify_guest(guest: &Path) -> Result<()> {
    check_directory(guest)?;
    for (name, hash) in BOOT_FILES {
        ensure!(
            payload_sha256(&guest.join(name))? == hash,
            "Unexpected dmx guest file: {name}"
        );
    }
    // Cradle owns guest updates. An upstream download receipt could cause
    // dmx to replace the guest on its own at startup.
    ensure!(
        !guest.join("release.json").try_exists()?,
        "Unexpected guest receipt"
    );
    Ok(())
}

impl Machine {
    fn verify_release(&self, root: &Path) -> Result<()> {
        check_directory(root)?;
        let cli = root.join(CLI);
        ensure!(
            cli.symlink_metadata()?.mode() & 0o100 != 0 && payload_sha256(&cli)? == CLI_SHA,
            "Unexpected dmx executable"
        );
        self.run("/usr/bin/codesign", &[
            "--verify", "--deep", "--strict", "-R",
            "=anchor apple generic and identifier \"dmx\" and certificate leaf[subject.OU] = \"V4YA23448U\" and certificate leaf[field.1.2.840.113635.100.6.1.13] exists",
            cli.to_str().context("Invalid runtime path")?,
        ])?;
        verify_guest(&root.join("guest"))
    }

    fn extract(
        &self,
        local: Option<&Path>,
        url: &str,
        digest: &str,
        dest: &Path,
        files: &[&str],
    ) -> Result<()> {
        let archive = self.base().join("release.tar.gz");
        if let Some(local) = local {
            let meta = local
                .symlink_metadata()
                .with_context(|| format!("Missing archive {}", local.display()))?;
            ensure!(meta.is_file() && meta.len() <= 150_000_000);
            fs::copy(local, &archive)?;
        } else {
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
                    url,
                ],
            )?;
        }
        ensure!(
            file_sha256(&archive)? == digest,
            "Unexpected release checksum"
        );
        let mut args = vec![
            "-xzf",
            "release.tar.gz",
            "-C",
            dest.to_str().context("Invalid staging path")?,
        ];
        args.extend_from_slice(files);
        self.run("/usr/bin/tar", &args)?;
        fs::remove_file(archive)?;
        Ok(())
    }

    fn unpack(&self, cached: Option<&Path>, destination: &Path) -> Result<PathBuf> {
        let root = destination.join(DIRECTORY);
        let guest = root.join("guest");
        fs::create_dir_all(&guest)?;
        self.extract(
            cached,
            RELEASE,
            DIGEST,
            &root,
            &[CLI, "LICENSE", "THIRD_PARTY.md"],
        )?;
        let archive = cached.map(|p| p.with_file_name(GUEST_ARCHIVE));
        self.extract(archive.as_deref(), GUEST_RELEASE, GUEST_DIGEST, &guest, &[])?;
        self.verify_release(&root)?;
        Ok(root)
    }

    // dmx looks for its boot files in DMX_HOME/guest. Give each machine
    // private copies once, and never replace a running VM's boot files.
    pub(super) fn prepare_guest(&self, create: bool) -> Result<()> {
        let storage = self.storage();
        let guest = storage.join("guest");
        if guest.try_exists()? || !create {
            return verify_guest(&guest);
        }
        ensure!(
            !storage.join("data.img").try_exists()? && !Self::active(&storage)?,
            "Existing engine disk has no verified dmx guest"
        );
        let src = self
            .dmx
            .parent()
            .context("Missing dmx installation")?
            .join("guest");
        let stage = tempfile::tempdir_in(&storage)?;
        for (name, _) in BOOT_FILES {
            let file = stage.path().join(name);
            fs::copy(src.join(name), &file)?;
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(file, fs::Permissions::from_mode(0o600))?;
        }
        verify_guest(stage.path())?;
        fs::rename(stage.path(), guest)?;
        Ok(())
    }

    pub(super) fn release(
        &self,
        cached: Option<&Path>,
        install_cache: Option<&Path>,
    ) -> Result<PathBuf> {
        let Some(storage) = &self.storage else {
            return Ok(self.unpack(cached, self.base())?.join(CLI));
        };
        let cache = match install_cache {
            Some(cache) => cache.to_owned(),
            None => storage
                .parent()
                .context("Missing engine state")?
                .join("cache"),
        };
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&cache)?;
        check_directory(&cache)?;
        // Setup can run in a separate process while the manager is waking.
        let lock = File::open(&cache)?;
        lock.lock()?;
        let root = cache.join(DIRECTORY);
        let cli = root.join(CLI);
        if self.verify_release(&root).is_ok() {
            return Ok(cli);
        }
        // A preloaded cache may have just the archives. Also use it to repair
        // a damaged installation, without disturbing an active machine.
        let existing = match root.symlink_metadata() {
            Ok(meta) => {
                ensure!(
                    meta.is_dir(),
                    "Unexpected file at the dmx installation path"
                );
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        if existing {
            let engine = match install_cache {
                Some(cache) => cache
                    .parent()
                    .context("Missing runtime state")?
                    .join("engine"),
                None => storage.clone(),
            };
            ensure!(
                !Self::active(&engine)?,
                "Stop the engine before repairing dmx"
            );
        }
        let staging = tempfile::tempdir_in(&cache)?;
        let ready = self.unpack(cached, staging.path())?;
        let previous = staging.path().join("previous");
        if existing {
            fs::rename(&root, &previous)?;
        }
        if let Err(error) = fs::rename(ready, &root) {
            if existing {
                fs::rename(previous, root)?;
            }
            return Err(error.into());
        }
        Ok(cli)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn payload_must_be_a_regular_file_in_the_installation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("image");
        fs::write(&file, b"fixture")?;
        assert_eq!(
            payload_sha256(&file)?,
            hex(digest::digest(&digest::SHA256, b"fixture"))
        );
        let link = dir.path().join("link");
        symlink(&file, &link)?;
        assert!(payload_sha256(&link).is_err());
        fs::hard_link(&file, dir.path().join("hardlink"))?;
        assert!(payload_sha256(&file).is_err());
        let alias = dir.path().join("bin");
        symlink(dir.path(), &alias)?;
        assert!(check_directory(&alias).is_err());
        Ok(())
    }

    #[test]
    fn repair_requires_a_stopped_engine_and_a_verified_archive() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let storage = dir.path().join("engine");
        let cache = dir.path().join("cache");
        let root = cache.join(DIRECTORY);
        fs::create_dir(&storage)?;
        fs::create_dir_all(&root)?;
        let prior = root.join("original");
        fs::write(&prior, "keep")?;
        let archive = cache.join("dmx.tgz");
        fs::write(&archive, "invalid")?;
        // Simulate the disposable readiness VM checking the real cache.
        let vm = Machine {
            dir: Some(tempfile::tempdir_in(dir.path())?),
            storage: Some(dir.path().join("staging/engine")),
            docker: PathBuf::new(),
            dmx: PathBuf::new(),
            pid: None,
            started: false,
            volume: std::sync::Mutex::new(None),
        };
        let check = || {
            vm.release(Some(&archive), Some(&cache))
                .unwrap_err()
                .to_string()
        };
        let live = storage.join("dmx.sock");
        fs::write(&live, "1")?;
        assert!(check().contains("Stop the engine"));
        fs::remove_file(live)?;
        assert!(check().contains("Unexpected release checksum"));
        assert_eq!(fs::read_to_string(prior)?, "keep");
        assert_eq!(fs::read_dir(&cache)?.count(), 2);
        Ok(())
    }
}
