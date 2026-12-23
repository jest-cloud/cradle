//! One readWrite login per consumer and approved server. The server's own
//! initialization credentials stay in its container. Never replace an account
//! or claim a database that predates the login.
use super::{Machine, Placement, Project, settings};
use crate::project::hash;
use anyhow::{Context, Result, ensure};
use ring::hmac;
use std::{fs, io::Write, os::unix::fs::MetadataExt, path::Path};

fn password(root: &Path, key: &str, identity: &str) -> Result<String> {
    let file = root.join("mongo.key");
    if !file.try_exists()? {
        let mut secret = [0; 32];
        getrandom::fill(&mut secret).map_err(|_| anyhow::anyhow!("Randomness unavailable"))?;
        let mut temp = tempfile::NamedTempFile::new_in(root)?;
        temp.write_all(&secret)?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(&file)?;
    }
    let meta = file.symlink_metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & 0o077 == 0
            && meta.nlink() == 1
            && meta.len() == 32,
        "Check the private MongoDB key"
    );
    let secret = hmac::Key::new(hmac::HMAC_SHA256, &fs::read(file)?);
    Ok(hash(
        hmac::sign(&secret, format!("{key}:{identity}").as_bytes()).as_ref(),
    ))
}

// Check access control before authenticating. A missing key, an unexpected
// role or a name collision must fail without updating passwords or data.
const GRANT: &str = r#"
const e = process.env, name = e.CRADLE_DATABASE, admin = db.getSiblingDB("admin");
const user = e.CRADLE_USER, own = db.getSiblingDB(name);
if (!e.MONGO_INITDB_ROOT_USERNAME || !e.MONGO_INITDB_ROOT_PASSWORD) quit(1);
let denied = false;
try { denied = admin.runCommand({usersInfo:1}).code === 13; }
catch (err) { denied = err.code === 13; }
if (!denied) quit(1);
if (!admin.auth(e.MONGO_INITDB_ROOT_USERNAME,e.MONGO_INITDB_ROOT_PASSWORD).ok) quit(1);
if (!own.getUser(user)) {
    const list = admin.runCommand({listDatabases:1,nameOnly:true,filter:{name}});
    if (!list.ok || list.databases.length || own.runCommand({usersInfo:1}).users.length) quit(1);
    own.createUser({user,pwd:e.CRADLE_PASSWORD,roles:[{role:"readWrite",db:name}]});
}
const roles = own.getUser(user).roles;
if (roles.length !== 1 || roles[0].db !== name || roles[0].role !== "readWrite") quit(1);
admin.logout();
if (!own.auth(user,e.CRADLE_PASSWORD).ok) quit(1);
print("verified");
"#;

pub(super) async fn connect(
    vm: &Machine,
    root: &Path,
    p: &Project,
    row: &Placement,
    id: &str,
) -> Result<String> {
    let database = p.scoped_name();
    let user = format!("cradle_{}", &p.identity[..32]);
    let password = password(root, &row.key, &p.identity)?;
    let file = settings(&[
        ("CRADLE_DATABASE".into(), database.clone()),
        ("CRADLE_USER".into(), user.clone()),
        ("CRADLE_PASSWORD".into(), password.clone()),
    ])?
    .context("Missing login")?;
    // Never include command output in diagnostics.
    let args = [
        "exec",
        "--env-file",
        file.path().to_str().context("Invalid settings path")?,
        id,
        "mongosh",
        "--quiet",
        "--norc",
        "--eval",
        GRANT,
    ];
    ensure!(
        vm.engine_timeout(&args, 45)
            .await
            .as_deref()
            .is_ok_and(|out| out == "verified"),
        "MongoDB login verification failed"
    );
    Ok(format!(
        "mongodb://{user}:{password}@{}:27017/{database}?authSource={database}&directConnection=true",
        row.service
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn login_survives_sleep_and_is_bound_to_both_identities() -> Result<()> {
        let root = tempfile::tempdir()?;
        let get = |provider, checkout| password(root.path(), provider, checkout);
        let secret = get("one", "a")?;
        assert_eq!(get("one", "a")?, secret);
        assert_ne!(get("two", "a")?, secret);
        assert_ne!(get("one", "b")?, secret);
        fs::write(root.path().join("mongo.key"), b"")?;
        assert!(get("one", "a").is_err());
        Ok(())
    }
}
