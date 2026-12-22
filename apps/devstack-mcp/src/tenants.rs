//! Credential bindings available to approved Compose consumers.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Adapter {
    MongoDatabase,
    RedisAcl,
    RedisPrivate,
}

use crate::{
    compose::{Placement, Recipe},
    project::{Project, hash, id},
};
use anyhow::{Context, Result, ensure};
use cradle_engine::machine::Machine;
use ring::hmac;
use std::{collections::BTreeMap, fs, io::Write, os::unix::fs::MetadataExt, path::Path};
use tempfile::NamedTempFile;
use tokio::time::{Duration, sleep};

/// This file is independent of checkout source and is never sent to agents.
/// The runtime mutex serializes launches, and persist_noclobber also protects
/// against a second process racing initial setup.
fn key(root: &Path) -> Result<hmac::Key> {
    let file = root.join("adapter.key");
    if !file.try_exists()? {
        let mut temp = NamedTempFile::new_in(root)?;
        temp.write_all(id("adapter").as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(&file)?;
    }
    let meta = file.symlink_metadata()?;
    ensure!(
        meta.is_file()
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.mode() & 0o077 == 0
            && meta.nlink() == 1
            && meta.len() == 48,
        "Check permissions and integrity of the adapter key"
    );
    Ok(hmac::Key::new(hmac::HMAC_SHA256, &fs::read(file)?))
}

pub fn settings(env: &[(String, String)]) -> Result<Option<NamedTempFile>> {
    if env.is_empty() {
        return Ok(None);
    }
    let mut file = NamedTempFile::new()?;
    for (name, value) in env {
        ensure!(!value.contains(['\r', '\n', '\0']));
        writeln!(file, "{name}={value}")?;
    }
    Ok(Some(file))
}

// Provisioner state remains on the trusted provider. Only this tenant's
// credentials are substituted into the launch environment of its callers.
pub struct Account {
    pub adapter: Adapter,
    namespace: String,
    user: String,
    password: String,
    provisioner: String,
}

#[derive(Default)]
pub struct Access(BTreeMap<String, Account>);

impl Access {
    pub fn new(root: &Path, p: &Project, rows: &[Placement]) -> Result<Self> {
        let recipe = p.compose.as_ref().context("Missing Compose plan")?;
        let mut accounts = BTreeMap::new();
        if recipe.adapters.is_empty() {
            return Ok(Self::default());
        }
        let key = key(root)?;
        let sharing = crate::datasets::approved(root, p)?;
        for row in rows {
            let Some(adapter) = recipe.adapters.get(&row.service) else {
                continue;
            };
            let is_shared = sharing
                .as_ref()
                .is_some_and(|group| group.services.contains_key(&row.service));
            let dataset = if let Some(group) = sharing.as_ref().filter(|_| is_shared) {
                ensure!(
                    group.services[&row.service] == row.key,
                    "End shared data access before overriding its provider"
                );
                &group.id
            } else {
                &p.identity
            };
            accounts.insert(
                row.service.clone(),
                Account::new(&key, *adapter, &row.key, &p.identity, dataset),
            );
        }
        Ok(Self(accounts))
    }
    pub fn account(&self, service: &str) -> Option<&Account> {
        self.0.get(service)
    }
    pub fn env(
        &self,
        recipe: &Recipe,
        service: &str,
        mut env: Vec<(String, String)>,
    ) -> Result<Option<NamedTempFile>> {
        if let Some(account) = self.account(service) {
            if account.adapter == Adapter::MongoDatabase {
                env.push(("MONGO_INITDB_ROOT_USERNAME".into(), "cradle".into()));
                env.push((
                    "MONGO_INITDB_ROOT_PASSWORD".into(),
                    account.provisioner.clone(),
                ));
            } else {
                env.push(("CRADLE_ADMIN".into(), account.provisioner.clone()));
            }
        }
        if let Some(bindings) = recipe.bindings.get(service) {
            for (name, template) in bindings {
                let value = if let Some(target) =
                    template.strip_prefix('{').and_then(|v| v.strip_suffix('}'))
                {
                    let (alias, field) = target.split_once('.').context("Invalid binding")?;
                    let account = self.account(alias).context("Missing account")?;
                    match field {
                        "uri" => account.uri(alias),
                        "prefix" => account.prefix(),
                        _ => anyhow::bail!("Unsupported binding"),
                    }
                } else {
                    ensure!(template.starts_with("http://"));
                    template.clone()
                };
                env.push((name.clone(), value));
            }
        }
        settings(&env)
    }
}

impl Account {
    fn new(
        key: &hmac::Key,
        adapter: Adapter,
        provider: &str,
        identity: &str,
        dataset: &str,
    ) -> Self {
        let namespace = format!("d_{}", &hash(format!("{provider}:{dataset}"))[..32]);
        let user = if adapter == Adapter::RedisPrivate {
            "default".into()
        } else {
            format!("u_{}", &hash(format!("{namespace}:{identity}"))[..32])
        };
        let secret =
            |label: &str| hash(hmac::sign(key, format!("{provider}:{label}").as_bytes()).as_ref());
        Self {
            password: secret(&format!("{namespace}:{user}")),
            provisioner: secret("admin"),
            adapter,
            namespace,
            user,
        }
    }
    fn prefix(&self) -> String {
        if self.adapter == Adapter::RedisPrivate {
            String::new()
        } else {
            format!("{}:", self.namespace)
        }
    }
    fn uri(&self, alias: &str) -> String {
        match self.adapter {
            Adapter::MongoDatabase => format!(
                "mongodb://{}:{}@{alias}:27017/{}?authSource={}&directConnection=true",
                self.user, self.password, self.namespace, self.namespace
            ),
            Adapter::RedisAcl => format!("redis://{}:{}@{alias}:6379/0", self.user, self.password),
            Adapter::RedisPrivate => format!("redis://:{}@{alias}:6379/0", self.password),
        }
    }
    pub fn volumes(&self) -> &'static [&'static str] {
        match self.adapter {
            Adapter::MongoDatabase => &["/data/db", "/data/configdb"],
            _ => &["/data"],
        }
    }
    pub fn command(&self) -> &'static [&'static str] {
        match self.adapter {
            Adapter::MongoDatabase => &["mongod", "--wiredTigerCacheSizeGB", "0.25"],
            _ => &["sh", "-ec", REDIS_START],
        }
    }
    pub fn options(&self) -> &'static [&'static str] {
        match self.adapter {
            // The official entrypoint fixes volume ownership and drops to
            // mongodb before boot. Application containers never get these.
            Adapter::MongoDatabase => &[
                "--cap-add",
                "CHOWN",
                "--cap-add",
                "SETGID",
                "--cap-add",
                "SETUID",
                "--cap-add",
                "DAC_OVERRIDE",
            ],
            _ => &["--user", "redis"],
        }
    }
    pub fn grant(&self) -> Option<Grant> {
        (self.adapter != Adapter::RedisPrivate).then(|| Grant {
            adapter: self.adapter,
            namespace: self.namespace.clone(),
            user: self.user.clone(),
        })
    }
    pub async fn provision(&self, vm: &Machine, container: &str) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(60), self.install(vm, container))
            .await
            .context("Timed out verifying namespace access")?
    }
    async fn install(&self, vm: &Machine, container: &str) -> Result<()> {
        let mut env = vec![
            ("TENANT_DB".into(), self.namespace.clone()),
            ("TENANT_USER".into(), self.user.clone()),
            ("TENANT_PASSWORD".into(), self.password.clone()),
            ("TENANT_PREFIX".into(), self.prefix()),
        ];
        let (ready, command): (&str, &[&str]) = match self.adapter {
            Adapter::MongoDatabase => (
                "test \"$(cat /proc/1/comm)\" = mongod",
                &["mongosh", "--quiet", "--norc", "--eval", MONGO_GRANT],
            ),
            _ => {
                env.push(("TENANT_DIGEST".into(), hash(&self.password)));
                (
                    "REDISCLI_AUTH=\"$CRADLE_ADMIN\" redis-cli --user provision ping | grep -qx PONG",
                    &["sh", "-ec", REDIS_GRANT],
                )
            }
        };
        let file = settings(&env)?.unwrap();
        for _ in 0..60 {
            if vm
                .engine(&["exec", container, "sh", "-ec", ready])
                .await
                .is_ok()
            {
                let mut args = vec![
                    "exec",
                    "--env-file",
                    file.path().to_str().context("Invalid adapter path")?,
                    container,
                ];
                args.extend(command);
                // Never surface server output or credentials from the CLI.
                if vm
                    .engine(&args)
                    .await
                    .as_deref()
                    .is_ok_and(|v| v == "verified")
                {
                    return Ok(());
                }
            }
            sleep(Duration::from_millis(500)).await;
        }
        anyhow::bail!(
            "Could not verify {:?} namespace. Check the approved image and retained volume.",
            self.adapter
        )
    }
}

/// Only non-secret account names survive provisioning. Never drop tenant
/// records or volumes while revoking a sleeping consumer's access.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Grant {
    adapter: Adapter,
    namespace: String,
    user: String,
}
impl Grant {
    pub async fn revoke(&self, vm: &Machine, id: &str) -> Result<()> {
        let env = settings(&[
            ("TENANT_USER".into(), self.user.clone()),
            ("TENANT_DB".into(), self.namespace.clone()),
        ])?
        .unwrap();
        let mut args = vec![
            "exec",
            "--env-file",
            env.path().to_str().context("Invalid path")?,
            id,
        ];
        if self.adapter == Adapter::MongoDatabase {
            args.extend([
                "mongosh",
                "--quiet",
                "--norc",
                "--eval",
                r#"
const e=process.env, d=db.getSiblingDB(e.TENANT_DB);
if(!db.getSiblingDB("admin").auth("cradle",e.MONGO_INITDB_ROOT_PASSWORD).ok) quit(1);
if(d.getUser(e.TENANT_USER)) d.dropUser(e.TENANT_USER);
if(d.getUser(e.TENANT_USER)) quit(1);
print("revoked")
"#,
            ]);
        } else {
            args.extend(["sh","-ec",r#"
REDISCLI_AUTH="$CRADLE_ADMIN" redis-cli --user provision --raw ACL DELUSER "$TENANT_USER" | grep -Eq '^[01]$'
echo revoked
"#]);
        }
        ensure!(
            vm.engine(&args)
                .await
                .as_deref()
                .is_ok_and(|s| s == "revoked"),
            "Could not revoke {:?} consumer access",
            self.adapter
        );
        Ok(())
    }
}

// For new volumes, the official image initializes root on its private loopback
// interface and starts the final service with --auth before this script runs.
const MONGO_GRANT: &str = r#"
const e=process.env, d=db.getSiblingDB(e.TENANT_DB), admin=db.getSiblingDB("admin");
if(!admin.auth("cradle",e.MONGO_INITDB_ROOT_PASSWORD).ok) quit(1);
const role={role:"readWrite",db:e.TENANT_DB};
if(!d.getUser(e.TENANT_USER)) d.createUser({user:e.TENANT_USER,pwd:e.TENANT_PASSWORD,roles:[role]});
const roles=d.getUser(e.TENANT_USER).roles;
if(roles.length!==1||roles[0].role!==role.role||roles[0].db!==role.db) quit(1);
admin.logout();
if(!d.auth(e.TENANT_USER,e.TENANT_PASSWORD).ok) quit(1);
if(!d.runCommand({find:"tenant_probe",filter:{},limit:1}).ok) quit(1);
print("verified");
"#;

// No unauthenticated listener during bootstrap. The provisioner can grant
// identities, but cannot read data. Recreate ACLs in memory on every wake.
const REDIS_START: &str = r#"
umask 077
printf 'user default off resetkeys resetchannels -@all\nuser provision on >%s resetkeys resetchannels -@all +acl|setuser +acl|deluser +ping\n' "$CRADLE_ADMIN" >/tmp/cradle.acl
exec redis-server --aclfile /tmp/cradle.acl --databases 1 --appendonly yes --save ""
"#;
const REDIS_GRANT: &str = r##"
REDISCLI_AUTH="$CRADLE_ADMIN" redis-cli --user provision --raw ACL SETUSER "$TENANT_USER" reset on "#$TENANT_DIGEST" resetkeys "~${TENANT_PREFIX}*" resetchannels "&${TENANT_PREFIX}*" -@all +ping +get +set +del +exists +expire +ttl +incr +lpush +rpush +lpop +rpop +llen +lrange +publish +subscribe +unsubscribe | grep -qx OK
REDISCLI_AUTH="$TENANT_PASSWORD" redis-cli --user "$TENANT_USER" --raw ping | grep -qx PONG
REDISCLI_AUTH="$TENANT_PASSWORD" redis-cli --user "$TENANT_USER" --raw exists "${TENANT_PREFIX}probe" | grep -Eq '^[01]$'
echo verified
"##;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{datasets, preview::testing::project};

    #[test]
    fn adapter_namespaces_survive_wake_and_approval_is_bound_to_consumers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let mut a = project("one.localhost");
        a.compose = Some(Recipe::isolated_recipe());
        let mut b = a.clone();
        b.identity = "b".repeat(32);
        let mut c = a.clone();
        c.identity = "c".repeat(32);
        let credentials =
            |p: &Project| Access::new(root, p, &p.compose.as_ref().unwrap().plan(p, &[]));
        let one = credentials(&a)?;
        let two = credentials(&b)?;
        for service in ["mongo", "cache"] {
            let first = one.account(service).unwrap();
            let other = two.account(service).unwrap();
            ensure!(
                first.namespace != other.namespace
                    && first.user != other.user
                    && first.password != other.password
            );
            ensure!(first.provisioner == other.provisioner);
            let env = one
                .env(a.compose.as_ref().unwrap(), "web", Vec::new())?
                .unwrap();
            let text = fs::read_to_string(env.path())?;
            ensure!(text.contains(&first.password) && !text.contains(&first.provisioner));
            ensure!(!a.describe().to_string().contains(&first.password));
        }
        let group = datasets::Dataset {
            id: id("dataset"),
            members: BTreeMap::from([
                (a.env(), datasets::revision(&a)?),
                (b.env(), datasets::revision(&b)?),
            ]),
            services: BTreeMap::from([
                ("mongo".into(), "test-mongo".into()),
                ("cache".into(), "test-cache".into()),
            ]),
        };
        datasets::save(root, &[group])?;
        ensure!(
            !datasets::isolated(root, &a)
                && !datasets::isolated(root, &b)
                && datasets::isolated(root, &c)
        );
        let shared_a = credentials(&a)?;
        let shared_b = credentials(&b)?;
        let other = credentials(&c)?;
        for service in ["mongo", "cache"] {
            let first = shared_a.account(service).unwrap();
            let second = shared_b.account(service).unwrap();
            ensure!(
                first.namespace == second.namespace
                    && first.user != second.user
                    && first.password != second.password
            );
            ensure!(
                first.namespace != one.account(service).unwrap().namespace
                    && first.namespace != other.account(service).unwrap().namespace
            );
        }
        let private = a.compose.as_ref().unwrap().plan(&a, &["mongo".into()]);
        ensure!(Access::new(root, &a, &private).is_err());
        b.manifest = "changed".into();
        ensure!(credentials(&b).is_err());
        datasets::save(root, &[])?;
        let restored = credentials(&a)?;
        ensure!(
            restored.account("mongo").unwrap().password == one.account("mongo").unwrap().password
        );
        fs::write(root.join("datasets.json"), "invalid")?;
        ensure!(!datasets::isolated(root, &a) && credentials(&a).is_err());
        Ok(())
    }
}
