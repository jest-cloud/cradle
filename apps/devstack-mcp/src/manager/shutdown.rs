//! Only the explicit Quit command ends holds. Routine manager upgrades,
//! maintenance and development tools still use the idle-only quit path.
use super::*;

pub(super) type Gate = Arc<tokio::sync::RwLock<bool>>;
pub(super) const PAUSED: &str =
    "Cradle is quitting, moving its data or restarting its engine. Try again in a moment.";

impl Hub {
    pub(super) async fn shutdown_all(&self) -> Value {
        // Drain earlier commands and keep both IPC starts and browser wakes
        // out until the daemon exits. An error reopens the gate for recovery.
        self.moves.cancel();
        let mut stopping = self.shutdown.write().await;
        if self.recovery_pause.is_some() || self.pool.admission.recovery_required() {
            return fail(
                "ENGINE_DOWN",
                "Check engine recovery in Projects before quitting.",
            );
        }
        let _changes = self.changes.lock().await;
        let entries: Vec<_> = self.entries.lock().await.values().cloned().collect();
        if let Err(error) = self.stop_engine(&entries).await {
            return error;
        }
        *stopping = true;
        ok(json!({"stopped":true}))
    }

    /// What to start again after a pause of the engine.
    pub(super) async fn running(&self) -> Vec<(Arc<Entry>, State)> {
        let mut running = Vec::new();
        let entries: Vec<_> = self.entries.lock().await.values().cloned().collect();
        for entry in entries {
            let s = entry.state.lock().await;
            if matches!(s.state.as_str(), "ready" | "starting" | "waking") {
                let before = s.clone();
                drop(s);
                running.push((entry, before));
            }
        }
        running
    }

    pub(super) async fn bring_back(&self, running: Vec<(Arc<Entry>, State)>) {
        for (entry, before) in running {
            let mut s = entry.state.lock().await;
            if !matches!(s.state.as_str(), "sleeping" | "stopped") || s.current.is_some() {
                continue;
            }
            s.keep_holds(before);
            entry.route.boot.clear();
            entry.wake(s, "desktop").await;
        }
    }

    pub(super) async fn stop_engine(&self, entries: &[Arc<Entry>]) -> Result<(), Value> {
        for entry in entries {
            if let Err(error) = entry.stop_for_quit().await {
                return Err(fail("CONFLICT", &error.to_string()));
            }
        }
        // The last consumer can leave a shared service in its grace period.
        if self.pool.admission.recovery_required() || self.pool.reap(true).await.is_err() {
            return Err(fail(
                "ENGINE_DOWN",
                "Could not verify shared service shutdown. Review Projects.",
            ));
        }
        Ok(())
    }

    /// The VM takes its memory and CPUs at boot. Stop what is running, save
    /// the new size and start the same environments again.
    pub(super) async fn resize(&self, a: Value) -> Value {
        let Ok(change) = serde_json::from_value::<crate::admission::LimitsUpdate>(a) else {
            return fail("INVALID_POLICY", "Review resource limits.");
        };
        let stopping = self.shutdown.write().await;
        if *stopping {
            return fail("IN_USE", PAUSED);
        }
        if self.recovery_pause.is_some() || self.pool.admission.recovery_required() {
            return fail(
                "ENGINE_DOWN",
                "Check engine recovery in Projects before changing the engine.",
            );
        }
        // An invalid size must not stop anyone's work.
        let restart = match self.pool.admission.resizes(change) {
            Ok(restart) => restart,
            Err(error) => return fail("INVALID_POLICY", &error.to_string()),
        };
        let _changes = self.changes.lock().await;
        let mut running = Vec::new();
        let mut stopped = Ok(());
        if restart {
            let entries: Vec<_> = self.entries.lock().await.values().cloned().collect();
            running = self.running().await;
            stopped = self.stop_engine(&entries).await;
        }
        let saved = match stopped {
            Ok(()) => match self.pool.admission.update_limits(change).await {
                Ok(limits) => ok(json!(limits)),
                Err(error) => fail("INVALID_POLICY", &error.to_string()),
            },
            Err(error) => error,
        };
        // Even after a failure, bring back whatever this stopped.
        self.bring_back(running).await;
        saved
    }
}

impl State {
    fn keep_holds(&mut self, before: State) {
        self.pinned = before.pinned;
        self.pin_until = before.pin_until;
        self.review = before.review;
        self.leases = before.leases;
        self.prune();
    }
}

impl Entry {
    async fn stop_for_quit(&self) -> Result<()> {
        // Checks finish normally. Starts with an uncommitted binding use the
        // existing cancellation path, which rolls back only their own work.
        loop {
            let mut s = self.state.lock().await;
            ensure!(
                s.retiring.is_none(),
                "Finish removing this worktree before quitting."
            );
            ensure!(
                s.interrupted().is_none(),
                "Verify the interrupted check in Projects before quitting."
            );
            if s.current.is_some() || s.state == "stopping" {
                if matches!(s.state.as_str(), "starting" | "waking")
                    && s.pending.is_some()
                    && s.binding.is_none()
                {
                    let old = s.state.clone();
                    s.state = "stopping".into();
                    if let Err(error) = self.save(&mut s) {
                        s.state = old;
                        return Err(error);
                    }
                }
                drop(s);
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            ensure!(
                s.pending.is_none(),
                "Review the interrupted start in Projects before quitting."
            );
            let active = s.binding.is_some() || s.state == "ready";
            if !active && !s.held() {
                return Ok(());
            }
            let previous = s.clone();
            s.pinned = false;
            s.pin_until = 0;
            s.review = 0;
            s.leases.clear();
            s.plans.clear();
            if active {
                s.state = "stopping".into();
            }
            if let Err(error) = self.save(&mut s) {
                *s = previous;
                return Err(error);
            }
            drop(s);
            if active {
                self.sleep().await?;
            }
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn only_desktop_quit_ends_holds_and_prevents_reentry() -> Result<()> {
        crate::preview::testing::follow_tokio_clock();
        let root = tempfile::tempdir()?;
        let hub = Hub::new(root.path().to_owned()).await?;
        let p = crate::preview::testing::project("quit.localhost");
        let entry = Entry::new(p.clone(), &hub, State::new());
        hub.entries.lock().await.insert(p.env(), entry.clone());
        {
            let mut s = entry.state.lock().await;
            s.state = "ready".into();
            s.set_pin(Some(30));
            s.start_review();
            s.leases.insert(
                id("lease"),
                Lease {
                    owner: "codex".into(),
                    end: now() + 600,
                },
            );
        }
        let quit = json!({"stop_environments":true});
        assert_eq!(
            hub.request("codex", "desktop_quit", quit.clone()).await["ok"],
            false
        );
        assert_eq!(
            hub.request("desktop", "desktop_quit", json!({})).await["ok"],
            false
        );
        assert!(entry.state.lock().await.held());
        assert_eq!(
            hub.request("desktop", "desktop_quit", quit).await["ok"],
            true
        );
        let s = entry.state.lock().await;
        assert_eq!(s.state, "sleeping");
        assert!(!s.held());
        drop(s);
        assert_eq!(
            hub.request("codex", "stack_start", json!({})).await["error"]["code"],
            "IN_USE"
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_resize_checks_the_size_first_and_brings_environments_back() -> Result<()> {
        let root = tempfile::tempdir()?;
        let hub = Hub::new(root.path().to_owned()).await?;
        let p = crate::preview::testing::project("resize.localhost");
        let entry = Entry::new(p.clone(), &hub, State::new());
        hub.entries.lock().await.insert(p.env(), entry.clone());
        entry.state.lock().await.state = "ready".into();
        entry.state.lock().await.pinned = true;
        let engine = root.path().join("engine");
        std::fs::create_dir(&engine)?;
        std::fs::write(engine.join("dmx.sock"), "")?;
        let change = |mib: u64, restart: bool| {
            json!({"environments":4,"workload_mib":4096,"engine_mib":mib,
                "engine_cpus":null,"restart":restart})
        };
        // Without a yes, nothing stops. Neither does it for a size that can't be used.
        for (mib, restart) in [(8192, false), (100, true)] {
            let reply = hub
                .request("desktop", "desktop_limits", change(mib, restart))
                .await;
            assert_eq!(reply["ok"], false);
            assert_eq!(entry.state.lock().await.state, "ready");
        }
        let agent = hub
            .request("codex", "desktop_limits", change(8192, true))
            .await;
        assert_eq!(agent["ok"], false);
        assert_eq!(entry.state.lock().await.state, "ready");
        // The lists stay readable while the engine restarts.
        let stopping = hub.shutdown.write().await;
        for (who, tool, ok) in [
            ("desktop", "desktop_summary", true),
            ("codex", "stack_start", false),
        ] {
            assert_eq!(hub.request(who, tool, json!({})).await["ok"], ok, "{tool}");
        }
        drop(stopping);
        // This engine is only a file, so it never stops and the size can't
        // change. The environment keeps its pin either way.
        let reply = hub
            .request("desktop", "desktop_limits", change(8192, true))
            .await;
        assert_eq!(reply["ok"], false);
        let s = entry.state.lock().await;
        assert!(s.pinned && s.state == "sleeping", "{}", s.state);
        Ok(())
    }

    #[tokio::test]
    async fn unsafe_recovery_leaves_the_manager_available_for_review() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut hub = Hub::new(root.path().to_owned()).await?;
        hub.recovery_pause = Some(UNVERIFIED);
        assert_eq!(hub.shutdown_all().await["ok"], false);
        assert_eq!(
            hub.request("desktop", "desktop_list", json!({})).await["ok"],
            true
        );
        Ok(())
    }
}
