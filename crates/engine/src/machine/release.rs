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

const DIRECTORY: &str = "lighter-0.13.11";
const CLI: &str = "bin/lighter";
const BUNDLE: &str = "share/lighter/lighter.app";
// SHA-256 of Contents/Resources/release.json in the pinned archive. This
// binds the signed bundle and its external guest files to this exact release.
const MANIFEST: &str = "a15169b054ff6f5e7ee56ba1f609f58a1b8b2a0d82a5108d1cbf2528d5449573";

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
        "Expected a private Lighter file"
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
        "Expected a private Lighter directory"
    );
    Ok(())
}

impl Machine {
    fn verify_release(&self, root: &Path) -> Result<()> {
        check_directory(root)?;
        for dir in ["bin", "share", "share/lighter", BUNDLE] {
            check_directory(&root.join(dir))?;
        }
        let contents = root.join(BUNDLE).join("Contents");
        check_directory(&contents)?;
        check_directory(&contents.join("Resources"))?;
        let cli = root.join(CLI).symlink_metadata()?;
        ensure!(
            cli.is_file() && cli.mode() & 0o100 != 0,
            "Invalid Lighter CLI"
        );
        for (item, identifier) in [(CLI, "lighter"), (BUNDLE, "dev.lighter.machine")] {
            let policy = format!(
                "=anchor apple generic and identifier \"{identifier}\" and certificate leaf[subject.OU] = \"N7N6BNF95K\" and certificate leaf[field.1.2.840.113635.100.6.1.13] exists"
            );
            let path = root.join(item);
            self.run(
                "/usr/bin/codesign",
                &[
                    "--verify",
                    "--deep",
                    "--strict",
                    "-R",
                    &policy,
                    path.to_str().context("Invalid runtime path")?,
                ],
            )?;
        }
        let manifest = contents.join("Resources/release.json");
        let meta = manifest.symlink_metadata()?;
        ensure!(meta.is_file() && meta.len() <= 65536);
        let bytes = fs::read(manifest)?;
        ensure!(
            hex(digest::digest(&digest::SHA256, &bytes)) == MANIFEST,
            "Unexpected Lighter manifest"
        );
        let release: serde_json::Value = serde_json::from_slice(&bytes)?;
        for name in [
            CLI,
            "share/lighter/Image",
            "share/lighter/kernel.version",
            "share/lighter/rootfs.ext4",
        ] {
            ensure!(
                release["files"][name] == payload_sha256(&root.join(name))?,
                "Unexpected Lighter file: {name}"
            );
        }
        Ok(())
    }

    fn unpack(&self, cached: Option<&Path>, destination: &Path) -> Result<PathBuf> {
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
        ensure!(
            file_sha256(&archive)? == DIGEST,
            "Unexpected release checksum"
        );
        // The mostly empty 2 GiB guest filesystem must stay sparse.
        self.run(
            "/usr/bin/tar",
            &[
                "-xSzf",
                "release.tar.gz",
                "-C",
                destination.to_str().context("Invalid staging path")?,
            ],
        )?;
        fs::remove_file(archive)?;
        let root = destination.join(DIRECTORY);
        self.verify_release(&root)?;
        Ok(root)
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
        // Legacy installations have only the archive. Also use it to repair
        // a damaged installation, without disturbing an active machine.
        let existing = match root.symlink_metadata() {
            Ok(meta) => {
                ensure!(
                    meta.is_dir(),
                    "Unexpected file at the Lighter installation path"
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
                "Stop the engine before repairing Lighter"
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
        let archive = cache.join("lighter.tgz");
        fs::write(&archive, "invalid")?;
        // Simulate the disposable readiness VM checking the real cache.
        let vm = Machine {
            dir: Some(tempfile::tempdir_in(dir.path())?),
            storage: Some(dir.path().join("staging/engine")),
            docker: PathBuf::new(),
            lighter: PathBuf::new(),
            started: false,
            volume: std::sync::Mutex::new(None),
        };
        let check = || {
            vm.release(Some(&archive), Some(&cache))
                .unwrap_err()
                .to_string()
        };
        let live = storage.join("lighter.pid");
        fs::write(&live, "1")?;
        assert!(check().contains("Stop the engine"));
        fs::remove_file(live)?;
        assert!(check().contains("Unexpected release checksum"));
        assert_eq!(fs::read_to_string(prior)?, "keep");
        assert_eq!(fs::read_dir(&cache)?.count(), 2);
        Ok(())
    }
}
