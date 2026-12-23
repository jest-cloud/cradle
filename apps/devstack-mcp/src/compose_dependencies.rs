//! Image-only dependencies are separate from the repository's Compose file.
//! No host paths, commands, credentials or published ports are accepted here.
use super::{Map, Recipe, compose_name, image_name, syntax::Sharing};
use crate::project::{atomic, family::Defaults};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Dependency {
    image: String,
    placement: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Dependencies {
    version: crate::project::family::Version,
    services: Map<Dependency>,
}

impl Dependencies {
    fn path(state: &Path, root: &Path) -> Result<Option<PathBuf>> {
        Ok(Defaults::policy_path(state, root, false)?
            .map(|p| p.with_file_name("dependencies.yaml")))
    }
    pub fn read(state: &Path, root: &Path) -> Result<Self> {
        let Some(path) = Self::path(state, root)? else {
            return Ok(Self::default());
        };
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let m = path.symlink_metadata()?;
        ensure!(
            m.is_file() && m.len() <= 65536,
            "Invalid project dependencies."
        );
        let data = fs::read(path)?;
        if let Ok(services) = serde_yaml_ng::from_slice::<Map<Dependency>>(&data) {
            return Ok(Self {
                version: Default::default(),
                services,
            });
        }
        serde_yaml_ng::from_slice(&data).context("Check dependencies.yaml.")
    }
    pub fn save(&self, state: &Path, root: &Path) -> Result<()> {
        let path = Self::path(state, root)?.context("Configure this project first.")?;
        let data = serde_yaml_ng::to_string(self)?;
        ensure!(data.len() <= 65536);
        atomic(&path, data.as_bytes())
    }
    pub fn view(&self) -> Vec<Value> {
        self.services
            .iter()
            .map(|(name, d)| json!({"service":name,"image":d.image,"placement":d.placement}))
            .collect()
    }
    pub fn change(&mut self, a: &Value, directory: &crate::offers::Directory) -> Result<()> {
        let name = a["service"].as_str().context("Choose a service name.")?;
        ensure!(
            compose_name(name) && !name.contains('.'),
            "Use a short local service name."
        );
        let placement = a["placement"]
            .as_str()
            .context("Choose a service placement.")?;
        if placement == "remove" {
            ensure!(
                self.services.remove(name).is_some(),
                "Only additional dependencies can be removed here."
            );
            return Ok(());
        }
        ensure!(
            !self.services.contains_key(name),
            "This service already exists."
        );
        let image = a["image"]
            .as_str()
            .filter(|s| image_name(s))
            .context("Choose a valid image reference.")?;
        let (from, provider) = if placement == "connect" {
            let from = a["from"]
                .as_str()
                .context("Choose an advertised provider.")?;
            (Some(from.to_string()), Some(directory.pin(from, image)?))
        } else {
            ensure!(
                matches!(placement, "add_private" | "add_project") && a["from"].is_null(),
                "Choose an explicit service placement."
            );
            (None, None)
        };
        self.services.insert(
            name.into(),
            Dependency {
                image: image.into(),
                placement: placement.into(),
                from,
                provider,
            },
        );
        Ok(())
    }
    pub fn apply(&self, r: &mut Recipe) -> Result<()> {
        ensure!(
            r.services.len() + self.services.len() <= 32,
            "Up to 32 services are supported."
        );
        for (name, d) in &self.services {
            ensure!(
                compose_name(name)
                    && image_name(&d.image)
                    && !r.services.keys().any(|n| n.eq_ignore_ascii_case(name)),
                "Choose a service name and image that do not conflict with the project."
            );
            let service = serde_json::from_value(json!({"image":d.image}))?;
            r.services.insert(name.clone(), service);
            r.services
                .get_mut(&r.web)
                .context("Missing project entry point")?
                .depends_on
                .push(name.clone());
            r.order.insert(0, name.clone());
            match d.placement.as_str() {
                "add_project" | "add_private" => {
                    ensure!(
                        d.provider.is_none() && d.from.is_none(),
                        "An existing provider cannot start a separate copy."
                    );
                    if d.placement == "add_project" {
                        r.sharing.insert(name.clone(), Sharing::default());
                    }
                }
                "connect" => {
                    let key = d
                        .provider
                        .as_ref()
                        .context("Missing original provider identity")?;
                    ensure!(
                        d.from.is_some() && key.starts_with("cradle-shared-"),
                        "Choose an existing provider."
                    );
                    r.provider
                        .insert(name.clone(), ("machine".into(), key.clone()));
                    // Never inherit executable setup commands via a suggestion.
                    r.sharing.insert(
                        name.clone(),
                        Sharing {
                            from: d.from.clone(),
                            isolation: Some("external".into()),
                            ..Default::default()
                        },
                    );
                }
                _ => anyhow::bail!("Unknown dependency placement."),
            }
        }
        if !self.services.is_empty() {
            r.check_existing_callers()?;
            r.identify_shared()?;
        }
        Ok(())
    }
}
