//! Updates for an installed Cradle.app. A download must satisfy the running
//! app's own designated requirement (bundle ID and Developer ID team), pass
//! Gatekeeper and contain the build the feed promised. Development builds and
//! unnumbered builds never contact the feed.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
};
use tokio::process::Command;

const SITE: &str = "https://cradlebuild.com";
const MAX_BYTES: u64 = 200_000_000;
pub const VERSION: &str = match option_env!("CRADLE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
static AVAILABLE: Mutex<Option<Release>> = Mutex::new(None);

#[derive(Clone, Debug, Deserialize)]
pub struct Release {
    pub version: String,
    build: u64,
    url: String,
    sha256: String,
    size: u64,
}
impl Release {
    fn parse(data: &[u8]) -> Result<Self> {
        let release: Self = serde_json::from_slice(data)?;
        let version = &release.version;
        ensure!(
            version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                && release.url == format!("{SITE}/download/mac/{version}/Cradle-{version}.zip")
                && release.sha256.len() == 64
                && release.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                && (1..=MAX_BYTES).contains(&release.size),
            "Unexpected update details"
        );
        Ok(release)
    }
}

/// The installed bundle, or nothing for a development build.
pub fn app() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let app = exe.ancestors().nth(3)?;
    app.join("Contents/Helpers/devstack-mcp")
        .is_file()
        .then(|| app.to_owned())
}
fn build() -> u64 {
    option_env!("CRADLE_BUILD")
        .and_then(|b| b.parse().ok())
        .unwrap_or(0)
}
// A locally installed preview carries the base release number, but
// cannot verify signed updates against an ad-hoc designated requirement.
pub fn label() -> String {
    if option_env!("CRADLE_LOCAL_PREVIEW").is_some() {
        format!("{VERSION} · local preview")
    } else {
        VERSION.to_owned()
    }
}
pub fn enabled() -> bool {
    option_env!("CRADLE_LOCAL_PREVIEW").is_none() && build() > 0 && app().is_some()
}
pub fn available() -> Option<Release> {
    AVAILABLE.lock().unwrap().clone()
}

/// Paths that change between launches cannot be registered with a client.
pub fn misplaced() -> bool {
    app().is_some_and(|app| {
        app.starts_with("/Volumes")
            || app
                .components()
                .any(|c| c.as_os_str() == "AppTranslocation")
    })
}

async fn output(exe: &str, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new(exe)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
            .trim()
            .chars()
            .take(300)
            .collect::<String>()
    );
    Ok(out.stdout)
}
async fn fetch(url: &str, seconds: &str, limit: u64, more: &[&str]) -> Result<Vec<u8>> {
    let limit = limit.to_string();
    let mut args = vec![
        "-q",
        "-fsS",
        "--proto",
        "=https",
        "--connect-timeout",
        "10",
        "--max-time",
        seconds,
        "--max-filesize",
        &limit,
    ];
    args.extend(more);
    args.push(url);
    output("/usr/bin/curl", &args).await
}

pub async fn check() -> Result<Option<Release>> {
    ensure!(enabled(), "This build does not update itself.");
    let data = fetch(&format!("{SITE}/updates/mac/cradle.json"), "20", 65536, &[])
        .await
        .context("Could not reach the update server.")?;
    let release = Some(Release::parse(&data)?).filter(|r| r.build > build());
    *AVAILABLE.lock().unwrap() = release.clone();
    Ok(release)
}

async fn plist(app: &Path, key: &str) -> Result<String> {
    let file = app.join("Contents/Info.plist");
    let file = file.to_str().context("Invalid path")?;
    let value = output("/usr/bin/plutil", &["-extract", key, "raw", file]).await?;
    Ok(String::from_utf8(value)?.trim().to_owned())
}
/// What macOS uses to recognize later versions of the same app. An ad hoc
/// signature names one exact build, so such a copy accepts no update.
async fn requirement(app: &str) -> Result<String> {
    let text = String::from_utf8(output("/usr/bin/codesign", &["-d", "-r-", app]).await?)?;
    let rule = text
        .lines()
        .find_map(|line| line.strip_prefix("designated => "))
        .context("This copy of Cradle is not signed.")?;
    ensure!(
        rule.contains("anchor apple generic") && rule.contains("certificate leaf[subject.OU]"),
        "This copy of Cradle has no Developer ID signature."
    );
    Ok(format!("={rule}"))
}
async fn verify(current: &Path, new: &Path, release: &Release) -> Result<()> {
    let path = new.to_str().context("Invalid path")?;
    let rule = requirement(current.to_str().context("Invalid path")?).await?;
    output(
        "/usr/bin/codesign",
        &["--verify", "--deep", "--strict", "-R", &rule, path],
    )
    .await
    .context("The update is not signed by the developer of this app.")?;
    output("/usr/sbin/spctl", &["--assess", "--type", "execute", path])
        .await
        .context("macOS did not accept the update.")?;
    ensure!(
        plist(new, "CFBundleVersion").await? == release.build.to_string()
            && plist(new, "CFBundleShortVersionString").await? == release.version,
        "The update contains a different version."
    );
    Ok(())
}

/// One verified download, kept private until the user responds. Dropping it
/// on cancellation or error removes both the archive and the staged bundle.
pub struct Prepared {
    app: PathBuf,
    work: tempfile::TempDir,
    release: Release,
}

pub async fn download(release: Release) -> Result<Prepared> {
    let app = app().context("Install Cradle in Applications first.")?;
    ensure!(
        enabled() && !misplaced(),
        "Move Cradle to the Applications folder first."
    );
    let root = PathBuf::from(std::env::var_os("HOME").context("Missing home")?)
        .join("Library/Application Support/Cradle");
    fs::create_dir_all(&root)?;
    let work = tempfile::Builder::new()
        .prefix("update-")
        .tempdir_in(root)?;
    let zip = work.path().join("update.zip");
    let zip = zip.to_str().context("Invalid path")?;
    fetch(&release.url, "600", release.size, &["--output", zip])
        .await
        .context("Could not download the update.")?;
    stage(app, work, release).await
}

async fn stage(app: PathBuf, work: tempfile::TempDir, release: Release) -> Result<Prepared> {
    let zip = work.path().join("update.zip");
    let zip = zip.to_str().context("Invalid path")?;
    let digest = String::from_utf8(output("/usr/bin/shasum", &["-a", "256", zip]).await?)?;
    ensure!(
        fs::metadata(zip)?.len() == release.size
            && digest.split_whitespace().next() == Some(release.sha256.as_str()),
        "The download is incomplete or has changed."
    );
    let files = work.path().join("new");
    let files_arg = files.to_str().context("Invalid path")?;
    output("/usr/bin/ditto", &["-x", "-k", zip, files_arg]).await?;
    verify(&app, &files.join("Cradle.app"), &release).await?;
    Ok(Prepared { app, work, release })
}

impl Prepared {
    pub async fn install(self) -> Result<()> {
        let app = self.swap().await?;
        reopen(&app)
    }

    async fn swap(self) -> Result<PathBuf> {
        // The prompt may have stayed open for a long time. Recheck the exact
        // download the user saw, even if a background check found a later one.
        let new = self.work.path().join("new/Cradle.app");
        verify(&self.app, &new, &self.release).await?;
        ensure!(
            plist(&self.app, "CFBundleVersion").await?.parse::<u64>()? < self.release.build,
            "Cradle has already been updated. Reopen it to use the new version."
        );
        let old = self.work.path().join("old.app");
        fs::rename(&self.app, &old).context("Cradle cannot replace itself in this folder.")?;
        if let Err(error) = fs::rename(&new, &self.app) {
            if fs::rename(&old, &self.app).is_err() {
                let _ = self.work.keep();
                anyhow::bail!(
                    "Restore your previous copy of Cradle from {}",
                    old.display()
                );
            }
            return Err(error).context("Could not install the update.");
        }
        Ok(self.app)
    }
}

fn reopen(app: &Path) -> Result<()> {
    use std::os::unix::process::CommandExt;
    std::process::Command::new("/bin/sh")
        .args([
            "-c",
            r#"while /bin/kill -0 "$1" 2>/dev/null; do /bin/sleep 0.2; done; exec /usr/bin/open "$2" --args --updated"#,
            "cradle-update",
            &std::process::id().to_string(),
        ])
        .arg(app)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn feed_cannot_redirect_the_download() {
        let good = json!({"version":"0.1.7","build":7,"commit":"abc","sha256":"a".repeat(64),"size":10,
            "url":"https://cradlebuild.com/download/mac/0.1.7/Cradle-0.1.7.zip"});
        let parse = |v: &serde_json::Value| Release::parse(v.to_string().as_bytes());
        assert_eq!(parse(&good).unwrap().build, 7);
        for (key, value) in [
            ("url", json!("https://example.com/Cradle-0.1.7.zip")),
            (
                "url",
                json!("http://cradlebuild.com/download/mac/0.1.7/Cradle-0.1.7.zip"),
            ),
            ("version", json!("../0.1.7")),
            ("sha256", json!("short")),
            ("size", json!(MAX_BYTES + 1)),
            ("size", json!(0)),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            assert!(parse(&bad).is_err(), "{key}");
        }
    }

    // OLD and NEW are notarized builds, NEW with a higher version. UNNOTARIZED is signed with the
    // same Developer ID only, and ADHOC comes from tools/package-mac.sh.
    #[tokio::test]
    #[ignore = "requires two notarized builds"]
    async fn signed_update_replaces_only_a_matching_app() {
        let var = |name: &str| std::env::var(name).unwrap();
        let root = tempfile::tempdir_in(var("CRADLE_UPDATE_DIR")).unwrap();
        let app = root.path().join("Cradle.app");
        let copied = Command::new("/usr/bin/ditto")
            .args([var("CRADLE_UPDATE_OLD").as_ref(), app.as_os_str()])
            .status()
            .await
            .unwrap();
        assert!(copied.success());
        let old = plist(&app, "CFBundleVersion").await.unwrap();
        for (name, accepted) in [
            ("CRADLE_UPDATE_ADHOC", false),
            ("CRADLE_UPDATE_UNNOTARIZED", false),
            ("CRADLE_UPDATE_NEW", true),
        ] {
            let source = PathBuf::from(var(name));
            let version = plist(&source, "CFBundleShortVersionString").await.unwrap();
            let build = plist(&source, "CFBundleVersion").await.unwrap();
            let work = tempfile::tempdir_in(root.path()).unwrap();
            let zip = work.path().join("update.zip");
            output(
                "/usr/bin/ditto",
                &[
                    "-c",
                    "-k",
                    "--keepParent",
                    source.to_str().unwrap(),
                    zip.to_str().unwrap(),
                ],
            )
            .await
            .unwrap();
            let digest = output("/usr/bin/shasum", &["-a", "256", zip.to_str().unwrap()])
                .await
                .unwrap();
            let release = Release {
                version,
                build: build.parse().unwrap(),
                url: String::new(),
                sha256: String::from_utf8(digest).unwrap()[..64].to_owned(),
                size: fs::metadata(&zip).unwrap().len(),
            };
            if accepted {
                let duplicate = || {
                    let dir = tempfile::tempdir_in(root.path()).unwrap();
                    fs::copy(&zip, dir.path().join("update.zip")).unwrap();
                    dir
                };
                let wrong = Release {
                    build: 999,
                    ..release.clone()
                };
                let error = stage(app.clone(), duplicate(), wrong).await.err().unwrap();
                assert!(error.to_string().contains("different version"));
                let later = stage(app.clone(), duplicate(), release.clone())
                    .await
                    .unwrap();
                let scratch = later.work.path().to_owned();
                drop(later);
                assert!(!scratch.exists());
                assert_eq!(plist(&app, "CFBundleVersion").await.unwrap(), old);
                let changed = stage(app.clone(), duplicate(), release.clone())
                    .await
                    .unwrap();
                fs::remove_file(
                    changed
                        .work
                        .path()
                        .join("new/Cradle.app/Contents/MacOS/Cradle"),
                )
                .unwrap();
                assert!(changed.swap().await.is_err());
                assert_eq!(plist(&app, "CFBundleVersion").await.unwrap(), old);
            }
            let result = stage(app.clone(), work, release).await;
            assert_eq!(result.is_ok(), accepted, "{name}");
            if let Ok(ready) = result {
                assert_eq!(plist(&app, "CFBundleVersion").await.unwrap(), old);
                ready.swap().await.unwrap();
            }
            let now = plist(&app, "CFBundleVersion").await.unwrap();
            assert_eq!(now, if accepted { build } else { old.clone() });
        }
    }

    #[tokio::test]
    async fn an_unsigned_copy_accepts_no_update() {
        // Cargo signs test binaries ad hoc, which has no team to match.
        let exe = std::env::current_exe().unwrap();
        assert!(requirement(exe.to_str().unwrap()).await.is_err());
        assert!(!enabled() && check().await.is_err());
    }
}
