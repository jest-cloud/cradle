//! Desktop-only trust provisioning. Never import or delete a user's existing
//! mkcert authority. Do not change trust while enrolling or starting a project.
use crate::project::{atomic, hash};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};
use tokio_rustls::rustls::{
    RootCertStore,
    client::{WebPkiServerVerifier, danger::ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime, pem::PemObject},
};

pub fn mkcert(state: &Path) -> Result<PathBuf> {
    if let Some(cli) = crate::installation::system_mkcert() {
        return Ok(cli);
    }
    let cli = state.join("cache/mkcert");
    crate::installation::verify(&cli, crate::installation::MKCERT_DIGEST)
        .context("Install mkcert in Cradle Settings.")?;
    Ok(cli)
}
fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(
        std::env::var_os("HOME").context("Missing home")?,
    ))
}
fn fingerprint(file: &Path) -> Result<String> {
    let cert = CertificateDer::from_pem_file(file)?;
    Ok(hash(cert.as_ref()))
}
fn owner(dir: &Path) -> Result<String> {
    ensure!(dir.symlink_metadata()?.is_dir());
    for file in ["rootCA.pem", "rootCA-key.pem", "fingerprint"] {
        ensure!(
            dir.join(file).symlink_metadata()?.is_file(),
            "Unexpected signing authority files"
        );
    }
    let id = fingerprint(&dir.join("rootCA.pem"))?;
    ensure!(
        fs::read_to_string(dir.join("fingerprint"))? == id,
        "Signing identity changed. Check Keychain Access."
    );
    Ok(id)
}
pub fn location(state: &Path) -> Result<PathBuf> {
    let dir = state.join("authority");
    if dir.try_exists()? {
        owner(&dir)?;
        return Ok(dir);
    }
    #[cfg(test)]
    if let Some(ca) = TEST_ROOT.with(|root| root.get().cloned()) {
        ensure!(ca == state.join("mkcert"), "Unexpected test state");
        return Ok(ca);
    }
    Ok(home()?.join("Library/Application Support/mkcert"))
}
// A single-threaded integration test can anchor verification to its own
// temporary CA. No test installs that root or changes the Keychain search list.
#[cfg(test)]
thread_local! {
    static TEST_ROOT: std::cell::OnceCell<PathBuf> = const { std::cell::OnceCell::new() };
}
#[cfg(test)]
pub(crate) fn test_root(state: &Path) -> Result<PathBuf> {
    let ca = state.join("mkcert");
    fs::create_dir(&ca)?;
    issue(state, &ca, tempfile::tempdir_in(state)?.path())?;
    TEST_ROOT.with(|root| root.set(ca.clone()).unwrap());
    Ok(ca)
}

pub(crate) fn verifier() -> Command {
    let mut check = Command::new("/usr/bin/security");
    check.args(["verify-cert", "-L"]);
    #[cfg(test)]
    TEST_ROOT.with(|root| {
        if let Some(path) = root.get() {
            check.args(["-N", "-r"]).arg(path.join("rootCA.pem"));
        }
    });
    check
}

pub fn status(state: &Path) -> &'static str {
    let owned = state.join("authority").exists();
    let Ok(dir) = location(state) else {
        return "conflict";
    };
    if !dir.join("rootCA-key.pem").is_file() || !dir.join("rootCA.pem").is_file() {
        return "setup";
    }
    // macOS can reject a CA as a TLS server even when a certificate
    // signed by it is trusted. Check the same hostname used during setup.
    let probe = dir.join("probe.pem");
    if owned && probe.exists() {
        return if probe.symlink_metadata().is_ok_and(|m| m.is_file())
            && signed_by(&dir, &probe, "cradle-trust.localhost").is_ok()
            && crate::preview::verify(&probe, "cradle-trust.localhost").is_ok()
        {
            "owned"
        } else {
            "repair"
        };
    }
    // Installations created before the probe was retained use the old
    // check until their next repair. Never generate keys during status.
    let mut check = verifier();
    check
        .args(["-p", if owned { "ssl" } else { "basic" }, "-c"])
        .arg(dir.join("rootCA.pem"));
    if check.output().is_ok_and(|o| o.status.success()) {
        if owned { "owned" } else { "existing" }
    } else if owned {
        "repair"
    } else {
        "setup"
    }
}
fn issue(state: &Path, dir: &Path, out: &Path) -> Result<()> {
    ensure!(
        Command::new(mkcert(state)?)
            .env("CAROOT", dir)
            .arg("-cert-file")
            .arg(out.join("probe.pem"))
            .arg("-key-file")
            .arg(out.join("probe-key.pem"))
            .arg("cradle-trust.localhost")
            .output()?
            .status
            .success(),
        "Could not create an HTTPS certificate."
    );
    Ok(())
}
fn provision(state: &Path) -> Result<PathBuf> {
    let dir = state.join("authority");
    if !dir.try_exists()? {
        let tmp = tempfile::tempdir_in(state)?;
        let probe = tempfile::tempdir_in(state)?;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o700))?;
        issue(state, tmp.path(), probe.path())?;
        let id = fingerprint(&tmp.path().join("rootCA.pem"))?;
        atomic(&tmp.path().join("fingerprint"), id.as_bytes())?;
        fs::rename(tmp.path(), &dir)?;
    }
    owner(&dir)?;
    Ok(dir)
}
// Establish ownership at issuance, including for expired cached leaves.
// This check never grants trust. Live TLS always uses the macOS verifier.
fn signed_by(authority: &Path, leaf: &Path, host: &str) -> Result<()> {
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_file(authority.join("rootCA.pem"))?)?;
    let verifier = WebPkiServerVerifier::builder(roots.into()).build()?;
    let cert = CertificateDer::from_pem_file(leaf)?;
    let issued = leaf
        .metadata()?
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)?;
    verifier.verify_server_cert(
        &cert,
        &[],
        &ServerName::try_from(host)?,
        &[],
        UnixTime::since_unix_epoch(issued),
    )?;
    Ok(())
}
// The directory can also contain identities issued by the user's own mkcert.
// Match the hostname, issuer and key before removing a cached identity.
fn remove_previews(state: &Path, authority: &Path) -> Result<()> {
    let tls = state.join("tls");
    if !tls.try_exists()? {
        return Ok(());
    }
    ensure!(tls.symlink_metadata()?.is_dir(), "Unexpected TLS cache");
    for entry in fs::read_dir(tls)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let dir = entry.path();
        let Some(host) = dir
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| s.ends_with(".localhost"))
        else {
            continue;
        };
        let leaf = dir.join("cert.pem");
        let key = dir.join("key.pem");
        if ![&leaf, &key]
            .iter()
            .all(|p| p.symlink_metadata().is_ok_and(|m| m.is_file()))
        {
            continue;
        }
        if signed_by(authority, &leaf, host).is_err()
            || crate::preview::load_identity(&leaf, &key).is_err()
        {
            continue;
        }
        fs::remove_file(key)?;
        fs::remove_file(leaf)?;
        if fs::read_dir(&dir)?.next().is_none() {
            fs::remove_dir(dir)?;
        }
    }
    Ok(())
}

// Removing a certificate in Keychain Access, or declining the original macOS
// prompt, may leave only the installation's local signing files behind.
fn installed(keychain: &Path, id: &str) -> Result<bool> {
    let output = Command::new("/usr/bin/security")
        .args(["find-certificate", "-a", "-p"])
        .arg(keychain)
        .output()?;
    ensure!(output.status.success(), "Cannot check the login keychain.");
    for cert in CertificateDer::pem_slice_iter(&output.stdout) {
        if hash(cert?.as_ref()) == id {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn change(state: &Path, remove: bool) -> Result<()> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.join("trust.lock"))?;
    lock.try_lock()?;
    let keychain = home()?.join("Library/Keychains/login.keychain-db");
    ensure!(keychain.is_file(), "No login keychain");
    if remove {
        let dir = state.join("authority");
        let id = owner(&dir)?;
        crate::preview::load_identity(&dir.join("rootCA.pem"), &dir.join("rootCA-key.pem"))
            .context("Signing key does not match this installation.")?;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            ensure!(
                entry.file_type()?.is_file()
                    && matches!(
                        entry.file_name().to_str(),
                        Some("rootCA.pem" | "rootCA-key.pem" | "fingerprint" | "probe.pem")
                    ),
                "Unexpected signing authority files"
            );
        }
        let tls = state.join("tls");
        ensure!(
            !tls.try_exists()? || tls.symlink_metadata()?.is_dir(),
            "Unexpected TLS cache"
        );
        if installed(&keychain, &id)? {
            ensure!(
                Command::new("/usr/bin/security")
                    .args(["delete-certificate", "-t", "-Z", &id])
                    .arg(&keychain)
                    .output()?
                    .status
                    .success()
                    && !installed(&keychain, &id)?,
                "Could not remove this Cradle certificate. Check Keychain Access."
            );
        }
        ensure!(
            status(state) == "repair",
            "This authority is still trusted. Check Keychain Access."
        );
        remove_previews(state, &dir)?;
        if dir.join("probe.pem").try_exists()? {
            fs::remove_file(dir.join("probe.pem"))?;
        }
        for file in ["rootCA-key.pem", "rootCA.pem", "fingerprint"] {
            fs::remove_file(dir.join(file))?;
        }
        fs::remove_dir(dir)?;
        return Ok(());
    }
    ensure!(
        matches!(status(state), "setup" | "repair"),
        "An authority is already in use or needs manual review."
    );
    let dir = provision(state)?;
    ensure!(
        Command::new("/usr/bin/security")
            .args(["add-trusted-cert", "-r", "trustRoot", "-p", "ssl", "-k"])
            .arg(&keychain)
            .arg(dir.join("rootCA.pem"))
            .output()?
            .status
            .success(),
        "macOS did not approve the Cradle authority."
    );
    let test = tempfile::tempdir_in(state)?;
    issue(state, &dir, test.path())?;
    let probe = test.path().join("probe.pem");
    signed_by(&dir, &probe, "cradle-trust.localhost")?;
    crate::preview::verify(&probe, "cradle-trust.localhost")?;
    atomic(&dir.join("probe.pem"), &fs::read(probe)?)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires installed mkcert and the macOS verifier"]
    fn untrusted_local_authority_cannot_issue_a_handoff() {
        let root = tempfile::tempdir().unwrap();
        let dir = provision(root.path()).unwrap();
        assert_eq!(status(root.path()), "repair");
        let sample = tempfile::tempdir_in(root.path()).unwrap();
        issue(root.path(), &dir, sample.path()).unwrap();
        assert!(
            crate::preview::verify(&sample.path().join("probe.pem"), "cradle-trust.localhost")
                .is_err()
        );
        fs::write(dir.join("fingerprint"), "unexpected").unwrap();
        assert_eq!(status(root.path()), "conflict");
        assert!(location(root.path()).is_err());
    }
    #[test]
    #[ignore = "requires installed mkcert"]
    fn cleanup_requires_our_issuer_hostname_and_key() -> Result<()> {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir()?;
        let state = root.path();
        let dir = provision(state)?;
        let foreign = tempfile::tempdir()?;
        let foreign_dir = provision(foreign.path())?;
        let tls = state.join("tls");
        let host = "cradle-trust.localhost";
        let cache = tls.join(host);
        let leaf = cache.join("cert.pem");
        let key = cache.join("key.pem");
        fs::create_dir_all(&cache)?;
        let issue_pair = |authority: &Path| -> Result<()> {
            issue(state, authority, &cache)?;
            fs::rename(cache.join("probe.pem"), &leaf)?;
            fs::rename(cache.join("probe-key.pem"), &key)?;
            Ok(())
        };
        issue_pair(&foreign_dir)?;
        let foreign_key = fs::read(&key)?;
        remove_previews(state, &dir)?;
        assert!(leaf.exists() && key.exists());
        issue_pair(&dir)?;
        let correct_key = fs::read(&key)?;
        fs::write(&key, &foreign_key)?;
        remove_previews(state, &dir)?;
        assert!(leaf.exists() && fs::read(&key)? == foreign_key);
        fs::write(&key, correct_key)?;
        let other = tls.join("other.localhost");
        fs::rename(&cache, &other)?;
        symlink(&other, &cache)?;
        remove_previews(state, &dir)?;
        assert!(leaf.exists() && key.exists());
        fs::remove_file(&cache)?;
        fs::rename(other, &cache)?;
        let backup = state.join("backup");
        fs::rename(&tls, &backup)?;
        symlink(&backup, &tls)?;
        assert!(remove_previews(state, &dir).is_err());
        assert!(leaf.exists() && key.exists());
        fs::remove_file(&tls)?;
        fs::rename(backup, tls)?;
        fs::write(cache.join("keep"), "untouched")?;
        remove_previews(state, &dir)?;
        assert!(!leaf.exists() && !key.exists());
        assert_eq!(fs::read_to_string(cache.join("keep"))?, "untouched");
        Ok(())
    }
    #[test]
    fn refusal_for_unowned_authority() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("authority");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("rootCA.pem"), "foreign").unwrap();
        assert!(location(root.path()).is_err());
        assert!(provision(root.path()).is_err());
        assert_eq!(
            fs::read_to_string(dir.join("rootCA.pem")).unwrap(),
            "foreign"
        );
    }
}
