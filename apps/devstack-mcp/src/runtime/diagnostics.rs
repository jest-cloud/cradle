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
    if let Some(c) = &p.compose {
        return c
            .plan(p, &b.private)
            .into_iter()
            .find(|row| row.service == name)
            .map(|row| row.key);
    }
    (name == p.service).then(|| b.primary.clone())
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
        let private = if let Some(recipe) = &p.compose {
            recipe
                .plan(p, &b.private)
                .iter()
                .any(|row| row.service == name && row.scope == "worktree")
        } else {
            name == p.service
        };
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
            if let Some(health) = p.compose.as_ref().and_then(|c| c.health(&name)) {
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
    fn redact_every_value_including_multiline_and_binary_output() {
        let lines = redact(b"error token=supersecret\npassword\n\xffConnection refused\n");
        assert_eq!(lines.len(), 3);
        assert!(!lines.join("").contains("secret") && !lines.join("").contains("password"));
        assert!(lines[2].contains("Connection refused"));
        assert_eq!(redact("ready\n".repeat(500).as_bytes()).len(), 12);
    }
}
