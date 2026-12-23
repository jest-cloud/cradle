//! Project-wide configuration is explicit. Legacy single-member registrations
//! remain local until someone selects Save project.
use super::*;
use crate::project::family::{Defaults, members, primary};

impl Hub {
    async fn activate_address(&self, p: &Project) -> Result<()> {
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
        Defaults::load(&self.root, &repo)?;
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
    ) -> Result<usize> {
        let roots = members(&main.root)?;
        ensure!(
            roots.first().map(|r| &r.0) == Some(&main.root)
                && defaults.main == main.identity
                && defaults.matches(main)
        );
        let mut pending = 0;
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
                    pending += 1;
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
                    p.compose.bind_existing(saved)?;
                }
                ensure!(defaults.matches(&p) && p.same_policy(main));
                Ok(p)
            })();
            let Ok(p) = candidate else {
                pending += 1;
                continue;
            };
            if self.enroll(p.clone()).await.is_err()
                || defaults.remember(&self.root, &p).is_err()
                || self.activate_address(&p).await.is_err()
            {
                pending += 1;
            }
        }
        Ok(pending)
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
        for p in &saved {
            if !p.root.join(".git").is_dir() {
                continue;
            }
            let Ok(repo) = p.repository() else { continue };
            let Ok(Some(defaults)) = Defaults::load(&self.root, &repo) else {
                continue;
            };
            if defaults.main != p.identity || !p.present() {
                continue;
            }
            if let Err(e) = self.extend_family(p, &defaults, &saved).await {
                eprintln!("Project discovery unavailable: {e}");
            }
        }
    }
}
