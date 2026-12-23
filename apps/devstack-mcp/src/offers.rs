//! The machine directory contains only explicitly advertised provider
//! references. Connecting still requires the consumer's exact configuration.
use crate::{
    profile::{private_folder, workspace},
    project::{Project, atomic, private_dir},
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    image: String,
    key: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    independent: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    always: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Directory {
    #[serde(default = "version")]
    version: u8,
    providers: BTreeMap<String, Offer>,
}
fn version() -> u8 {
    1
}
impl Default for Directory {
    fn default() -> Self {
        Self {
            version: version(),
            providers: BTreeMap::new(),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct Independent {
    pub owner: Project,
    pub server: Option<crate::runtime::Server>,
}
impl Independent {
    pub fn save(&self, state: &Path, key: &str) -> Result<()> {
        crate::journal::Journal::open(state)?.put(&format!("#shared/{key}"), self)
    }
}
/// Include machine definitions only in provider resolution. They are never
/// registered as worktrees, granted routes, or counted as application users.
pub fn sources(state: &Path, mut projects: Vec<Project>) -> Result<Vec<Project>> {
    let directory = Directory::read(state)?;
    for (_, independent) in directory.services(state)? {
        projects.push(independent.owner);
    }
    Ok(projects)
}

fn location(state: &Path, create: bool) -> Result<PathBuf> {
    let home = workspace(state);
    let folder = home.join("shared");
    for path in [&home, &folder] {
        if path.try_exists()? {
            private_folder(path)?
        } else if create {
            private_dir(path)?
        }
    }
    Ok(folder.join("config.yaml"))
}
fn image_family(image: &str) -> &str {
    let base = image.split('@').next().unwrap_or_default();
    base.rsplit_once(':')
        .filter(|(_, tag)| !tag.contains('/'))
        .map_or(base, |(name, _)| name)
}
impl Directory {
    pub fn read(state: &Path) -> Result<Self> {
        let path = location(state, false)?;
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let m = path.symlink_metadata()?;
        ensure!(
            m.is_file() && m.len() <= 65536,
            "Invalid shared service directory."
        );
        let dir: Self = serde_yaml_ng::from_slice(&fs::read(path)?)
            .context("Check shared service settings.")?;
        ensure!(
            dir.version == version(),
            "Unsupported shared settings version."
        );
        for (name, offer) in &dir.providers {
            ensure!(!offer.always || offer.independent);
            ensure!(
                offer
                    .key
                    .strip_prefix("cradle-shared-")
                    .is_some_and(|v| v.len() == 24 && v.bytes().all(|c| c.is_ascii_hexdigit())),
                "Invalid provider identity."
            );
            ensure!(
                name.len() <= 96
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                    && offer.image.len() <= 512
                    && !offer.image.contains("://")
                    && !offer.image.contains(char::is_whitespace),
                "Invalid shared service entry."
            );
        }
        Ok(dir)
    }
    pub fn services(&self, state: &Path) -> Result<BTreeMap<String, Independent>> {
        let mut found = BTreeMap::new();
        for (source, offer) in self.providers.iter().filter(|(_, o)| o.independent) {
            let item: Independent = crate::journal::Journal::open(state)?
                .grace(&format!("#shared/{}", offer.key))?
                .context("Shared service record missing. Restore the original manager data.")?;
            let row = item
                .owner
                .compose
                .plan(&item.owner, &[])
                .into_iter()
                .next()
                .context("Missing service")?;
            ensure!(
                item.owner.service == *source
                    && row.key == offer.key
                    && item.owner.compose.image(&row.service) == offer.image
                    && found.insert(offer.key.clone(), item).is_none(),
                "Shared service identity mismatch"
            );
        }
        Ok(found)
    }
    pub fn always(&self, key: &str) -> bool {
        self.providers.values().any(|o| o.key == key && o.always)
    }
    pub fn revision(&self) -> String {
        crate::project::hash(serde_json::to_vec(self).expect("serializable directory"))
    }
    pub fn controls(&self) -> Vec<Value> {
        self.providers
            .iter()
            .filter(|(_, o)| o.independent)
            .map(|(source, o)| json!({"from":source,"image":o.image,"always":o.always}))
            .collect()
    }
    pub fn inventory(&self) -> Vec<Value> {
        self.providers
            .iter()
            .filter(|(_, o)| o.independent)
            .map(|(source, o)| json!({"from":source,"image":o.image,"key":o.key,"always":o.always}))
            .collect()
    }
    pub fn promote(
        &mut self,
        p: &Project,
        name: &str,
        binding: &crate::runtime::Binding,
    ) -> Result<(String, Independent)> {
        self.set(p, name, true)?;
        let source = format!("{}.{name}", p.name);
        let o = self.providers.get_mut(&source).unwrap();
        let server = Some(binding.server(&o.key)?);
        let owner = crate::compose::Recipe::standalone(&source, &o.image, &o.key, Some(p))?;
        o.independent = true;
        Ok((o.key.clone(), Independent { owner, server }))
    }
    pub fn create(&mut self, name: &str, image: &str) -> Result<(String, Independent)> {
        let source = format!("shared.{name}");
        ensure!(
            !self.providers.contains_key(&source),
            "This service name is already in use."
        );
        let key = format!(
            "cradle-shared-{}",
            &crate::project::hash(crate::project::id("machine"))[..24]
        );
        let owner = crate::compose::Recipe::standalone(&source, image, &key, None)?;
        self.providers.insert(
            source,
            Offer {
                image: image.into(),
                key: key.clone(),
                independent: true,
                always: false,
            },
        );
        Ok((
            key,
            Independent {
                owner,
                server: None,
            },
        ))
    }
    pub fn run_policy(&mut self, source: &str, always: bool) -> Result<String> {
        let o = self
            .providers
            .get_mut(source)
            .filter(|o| o.independent)
            .context("Choose a shared service.")?;
        o.always = always;
        Ok(o.key.clone())
    }
    pub fn pin(&self, name: &str, image: &str) -> Result<String> {
        let offer = self
            .providers
            .get(name)
            .context("Provider no longer advertised.")?;
        ensure!(
            offer.image == image,
            "The provider image differs. Check the selected version."
        );
        Ok(offer.key.clone())
    }
    pub fn choices(&self) -> Vec<Value> {
        self.providers
            .iter()
            .map(|(name, offer)| json!({"from":name,"image":offer.image}))
            .collect()
    }
    pub fn advertised(&self, p: &Project, service: &str, key: &str) -> bool {
        self.providers
            .get(&format!("{}.{service}", p.name))
            .is_some_and(|s| s.key == key)
    }
    pub fn set(&mut self, p: &Project, service: &str, offer: bool) -> Result<()> {
        let row = p
            .compose
            .plan(p, &[])
            .into_iter()
            .find(|r| r.service == service && r.scope == "project")
            .context("Choose a project provider.")?;
        let name = format!("{}.{service}", p.name);
        ensure!(
            self.providers
                .get(&name)
                .is_none_or(|old| old.key == row.key),
            "Another provider uses this name. Check shared settings."
        );
        ensure!(
            !self.providers.get(&name).is_some_and(|o| o.independent),
            "This service is managed under Shared."
        );
        if offer {
            ensure!(
                p.compose.can_offer(service),
                "Choose a standalone project service with a self-contained health check."
            );
            self.providers.insert(
                name,
                Offer {
                    image: p.compose.image(service).into(),
                    key: row.key,
                    independent: false,
                    always: false,
                },
            );
        } else {
            self.providers.remove(&name);
        }
        Ok(())
    }
    pub fn save(&self, state: &Path) -> Result<()> {
        let data = serde_yaml_ng::to_string(self)?;
        ensure!(data.len() <= 65536);
        atomic(&location(state, true)?, data.as_bytes())
    }
    pub fn suggestions(&self, p: &Project, registered: &[Project]) -> Vec<Value> {
        let mut suggestions = vec![];
        if self.providers.is_empty() {
            return suggestions;
        }
        for row in p.compose.plan(p, &[]) {
            let local = &row.service;
            if local == &p.compose.web || p.compose.existing(local) {
                continue;
            }
            let image = p.compose.image(local);
            for (source, offer) in &self.providers {
                if row.key == offer.key || image_family(image) != image_family(&offer.image) {
                    continue;
                }
                let available = offer.independent
                    || registered.iter().any(|q| {
                        !q.compose.same_repository(&p.compose)
                            && q.compose.plan(q, &[]).iter().any(|r| {
                                r.key == offer.key
                                    && r.scope == "project"
                                    && source == &format!("{}.{}", q.name, r.service)
                            })
                            && q.present()
                    });
                let status = if !available {
                    "unavailable"
                } else if image != offer.image {
                    "different_version"
                } else {
                    "review"
                };
                suggestions.push(
                    json!({"service":local,"from":source,"image":offer.image,"status":status}),
                );
            }
        }
        suggestions.sort_by_key(|r| r["status"] != "review");
        suggestions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_version_is_advisory_and_missing_providers_never_match() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let project = |name: &str, tag: &str| -> Result<Project> {
            let folder = root.join(name);
            fs::create_dir(&folder)?;
            crate::project::git(&folder, &["init", "-q", "-b", "main"])?;
            fs::write(
                folder.join("compose.yaml"),
                format!(
                    "services:\n  web: {{image: web, ports: ['80'], depends_on: [db]}}\n  db: {{image: 'mongo:{tag}', x-cradle: {{share: project}}}}\n"
                ),
            )?;
            Project::discover(&folder)
        };
        let owner = project("library", "8")?;
        let consumer = project("store", "8")?;
        let mismatch = project("legacy", "7")?;
        let mut dir = Directory::read(&root)?;
        let owners = std::slice::from_ref(&owner);
        assert!(dir.suggestions(&consumer, owners).is_empty());
        dir.set(&owner, "db", true)?;
        dir.save(&root)?;
        let mut dir = Directory::read(&root)?;
        assert_eq!(dir.suggestions(&consumer, owners)[0]["status"], "review");
        assert_eq!(
            dir.suggestions(&mismatch, owners)[0]["status"],
            "different_version"
        );
        assert_eq!(dir.suggestions(&consumer, &[])[0]["status"], "unavailable");
        assert!(dir.suggestions(&owner, owners).is_empty());
        dir.set(&owner, "db", false)?;
        assert!(dir.suggestions(&consumer, owners).is_empty());
        Ok(())
    }
}
