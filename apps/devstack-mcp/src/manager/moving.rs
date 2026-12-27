//! Someone moved a project to another folder or drive and says so in the app.
//! The approvals, addresses and data stay. Only the paths change.
use super::*;
use crate::project::place;
use anyhow::Context;
use std::path::Path;

impl Hub {
    /// Without a token this only checks the folder and describes the move.
    pub(super) async fn move_project(&self, a: &Value) -> Result<Value> {
        let _changes = self.changes.lock().await;
        let folder = Path::new(a["folder"].as_str().context("Choose a folder.")?).to_owned();
        ensure!(folder.is_absolute(), "Choose a folder.");
        let saved = registered(&self.root)?;
        let selected = saved
            .iter()
            .find(|p| a["environment_id"] == p.env())
            .context("Refresh Projects.")?
            .clone();
        let (state, projects) = (self.root.clone(), saved.clone());
        let plan =
            tokio::task::spawn_blocking(move || place::plan(&state, &projects, &selected, &folder))
                .await??;
        let mut view = plan.view()?;
        if a["token"].is_null() {
            return Ok(view);
        }
        ensure!(
            a["confirmed"] == true && a["token"] == view["token"],
            "The project changed. Review the move again."
        );
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.root.join("enrollment.lock"))?;
        let _lock = crate::file_lock::FileLock::try_acquire(lock)
            .context("Another project is being saved. Try again.")?;

        // Hold every affected environment still until its path is replaced.
        let mut items = self.entries.lock().await;
        let affected: Vec<_> = saved
            .iter()
            .filter(|p| plan.covers(p))
            .filter_map(|p| items.get(&p.env()).cloned())
            .collect();
        let mut states = Vec::new();
        for entry in &affected {
            let mut s = entry.state.lock().await;
            s.prune();
            ensure!(
                !s.held()
                    && s.retiring.is_none()
                    && s.pending.is_none()
                    && s.binding.is_none()
                    && matches!(s.state.as_str(), "sleeping" | "stopped" | "failed")
                    && entry.route.requests.load(SeqCst) == 0,
                "{} is still in use. Choose Sleep for it and release its pins, then move the project.",
                entry.route.p.root.display()
            );
            states.push(s);
        }
        place::commit(&self.root, &plan)?;
        place::settle(&self.root, &self.journal)
            .context("The move was saved but not finished. Quit Cradle and open it again")?;

        let current = registered(&self.root)?;
        let mut replaced = Vec::new();
        for (entry, mut s) in affected.iter().zip(states) {
            let mut next = s.clone();
            next.plans.clear();
            next.inputs = Default::default();
            entry.route.closed.store(true, SeqCst);
            s.plans.clear();
            replaced.push(next);
        }
        for (old, mut next) in affected.into_iter().zip(replaced) {
            let id = old.route.p.env();
            let listening = {
                let mut listener = old.listener.lock().await;
                old.route.detach().await;
                std::mem::take(&mut *listener)
            };
            let p = current
                .iter()
                .find(|p| p.env() == id)
                .context("The move was saved but not finished. Quit Cradle and open it again")?;
            next.event("Its project moved. Data and address stay the same.");
            let entry = Entry::new(p.clone(), self, next);
            if listening && entry.route.listen(&self.root).await.is_ok() {
                *entry.listener.lock().await = true;
            }
            entry.save(&mut *entry.state.lock().await)?;
            tokio::spawn(entry.clone().monitor());
            items.insert(id, entry);
        }
        self.members_changed.notify_one();
        view["moved"] = json!(true);
        Ok(view)
    }
}
