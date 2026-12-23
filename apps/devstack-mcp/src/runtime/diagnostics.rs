//! Keep private runtime data out of MCP responses. The dashboard only gets
//! fixed categories, never raw stderr, request paths, arguments or payloads.
use super::{Binding, Pool, Project, engine_id, lighter_pid};
use anyhow::{Context, Result, ensure};
use serde_json::Value;

#[derive(Debug)]
pub(crate) struct ServiceFailure(pub String);
impl std::fmt::Display for ServiceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Could not start {}", self.0)
    }
}

/// The last lines of a failed build or service. They can hold secrets, so
/// they're never saved, logged or given to agents. Only the app shows them.
#[derive(Debug)]
pub(crate) struct LastOutput(pub Vec<String>);
impl std::fmt::Display for LastOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The app shows its last output")
    }
}
impl LastOutput {
    pub fn read(text: &str) -> Self {
        let mut lines: Vec<String> = text
            .lines()
            .map(|line| {
                // Without colors and cursor movements.
                let mut plain = String::new();
                let mut chars = line.rsplit('\r').next().unwrap_or(line).chars().peekable();
                while let Some(c) = chars.next() {
                    if c == '\u{1b}' && chars.next_if_eq(&'[').is_some() {
                        while chars.next().is_some_and(|c| !c.is_ascii_alphabetic()) {}
                    } else if c == '\t' || !c.is_control() {
                        plain.push(c);
                    }
                }
                plain.trim_end().chars().take(300).collect()
            })
            .filter(|line: &String| !line.is_empty())
            .collect();
        lines.drain(..lines.len().saturating_sub(40));
        Self(lines)
    }
}
impl super::Runtime {
    /// What a service of this project printed last, while it still exists.
    pub(super) async fn said(
        &self,
        p: &Project,
        private: &[String],
        service: &str,
    ) -> Option<LastOutput> {
        let name = service.rsplit('.').next()?;
        let steps = p.compose.steps(p, private);
        let row = steps.iter().find(|row| {
            row.service == name || service == p.qualified() && row.service == p.compose.web
        })?;
        // Do not relay arbitrary startup output from a service that received
        // a generated login. A client may print its connection string.
        if p.compose.dependencies(&row.service).iter().any(|dep| {
            p.compose
                .sharing
                .get(dep)
                .is_some_and(|r| r.mongo_uri.is_some())
        }) {
            return None;
        }
        // Services shared by the whole Mac can belong to other projects.
        if !matches!(row.scope.as_str(), "worktree" | "project") {
            return None;
        }
        let (id, _) = self.compose.nodes.get(&row.key)?;
        let text = self.vm.last_output(id, "40").await.ok()?;
        Some(LastOutput::read(&String::from_utf8_lossy(&text))).filter(|said| !said.0.is_empty())
    }
}
impl Pool {
    pub(crate) async fn said(
        &self,
        p: &Project,
        private: &[String],
        service: &str,
    ) -> Option<LastOutput> {
        self.inner
            .lock()
            .await
            .as_ref()?
            .said(p, private, service)
            .await
    }
}

// A positive allowlist protects arbitrary secret formats (including multiline
// values). Preserve order and line numbers so repeated issues are visible.
pub(super) fn redact(output: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(output);
    text.trim_end()
        .lines()
        .rev()
        .take(12)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .enumerate()
        .map(|(i, line)| {
            let line = line.to_ascii_lowercase();
            let category = if line.contains("econnrefused") || line.contains("connection refused") {
                "Connection refused"
            } else if line.contains("timeout") || line.contains("timed out") {
                "Timeout"
            } else if line.contains("permission denied") || line.contains("unauthorized") {
                "Access denied"
            } else if line.contains("no space left") {
                "Storage full"
            } else if line.contains("failed") || line.contains("error") || line.contains("panic") {
                "Error"
            } else if line.contains("listening") || line.contains("ready") {
                "Readiness message"
            } else {
                "Output"
            };
            format!("{} · {category} · [redacted]", i + 1)
        })
        .collect()
}

fn key(p: &Project, b: &Binding, name: &str) -> Option<String> {
    p.compose
        .plan(p, &b.private)
        .into_iter()
        .find(|row| row.service == name)
        .map(|row| row.key)
}

impl Pool {
    // Resolve the qualified service against the active binding, including an
    // explicitly private override. Never use a caller-supplied container ID.
    pub(crate) async fn private_logs(
        &self,
        p: &Project,
        b: &Binding,
        service: &str,
    ) -> Result<Vec<String>> {
        let name = service
            .strip_prefix(&format!("{}.", p.name))
            .context("Wrong project")?;
        let private = p
            .compose
            .plan(p, &b.private)
            .iter()
            .any(|row| row.service == name && row.scope == "worktree");
        ensure!(private, "Private service required");
        let placement = key(p, b, name).context("Unknown service")?;
        let id = b.containers.get(&placement).context("No active binding")?;
        ensure!(id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit()));
        let guard = self.inner.try_lock().context("Engine busy")?;
        let rt = guard.as_ref().context("No engine")?;
        ensure!(
            rt.active.get(&p.env()) == Some(&b.primary)
                && b.pid == lighter_pid(self.root())?
                && b.engine == engine_id(&rt.vm).await?
        );
        Ok(redact(&rt.vm.recent_output(id).await?))
    }

    pub async fn diagnostics(
        &self,
        p: &Project,
        b: &Binding,
        rows: &mut [Value],
        retry: Option<&str>,
    ) -> Result<()> {
        let guard = self.inner.try_lock().context("Engine busy")?;
        let rt = guard.as_ref().context("No engine")?;
        ensure!(
            rt.active.get(&p.env()) == Some(&b.primary)
                && b.pid == lighter_pid(self.root())?
                && b.engine == engine_id(&rt.vm).await?
        );
        let mut retried = false;
        for row in rows.iter_mut() {
            let name = row["service"]
                .as_str()
                .context("Unknown service")?
                .to_owned();
            let key = key(p, b, &name).context("Unknown placement")?;
            let id = b.containers.get(&key).context("Missing binding")?;
            ensure!(id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit()));
            // Use immutable IDs even when a process is no longer running.
            let status = rt
                .vm
                .engine_timeout(
                    &["inspect", "--format", "{{.Id}} {{.State.Running}}", id],
                    3,
                )
                .await;
            let running = status.is_ok_and(|s| s == format!("{id} true"));
            row["status"] = Value::from(if running {
                "Running"
            } else {
                "Stopped or unavailable"
            });
            if !running {
                row["failed"] = Value::Bool(true);
                continue;
            }
            if row["scope"] != "worktree" {
                continue;
            }
            if let Some(health) = p
                .compose
                .filled_health(&name, &crate::compose::settings::Settings::of(p)?)?
            {
                row["retry"] = Value::Bool(true);
                if retry == Some(&name) {
                    let mut cmd = vec!["exec", id.as_str()];
                    cmd.extend(health.test.iter().skip(1).map(String::as_str));
                    let seconds = crate::compose::Health::seconds(&health.timeout, 3)?;
                    let passed = rt.vm.engine_timeout(&cmd, seconds).await.is_ok();
                    row["failed"] = Value::Bool(!passed);
                    row["status"] = Value::from(if passed {
                        "Readiness passed"
                    } else {
                        "Readiness failed"
                    });
                    retried = true;
                }
            }
            row["logs"] = match rt.vm.recent_output(id).await {
                Ok(bytes) => serde_json::json!(redact(&bytes)),
                Err(_) => serde_json::json!(["Log unavailable"]),
            };
        }
        ensure!(
            retry.is_none() || retried,
            "Choose an approved private readiness check"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn last_output_is_short_and_plain() {
        let text = format!(
            "{}10%\r100%\n\u{1b}[31mbad\u{1b}[0m thing\u{7}\n\n",
            "old\n".repeat(60)
        );
        let said = LastOutput::read(&text);
        assert_eq!(said.0.len(), 40);
        assert_eq!(said.0[37..], ["old", "100%", "bad thing"]);
        assert!(!said.to_string().contains("bad"));
    }

    #[test]
    fn redact_every_value_including_multiline_and_binary_output() {
        let lines = redact(b"error token=supersecret\npassword\n\xffConnection refused\n");
        assert_eq!(lines.len(), 3);
        assert!(!lines.join("").contains("secret") && !lines.join("").contains("password"));
        assert!(lines[2].contains("Connection refused"));
        assert_eq!(redact("ready\n".repeat(500).as_bytes()).len(), 12);
    }
}
