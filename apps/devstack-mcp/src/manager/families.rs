//! Project-wide configuration is explicit. Legacy single-member registrations
//! remain local until someone selects Save project.
use super::*;
use crate::project::family::{Defaults, members, primary};
use anyhow::Context;

impl Hub {
    pub(super) async fn activate_address(&self, p: &Project) -> Result<()> {
        let saved = resolve(&self.root, p.root.to_str().unwrap_or_default())?;
        ensure!(p.identity == saved.identity);
        let e = self.entry(&mut *self.entries.lock().await, &saved);
        let mut s = e.state.lock().await;
        if s.state == "stopped" && !e.route.closed.load(SeqCst) && !s.held() {
            let mut listener = e.listener.lock().await;
            e.route.listen(&self.root).await?;
            *listener = true;
            // A sleeping route can accept its first browser request. There is
            // no worker, lease, reservation or app data until actual demand.
            s.state = "sleeping".into();
            e.save(&mut s)?;
        }
        Ok(())
    }

    pub(super) async fn configure_family(&self, p: Project) -> Result<Value> {
        ensure!(primary(&p.root)?.0 == p.root, "Select the main worktree.");
        let defaults = Defaults::new(&p)?;
        let repo = p.repository()?;
        ensure!(
            !Defaults::load(&self.root, &repo)?.is_some_and(|d| d.removing),
            "Finish removing the project first."
        );
        let mut view = self.enroll(p.clone()).await?;
        defaults.save(&self.root)?;
        self.activate_address(&p).await?;
        // Return the main URL promptly even for large repositories. The
        // manager owns discovery, so closing the picker cannot interrupt it.
        view["worktree_count"] = json!(members(&p.root)?.len());
        self.members_changed.notify_one();
        Ok(view)
    }

    async fn extend_family(
        &self,
        main: &Project,
        defaults: &Defaults,
        saved: &[Project],
    ) -> Result<Vec<PathBuf>> {
        let roots = members(&main.root)?;
        ensure!(
            roots.first().map(|r| &r.0) == Some(&main.root)
                && defaults.main == main.identity
                && defaults.matches(main)
        );
        let mut pending = Vec::new();
        for (old, record) in defaults.removed(&self.root, main, saved)? {
            let entry = self.entry(&mut *self.entries.lock().await, &old);
            let reply = entry
                .retire(
                    "desktop",
                    "desktop_retire",
                    &json!({"environment_id":old.env(),"confirmed":true,"request_id":id("req")}),
                    self.entries.clone(),
                )
                .await;
            if reply["ok"] == true {
                std::fs::remove_file(record)?;
            }
        }
        for (root, branch) in roots {
            let is_main = root == main.root;
            if let Some(old) = saved.iter().find(|p| p.root == root) {
                if old.branch == branch {
                    if !is_main
                        && !self.entries.lock().await.contains_key(&old.env())
                        && defaults.matches(old)
                        && old.verify().is_ok()
                    {
                        defaults.remember(&self.root, old)?;
                        self.activate_address(old).await?;
                    }
                    continue;
                }
                // Never replace a worktree-specific configuration.
                if !defaults.matches(old) || !old.present() {
                    pending.push(root);
                    continue;
                }
            }
            let candidate = (|| -> Result<Project> {
                ensure!(
                    root.canonicalize()? == root
                        && crate::project::repository(&root)? == main.repository()?
                );
                let mut p = Project::discover(&root)?;
                ensure!(p.root == root);
                if p.compose.uses_existing() {
                    p.compose
                        .bind_existing(&crate::offers::sources(&self.root, saved.to_vec())?)?;
                }
                ensure!(defaults.matches(&p) && p.same_policy(main));
                Ok(p)
            })();
            let Ok(p) = candidate else {
                pending.push(root);
                continue;
            };
            if self.enroll(p.clone()).await.is_err()
                || defaults.remember(&self.root, &p).is_err()
                || self.activate_address(&p).await.is_err()
            {
                pending.push(root);
            }
        }
        Ok(pending)
    }

    pub(super) fn family_info(&self, main: &Project, saved: &[Project]) -> Result<Value> {
        ensure!(main.root.join(".git").is_dir());
        let defaults =
            Defaults::load(&self.root, &main.repository()?)?.context("Unconfigured project")?;
        ensure!(defaults.main == main.identity);
        let mut group = saved
            .iter()
            .filter(|p| main.compose.same_repository(&p.compose))
            .collect::<Vec<_>>();
        group.sort_by_key(|p| p.env());
        let revision = crate::project::hash(serde_json::to_vec(&(&defaults, &group))?);
        Ok(
            json!({"revision":revision,"members":group.iter().map(|p|p.env()).collect::<Vec<_>>(),"removing":defaults.removing}),
        )
    }

    /// Agents must identify the main worktree, preview the complete set and
    /// send its exact revision back. Never allow a caller to choose a peer ID.
    pub(super) async fn agent_remove(&self, a: &Value) -> Result<Value> {
        ensure!(
            super::adding::agents_can_add(&self.root),
            "Agent project changes are disabled."
        );
        let p = resolve(&self.root, a["worktree"].as_str().unwrap_or(""))?;
        let info = self.family_info(&p, &registered(&self.root)?)?;
        let count = info["members"].as_array().context("No worktrees")?.len();
        let remove = a["action"] == "remove";
        if remove {
            ensure!(
                a["project_id"] == p.env() && a["revision"] == info["revision"],
                "Preview this project again before removing it."
            );
            self.remove_family(&json!({"confirmed":true,"environment_id":p.env(),"revision":info["revision"],"agent":true})).await?;
        } else {
            ensure!(a["action"] == "preview");
        }
        Ok(
            json!({"project_id":p.env(),"revision":info["revision"],"affected":count,"removed":remove}),
        )
    }

    pub(super) async fn remove_family(&self, a: &Value) -> Result<Value> {
        let _lock = self.changes.lock().await;
        ensure!(
            a["agent"] != true || super::adding::agents_can_add(&self.root),
            "Agent project changes are disabled."
        );
        ensure!(a["confirmed"] == true, "Confirm project removal.");
        let saved = registered(&self.root)?;
        let main = saved
            .iter()
            .find(|p| a["environment_id"] == p.env())
            .context("Project no longer present")?;
        let info = self.family_info(main, &saved)?;
        ensure!(
            a["revision"] == info["revision"] && main.present(),
            "Project changed. Refresh and review the affected worktrees."
        );
        let mut defaults =
            Defaults::load(&self.root, &main.repository()?)?.context("Missing project settings")?;
        let mut group = saved
            .iter()
            .filter(|p| p.compose.same_repository(&main.compose))
            .collect::<Vec<_>>();
        let outside = saved
            .iter()
            .filter(|p| !p.compose.same_repository(&main.compose))
            .cloned()
            .collect::<Vec<_>>();
        let outside = crate::offers::sources(&self.root, outside)?;
        group.sort_by_key(|p| p.identity == main.identity);
        // Preflight every member before starting any private teardown. Leaving
        // the main entry until last makes an interrupted removal retryable.
        for p in &group {
            ensure!(
                p.present() && p.repository()? == main.repository()?,
                "Reconnect unavailable worktrees first."
            );
            ensure!(
                !crate::compose::Recipe::provider_in_use(p, &outside, None)
                    && !saved.iter().any(|q| q
                        .compose
                        .link
                        .as_ref()
                        .is_some_and(|l| l.identity == p.identity)),
                "Another worktree depends on a service here. Disconnect it before removing this project."
            );
            if let Some(e) = self.entries.lock().await.get(&p.env()).cloned() {
                let mut s = e.state.lock().await;
                s.prune();
                ensure!(
                    !s.held()
                        && s.pending.is_none()
                        && s.retiring.is_none()
                        && s.current.is_none()
                        && matches!(
                            s.state.as_str(),
                            "ready" | "sleeping" | "failed" | "stopped"
                        )
                        && e.route.requests.load(SeqCst) == 0,
                    "Finish active work and release holds before removing this project."
                );
            }
        }
        defaults.removing = true;
        defaults.save(&self.root)?;
        let count = group.len();
        for p in group {
            let e = self.entry(&mut *self.entries.lock().await, p);
            let result = e
                .retire(
                    "desktop",
                    "desktop_retire",
                    &json!({"environment_id":p.env(),"confirmed":true,"request_id":id("req")}),
                    self.entries.clone(),
                )
                .await;
            ensure!(
                result["ok"] == true,
                "Project removal paused. Refresh and try again."
            );
            tokio::time::timeout(Duration::from_secs(45), async {
                while self.entries.lock().await.contains_key(&p.env()) {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
            .await
            .context("Cleanup is still in progress. Refresh to check it.")?;
        }
        defaults.archive(&self.root)?;
        Ok(json!({"removed":count}))
    }

    pub(crate) async fn watch_families(self: Arc<Self>) {
        if self.recovery_pause.is_some() {
            return;
        }
        loop {
            self.refresh_families().await;
            tokio::select! {
                _=self.members_changed.notified()=>{},
                _=tokio::time::sleep(Duration::from_secs(15))=>{}
            }
        }
    }

    async fn refresh_families(&self) {
        let _lock = self.changes.lock().await;
        if !crate::profile::workspace(&self.root)
            .join("projects")
            .is_dir()
        {
            return;
        }
        let Ok(saved) = registered(&self.root) else {
            return;
        };
        let mut pending = Map::new();
        for p in &saved {
            if !p.root.join(".git").is_dir() {
                continue;
            }
            let Ok(repo) = p.repository() else { continue };
            let Ok(Some(defaults)) = Defaults::load(&self.root, &repo) else {
                continue;
            };
            if defaults.removing || defaults.main != p.identity || !p.present() {
                continue;
            }
            match self.extend_family(p, &defaults, &saved).await {
                Ok(rows) => {
                    pending.insert(p.env(), rows);
                }
                Err(e) => eprintln!("Project discovery unavailable: {e}"),
            }
        }
        *self.pending_members.lock().await = pending;
    }
}
