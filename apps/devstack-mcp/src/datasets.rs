//! Exact mutable data sharing is a local desktop decision. No project field
//! can name a namespace, join an existing pair or opt in on a peer's behalf.
use crate::project::{self, Project, hash};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Dataset {
    pub id: String,
    pub members: BTreeMap<String, String>,
    pub services: BTreeMap<String, String>,
}

pub fn revision(p: &Project) -> Result<String> {
    Ok(hash(serde_json::to_vec(&(
        &p.identity,
        &p.manifest,
        &p.branch,
        &p.compose,
    ))?))
}

pub fn read(root: &Path) -> Result<Vec<Dataset>> {
    let file = root.join("datasets.json");
    match fs::read(&file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        other => Ok(serde_json::from_slice(&other?)?),
    }
}
pub fn save(root: &Path, groups: &[Dataset]) -> Result<()> {
    project::atomic(&root.join("datasets.json"), &serde_json::to_vec(groups)?)
}
pub fn lookup<'a>(groups: &'a [Dataset], p: &Project) -> Option<&'a Dataset> {
    groups.iter().find(|g| g.members.contains_key(&p.env()))
}

pub fn approved(root: &Path, p: &Project) -> Result<Option<Dataset>> {
    let groups = read(root)?;
    let Some(pair) = lookup(&groups, p) else {
        return Ok(None);
    };
    ensure!(
        pair.members.get(&p.env()) == Some(&revision(p)?)
            && pair.members.len() == 2
            && !pair.services.is_empty(),
        "Review shared data access in Cradle"
    );
    Ok(Some(pair.clone()))
}
pub fn pair(a: &Project, b: &Project) -> Result<Dataset> {
    ensure!(
        a.env() != b.env() && a.repository()? == b.repository()? && a.linkless() && b.linkless(),
        "Choose unlinked checkouts from the same repository"
    );
    fn eligible(p: &Project) -> Result<BTreeMap<String, String>> {
        let r = p.compose.as_ref().context("Choose a Compose checkout")?;
        let services: BTreeMap<_, _> = r
            .plan(p, &[])
            .into_iter()
            .filter(|row| row.scope != "worktree" && r.adapters.contains_key(&row.service))
            .map(|row| (row.service, row.key))
            .collect();
        ensure!(
            !services.is_empty(),
            "Choose matching shared data providers"
        );
        Ok(services)
    }
    let services = eligible(a)?;
    ensure!(services == eligible(b)?, "Choose matching data providers");
    Ok(Dataset {
        id: project::id("dataset"),
        members: BTreeMap::from([(a.env(), revision(a)?), (b.env(), revision(b)?)]),
        services,
    })
}

/// A damaged approval must fail closed for automated checks as well as starts.
pub fn isolated(root: &Path, p: &Project) -> bool {
    p.compose.as_ref().is_none_or(|c| c.adapters.is_empty())
        || approved(root, p).is_ok_and(|group| group.is_none())
}

pub struct Choice {
    pub group: Dataset,
    pub active: bool,
    pub token: String,
    summary: String,
}
impl Choice {
    fn new(group: Dataset, active: bool, projects: &[Project]) -> Result<Self> {
        // Bind the native confirmation to both exact revisions. Ending access
        // also binds to the random generation, even after a repeated pairing.
        let token = hash(serde_json::to_vec(&(
            &group.members,
            &group.services,
            active.then_some(&group.id),
        ))?);
        let mut labels = vec![];
        for env in group.members.keys() {
            let p = projects
                .iter()
                .find(|p| p.env() == *env)
                .context("Review missing shared checkout")?;
            let r = p.compose.as_ref().context("Missing consumer")?;
            let mut accesses = vec![];
            for adapter in group.services.keys() {
                for (name, env) in &r.bindings {
                    if env.values().any(|v| *v == format!("{{{adapter}.uri}}")) {
                        accesses.push(format!("{name} → {adapter}"));
                    }
                }
            }
            labels.push(format!(
                "{} ({}) · {}",
                p.root.display(),
                p.branch,
                accesses.join(", ")
            ));
        }
        Ok(Self {
            group,
            active,
            token,
            summary: labels.join("\n"),
        })
    }
    pub fn view(&self) -> serde_json::Value {
        serde_json::json!({"active":self.active,"token":self.token,"summary":self.summary,"members":self.group.members.keys().collect::<Vec<_>>()})
    }
}
pub fn choices(groups: &[Dataset], projects: &[Project]) -> Result<Vec<Choice>> {
    let mut choices = Vec::new();
    for group in groups {
        choices.push(Choice::new(group.clone(), true, projects)?);
    }
    let candidates = projects
        .iter()
        .filter(|p| {
            p.compose.as_ref().is_some_and(|r| !r.adapters.is_empty())
                && p.linkless()
                && lookup(groups, p).is_none()
        })
        .collect::<Vec<_>>();
    for (i, p) in candidates.iter().enumerate() {
        for q in &candidates[i + 1..] {
            if let Ok(group) = pair(p, q) {
                choices.push(Choice::new(group, false, projects)?)
            }
        }
    }
    Ok(choices)
}
