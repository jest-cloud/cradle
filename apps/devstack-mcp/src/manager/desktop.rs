//! Desktop-only diagnosis and private placement review. Actions are keyed by
//! the selected manager's enrollment. No file path or engine ID comes from JS.
use super::*;
use anyhow::Context;
use std::collections::BTreeSet;

fn graph(p: &Project, s: &State) -> Vec<Value> {
    let mut rows = p.services();
    for row in &mut rows {
        let name = row["service"]
            .as_str()
            .unwrap_or_default()
            .split_once('.')
            .map_or("", |v| v.1)
            .to_owned();
        row["service"] = json!(name);
        if s.private.contains(&name) {
            row["scope"] = json!("worktree");
        }
        row["status"] = json!(if s.state == "ready" {
            "Unverified"
        } else {
            "Inactive"
        });
        if s.state == "failed" && s.first_failure.as_ref() == Some(&name) {
            row["failed"] = json!(true);
            row["status"] = json!("Start failed");
        }
    }
    rows
}
#[derive(Debug)]
struct Change {
    private: Vec<String>,
    snapshot: String,
    restart: Vec<String>,
    callers: Vec<String>,
    token: String,
}
fn change(p: &Project, s: &State, name: &str) -> Result<Change> {
    let recipe = p.compose.as_ref().context("Compose required")?;
    ensure!(recipe.can_override(name));
    let current = recipe.plan(p, &s.private);
    ensure!(
        current
            .iter()
            .any(|row| row.service == name && row.scope != "worktree")
    );
    let mut requested = s.private.clone();
    requested.push(name.to_owned());
    let mut callers = BTreeSet::from([name.to_owned()]);
    // review() uses dependency order, so a single forward walk also covers
    // indirect callers. Existing sharing outside this checkout is untouched.
    for row in recipe.review(p) {
        if row["dependencies"].as_array().is_some_and(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .any(|n| callers.contains(n))
        }) {
            let caller = row["service"]
                .as_str()
                .context("Missing caller")?
                .to_owned();
            if current
                .iter()
                .any(|v| v.service == caller && v.scope != "worktree")
            {
                ensure!(recipe.can_override(&caller));
                requested.push(caller.clone());
            }
            callers.insert(caller);
        }
    }
    let private = recipe.overrides(
        p,
        &requested
            .iter()
            .map(|v| json!(format!("{}.{}", p.name, v)))
            .collect::<Vec<_>>(),
    )?;
    let plan = recipe.plan(p, &private);
    ensure!(
        plan.iter()
            .filter(|r| callers.contains(&r.service))
            .all(|r| r.scope == "worktree")
    );
    let restart = plan
        .into_iter()
        .filter(|r| r.scope == "worktree")
        .map(|r| r.service)
        .collect();
    callers.remove(name);
    let snapshot = p.sources()?.key();
    let token = crate::project::hash(serde_json::to_vec(&(
        p, &s.private, &s.binding, &s.state, name, &snapshot, &private,
    ))?);
    Ok(Change {
        private,
        snapshot,
        restart,
        callers: callers.into_iter().collect(),
        token,
    })
}

impl Entry {
    pub(super) async fn controls(self: &Arc<Self>, tool: &str, a: &Value) -> Value {
        let p = &self.route.p;
        let mut s = self.state.lock().await;
        s.prune();
        if self.route.closed.load(SeqCst) || !p.present() {
            return fail("CONFLICT", "This checkout is unavailable.");
        }
        let name = a["service"].as_str().unwrap_or("");
        if matches!(tool, "desktop_diagnose" | "desktop_retry") {
            let retry = (tool == "desktop_retry").then_some(name);
            if retry.is_some()
                && (s.state != "ready"
                    || s.held()
                    || self.route.requests.load(SeqCst) > 0
                    || p.verify().is_err())
            {
                return fail(
                    "CONFLICT",
                    "Wait for this checkout to be idle and confirm its configuration.",
                );
            }
            let mut rows = graph(p, &s);
            let binding = s.binding.clone();
            let ready = s.state == "ready";
            let mut first = if s.state == "failed" {
                s.first_failure.clone()
            } else {
                None
            };
            let events = s.events.iter().rev().take(12).cloned().collect::<Vec<_>>();
            let rolled_back =
                s.state == "failed" && binding.is_none() && s.pending.is_none() && !s.held();
            // Holding the state while awaiting a launcher's Pool mutex could
            // deadlock a journal write. Diagnostics use try_lock and timeouts.
            if ready && let Some(b) = binding {
                let result = tokio::time::timeout(
                    Duration::from_secs(30),
                    self.pool.diagnostics(p, &b, &mut rows, retry),
                )
                .await;
                if !matches!(result, Ok(Ok(()))) {
                    return fail(
                        "CONFLICT",
                        "Could not confirm the selected service. Wait for other operations and refresh.",
                    );
                }
                if self.route.verify().await.is_err()
                    && let Some(primary) = rows.iter_mut().find(|r| r["service"] == p.service)
                {
                    primary["status"] = json!("HTTPS unavailable");
                    primary["failed"] = json!(true);
                }
                first = rows
                    .iter()
                    .find(|v| v["failed"] == true)
                    .and_then(|v| v["service"].as_str().map(str::to_owned));
            } else if retry.is_some() {
                return fail("CONFLICT", "No active services to check.");
            }
            return ok(
                json!({"root":p.root,"rows":rows,"first":first,"events":events,"rolled_back":rolled_back}),
            );
        }
        let Ok(change) = change(p, &s, name) else {
            return fail(
                "INVALID_POLICY",
                "The approved placement or its dependencies changed. Review the project and try again.",
            );
        };
        let running = s.state == "ready";
        let quote = if running {
            self.pool
                .admission
                .project(p, true, &change.private, &[p.env()])
                .await
        } else {
            self.quote(s.state == "sleeping", false, &change.private)
                .await
        };
        let blocked = if s.held()
            || self.route.requests.load(SeqCst) > 0
            || s.pending.is_some()
            || s.sync_error
            || (!running
                && (!matches!(s.state.as_str(), "sleeping" | "stopped" | "failed")
                    || s.binding.is_some()))
        {
            Some("Wait for holds and requests to end and resolve any recovery issue.".to_string())
        } else if running && (s.binding.is_none() || s.snapshot != change.snapshot) {
            Some("Refresh this environment before changing its placement.".to_string())
        } else {
            quote.blocked
        };
        // Compare only values approved by the operator. Headroom can change
        // while the review is open, and is checked again before reserving.
        let token = crate::project::hash(format!("{}-{}", change.token, quote.cost));
        if tool == "desktop_impact" {
            return ok(
                json!({"token":token,"root":p.root,"service":name,"restart":change.restart,"callers":change.callers,
                "additional_mib":quote.cost,"left":quote.left,"blocked":blocked,"running":running}),
            );
        }
        if a["token"] != token {
            return fail("STALE_PLAN", "Placement changed. Review the impact again.");
        }
        if let Some(message) = blocked {
            return fail("CONFLICT", &message);
        }
        let previous = s.clone();
        // The gateway increments requests before loading port. Once this
        // exchange succeeds, any later request sees an offline route.
        let old_port = if running {
            let port = self.route.port.swap(0, SeqCst);
            if port == 0 || self.route.requests.load(SeqCst) > 0 {
                self.route.port.store(port, SeqCst);
                return fail(
                    "CONFLICT",
                    "Wait for active requests and refresh this environment.",
                );
            }
            Some(port)
        } else {
            None
        };
        if running {
            s.state = "stopping".into();
            s.job("desktop", "start");
        } else {
            s.private = change.private.clone();
        }
        s.plans.clear();
        s.event("Approved a private placement for this checkout.");
        if self.save(&mut s).is_err() {
            *s = previous;
            if let Some(port) = old_port {
                self.route.port.store(port, SeqCst);
            }
            return fail("ENGINE_DOWN", "Could not record the approved placement.");
        }
        if running {
            let entry = self.clone();
            tokio::spawn(async move {
                entry.replace(change).await;
            });
        }
        ok(json!({"restarting":running}))
    }

    async fn replace(self: Arc<Self>, change: Change) {
        let stopped = self.sleep().await;
        let mut s = self.state.lock().await;
        if stopped.is_err() {
            s.finish(
                false,
                "Could not verify shutdown. Review this checkout before retrying.",
            );
            self.route
                .refuse("Private placement paused. Check this environment in Cradle.");
            self.record(&mut s);
            return;
        }
        let p = &self.route.p;
        if !p.sources().is_ok_and(|src| src.key() == change.snapshot) {
            s.finish(
                false,
                "Checkout changed while stopping. Review placement again.",
            );
            self.route
                .refuse("Private placement paused. Check this environment in Cradle.");
            self.record(&mut s);
            return;
        }
        s.private = change.private;
        let quote = self.quote(true, true, &s.private).await;
        if let Some(reason) = quote.blocked {
            s.finish(false, &reason);
            self.route
                .refuse("Private placement paused. Check this environment in Cradle.");
            self.record(&mut s);
            return;
        }
        s.state = "starting".into();
        s.snapshot = change.snapshot.clone();
        if self.save(&mut s).is_err() {
            s.state = "sleeping".into();
            s.finish(false, "Journal unavailable. Check storage before retrying.");
            self.pool.release(p).await;
            self.route
                .refuse("Private placement paused. Check this environment in Cradle.");
            self.record(&mut s);
            return;
        }
        drop(s);
        self.begin(change.snapshot);
    }
}

// One bounded, volatile baseline per checkout. Keep names local to the
// desktop and out of client logs and the persistent journal.
#[derive(Default, Clone)]
pub(super) struct Inputs {
    last: Option<Arc<crate::project::Snapshot>>,
    pub(super) changes: Vec<String>,
}
impl Inputs {
    pub(super) fn record(&mut self, p: &Project, files: &crate::project::Snapshot) {
        self.last = if p.compose.is_some() {
            p.file_snapshot().ok().map(Arc::new)
        } else {
            Some(Arc::new(files.clone()))
        };
        self.changes.clear();
    }
    pub(super) fn compare(&mut self, p: &Project) {
        self.changes.clear();
        let Some(before) = &self.last else { return };
        let Ok(after) = p.file_snapshot() else {
            self.changes
                .push("Check for a missing or unsafe input path".into());
            return;
        };
        let mut changed = after
            .0
            .iter()
            .filter_map(|(name, metadata)| match before.0.get(name) {
                None => Some(("Added", name)),
                Some(previous) if previous != metadata => Some(("Changed", name)),
                _ => None,
            })
            .chain(
                before
                    .0
                    .keys()
                    .filter(|name| !after.0.contains_key(*name))
                    .map(|name| ("Removed", name)),
            );
        self.changes = changed
            .by_ref()
            .take(8)
            .map(|(label, name)| {
                format!(
                    "{label} · {}",
                    name.chars()
                        .filter(|c| !c.is_control())
                        .take(260)
                        .collect::<String>()
                )
            })
            .collect();
        if self.changes.is_empty() && p.compose.is_some() {
            self.changes
                .push("Check the catalog, source baseline and linked checkout approvals".into());
        }
        let rest = changed.count();
        if rest > 0 {
            self.changes.push(format!("{rest} more changed inputs"));
        }
    }
}
