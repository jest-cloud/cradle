//! A retirement blocks new work before the verified stop. Only after a durable
//! unbound record exists can a route or enrollment be removed.
use super::*;
use anyhow::Context;
use std::fs;

type Entries = Arc<Mutex<Map<Arc<Entry>>>>;

impl Hub {
    pub(super) fn retirement_receipt(&self, who: &str, tool: &str, a: &Value) -> Option<Value> {
        let records = records(&self.journal).ok()?;
        for (id, (p, s)) in records {
            // The approval can disappear between the last verified stop and
            // the archive transaction. The live receipt still owns this job.
            let archived = id.starts_with("closed/");
            if (!archived && s.retiring.is_none()) || a["worktree"].as_str() != p.root.to_str() {
                continue;
            }
            if tool == "stack_retire" {
                let key = format!("{who}:stack_retire:{}", a["request_id"].as_str()?);
                if let Some(r) = s.replays.get(&key).filter(|r| r.end > now()) {
                    return Some(if r.args == *a {
                        r.reply.clone()
                    } else {
                        fail("IDEMPOTENCY_CONFLICT", "Retry with the original arguments.")
                    });
                }
            } else if let Some(job) = s.jobs.get(a["job_id"].as_str()?).filter(|j| {
                j.owner == who && j.end > now() && s.retiring.as_deref() == a["job_id"].as_str()
            }) {
                let state = if archived { "retired" } else { "retiring" };
                let wait = if archived { 0 } else { 500 };
                return Some(ok(
                    json!({"environment_id":p.env(),"state":state,"urls":[],"warnings":[],"unhealthy":[],"poll_after_ms":wait,"job":job.value}),
                ));
            }
        }
        None
    }
}

impl Entry {
    pub(super) async fn retire(
        self: &Arc<Self>,
        who: &str,
        tool: &str,
        a: &Value,
        entries: Entries,
    ) -> Value {
        let p = &self.route.p;
        let mut s = self.state.lock().await;
        let replay = format!("{who}:{tool}:{}", a["request_id"].as_str().unwrap_or(""));
        s.prune();
        if let Some(r) = s.replays.get(&replay) {
            return if r.args == *a {
                r.reply.clone()
            } else {
                fail("IDEMPOTENCY_CONFLICT", "Retry with the original arguments.")
            };
        }
        if self.route.closed.load(SeqCst)
            || s.pending.is_some()
            || s.retiring.is_some()
            || !matches!(
                s.state.as_str(),
                "ready" | "sleeping" | "stopped" | "failed"
            )
        {
            return fail(
                "IN_USE",
                "Wait for the current operation or resolve the interrupted start.",
            );
        }
        if s.held() {
            return fail(
                "IN_USE",
                if s.pinned() {
                    "Unpin the environment in Cradle first."
                } else if s.review > now() {
                    "Wait for the review hold to expire or end it in Cradle."
                } else if !s.leases.is_empty() {
                    "Active leases protect this checkout. Release only your own lease."
                } else {
                    "Wait for the current job to finish."
                },
            );
        }
        if !registered(&self.root)
            .and_then(|items| crate::offers::sources(&self.root, items))
            .is_ok_and(|items| {
                !crate::compose::Recipe::provider_in_use(p, &items, None)
                    && items.iter().all(|item| {
                        item.compose
                            .link
                            .as_ref()
                            .is_none_or(|link| link.identity != p.identity)
                    })
            })
        {
            return fail(
                "IN_USE",
                "Remove links and existing provider references from dependent checkouts in Cradle first.",
            );
        }
        let mut result = if who == "desktop"
            && tool == "desktop_retire"
            && a["confirmed"] == true
            && a["environment_id"] == p.env()
        {
            json!({})
        } else {
            match crate::project::retire::evidence(p, a["into"].as_str()) {
                Ok(v) => v,
                Err(code) => {
                    return fail(
                        code,
                        match code {
                            "UNCOMMITTED_WORK" => {
                                "Commit changes or review untracked files before cleanup."
                            }
                            "ACCESS_DENIED" => {
                                "Choose a linked checkout and a destination checked out elsewhere."
                            }
                            "NOT_MERGED" => {
                                "Could not prove the branch has merged. Review it in Cradle."
                            }
                            _ => "Checkout identity changed. Review Leftovers in Cradle.",
                        },
                    );
                }
            }
        };
        self.route.closed.store(true, SeqCst);
        if self.route.requests.load(SeqCst) > 0 {
            self.route.closed.store(false, SeqCst);
            return fail("IN_USE", "Close active browser connections and retry.");
        }
        let previous = s.clone();
        let key = s.job(who, "retire");
        result["job_id"] = json!(key);
        result["environment_id"] = json!(p.env());
        s.retention = retention::Retention::for_project(p);
        let data = if s.retention.is_some() {
            "kept"
        } else {
            "none"
        };
        result["data"] = json!({"state":data});
        s.retiring = Some(key);
        s.state = "retiring".into();
        s.plans.clear();
        let response = ok(result);
        s.replays.insert(
            replay,
            Receipt {
                args: a.clone(),
                reply: response.clone(),
                end: now() + 86400,
            },
        );
        if self.save(&mut s).is_err() {
            *s = previous;
            self.route.closed.store(false, SeqCst);
            return fail("ENGINE_DOWN", "Retirement could not be recorded.");
        }
        drop(s);
        self.resume_retirement(entries);
        response
    }

    pub(super) fn resume_retirement(self: &Arc<Self>, entries: Entries) {
        let e = self.clone();
        tokio::spawn(async move {
            if let Err(err) = e.finish_retirement(&entries).await {
                eprintln!("Retirement paused: {err:#}");
                let mut s = e.state.lock().await;
                if let Some(id) = s.retiring.clone()
                    && let Some(j) = s.jobs.get_mut(&id)
                {
                    j.value["state"] = json!("failed");
                    j.value["summary"] = json!(
                        "Retirement paused. Check the private engine and restart the manager to retry."
                    );
                }
                s.event("Retirement paused. Review the engine and disk.");
                s.state = "failed".into();
                e.record(&mut s);
            }
        });
    }

    async fn finish_retirement(self: &Arc<Self>, entries: &Entries) -> Result<()> {
        let p = &self.route.p;
        let env = p.env();
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join("enrollment.lock"))?;
        // Another checkout may be finishing its own retirement. Never
        // block a Tokio worker or strand the second job on a brief overlap.
        let _lock = tokio::task::spawn_blocking(move || crate::file_lock::FileLock::acquire(lock))
            .await??;
        let approved = crate::offers::sources(&self.root, registered(&self.root)?)?;
        ensure!(
            !crate::compose::Recipe::provider_in_use(p, &approved, None)
                && approved.iter().all(|q| q
                    .compose
                    .link
                    .as_ref()
                    .is_none_or(|l| l.identity != p.identity)),
            "A new approval uses the retiring checkout"
        );
        let config = p.config(&self.root);
        if config.try_exists()? {
            let approval: Project = serde_json::from_slice(&fs::read(&config)?)?;
            ensure!(approval == *p, "Approval changed");
        }
        let binding = self.state.lock().await.binding.clone();
        if binding.is_some() {
            self.sleep().await?;
        }
        let mut listener = self.listener.lock().await;
        self.route.detach().await;
        *listener = false;
        drop(listener);
        ensure!(
            p.host.ends_with(".localhost")
                && p.host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        );
        let tls = self.root.join("tls");
        if tls.try_exists()? {
            ensure!(tls.symlink_metadata()?.is_dir());
            let dir = tls.join(&p.host);
            if dir.try_exists()? {
                ensure!(dir.symlink_metadata()?.is_dir());
                for name in ["key.pem", "cert.pem"] {
                    let f = dir.join(name);
                    if f.try_exists()? {
                        fs::remove_file(f)?;
                    }
                }
                fs::remove_dir(dir)?;
            }
        }
        for file in [self.root.join(format!("settings-{env}.allow")), config] {
            if file.try_exists()? {
                fs::remove_file(file)?;
            }
        }
        let mut items = entries.lock().await;
        ensure!(items.get(&env).is_some_and(|v| Arc::ptr_eq(v, self)));
        let mut s = self.state.lock().await;
        let id = s.retiring.clone().context("Missing retirement record")?;
        ensure!(s.binding.is_none() && s.pending.is_none());
        let mut closed = s.clone();
        closed.jobs.retain(|key, _| *key == id);
        closed
            .replays
            .retain(|_, r| r.reply["data"]["job_id"] == id);
        closed.current = None;
        closed.events.clear();
        closed.state = "retired".into();
        let j = closed.jobs.get_mut(&id).context("Missing retirement job")?;
        j.value["state"] = json!("passed");
        j.value["summary"] = json!("Environment retired. Git and persistent data preserved.");
        self.journal
            .archive(&env, &format!("closed/{id}"), &(p, &closed))?;
        *s = closed;
        items.remove(&env);
        Ok(())
    }
}
