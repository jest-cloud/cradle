//! Placement settings store only service names and choices. The configured
//! recipe still determines which providers a worktree is allowed to use.
use super::*;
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
        let directory = crate::offers::Directory::read(state)?;
        let revision = hash(serde_json::to_vec(&(
            &p.identity,
            &p.manifest,
            &p.compose,
            &choices,
            &directory,
        ))?);
        Ok(Self {
            choices,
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
        json!({"revision":self.revision,"options":options})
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
}
