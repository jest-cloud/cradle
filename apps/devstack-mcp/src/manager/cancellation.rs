//! Explicit desktop cancellation is scoped to one unbound start. Dropping a
//! client connection or releasing a lease never invokes this path.
use super::*;

impl Entry {
    pub(super) fn cancel_target<'a>(&self, s: &'a State) -> Option<&'a str> {
        let id = s.current.as_deref()?;
        let job = s.jobs.get(id)?;
        (s.state == "starting"
            && s.pending.is_some()
            && s.binding.is_none()
            && job.owner == "desktop"
            && job.value["kind"] == "start"
            && job.value["state"] == "running"
            && !s
                .jobs
                .iter()
                .any(|(key, j)| key != id && j.value["state"] == "running")
            && s.leases.is_empty()
            && !s.pinned()
            && s.review <= now()
            && !self.route.closed.load(SeqCst)
            && self.route.requests.load(SeqCst) == 0)
            .then_some(id)
    }

    pub(super) async fn cancel_start(&self, who: &str, args: &Value) -> Value {
        if who != "desktop" || args["confirmed"] != true {
            return fail("ACCESS_DENIED", "Confirm cancellation in Cradle.");
        }
        let mut s = self.state.lock().await;
        s.prune();
        if args["environment_id"] != self.route.p.env()
            || self.cancel_target(&s).is_none_or(|id| args["job_id"] != id)
        {
            return fail(
                "CONFLICT",
                "This start changed or is now in use. Refresh Projects.",
            );
        }
        let previous = s.clone();
        s.state = "stopping".into();
        s.event("Cancelling this start after the current engine operation.");
        if self.save(&mut s).is_err() {
            *s = previous;
            return fail("ENGINE_DOWN", "Could not record the cancellation.");
        }
        ok(json!({"state":"stopping","job_id":args["job_id"]}))
    }

    pub(super) async fn finish_cancellation(&self, stopped: bool) {
        if stopped {
            self.pool.release(&self.route.p).await;
        }
        let mut s = self.state.lock().await;
        let message = if stopped {
            s.pending = None;
            s.state = "stopped".into();
            s.first_failure = None;
            "Startup cancelled. Start the environment again when ready."
        } else {
            // Keep both the reservation and the journal. Recovery must
            // verify ownership again before the engine can retry cleanup.
            s.state = "failed".into();
            s.pinned = true;
            "Could not verify cancellation. Restart the manager to check the interrupted start."
        };
        if let Some(id) = s.current.take()
            && let Some(job) = s.jobs.get_mut(&id)
        {
            job.value["state"] = json!(if stopped { "cancelled" } else { "failed" });
            job.value["summary"] = json!(message);
        }
        self.route.refuse(message);
        s.event(message);
        self.record(&mut s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preview::testing::project;

    fn pending() -> Pending {
        serde_json::from_value(json!({
            "pid":12,"engine":"engine","network":{"name":"env","token":"nonce","id":"net"},
            "containers":[],"borrowed":{}
        }))
        .unwrap()
    }

    fn binding() -> Binding {
        serde_json::from_value(json!({
            "private":[],"network":"net","pid":12,"engine":"engine","containers":{},
            "primary":"home","ports":[3000,0,0,0],"files":{}
        }))
        .unwrap()
    }

    fn starting(hub: &Hub) -> (Arc<Entry>, Value) {
        let p = project("cancel.localhost");
        let mut s = State::new();
        s.state = "starting".into();
        s.pending = Some(pending());
        let job = s.job("desktop", "start");
        let request = json!({"environment_id":p.env(),"job_id":job,"confirmed":true});
        (Entry::new(p, hub, s), request)
    }

    #[tokio::test]
    async fn failed_start_ends_the_browser_wait_before_cleanup() -> Result<()> {
        let root = tempfile::tempdir()?;
        let hub = Hub::new(root.path().into()).await?;
        let (e, _) = starting(&hub);
        e.route.starting();
        let error = anyhow::anyhow!("HTTP readiness failed. Private output");
        assert!(e.begin_rollback(&error).await.is_none());
        assert!(!e.route.waking.load(SeqCst));
        let s = e.state.lock().await;
        assert_eq!(s.state, "stopping");
        let message = s.events.back().unwrap();
        assert!(message.contains("HTTP readiness") && !message.contains("Private output"));
        Ok(())
    }

    #[tokio::test]
    async fn a_long_start_elsewhere_does_not_hide_a_project() -> Result<()> {
        let root = tempfile::tempdir()?;
        let hub = Hub::new(root.path().into()).await?;
        let (e, _) = starting(&hub);
        // Someone else's start has the engine, then takes it again right after
        // this project has stopped.
        let first = hub.pool.busy().await;
        let sleeper = e.clone();
        let sleep = tokio::spawn(async move { sleeper.sleep().await });
        let settle = || tokio::time::sleep(Duration::from_millis(50));
        settle().await;
        assert!(e.state.try_lock().is_ok());
        let pool = hub.pool.clone();
        let next = tokio::spawn(async move {
            let _engine = pool.busy().await;
            tokio::time::sleep(Duration::from_millis(400)).await;
        });
        settle().await;
        drop(first);
        settle().await;
        assert!(!sleep.is_finished() && e.state.try_lock().is_ok());
        next.await?;
        sleep.await??;
        assert_eq!(e.state.lock().await.state, "sleeping");
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_is_for_one_approved_desktop_job_only() -> Result<()> {
        let root = tempfile::tempdir()?;
        let hub = Hub::new(root.path().into()).await?;
        let (e, request) = starting(&hub);
        let denied = async |who: &str, args: &Value| {
            assert_eq!(e.cancel_start(who, args).await["ok"], false);
            assert!(e.state.lock().await.state == "starting");
        };
        denied("codex", &request).await;
        for field in ["confirmed", "environment_id", "job_id"] {
            let mut stale = request.clone();
            stale[field] = json!("stale");
            denied("desktop", &stale).await;
        }
        let mut s = e.state.lock().await;
        assert_eq!(e.cancel_target(&s), request["job_id"].as_str());
        let original = s.clone();
        s.pinned = true;
        assert_eq!(e.cancel_target(&s), None);
        s.pinned = false;
        s.start_review();
        assert_eq!(e.cancel_target(&s), None);
        s.review = 0;
        s.leases.insert(
            "other".into(),
            Lease {
                owner: "claude".into(),
                end: now() + 600,
            },
        );
        assert_eq!(e.cancel_target(&s), None);
        s.leases.clear();
        e.route.requests.store(1, SeqCst);
        assert_eq!(e.cancel_target(&s), None);
        e.route.requests.store(0, SeqCst);
        // A join protects both jobs even after the final lease is released.
        s.job("desktop", "start");
        assert_eq!(e.cancel_target(&s), None);
        *s = original;
        s.jobs.clear();
        s.job("claude", "start");
        assert_eq!(e.cancel_target(&s), None);
        Ok(())
    }

    #[tokio::test]
    async fn cancellation_and_bind_are_exclusive_and_ambiguous_cleanup_keeps_evidence() -> Result<()>
    {
        let root = tempfile::tempdir()?;
        let hub = Hub::new(root.path().into()).await?;
        let (e, request) = starting(&hub);
        e.bind(binding()).await?;
        assert_eq!(e.cancel_start("desktop", &request).await["ok"], false);
        assert!(e.state.lock().await.binding.is_some());
        for stopped in [true, false] {
            let (e, request) = starting(&hub);
            let job = request["job_id"].as_str().unwrap();
            let initial = hub.pool.admission.remaining().await;
            hub.pool.admission.restore(&e.route.p, &[]).await;
            assert_eq!(e.cancel_start("desktop", &request).await["ok"], true);
            assert!(e.cancelled().await);
            assert_eq!(e.cancel_start("desktop", &request).await["ok"], false);
            // Even a late Docker response is durable. A binding never wins
            // after cancellation has been accepted.
            e.pending(&pending()).await?;
            assert!(e.bind(binding()).await.is_err());
            assert!(
                e.begin_rollback(&anyhow::anyhow!("cancelled"))
                    .await
                    .is_some()
            );
            let saved = hub.journal.read::<(Project, State)>()?.pop().unwrap().1.1;
            assert!(saved.state == "stopping" && saved.pending.is_some());
            e.finish_cancellation(stopped).await;
            let s = e.state.lock().await;
            assert_eq!(s.state, if stopped { "stopped" } else { "failed" });
            assert_eq!(
                s.jobs[job].value["state"],
                if stopped { "cancelled" } else { "failed" }
            );
            assert_eq!(s.held(), !stopped);
            assert_eq!(s.pending.is_some(), !stopped);
            assert_eq!(hub.pool.admission.remaining().await == initial, stopped);
        }
        Ok(())
    }
}
