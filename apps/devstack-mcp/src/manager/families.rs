//! Project-wide configuration is explicit. Legacy single-member registrations
//! remain local until Add project saves project settings.
use super::*;
use crate::project::family::{Defaults, members, primary};
use anyhow::Context;

// A profile is shared across a repository. A newly saved profile may
// supersede an older copy, but must not replace a link or redirect data.
fn profile_update(old: &Project, main: &Project) -> bool {
    old.compose.profile.is_some()
        && main.compose.profile.is_some()
        && old.compose.profile != main.compose.profile
        && old.linkless()
        && old.compose.same_repository(&main.compose)
        && main.compose.clone().preserve_bindings(&old.compose).is_ok()
}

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

    // A Start click selects one worktree. It cannot authorize new service
    // access, overwrite project defaults, or start the main checkout instead.
    pub(super) async fn environment(&self, a: &Value) -> Result<Value> {
        let root = std::path::Path::new(a["root"].as_str().context("Missing worktree.")?);
        let (main, _) = primary(root)?;
        let saved = registered(&self.root)?;
        let previous = saved.iter().find(|p| p.root == root);
        let mut p = Project::discover_bound(&self.root, root)?;
        ensure!(p.root == root, "The worktree moved. Refresh Worktrees.");
        if let Some(old) = previous {
            ensure!(
                old.identity == p.identity,
                "The worktree changed. Refresh Worktrees."
            );
            if !old.linkless() {
                old.verify()
                    .context("Review the linked service in Manage.")?;
                p = old.clone();
            } else {
                p.compose.preserve_bindings(&old.compose)?;
            }
        }
        let defaults = Defaults::load(&self.root, &p.repository()?)?;
        ensure!(
            !defaults.as_ref().is_some_and(|d| d.removing),
            "Finish removing this project first."
        );
        if a["action"] == "prepare" {
            ensure!(
                a["main"] == json!(main) && a["branch"] == p.branch,
                "The worktree changed. Refresh Worktrees."
            );
            // The project watcher may have finished while the click was in flight.
            if let Some(old) = previous
                && old.branch == p.branch
                && old.verify().is_ok()
            {
                return Ok(old.describe());
            }
            let inherited = if let Some(d) = &defaults {
                d.matches(&p)
                    && saved.iter().any(|owner| {
                        owner.root == main
                            && owner.identity == d.main
                            && owner.present()
                            && owner.same_policy(&p)
                    })
            } else {
                // A legacy project may consist of just one registered sibling.
                // Require an exact approved recipe from this same Git repository.
                let reference = saved.iter().find(|owner| owner.root == main);
                let repo = p.repository()?;
                saved.iter().any(|owner| {
                    reference.is_none_or(|r| owner == r)
                        && owner.compose.same_repository(&p.compose)
                        && owner.same_policy(&p)
                        && owner.present()
                        && owner.repository().is_ok_and(|id| id == repo)
                })
            };
            ensure!(
                inherited,
                "This worktree differs from the project defaults. Choose ••• → Configure environment to review its services."
            );
            if let Some(d) = defaults {
                self.enroll_member(&d, &p).await?;
            } else {
                self.enroll(p.clone()).await?;
            }
            return Ok(p.describe());
        }
        let mut preferences = Preferences::read(&self.root, &p)?;
        let approval =
            crate::project::hash(serde_json::to_vec(&(&p, previous, &preferences.revision))?);
        if a["action"] == "review" {
            let mut view = p.describe();
            view["service_settings"] = preferences.view(&p);
            view["approval"] = json!(approval);
            return Ok(view);
        }
        ensure!(
            a["action"] == "save" && a["approval"] == approval,
            "The environment changed. Reopen Configure environment."
        );
        let changed = preferences.edit_environment(&p, &a["placements"])?;
        let view = self.enroll(p.clone()).await?;
        if changed {
            preferences.save_environment(&self.root, &p)?;
        }
        if let Some(d) = defaults
            && d.matches(&p)
        {
            d.remember(&self.root, &p)?;
        }
        self.activate_address(&p).await?;
        Ok(view)
    }

    // Repair never treats Git discovery as permission to run a new recipe.
    // A legacy approval on a sibling can restore the same project defaults.
    pub(super) async fn repair_project(&self, a: &Value) -> Result<Value> {
        let root = std::path::Path::new(a["root"].as_str().context("Missing project.")?);
        ensure!(primary(root)?.0 == root, "Refresh Worktrees.");
        let saved = registered(&self.root)?;
        let main = Project::discover_bound(&self.root, root)?;
        let defaults = Defaults::new(&main)?;
        let mut known = saved
            .iter()
            .filter(|old| old.compose.same_repository(&main.compose));
        ensure!(
            known.any(|old| old.present() && main.same_policy(old) && defaults.matches(old)),
            "The service configuration changed. Use Configure project to review it."
        );
        if let Some(old) = saved.iter().find(|old| old.root == root) {
            ensure!(
                old.identity == main.identity && old.linkless() && main.same_policy(old),
                "The main worktree changed. Use Configure project to review it."
            );
        }
        self.configure_family(main.clone()).await?;
        let repo = main.repository()?;
        let mut restored = 0;
        let mut skipped = 0;
        let mut blocked = Vec::new();
        for (path, branch) in members(root)? {
            // Missing volumes, custom links and different recipes stay intact.
            if !path.canonicalize().is_ok_and(|actual| actual == path)
                || !crate::project::repository(&path).is_ok_and(|id| id == repo)
            {
                skipped += 1;
                continue;
            }
            let Ok(p) = Project::discover_bound(&self.root, &path) else {
                skipped += 1;
                continue;
            };
            if p.root != path
                || !p.same_policy(&main)
                || !defaults.matches(&p)
                || saved.iter().any(|old| {
                    old.root == path
                        && (old.identity != p.identity
                            || (!old.same_policy(&main) && !profile_update(old, &main)))
                })
            {
                skipped += 1;
                continue;
            }
            let result: Result<()> = async {
                if path != root {
                    self.enroll_member(&defaults, &p).await?;
                }
                let entry = self
                    .entries
                    .lock()
                    .await
                    .get(&p.env())
                    .cloned()
                    .context("Environment unavailable")?;
                {
                    let mut listener = entry.listener.lock().await;
                    ensure!(!entry.route.closed.load(SeqCst));
                    entry.route.listen(&self.root).await?;
                    *listener = true;
                }
                // A failed, fully cleaned-up start can retry on the next
                // browser visit. Never clear a binding, hold or uncertain stop.
                let mut state = entry.state.lock().await;
                if state.state == "failed" {
                    ensure!(
                        self.recovery_pause.is_none()
                            && can_restore_address(&state)
                            && entry.route.port.load(SeqCst) == 0
                            && entry.route.requests.load(SeqCst) == 0
                    );
                    state.state = "sleeping".into();
                    state.event("Address restored. Open it to retry the failed start.");
                    entry.save(&mut state)?;
                }
                drop(state);
                if entry.route.port.load(SeqCst) > 0 {
                    entry.route.verify().await?;
                }
                Ok(())
            }
            .await;
            if result.is_ok() {
                restored += 1;
            } else {
                blocked.push(branch);
            }
        }
        Ok(json!({"restored":restored,"skipped":skipped,"blocked":blocked}))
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

    pub(super) async fn enroll_member(&self, defaults: &Defaults, p: &Project) -> Result<()> {
        ensure!(
            defaults.matches(p),
            "Worktree settings differ from the project."
        );
        self.enroll(p.clone()).await?;
        defaults.remember(&self.root, p)?;
        self.activate_address(p).await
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
                let refresh_profile = profile_update(old, main);
                if old.branch == branch && !refresh_profile {
                    if is_main {
                        continue;
                    }
                    // An earlier single-worktree registration can already
                    // have an activity entry but no sleeping HTTPS route.
                    let entry = self.entries.lock().await.get(&old.env()).cloned();
                    if let Some(entry) = entry
                        && entry.state.lock().await.state != "stopped"
                    {
                        continue;
                    }
                    if defaults.matches(old) && old.verify().is_ok() {
                        defaults.remember(&self.root, old)?;
                        self.activate_address(old).await?;
                    }
                    continue;
                }
                // Never replace a worktree-specific configuration.
                if (!refresh_profile && !defaults.matches(old)) || !old.present() {
                    pending.push(root);
                    continue;
                }
            }
            let candidate = (|| -> Result<Project> {
                ensure!(
                    root.canonicalize()? == root
                        && crate::project::repository(&root)? == main.repository()?
                );
                let p = Project::discover_bound(&self.root, &root)?;
                ensure!(p.root == root && p.same_policy(main));
                ensure!(
                    !saved
                        .iter()
                        .any(|old| old.root == root && old.identity != p.identity)
                );
                Ok(p)
            })();
            let Ok(p) = candidate else {
                pending.push(root);
                continue;
            };
            if self.enroll_member(defaults, &p).await.is_err() {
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
        let root = self.root.clone();
        let seen = tokio::task::spawn_blocking(move || crate::project::place::refresh(&root));
        if let Ok(Err(error)) = seen.await {
            eprintln!("Could not record where projects are: {error:#}");
        }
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

fn can_restore_address(state: &State) -> bool {
    !state.held()
        && state.binding.is_none()
        && state.pending.is_none()
        && state.retiring.is_none()
        && state.check_warning().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repair_cannot_override_a_hold_or_cleanup() {
        let mut state = State::new();
        state.state = "failed".into();
        assert!(can_restore_address(&state));
        state.pinned = true;
        assert!(!can_restore_address(&state));
        state.pinned = false;
        state.retiring = Some("cleanup".into());
        assert!(!can_restore_address(&state));
        state.retiring = None;
        state.current = Some("job".into());
        assert!(!can_restore_address(&state));
    }
}
