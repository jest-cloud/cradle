//! Linked endpoints are selected in the native app and copied into a private
//! placement. A repository cannot select another checkout via its manifest.
use super::{Project, Recipe};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Link {
    pub slot: String,
    pub root: PathBuf,
    pub identity: String,
    pub source: String,
    pub manifest: String,
    // Older links remain readable but require review before they can run.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub approval: String,
}

fn peer_approval(peer: &Project) -> Result<String> {
    // A fresh discovery has no assigned listener port. Bind the link to the
    // approved branch and all captured build inputs without hashing that port.
    Ok(crate::project::hash(serde_json::to_vec(&(
        &peer.branch,
        &peer.compose,
    ))?))
}

impl Recipe {
    fn import(&mut self, slot: &str, peer: &Project, name: &str) -> Result<()> {
        let other = peer
            .compose
            .as_ref()
            .context("Choose an approved Compose checkout")?;
        ensure!(
            self.link.is_none() && other.link.is_none(),
            "Nested links are unsupported"
        );
        ensure!(
            !self.live_reload.contains_key(slot) && !other.live_reload.contains_key(name),
            "Live reload is limited to the approved checkout"
        );
        ensure!(
            !self.sharing.contains_key(slot)
                && !other.sharing.contains_key(name)
                && !self.adapters.contains_key(slot)
                && !other.adapters.contains_key(name)
                && !other.rules.catalog_images.contains_key(name),
            "Link a private service without a data adapter or catalog variant"
        );
        self.rules.catalog_images.remove(slot);
        let dest = self
            .services
            .get(slot)
            .context("Choose a local dependency")?;
        let mut svc = other
            .services
            .get(name)
            .context("Choose a linked service")?
            .clone();
        ensure!(
            slot != self.web
                && dest.depends_on.is_empty()
                && dest.volumes.is_empty()
                && self
                    .services
                    .values()
                    .any(|s| s.depends_on.iter().any(|d| d == slot)),
            "Select a dependency without state or nested dependencies"
        );
        ensure!(
            svc.depends_on.is_empty() && svc.volumes.is_empty(),
            "A linked service must be a leaf without persistent volumes"
        );
        if self
            .services
            .values()
            .any(|s| s.healthy.iter().any(|dep| dep == slot))
        {
            ensure!(
                svc.healthcheck.is_some(),
                "The linked service needs a healthcheck"
            );
        }
        // Keep the original service name on this network and never publish
        // the second checkout's port. Only this consumer gets the replacement.
        svc.ports.clear();
        self.services.insert(slot.to_owned(), svc);
        self.provider.remove(slot);
        self.cost.insert(
            slot.to_owned(),
            other.cost.get(name).copied().unwrap_or(256),
        );
        self.link = Some(Link {
            slot: slot.into(),
            root: peer.root.clone(),
            identity: peer.identity.clone(),
            source: name.into(),
            manifest: peer.manifest.clone(),
            approval: peer_approval(peer)?,
        });
        Ok(())
    }
    pub fn linked_root<'a>(&'a self, local: &'a Path, name: &str) -> &'a Path {
        self.link
            .as_ref()
            .filter(|l| l.slot == name)
            .map_or(local, |l| l.root.as_path())
    }
}
impl Project {
    pub fn members(&self) -> Vec<&Path> {
        let mut roots = vec![self.root.as_path()];
        if let Some(l) = self.compose.as_ref().and_then(|r| r.link.as_ref()) {
            roots.push(l.root.as_path());
        }
        roots
    }
    pub fn import(&mut self, slot: &str, peer: &Project, name: &str) -> Result<()> {
        ensure!(
            self.identity != peer.identity && self.root != peer.root,
            "Select another checkout"
        );
        self.compose
            .as_mut()
            .context("Select a Compose project")?
            .import(slot, peer, name)
    }
    pub fn apply_link(&self, current: &mut Self) -> Result<()> {
        if let Some(l) = self.compose.as_ref().and_then(|r| r.link.as_ref()) {
            let peer = Self::discover(&l.root)?;
            ensure!(
                peer.identity == l.identity
                    && peer.manifest == l.manifest
                    && peer_approval(&peer)? == l.approval,
                "Review the linked checkout again"
            );
            current.import(&l.slot, &peer, &l.source)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::git;
    use std::fs;

    #[test]
    fn link_requires_current_peer_approval() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let consumer = root.join("consumer");
        let source = root.join("source");
        let image = format!("fixture@sha256:{}", "a".repeat(64));
        for dir in [&consumer, &source] {
            fs::create_dir(dir)?;
            git(dir, &["init", "-q", "-b", "main"])?;
        }
        fs::write(
            consumer.join("compose.yaml"),
            format!(
                "services:\n  web:\n    image: {image}\n    ports: ['80']\n    depends_on: [pdf]\n  pdf:\n    image: {image}\n"
            ),
        )?;
        fs::write(
            source.join("compose.yaml"),
            format!(
                "services:\n  web:\n    build: .\n    ports: ['80']\n  renderer:\n    image: {image}\n"
            ),
        )?;
        fs::write(source.join("Dockerfile"), format!("FROM {image}\n"))?;
        fs::write(source.join("app.js"), "approved")?;
        git(&source, &["add", "."])?;
        let mut peer = Project::discover(&source)?;
        peer.port = 443;
        let mut linked = Project::discover(&consumer)?;
        linked.import("pdf", &peer, "renderer")?;
        linked.verify()?;
        git(&source, &["symbolic-ref", "HEAD", "refs/heads/other"])?;
        assert!(linked.verify().is_err());
        git(&source, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
        linked.verify()?;
        fs::write(source.join("app.js"), "changed")?;
        assert!(linked.verify().is_err());
        Ok(())
    }
}
