//! Reconfigure a single idle enrollment without restarting any manager.
//! Approval comes from the native bridge or stack_add and is rechecked before dispatch.
use super::{adding::Refusal, *};
use anyhow::Context;
use std::fs;

impl Hub {
    pub(super) async fn enroll(&self, mut p: Project) -> Result<Value> {
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join("enrollment.lock"))?;
        let _lock = crate::file_lock::FileLock::try_acquire(lock).map_err(|_| {
            Refusal::new(
                "NOT_READY",
                "Another enrollment is in progress. Retry.",
                "Wait a moment and call stack_add again.",
            )
        })?;
        p.verify()?;
        let mut items = self.entries.lock().await;
        let registered = registered(&self.root)?;
        let sources = if p.compose.uses_existing() {
            crate::offers::sources(&self.root, registered.clone())?
        } else {
            vec![]
        };
        for owner in p.compose.approved_owners(&sources)?.values() {
            ensure!(
                items
                    .get(&owner.env())
                    .is_none_or(|e| !e.route.closed.load(SeqCst)),
                "Choose a provider that is still approved."
            );
        }
        let previous = registered.iter().find(|old| old.env() == p.env());
        if let Some(link) = &p.compose.link {
            let peer = registered
                .iter()
                .find(|a| {
                    a.identity == link.identity
                        && a.root == link.root
                        && a.manifest == link.manifest
                })
                .context("Linked service lost approval.")?;
            ensure!(
                peer.compose.link.is_none()
                    && items
                        .get(&peer.env())
                        .is_none_or(|entry| !entry.route.closed.load(SeqCst)),
                "Choose an active unlinked approval."
            );
            peer.verify()?;
        }
        p.port = crate::preview::shared_port(
            previous.map_or(443, |old| old.port),
            crate::development(&self.root),
        )
        .await?;
        let id = p.env();
        if previous == Some(&p) {
            ensure!(
                items
                    .get(&id)
                    .is_none_or(|entry| !entry.route.closed.load(SeqCst)),
                Refusal::new(
                    "IN_USE",
                    "Retirement in progress.",
                    "Wait for the retirement job to finish.",
                )
            );
            crate::preview::approve_tls(&self.root, &p)?;
            return Ok(p.describe());
        }
        ensure!(
            !registered.iter().any(|q| q
                .compose
                .link
                .as_ref()
                .is_some_and(|l| l.identity == p.identity)),
            Refusal::new(
                "IN_USE",
                "Unlink the service from its consumer before changing its approval.",
                "Ask the user to choose Review unlink in Cradle → Projects → Environments.",
            )
        );
        ensure!(
            !previous.is_some_and(|old| crate::compose::Recipe::provider_in_use(
                old,
                &registered,
                Some(&p)
            )),
            Refusal::new(
                "IN_USE",
                "Another project relies on this provider definition.",
                "Review or retire the borrowing checkout before replacing the last owner."
            )
        );
        let prior = items.get(&id).cloned();
        let mut existing = if let Some(e) = &prior {
            let mut s = e.state.lock().await;
            s.prune();
            ensure!(
                !s.held()
                    && s.retiring.is_none()
                    && s.pending.is_none()
                    && s.binding.is_none()
                    && matches!(s.state.as_str(), "sleeping" | "stopped" | "failed")
                    && e.route.requests.load(SeqCst) == 0,
                Refusal::new(
                    "IN_USE",
                    "Sleep this checkout and finish any active work before updating it.",
                    "Release your own lease. Then ask the user to choose Sleep in Cradle → Projects → Environments, or wait for it to sleep after 15 idle minutes. Call stack_add again once it sleeps.",
                )
            );
            Some(s)
        } else {
            None
        };
        crate::preview::approve_tls(&self.root, &p)?;
        self.reuse_retained(&p)?;
        crate::project::place::record(&self.root, &p)?;
        crate::project::atomic(&p.config(&self.root), &serde_json::to_vec_pretty(&p)?)?;
        if let Some(e) = prior.as_ref() {
            e.route.closed.store(true, SeqCst);
            drop(existing.take());
            let mut listener = e.listener.lock().await;
            e.route.detach().await;
            *listener = false;
            items.remove(&id);
            self.journal.delete(&id)?;
        }
        Ok(p.describe())
    }
}
