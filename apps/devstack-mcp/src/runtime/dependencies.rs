//! Only a verified hit on the required npm image can waive build memory.
//! Admission reads the checkout. Launch checks the exact staged inputs again.
use super::{Project, Workspace};
use crate::project::{hash, read_file};
use anyhow::{Context, Result, ensure};
use std::path::Path;

pub(super) fn image(
    directory: &Path,
    workspace: Option<(&Workspace, &str)>,
) -> Result<(String, Vec<String>)> {
    let files = match workspace {
        Some((w, _)) => w.manifests().collect(),
        None => vec!["package.json".to_owned(), "package-lock.json".to_owned()],
    };
    // Keep the runtime's existing image names so a manager upgrade can find
    // images already present on the private disk.
    let mut data = Vec::new();
    for file in &files {
        let content = read_file(directory, Path::new(file))?;
        if workspace.is_some() {
            data.extend(format!("{file}\0{}\0", content.len()).into_bytes());
        }
        data.extend(content);
    }
    if let Some((w, app)) = workspace {
        data.extend(format!("{app}\0{}", w.legacy_peer_deps).into_bytes());
    }
    let manifest = hash(data);
    Ok((format!("cradle-deps:lock-{}", &manifest[..32]), files))
}

#[derive(Clone, Default)]
pub(crate) enum Build {
    #[default]
    None,
    Reserved,
    Cached {
        tag: String,
        id: String,
    },
}

impl Build {
    pub(crate) async fn required(p: &Project, engine: &Path) -> Self {
        // Compose still runs docker build. Never boot a VM to check a cache.
        if p.compose.is_some() || !engine.join("docker.sock").exists() {
            return Self::Reserved;
        }
        Self::verify(p, engine).await.unwrap_or(Self::Reserved)
    }

    async fn verify(p: &Project, engine: &Path) -> Result<Self> {
        let app = p.app.to_str().context("Invalid app folder")?;
        let (tag, _) = image(&p.base(), p.workspace.as_ref().map(|w| (w, app)))?;
        let id = cradle_engine::docker::local_image(engine, &tag).await?;
        Ok(Self::Cached { tag, id })
    }

    // A tag can disappear or be replaced while this job waits for the VM.
    // Only an admitted cold build may fall back to npm ci. Always create
    // the actual service from the immutable ID when reusing an image.
    pub(super) fn resolve(&self, tag: &str, current: Option<String>) -> Result<Option<String>> {
        match self {
            Self::Reserved => Ok(current),
            Self::Cached { tag: cached, id } => {
                ensure!(
                    tag == cached && current.as_ref() == Some(id),
                    "Dependency image changed after planning"
                );
                Ok(current)
            }
            Self::None => anyhow::bail!("Missing dependency reservation"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn workspace_images_track_members_selected_app_and_install_flags() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        fs::create_dir_all(root.join("packages/ui"))?;
        let member = root.join("packages/ui/package.json");
        for path in [
            root.join("package.json"),
            root.join("package-lock.json"),
            member.clone(),
        ] {
            fs::write(path, "{}")?;
        }
        let mut w = Workspace {
            members: vec!["packages/ui".to_owned()],
            linked: vec![],
            next: "node_modules/next".to_owned(),
            legacy_peer_deps: false,
        };
        let tag = image(&root, Some((&w, "apps/home")))?.0;
        assert_ne!(image(&root, None)?.0, tag);
        assert_ne!(image(&root, Some((&w, "apps/blog")))?.0, tag);
        w.legacy_peer_deps = true;
        assert_ne!(image(&root, Some((&w, "apps/home")))?.0, tag);
        w.legacy_peer_deps = false;
        fs::write(member, r#"{"version":"2.0.0"}"#)?;
        assert_ne!(image(&root, Some((&w, "apps/home")))?.0, tag);
        Ok(())
    }

    #[test]
    fn a_cached_launch_cannot_fall_back_to_building_or_switch_images() -> Result<()> {
        let tag = "cradle-deps:lock-abc";
        let id = format!("sha256:{}", "a".repeat(64));
        let build = Build::Cached {
            tag: tag.to_owned(),
            id: id.clone(),
        };
        assert_eq!(build.resolve(tag, Some(id.clone()))?, Some(id.clone()));
        assert!(build.resolve(tag, None).is_err());
        assert!(build.resolve(tag, Some("replacement".to_owned())).is_err());
        assert!(build.resolve("changed-inputs", Some(id)).is_err());
        assert!(Build::None.resolve(tag, None).is_err());
        assert_eq!(Build::Reserved.resolve(tag, None)?, None);
        Ok(())
    }
}
