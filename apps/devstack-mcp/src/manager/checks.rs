//! An interrupted check fails immediately. Its worker continues to hold the
//! checkout until the engine confirms exit.
use super::*;
use anyhow::Context;
use cradle_engine::docker::Exec;

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Check {
    name: String,
    worker: Option<CheckWorker>,
}
#[derive(Clone, Serialize, Deserialize)]
struct CheckWorker {
    exec: Exec,
    exit: Option<i32>,
}

const REVIEW_CHECK: &str = "Cannot confirm the interrupted check worker exited. Review the private engine before retrying.";
const WAIT_CHECK: &str = "Check interrupted. Waiting for the original worker to exit.";
const INTERRUPTED: &str = "Manager interrupted the check before verification.";

impl State {
    pub(super) fn interrupt_check(&mut self, key: &str) {
        if self.jobs[key].value["state"] == "running" {
            self.finish_check(key, false, INTERRUPTED);
            if self.current.is_none() {
                self.activity = now();
            }
        }
    }

    // Cold recovery inspected every container as exited on the original
    // disk. No exec from the previous VM can survive this boundary.
    pub(super) fn finish_cold_check(&mut self) {
        if self.interrupted().is_some() {
            let key = self.current.take().unwrap();
            self.jobs.get_mut(&key).unwrap().value["summary"] = json!(INTERRUPTED);
            self.event(INTERRUPTED);
        }
    }

    pub(super) fn check_warning(&self) -> Option<&str> {
        self.interrupted()
            .map(|job| job.value["summary"].as_str().unwrap_or(REVIEW_CHECK))
    }

    pub(super) fn check_job(&mut self, who: &str, name: &str) -> String {
        let key = self.job(who, "check");
        self.jobs.get_mut(&key).unwrap().check = Some(Check {
            name: name.to_owned(),
            worker: None,
        });
        key
    }

    fn active_check(&mut self, key: &str) -> Result<&mut Check> {
        ensure!(self.current.as_deref() == Some(key));
        self.jobs
            .get_mut(key)
            .and_then(|j| j.check.as_mut())
            .context("Missing check")
    }

    // A failed result is terminal for the caller. The operation hold (current)
    // also blocks sync and new jobs until we have positive evidence of exit.
    fn finish_check(&mut self, key: &str, success: bool, message: &str) {
        if self.current.as_deref() != Some(key) {
            return;
        }
        let job = self.jobs.get_mut(key).unwrap();
        let (summary, finished) = match &job.check {
            None => (REVIEW_CHECK.to_owned(), false),
            Some(check) => match &check.worker {
                None => (message.to_owned(), true),
                Some(CheckWorker { exit: None, .. }) => (WAIT_CHECK.to_owned(), false),
                Some(CheckWorker {
                    exit: Some(code), ..
                }) => (format!("{} (exit {code}). {message}", check.name), true),
            },
        };
        if finished {
            self.current = None;
        }
        let passed = success && finished && job.value["state"] == "running";
        job.value["state"] = json!(if passed { "passed" } else { "failed" });
        job.value["summary"] = json!(summary);
        job.end = now() + 86400;
        self.event(&summary);
    }

    pub(super) fn interrupted(&self) -> Option<&Job> {
        self.jobs
            .get(self.current.as_ref()?)
            .filter(|job| job.value["kind"] == "check" && job.value["state"] == "failed")
    }

    // Ignore a stale observation. An expired deadline, missing exec or engine
    // error says nothing about whether a worker is still using this checkout.
    fn observe_check(&mut self, key: &str, exit: Result<Option<i32>>) -> bool {
        if self.current.as_deref() != Some(key) || self.interrupted().is_none() {
            return false;
        }
        let job = self.jobs.get_mut(key).unwrap();
        let summary = match exit {
            Ok(Some(code)) => {
                let Some(worker) = job.check.as_mut().and_then(|c| c.worker.as_mut()) else {
                    return false;
                };
                worker.exit = Some(code);
                self.finish_check(key, false, INTERRUPTED);
                return true;
            }
            Ok(None) => WAIT_CHECK,
            Err(_) => REVIEW_CHECK,
        };
        if job.value["summary"] == summary {
            return false;
        }
        job.value["summary"] = json!(summary);
        self.event(summary);
        true
    }
}
impl Entry {
    pub(super) async fn reconcile_check(&self) {
        let (key, exec, container) = {
            let s = self.state.lock().await;
            let Some((check, worker)) = s
                .interrupted()
                .and_then(|j| j.check.as_ref())
                .and_then(|c| c.worker.as_ref().map(|w| (&c.name, w)))
            else {
                // No identity in legacy journals. Leave the review hold intact.
                return;
            };
            let container = s
                .binding
                .as_ref()
                .and_then(|b| b.check_id(&self.route.p, check).ok())
                .map(str::to_owned);
            (s.current.clone().unwrap(), worker.exec.clone(), container)
        };
        let exit = match container {
            Some(container) => exec.exit(&self.root.join("engine"), &container).await,
            None => Err(anyhow::anyhow!("Missing binding")),
        };
        let mut s = self.state.lock().await;
        if s.observe_check(&key, exit) {
            if s.current.is_none() {
                self.route.activity.store(now(), SeqCst);
            }
            self.record(&mut s);
        }
    }

    async fn check(&self, key: &str) -> Result<String> {
        self.sync().await?;
        let p = &self.route.p;
        let check = self.state.lock().await.active_check(key)?.name.clone();
        let summary = if p
            .compose
            .as_ref()
            .is_some_and(|r| r.rules.checks.is_empty())
        {
            "Compose environment responded over verified HTTPS.".into()
        } else {
            let binding = self
                .state
                .lock()
                .await
                .binding
                .clone()
                .context("Missing binding")?;
            let test = check.ends_with(".test");
            let exec = self.pool.prepare_check(p, &binding, test, &check).await?;
            {
                // Creating an exec cannot run code. Never send Start until
                // this exact exec and the original job are durable together.
                let mut s = self.state.lock().await;
                s.active_check(key)?.worker = Some(CheckWorker {
                    exec: exec.clone(),
                    exit: None,
                });
                if let Err(err) = self.save(&mut s) {
                    s.active_check(key)?.worker = None;
                    return Err(err);
                }
            }
            let engine = self.root.join("engine");
            exec.start(&engine).await?;
            let code = loop {
                if let Some(code) = exec.exit(&engine, binding.check_id(p, &check)?).await? {
                    break code;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            };
            {
                // A crash during the final HTTPS probe must still fail the
                // check but no longer needs to hold a finished worker.
                let mut s = self.state.lock().await;
                s.active_check(key)?
                    .worker
                    .as_mut()
                    .context("Missing worker")?
                    .exit = Some(code);
                self.save(&mut s)?;
            }
            ensure!(code == 0);
            if p.compose.is_some() {
                "Approved Compose check and HTTPS verification passed."
            } else if test {
                "npm test passed. HTTPS verified."
            } else {
                "Private web service returned HTML. HTTPS verified."
            }
            .into()
        };
        self.route.verify().await?;
        Ok(summary)
    }

    pub(super) async fn supervise_check(
        &self,
        key: &str,
        limit: Duration,
        check: impl Future<Output = Result<String>>,
    ) {
        let result = tokio::time::timeout(limit, check).await;
        self.route.activity.store(now(), SeqCst);
        let mut s = self.state.lock().await;
        match result {
            Ok(Ok(message)) => s.finish_check(key, true, &message),
            _ => s.finish_check(
                key,
                false,
                "The named check or HTTPS verification failed. Check the worktree and retry.",
            ),
        }
        self.record(&mut s);
    }

    pub(super) fn run_check(self: Arc<Self>, key: String) {
        tokio::spawn(async move {
            self.supervise_check(&key, Duration::from_secs(180), self.check(&key))
                .await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready() -> State {
        let mut s = State::new();
        s.state = "ready".into();
        s.binding = Some(
            serde_json::from_value(json!({
                "private": [], "network": "net", "pid":42, "engine":"vm",
                "containers": {"home": "b".repeat(64)}, "primary": "home",
                "ports": [3000,0,0,0], "files":{}
            }))
            .unwrap(),
        );
        s
    }

    fn dispatched(s: &mut State) -> String {
        let key = s.check_job("codex", "sample.test");
        s.active_check(&key).unwrap().worker = Some(CheckWorker {
            exec: serde_json::from_value(json!({"id":"a".repeat(64), "container":"b".repeat(64)}))
                .unwrap(),
            exit: None,
        });
        key
    }

    #[test]
    fn recovery_waits_for_positive_exit_even_after_deadlines_and_repeated_crashes() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = ready();
        let key = dispatched(&mut s);
        s.replays.insert(
            "check".into(),
            Receipt {
                args: json!({"check":"sample.test"}),
                reply: json!({"job_id":key}),
                end: now() + 300,
            },
        );
        Journal::open(dir.path()).unwrap().put("env", &s).unwrap();
        let mut s = Journal::open(dir.path())
            .unwrap()
            .read::<State>()
            .unwrap()
            .pop()
            .unwrap()
            .1;
        s.reconcile();
        assert_eq!(s.jobs[&key].value["state"], "failed");
        assert_eq!(s.replays["check"].reply["job_id"], key);
        assert!(s.held() && !s.pinned && !s.idle(3600, 0));
        assert!(!s.observe_check(&key, Ok(None)));
        assert!(s.observe_check(&key, Err(anyhow::anyhow!("exec disappeared"))));
        assert_eq!(s.jobs[&key].value["summary"], REVIEW_CHECK);
        s.jobs.get_mut(&key).unwrap().end = now() - 1;
        s.reconcile();
        assert!(s.held() && !s.idle(86401, 0));
        assert!(s.observe_check(&key, Ok(Some(0))));
        assert!(!s.held() && !s.idle(899, 0) && s.idle(900, 0));
        assert!(!s.idle(900, 1));
        let result = s.jobs[&key].value.clone();
        assert_eq!(result["state"], "failed");
        assert!(!result.to_string().contains(&"a".repeat(64)));
        assert!(
            serde_json::to_string(&s.jobs[&key])
                .unwrap()
                .contains(&"a".repeat(64))
        );
        s.reconcile();
        let next = dispatched(&mut s);
        assert!(!s.observe_check(&key, Ok(Some(0))));
        assert_eq!(s.current.as_ref(), Some(&next));
        assert_eq!(s.jobs[&key].value, result);
    }

    #[test]
    fn verified_cold_restart_marks_lost_worker_failed_and_preserves_timed_holds() {
        let mut s = ready();
        let key = dispatched(&mut s);
        s.review = now() + 120;
        s.pin_until = now() + 300;
        s.reconcile();
        assert!(s.interrupted().is_some());
        s.finish_cold_check();
        assert!(s.current.is_none() && s.held());
        assert_eq!(s.jobs[&key].value["state"], "failed");
        assert_eq!(s.jobs[&key].value["summary"], INTERRUPTED);
        assert!(s.pinned() && s.review > now());
        s.pin_until = now() - 1;
        s.review = now() - 1;
        assert!(s.idle(900, 0));
    }

    #[test]
    fn legacy_check_requires_review_even_after_unpin() {
        let mut s = ready();
        let key = s.job("desktop", "check");
        let mut s: State = serde_json::from_value(serde_json::to_value(s).unwrap()).unwrap();
        s.reconcile();
        assert_eq!(s.jobs[&key].value["summary"], REVIEW_CHECK);
        s.pinned = false;
        assert!(!s.observe_check(&key, Ok(Some(0))));
        s.reconcile();
        assert!(s.held() && !s.idle(3600, 0));
        assert_eq!(s.jobs[&key].value["state"], "failed");
    }

    #[test]
    fn interrupted_check_only_releases_its_own_hold() {
        for code in [0, 1, 124] {
            let mut s = ready();
            s.pinned = true;
            let end = now() + 300;
            s.review = end;
            s.leases.insert(
                "live".into(),
                Lease {
                    owner: "claude".into(),
                    end,
                },
            );
            s.leases.insert(
                "old".into(),
                Lease {
                    owner: "codex".into(),
                    end: now() - 1,
                },
            );
            let key = dispatched(&mut s);
            s.reconcile();
            assert!(s.observe_check(&key, Ok(Some(code))));
            assert_eq!(s.jobs[&key].value["state"], "failed");
            assert!(s.current.is_none() && s.pinned && s.review == end);
            assert_eq!(s.leases.len(), 1);
            assert_eq!(s.leases["live"].end, end);
            assert!(!s.idle(3600, 0));
        }
    }

    #[test]
    fn crash_before_dispatch_or_during_https_verification_has_no_live_worker() {
        let mut s = ready();
        let before = s.check_job("desktop", "sample.test");
        s.reconcile();
        assert!(!s.held());
        let after = dispatched(&mut s);
        s.active_check(&after)
            .unwrap()
            .worker
            .as_mut()
            .unwrap()
            .exit = Some(0);
        s.reconcile();
        assert!(!s.held());
        let next = s.job("codex", "start");
        s.finish(true, "Reused the active private service.");
        assert_eq!(s.jobs[&next].value["state"], "passed");
        for key in [before, after] {
            assert_eq!(s.jobs[&key].value["state"], "failed");
        }
    }
}
