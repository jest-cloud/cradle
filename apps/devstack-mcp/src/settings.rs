//! Settings for one app. The repository declares names in cradle.toml. The
//! user keeps the values in an ignored .env.cradle beside it and turns them on
//! in the desktop. Values go from that file to the container and nowhere else.
use crate::project::{self, Project, hash, read_file};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// A separate file, so an environment never picks up .env.local by accident.
const FILE: &str = ".env.cradle";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct App {
    env: Vec<String>,
}

// Cradle sets some names itself. Node and TLS options could weaken the
// container or certificate checks, so a repository cannot ask for them.
fn allowed(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_uppercase())
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        && !(name.starts_with("NEXT_PUBLIC_SUPABASE_")
            && (name.contains("SERVICE_ROLE") || name.contains("SECRET")))
        && !matches!(
            name,
            "PATH" | "HOME" | "PORT" | "HOSTNAME" | "NEXT_TELEMETRY_DISABLED"
        )
        && !["NODE_", "NPM_", "LD_", "SSL_", "CRADLE_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

/// Names from the [app] table of the app's cradle.toml.
pub fn declared(app: &Path) -> Result<Vec<String>> {
    if app.join("cradle.toml").symlink_metadata().is_err() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8(read_file(app, Path::new("cradle.toml"))?)?;
    let mut policy: toml::Table = toml::from_str(&text).context("Check the app's cradle.toml")?;
    let Some(table) = policy.remove("app") else {
        return Ok(Vec::new());
    };
    ensure!(
        policy.get("version").and_then(toml::Value::as_integer) == Some(1),
        "Set version = 1 in the app's cradle.toml"
    );
    let App { mut env } = table.try_into().context("Check the app's cradle.toml")?;
    for name in &env {
        ensure!(
            allowed(name),
            "{} cannot be an app setting",
            name.escape_debug().take(64).collect::<String>()
        );
    }
    let count = env.len();
    env.sort();
    env.dedup();
    ensure!(
        env.len() == count && count <= 64,
        "List up to 64 app settings once each"
    );
    Ok(env)
}

fn permission(state: &Path, p: &Project) -> PathBuf {
    state.join(format!("settings-{}.allow", p.env()))
}
fn digest(p: &Project) -> Result<String> {
    Ok(hash(serde_json::to_vec(p)?))
}

// Bind consent to the approved checkout and Supabase target. A credential
// rotation for the same project doesn't require storing or hashing the key.
fn approval(p: &Project, env: &str) -> Result<String> {
    let target: Vec<_> = env
        .lines()
        .filter(|line| {
            line.starts_with("SUPABASE_URL=") || line.starts_with("NEXT_PUBLIC_SUPABASE_URL=")
        })
        .collect();
    Ok(format!("{}:{}", digest(p)?, hash(target.join("\n"))))
}

/// Consent covers the approved project. Any new approval turns it off.
pub fn enabled(state: &Path, p: &Project) -> bool {
    !p.settings.is_empty()
        && fs::read_to_string(permission(state, p)).is_ok_and(|saved| {
            saved
                .split_once(':')
                .is_some_and(|(id, _)| digest(p).is_ok_and(|current| id == current))
        })
}

// Desktop control only.
pub fn set_enabled(state: &Path, p: &Project, on: bool) -> Result<()> {
    let path = permission(state, p);
    if on {
        ensure!(
            !p.settings.is_empty(),
            "This app declares no settings in cradle.toml"
        );
        let env = values(state, p)?;
        project::atomic(&path, approval(p, &env)?.as_bytes())?;
    } else if path.try_exists()? {
        fs::remove_file(path)?;
    }
    Ok(())
}

// Guard against accidentally publishing a server key under a public name.
// This is a disclosure check, not authentication of the token.
fn server_key(value: &str) -> bool {
    if value.starts_with("sb_secret_") {
        return true;
    }
    let mut parts = value.split('.');
    let (Some(_), Some(payload), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|claims| claims["role"] == "service_role")
}

// One value from an .env line, without quotes or a trailing comment.
// Errors never include the text.
fn literal(v: &str) -> Result<&str> {
    let v = v.trim_start();
    if v.starts_with(['"', '\'']) {
        let (value, rest) = v[1..].split_once(&v[..1]).context("Unclosed quote")?;
        ensure!(
            rest.trim().is_empty() || rest.trim_start().starts_with('#'),
            "Unexpected text after a quoted value"
        );
        return Ok(value);
    }
    Ok(v.split_once(" #").map_or(v, |(value, _)| value).trim_end())
}

/// Read a small file that only this user can change. None if it is absent.
fn read_private(path: &Path) -> Result<Option<String>> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path);
    let file = match file {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.nlink() == 1
            && meta.mode() & 0o022 == 0,
        "Keep this settings file private to your account, without links"
    );
    let mut contents = String::new();
    file.take(65537).read_to_string(&mut contents)?;
    ensure!(contents.len() <= 65536, "This settings file is too large");
    Ok(Some(contents))
}

// Errors name settings, never their values.
fn parse(names: &[String], contents: &str) -> Result<String> {
    let mut found = BTreeMap::new();
    for line in contents.lines() {
        let line = line.trim();
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let Some(name) = names.iter().find(|name| *name == key.trim()) else {
            continue;
        };
        let value = literal(value).with_context(|| format!("Check {name} in {FILE}"))?;
        ensure!(
            value.len() <= 8192 && !value.contains(char::is_control),
            "Check {name} in {FILE}"
        );
        ensure!(
            !name.starts_with("NEXT_PUBLIC_") || !server_key(value),
            "Keep server credentials out of {name} in {FILE}"
        );
        ensure!(
            found.insert(name, value).is_none(),
            "{name} appears twice in {FILE}"
        );
    }
    let missing: Vec<_> = names
        .iter()
        .filter(|name| !found.contains_key(name))
        .map(String::as_str)
        .collect();
    ensure!(
        missing.is_empty(),
        "Add these to {FILE}: {}",
        missing.join(", ")
    );
    Ok(found
        .into_iter()
        .map(|(name, value)| format!("{name}={value}\n"))
        .collect())
}

fn read(p: &Project) -> Result<Option<String>> {
    let file = p.app.join(FILE);
    let Some(contents) = read_private(&p.root.join(&file))? else {
        return Ok(None);
    };
    // Listed only when Git ignores the file and does not track it.
    let file = file.to_str().context("Invalid app folder")?;
    let ignored = project::git(
        &p.root,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
            "--",
            file,
        ],
    )?;
    ensure!(
        ignored.strip_suffix(b"\0") == Some(file.as_bytes()),
        "Add {FILE} to the repository's .gitignore and keep it out of Git"
    );
    Ok(Some(contents))
}

fn values(state: &Path, p: &Project) -> Result<String> {
    let contents = match read(p)? {
        Some(contents) => contents,
        None => p
            .approved_main(state)
            .ok()
            .and_then(|main| read(&main).transpose())
            .transpose()?
            .with_context(|| format!("Create {}", p.app.join(FILE).display()))?,
    };
    parse(&p.settings, &contents)
}

/// A private temporary file for `docker create`. Drop it once that returns.
pub fn env_file(state: &Path, p: &Project) -> Result<Option<tempfile::NamedTempFile>> {
    if !enabled(state, p) {
        return Ok(None);
    }
    let values = values(state, p).context("App settings unavailable")?;
    ensure!(
        fs::read_to_string(permission(state, p))? == approval(p, &values)?,
        "App settings target changed. Disable settings and enable them again to approve the new Supabase project."
    );
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(values.as_bytes())?;
    Ok(Some(file))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{project::git, workspace::tests::fixture};
    use std::os::unix::fs::{PermissionsExt, symlink};

    const ENV: &str = "# test\nexport NEXT_PUBLIC_SUPABASE_URL=\"https://db.example.test\" # note\n\
        SUPABASE_SERVICE_ROLE_KEY='s3cret # value'\nDEMO_UNDECLARED=leak\n";

    fn approve(state: &Path, p: &Project) -> Result<()> {
        Ok(fs::write(p.config(state), serde_json::to_vec(p)?)?)
    }

    #[test]
    fn public_settings_refuse_supabase_server_credentials() {
        assert!(!allowed("NEXT_PUBLIC_SUPABASE_SERVICE_ROLE_KEY"));
        assert!(!allowed("NEXT_PUBLIC_SUPABASE_SECRET_KEY"));
        let name = "NEXT_PUBLIC_SUPABASE_ANON_KEY";
        let payload = URL_SAFE_NO_PAD.encode(br#"{"role":"service_role"}"#);
        for value in ["sb_secret_disposable", &format!("a.{payload}.b")] {
            let err = parse(&[name.into()], &format!("{name}={value}")).unwrap_err();
            assert!(!err.to_string().contains(value));
        }
        assert!(parse(&[name.into()], &format!("{name}=sb_publishable_example")).is_ok());
    }

    #[test]
    fn changing_the_supabase_target_requires_consent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = tempfile::tempdir()?;
        let app = fixture(dir.path())?.join("apps/web");
        fs::write(
            app.join("cradle.toml"),
            "version=1\n[app]\nenv=['NEXT_PUBLIC_SUPABASE_URL','SUPABASE_SERVICE_ROLE_KEY']",
        )?;
        let project = Project::discover(&app)?;
        let file = app.join(FILE);
        fs::write(
            &file,
            "NEXT_PUBLIC_SUPABASE_URL=https://a.example.test\nSUPABASE_SERVICE_ROLE_KEY=sb_secret_test",
        )?;
        set_enabled(state.path(), &project, true)?;
        assert!(env_file(state.path(), &project)?.is_some());
        fs::write(
            &file,
            "NEXT_PUBLIC_SUPABASE_URL=https://b.example.test\nSUPABASE_SERVICE_ROLE_KEY=sb_secret_test",
        )?;
        let error = env_file(state.path(), &project).unwrap_err().to_string();
        assert!(error.contains("target changed") && !error.contains("example.test"));
        set_enabled(state.path(), &project, true)?;
        assert!(env_file(state.path(), &project)?.is_some());
        Ok(())
    }

    #[test]
    fn only_declared_names_reach_the_container_after_consent() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = tempfile::tempdir()?;
        let root = fixture(dir.path())?;
        let app = root.join("apps/web");
        let p = Project::discover(&app)?;
        assert_eq!(
            p.settings,
            ["NEXT_PUBLIC_SUPABASE_URL", "SUPABASE_SERVICE_ROLE_KEY"]
        );
        assert!(set_enabled(state.path(), &p, true).is_err(), "no file");

        let file = app.join(FILE);
        fs::write(&file, ENV)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        assert!(!enabled(state.path(), &p) && env_file(state.path(), &p)?.is_none());
        set_enabled(state.path(), &p, true)?;
        let passed = env_file(state.path(), &p)?.unwrap();
        assert_eq!(passed.as_file().metadata()?.mode() & 0o077, 0);
        assert_eq!(
            fs::read_to_string(passed.path())?,
            "NEXT_PUBLIC_SUPABASE_URL=https://db.example.test\nSUPABASE_SERVICE_ROLE_KEY=s3cret # value\n"
        );
        let path = passed.path().to_owned();
        drop(passed);
        assert!(!path.exists());

        // Nothing Cradle stores, shows or copies to the engine has a value.
        for entry in fs::read_dir(state.path())? {
            assert!(!fs::read_to_string(entry?.path())?.contains("s3cret"));
        }
        let shown = format!("{}{}", p.describe(), serde_json::to_string(&p)?);
        assert!(shown.contains("SUPABASE_SERVICE_ROLE_KEY") && !shown.contains("s3cret"));
        assert!(!p.sources()?.0.keys().any(|name| name.contains(".env")));

        // A new branch or approval needs fresh consent.
        let mut changed = p.clone();
        changed.branch = "other".into();
        assert!(!enabled(state.path(), &changed));
        fs::write(
            app.join("cradle.toml"),
            "version = 1\n[app]\nenv = [\"OTHER\"]",
        )?;
        assert!(p.verify().is_err());
        set_enabled(state.path(), &p, false)?;
        assert!(!enabled(state.path(), &p));
        Ok(())
    }

    #[test]
    fn unsafe_files_are_refused_without_showing_values() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = fixture(dir.path())?;
        let state = dir.path();
        let p = Project::discover(&root.join("apps/web"))?;
        let file = root.join("apps/web").join(FILE);
        let refuse = |why: &str| {
            let text = format!("{:#}", set_enabled(state, &p, true).expect_err(why));
            assert!(!text.contains("s3cret"), "{why}: {text}");
            text
        };
        for (text, why) in [
            (
                "SUPABASE_SERVICE_ROLE_KEY=s3cret",
                "NEXT_PUBLIC_SUPABASE_URL",
            ),
            (&format!("{ENV}SUPABASE_SERVICE_ROLE_KEY=s3cret2"), "twice"),
            (
                "SUPABASE_SERVICE_ROLE_KEY='s3cret\nNEXT_PUBLIC_SUPABASE_URL=a",
                "SUPABASE_SERVICE_ROLE_KEY",
            ),
            (
                "SUPABASE_SERVICE_ROLE_KEY='s3cret' x\nNEXT_PUBLIC_SUPABASE_URL=a",
                "SUPABASE_SERVICE_ROLE_KEY",
            ),
            (
                "SUPABASE_SERVICE_ROLE_KEY=s3cret\rX=1\nNEXT_PUBLIC_SUPABASE_URL=a",
                "SUPABASE_SERVICE_ROLE_KEY",
            ),
        ] {
            fs::write(&file, text)?;
            assert!(refuse(why).contains(why), "{why}");
        }
        fs::write(&file, ENV)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o666))?;
        refuse("writable by others");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600))?;
        set_enabled(state, &p, true)?;

        git(&root, &["add", "-f", "apps/web/.env.cradle"])?;
        assert!(refuse("tracked").contains(".gitignore"));
        assert!(env_file(state, &p).is_err(), "checked again at each start");
        git(&root, &["rm", "-q", "--cached", "apps/web/.env.cradle"])?;
        fs::write(root.join(".gitignore"), "node_modules/\n")?;
        refuse("not ignored");
        fs::write(root.join(".gitignore"), ".env*\n")?;
        fs::rename(&file, root.join(".env.real"))?;
        symlink(root.join(".env.real"), &file)?;
        refuse("symlink");
        Ok(())
    }

    #[test]
    fn a_worktree_can_use_the_approved_main_checkout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = tempfile::tempdir()?;
        let root = fixture(dir.path())?;
        git(&root, &["add", "."])?;
        let who = [
            "-c",
            "user.name=Cradle",
            "-c",
            "user.email=test@example.invalid",
        ];
        git(&root, &[&who[..], &["commit", "-qm", "Base"]].concat())?;
        let child = dir.path().canonicalize()?.join("shop-returns");
        let add = ["worktree", "add", "-q", "-b", "returns"];
        git(&root, &[&add[..], &[child.to_str().unwrap()]].concat())?;
        fs::write(root.join("apps/web").join(FILE), ENV)?;
        let p = Project::discover(&child.join("apps/web"))?;
        assert!(
            set_enabled(state.path(), &p, true).is_err(),
            "main not approved"
        );
        approve(state.path(), &Project::discover(&root.join("apps/web"))?)?;
        set_enabled(state.path(), &p, true)?;
        assert!(env_file(state.path(), &p)?.is_some());
        Ok(())
    }

    #[test]
    fn a_repository_cannot_ask_for_reserved_names() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let app = dir.path().canonicalize()?;
        assert!(declared(&app)?.is_empty());
        let write = |text: &str| {
            fs::write(app.join("cradle.toml"), text).unwrap();
            declared(&app)
        };
        assert!(write("version = 1\nproject = 'compose'")?.is_empty());
        assert_eq!(
            write("version = 1\n[app]\nenv = ['B', 'A_1']")?,
            ["A_1", "B"]
        );
        for name in [
            "NODE_OPTIONS",
            "NODE_TLS_REJECT_UNAUTHORIZED",
            "NODE_ENV",
            "SSL_CERT_FILE",
            "LD_PRELOAD",
            "PATH",
            "CRADLE_PREVIEW_URL",
            "lower",
            "A=B",
            "A\\nB",
            "",
        ] {
            let text = format!("version = 1\n[app]\nenv = [\"{name}\"]");
            assert!(write(&text).is_err(), "{name}");
        }
        for text in [
            "[app]\nenv = ['A']",
            "version = 2\n[app]\nenv = ['A']",
            "version = 1\n[app]\nenv = ['A', 'A']",
            "version = 1\n[app]\nenv = ['A']\nvalues = 1",
            "version = 1\n[app]\nenv = 'A'",
        ] {
            assert!(write(text).is_err(), "{text}");
        }
        Ok(())
    }
}
