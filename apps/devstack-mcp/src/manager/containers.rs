use super::*;
use anyhow::Context;
use cradle_engine::{docker::Operation, usage::parse_selection};

impl Entry {
    pub(super) async fn containers(&self, a: &Value) -> Result<()> {
        let (op, keys) = a["selection"]
            .as_str()
            .and_then(parse_selection)
            .context("Invalid selection.")?;
        let p = &self.route.p;
        ensure!(
            verify_checkout(p).await,
            "Check this checkout’s approval and refresh."
        );
        // Use the same lock order as sync and sleep. Hold the state until
        // verification, so new leases and auto-sleep cannot race the action.
        let mut worker = tokio::time::timeout(Duration::from_secs(12), self.worker.lock())
            .await
            .context("Sync in progress. Try again shortly.")?;
        let worker = worker
            .as_mut()
            .context("Environment is no longer active.")?;
        let mut s = self.state.lock().await;
        s.prune();
        ensure!(
            p.present()
                && !self.route.closed.load(SeqCst)
                && !self.route.waking.load(SeqCst)
                && s.state == "ready"
                && s.current.is_none()
                && s.retiring.is_none()
                && s.leases.is_empty()
                && s.review <= now()
                && self.route.requests.load(SeqCst) == 0,
            "Wait for work, requests and review holds to finish, then refresh."
        );
        let binding = s.binding.clone().context("Refresh the environment.")?;
        let mut replayed = false;
        self.pool
            .operate(p, &binding, op, &keys, |inactive| {
                let b = s.binding.as_mut().context("Environment changed.")?;
                if !replayed && !binding.inactive.is_subset(inactive) {
                    // Resend edits and deletions that the inactive services missed.
                    b.files.forget();
                    worker.files.forget();
                    replayed = true;
                }
                b.inactive = inactive.clone();
                self.save(&mut s)
            })
            .await?;
        self.route.activity.store(now(), SeqCst);
        s.event(match op {
            Operation::Stop => "Stopped private containers from the desktop.",
            Operation::Pause => "Paused private containers from the desktop.",
            Operation::Start => "Started private containers from the desktop.",
            Operation::Resume => "Resumed private containers from the desktop.",
            Operation::Restart => "Restarted private containers from the desktop.",
        });
        self.save(&mut s)
    }
}
