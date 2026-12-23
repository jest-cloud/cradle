//! Placement settings store only service names and choices. The configured
//! recipe still determines which providers a worktree is allowed to use.
use super::*;
use crate::compose::dependencies::Dependencies;
use crate::project::{atomic, family::Defaults, hash};
use anyhow::Context;
use std::{fs, path::Path};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Choices {
    #[serde(default)]
    project: Map<bool>,
    #[serde(default)]
    worktrees: Map<Map<Option<bool>>>,
}
pub(super) struct Preferences {
    choices: Choices,
    dependencies: Dependencies,
    directory: crate::offers::Directory,
    pub revision: String,
    path: Option<PathBuf>,
}
impl Preferences {
    pub fn read(state: &Path, p: &Project) -> Result<Self> {
        let path = Defaults::policy_path(state, &p.root, false)?
            .map(|p| p.with_file_name("services.yaml"));
        let choices = if let Some(path) = &path
            && path.try_exists()?
        {
            let m = path.symlink_metadata()?;
            ensure!(m.is_file() && m.len() <= 262144, "Invalid service settings");
            serde_yaml_ng::from_slice(&fs::read(path)?)?
        } else {
            Choices::default()
        };
        let dependencies = Dependencies::read(state, &p.root)?;
        let directory = crate::offers::Directory::read(state)?;
        let revision = hash(serde_json::to_vec(&(
            &p.identity,
            &p.manifest,
            &p.compose,
            &choices,
            &dependencies,
            &directory,
        ))?);
        Ok(Self {
            choices,
            dependencies,
            directory,
            revision,
            path,
        })
    }
    fn local(&self, p: &Project, name: &str) -> Option<bool> {
        self.choices
            .worktrees
            .get(&p.identity)?
            .get(name)
            .copied()
            .flatten()
    }
    pub fn view(&self, p: &Project) -> Value {
        let options=p.compose.plan(p,&[]).into_iter().filter(|s|p.compose.can_override(&s.service)).map(|row|{
            let name=row.service;
            let default=self.choices.project.get(&name).copied().unwrap_or(false);
            let local=self.local(p,&name);
            json!({"service":name,"can_offer":p.compose.can_offer(&name),"offered":self.directory.advertised(p,&name,&row.key),"project_private":default,"worktree":match local{Some(true)=>"private",Some(false)=>"configured",None=>"inherit"},"effective_private":local.unwrap_or(default)})
        }).collect::<Vec<_>>();
        json!({"revision":self.revision,"options":options,"additional":self.dependencies.view(),"available":self.directory.choices()})
    }
    pub fn effective(&self, p: &Project, previous: &[String]) -> Result<Vec<String>> {
        // Preserve existing one-off placements until that specific service is configured.
        let mut requested = Vec::new();
        for row in p.compose.plan(p, &[]) {
            let name = row.service;
            let configured = self
                .local(p, &name)
                .or_else(|| self.choices.project.get(&name).copied());
            if configured.unwrap_or_else(|| {
                previous.contains(&name)
                    && !self
                        .choices
                        .worktrees
                        .get(&p.identity)
                        .is_some_and(|m| m.contains_key(&name))
            }) {
                ensure!(
                    p.compose.can_override(&name),
                    "Service no longer permits private placement."
                );
                requested.push(json!(format!("{}.{name}", p.name)));
            }
        }
        p.compose.overrides(p, &requested)
    }
    fn change(&mut self, p: &Project, a: &Value) -> Result<()> {
        ensure!(
            a["revision"] == self.revision,
            "Settings changed. Refresh before saving."
        );
        let name = a["service"].as_str().context("Choose a service")?;
        ensure!(
            p.compose.can_override(name),
            "Only configured providers with private copies can be changed."
        );
        let mode = a["placement"].as_str().context("Choose a placement")?;
        if matches!(mode, "offer" | "withdraw") {
            ensure!(
                a["scope"] == "project",
                "Only project services can be advertised."
            );
            return self.directory.set(p, name, mode == "offer");
        }
        ensure!(matches!(mode, "configured" | "private" | "inherit"));
        match a["scope"].as_str() {
            Some("project") => {
                ensure!(mode != "inherit", "Only worktrees can inherit.");
                self.choices.project.insert(name.into(), mode == "private");
            }
            Some("worktree") => {
                let local = self
                    .choices
                    .worktrees
                    .entry(p.identity.clone())
                    .or_default();
                local.insert(
                    name.into(),
                    (mode != "inherit").then_some(mode == "private"),
                );
            }
            _ => anyhow::bail!("Choose project or worktree."),
        }
        Ok(())
    }
    fn save(&self) -> Result<()> {
        let bytes = serde_yaml_ng::to_string(&self.choices)?;
        ensure!(bytes.len() <= 262144, "Service settings too large.");
        atomic(
            self.path
                .as_deref()
                .context("Configure this project first.")?,
            bytes.as_bytes(),
        )
    }
}

impl Hub {
    pub(super) async fn configure_placement(&self, who: &str, a: &Value) -> Result<Value> {
        let _lock = self.changes.lock().await;
        ensure!(
            who == "desktop" || super::adding::agents_can_add(&self.root),
            "Agent configuration is disabled."
        );
        let p = resolve(&self.root, a["worktree"].as_str().unwrap_or_default())?;
        let defaults = Defaults::load(&self.root, &p.repository()?)?
            .context("Configure this project first.")?;
        ensure!(
            !defaults.removing && defaults.matches(&p),
            "Refresh project settings first."
        );
        p.verify()?;
        let mut settings = Preferences::read(&self.root, &p)?;
        if matches!(
            a["placement"].as_str(),
            Some("add_private" | "add_project" | "remove" | "connect")
        ) {
            return self.configure_dependency(&p, &defaults, settings, a).await;
        }
        ensure!(
            a.get("image").is_none() && a.get("from").is_none(),
            "Do not replace a configured provider through placement settings."
        );
        settings.change(&p, a)?;
        let offering = matches!(a["placement"].as_str(), Some("offer" | "withdraw"));
        let mut affected = 0;
        for member in registered(&self.root)? {
            if (a["scope"] == "worktree" && member.identity != p.identity)
                || (a["scope"] == "project"
                    && (!member.compose.same_repository(&p.compose)
                        || (!offering
                            && settings
                                .local(&member, a["service"].as_str().unwrap())
                                .is_some())))
            {
                continue;
            }
            ensure!(
                defaults.matches(&member),
                "A worktree needs different settings. Configure it separately."
            );
            settings.effective(&member, &[])?;
            affected += 1;
        }
        let saved = a["action"] == "save";
        ensure!(saved || a["action"] == "preview", "Choose preview or save.");
        if saved {
            ensure!(
                Preferences::read(&self.root, &p)?.revision == settings.revision,
                "Settings changed. Refresh before saving."
            );
            if offering {
                settings.directory.save(&self.root)?;
            } else {
                settings.save()?;
            }
            settings = Preferences::read(&self.root, &p)?;
        }
        Ok(json!({"saved":saved,"affected":affected,"settings":settings.view(&p)}))
    }

    async fn configure_dependency(
        &self,
        p: &Project,
        defaults: &Defaults,
        mut settings: Preferences,
        a: &Value,
    ) -> Result<Value> {
        ensure!(
            a["revision"] == settings.revision && a["scope"] == "project",
            "Refresh settings and choose project scope."
        );
        let name = a["service"].as_str().context("Choose a service.")?;
        let before = settings.dependencies.clone();
        settings.dependencies.change(a, &settings.directory)?;
        if a["placement"] == "remove" {
            ensure!(
                !settings.choices.project.get(name).copied().unwrap_or(false)
                    && !settings
                        .choices
                        .worktrees
                        .values()
                        .any(|row| row.get(name).is_some_and(Option::is_some)),
                "Reset placement overrides first."
            );
            ensure!(
                !p.compose
                    .plan(p, &[])
                    .iter()
                    .any(|s| s.service == name && settings.directory.advertised(p, name, &s.key)),
                "Stop suggesting this service before removing it."
            );
        }
        let registered = registered(&self.root)?;
        let mut changes = Vec::new();
        for old in registered
            .iter()
            .filter(|q| q.compose.same_repository(&p.compose))
        {
            ensure!(
                defaults.matches(old),
                "Check all worktree configurations before editing dependencies."
            );
            old.verify()?;
            if let Some(e) = self.entries.lock().await.get(&old.env()).cloned() {
                let mut s = e.state.lock().await;
                s.prune();
                ensure!(
                    matches!(s.state.as_str(), "sleeping" | "stopped")
                        && !s.held()
                        && s.binding.is_none()
                        && s.pending.is_none()
                        && s.retiring.is_none()
                        && s.current.is_none()
                        && e.route.requests.load(SeqCst) == 0,
                    "Sleep all worktrees and finish active work before changing dependencies."
                );
            }
            let mut next = Project::with_dependencies(&old.root, &settings.dependencies)?;
            ensure!(
                next.identity == old.identity
                    && next.manifest == old.manifest
                    && next.branch == old.branch,
                "The project changed while preparing the dependency."
            );
            next.compose.preserve_bindings(&old.compose)?;
            if next.compose.uses_existing() {
                next.compose.bind_existing(&registered)?;
            }
            ensure!(
                !crate::compose::Recipe::provider_in_use(old, &registered, Some(&next))
                    || a["placement"] != "remove",
                "Other projects still depend on this service."
            );
            // A changed project must not disturb an existing link or consumer.
            if a["placement"] == "remove" {
                let others = registered
                    .iter()
                    .filter(|q| !q.compose.same_repository(&p.compose))
                    .cloned()
                    .collect::<Vec<_>>();
                ensure!(
                    !crate::compose::Recipe::provider_in_use(old, &others, Some(&next)),
                    "Disconnect existing consumers first."
                );
            }
            ensure!(
                !registered.iter().any(|q| q
                    .compose
                    .link
                    .as_ref()
                    .is_some_and(|l| l.identity == old.identity)),
                "Disconnect linked worktrees first."
            );
            changes.push((old, next));
        }
        let (_, main) = changes
            .iter()
            .find(|(old, _)| old.identity == defaults.main)
            .context("Reconnect the main worktree.")?;
        ensure!(
            changes.iter().all(|(_, q)| q.same_policy(main)),
            "A worktree has a different policy."
        );
        let new_defaults = Defaults::new(main)?;
        let updated = changes
            .iter()
            .find(|(old, _)| old.identity == p.identity)
            .context("Reconnect the worktree.")?
            .1
            .clone();
        let save = a["action"] == "save";
        if save {
            ensure!(
                Preferences::read(&self.root, p)?.revision == settings.revision,
                "The settings changed. Refresh and retry."
            );
            settings.dependencies.save(&self.root, &p.root)?;
            let apply = async {
                for (_, next) in &changes {
                    self.enroll(next.clone()).await?;
                    self.activate_address(next).await?;
                }
                new_defaults.save(&self.root)
            }
            .await;
            if let Err(e) = apply {
                before.save(&self.root, &p.root)?;
                for (old, _) in &changes {
                    self.enroll((*old).clone())
                        .await
                        .context("Reopen project settings to finish recovery.")?;
                    self.activate_address(old).await?;
                }
                return Err(e);
            }
            settings = Preferences::read(&self.root, &updated)?;
        }
        Ok(json!({"saved":save,"affected":changes.len(),"settings":settings.view(&updated)}))
    }
}
