//! Owner-private state. Store only approved project metadata, handles, digests,
//! exact resource identities and redacted outcomes. No source or service secrets.
use anyhow::{Result, ensure};
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use rusqlite::{Connection, params};
use serde::{Serialize, de::DeserializeOwned};
use std::{path::Path, sync::Mutex};

pub struct Journal(Mutex<Connection>, LessSafeKey);
impl Journal {
    pub fn open(dir: &Path) -> Result<Self> {
        let key_path = dir.join("manager.key");
        if !key_path.exists() {
            ensure!(!dir.join("manager.sqlite").exists(), "Missing journal key");
            let mut key = [0; 32];
            getrandom::fill(&mut key).map_err(|_| anyhow::anyhow!("Randomness unavailable"))?;
            crate::project::atomic(&key_path, &key)?;
        }
        let key = UnboundKey::new(&aead::AES_256_GCM, &std::fs::read(key_path)?)
            .map_err(|_| anyhow::anyhow!("Invalid journal key"))?;
        let db = Connection::open(dir.join("manager.sqlite"))?;
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            CREATE TABLE IF NOT EXISTS environments (
              environment TEXT PRIMARY KEY, version INTEGER NOT NULL, state BLOB NOT NULL
            );",
        )?;
        Ok(Self(Mutex::new(db), LessSafeKey::new(key)))
    }

    pub fn put(&self, env: &str, state: &impl Serialize) -> Result<()> {
        self.write(env, state, None)
    }

    pub fn delete(&self, env: &str) -> Result<()> {
        self.0
            .lock()
            .unwrap()
            .execute("DELETE FROM environments WHERE environment=?1", [env])?;
        Ok(())
    }
    // Replace the active record with its replay receipt in one transaction.
    pub fn archive(&self, env: &str, key: &str, state: &impl Serialize) -> Result<()> {
        self.write(key, state, Some(env))
    }
    fn write(&self, env: &str, state: &impl Serialize, previous: Option<&str>) -> Result<()> {
        self.write_rows([(env, state)], previous)
    }

    // One VM process backs multiple environments. Publish its new identity in
    // every encrypted binding (including retained providers) at one commit.
    pub fn put_group(&self, rows: &[(String, serde_json::Value)]) -> Result<()> {
        self.write_rows(rows.iter().map(|(key, state)| (key.as_str(), state)), None)
    }
    fn write_rows<'a, T: Serialize + 'a>(
        &self,
        rows: impl IntoIterator<Item = (&'a str, &'a T)>,
        previous: Option<&str>,
    ) -> Result<()> {
        let mut db = self.0.lock().unwrap();
        let tx = db.transaction()?;
        if let Some(old) = previous {
            tx.execute("DELETE FROM environments WHERE environment=?1", [old])?;
        }
        for (env, state) in rows {
            let mut data = serde_json::to_vec(state)?;
            let mut nonce = [0; 12];
            getrandom::fill(&mut nonce).map_err(|_| anyhow::anyhow!("Randomness unavailable"))?;
            self.1
                .seal_in_place_append_tag(
                    Nonce::assume_unique_for_key(nonce),
                    Aad::from(env.as_bytes()),
                    &mut data,
                )
                .map_err(|_| anyhow::anyhow!("Could not protect state"))?;
            data.extend(nonce);
            tx.execute(
                "INSERT INTO environments VALUES (?1,1,?2)
            ON CONFLICT(environment) DO UPDATE SET state=excluded.state, version=excluded.version",
                params![env, data],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn read<T: DeserializeOwned>(&self) -> Result<Vec<(String, T)>> {
        self.matching(None)
    }

    pub fn grace<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        Ok(self.matching(Some(key))?.pop().map(|(_, v)| v))
    }

    fn matching<T: DeserializeOwned>(&self, only: Option<&str>) -> Result<Vec<(String, T)>> {
        let guard = self.0.lock().unwrap();
        let mut stmt = guard
            .prepare("SELECT environment,version,state FROM environments ORDER BY environment")?;
        let mut rows = stmt.query([])?;
        let mut result = Vec::new();
        while let Some(row) = rows.next()? {
            ensure!(row.get::<_, i64>(1)? == 1, "Unsupported journal version");
            let mut data: Vec<u8> = row.get(2)?;
            let env: String = row.get(0)?;
            if !only.map_or(!env.starts_with('#'), |key| key == env) {
                continue;
            }
            ensure!(data.len() >= 28, "Corrupt journal");
            let n = data.len() - 12;
            let (bytes, nonce) = data.split_at_mut(n);
            let plain = self
                .1
                .open_in_place(
                    Nonce::assume_unique_for_key(nonce.try_into()?),
                    Aad::from(env.as_bytes()),
                    bytes,
                )
                .map_err(|_| anyhow::anyhow!("Journal authentication failed"))?;
            result.push((env, serde_json::from_slice(plain)?));
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::{fs, process::Command};

    const CHILD: &str = "CRADLE_ISOLATED_INTERRUPT_WRITER";
    const INTERRUPTED: i32 = 77;

    #[test]
    fn interrupted_write_preserves_bindings_and_holds() -> Result<()> {
        // Exercise the production encrypted write path in a child. Exiting
        // inside SQLite's pre-commit hook skips unwinding and DB close.
        if let Ok(operation) = std::env::var(CHILD) {
            ensure!(fs::read_to_string(".disposable-writer")? == operation);
            let db = Journal::open(Path::new("."))?;
            {
                let mut conn = db.0.lock().unwrap();
                conn.execute_batch(
                    "PRAGMA cache_size=4; PRAGMA cache_spill=ON; PRAGMA wal_autocheckpoint=0;",
                )?;
                conn.commit_hook(Some(|| -> bool { std::process::exit(INTERRUPTED) }))?;
            }
            // Force dirty pages to spill to WAL before interruption.
            let replacement =
                json!({"binding":null,"leases":{},"pinned":false,"data":"x".repeat(1024*1024)});
            match operation.as_str() {
                "put" => db.put("env_a", &replacement)?,
                "group" => db.put_group(&[
                    ("env_a".into(), replacement.clone()),
                    ("env_b".into(), replacement.clone()),
                    ("#provider-grace".into(), replacement.clone()),
                ])?,
                "archive" => db.archive("env_a", "closed/env_a", &replacement)?,
                _ => anyhow::bail!("Unexpected operation"),
            }
            anyhow::bail!("The writer reached the end of the transaction")
        }

        for operation in ["put", "archive", "group"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path();
            fs::write(root.join(".disposable-writer"), operation)?;
            let original = json!({"binding":{"engine":"engine_a","containers":{"renderer":"first"},"network":"first-net"},
                "leases":{"l1":{"owner":"codex","end":2000000000}},"pinned":true,"review":2000000001,
                "data":{"invoice":42,"footer":"original"}});
            let peer = json!({"binding":{"engine":"engine_a","containers":{"renderer":"first"},"network":"second-net"},"pinned":true});
            {
                let db = Journal::open(root)?;
                db.put("env_a", &original)?;
                db.put("env_b", &peer)?;
            }
            let output = Command::new(std::env::current_exe()?)
                .current_dir(root)
                .args([
                    "--exact",
                    "journal::tests::interrupted_write_preserves_bindings_and_holds",
                ])
                .env(CHILD, operation)
                .output()?;
            ensure!(
                output.status.code() == Some(INTERRUPTED),
                "Writer did not exit at commit"
            );
            ensure!(
                fs::metadata(root.join("manager.sqlite-wal"))?.len() > 8192,
                "No page spill in interrupted transaction"
            );
            let recovered = Journal::open(root)?;
            let wanted = vec![
                ("env_a".to_owned(), original.clone()),
                ("env_b".to_owned(), peer.clone()),
            ];
            assert_eq!(recovered.read::<Value>()?, wanted);
            let integrity: String =
                recovered
                    .0
                    .lock()
                    .unwrap()
                    .query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
            assert_eq!(integrity, "ok");
            // A retry succeeds once and keeps the surviving peer's state.
            let receipt = json!({"retired":true});
            recovered.archive("env_a", "closed/env_a", &receipt)?;
            drop(recovered);
            assert_eq!(
                Journal::open(root)?.read::<Value>()?,
                vec![("closed/env_a".into(), receipt), ("env_b".into(), peer)]
            );
        }
        Ok(())
    }
}
