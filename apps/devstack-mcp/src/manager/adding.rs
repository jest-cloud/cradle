//! Add project is explicit. An ordinary worktree request cannot grant a
//! repository new access or change its defaults.
use super::*;
use crate::project::{checkout_root, family, repository};
use std::{
    fmt,
    path::{Path, PathBuf},
};

const TURNED_OFF: &str = "Ask the user to choose Add project in Cradle → Projects, or to turn on Agents can manage projects under Settings there.";
const PROJECT: &str = "If the user explicitly requested Add project, call stack_add with scope project and this same worktree. Otherwise report the required project access and stop.";
const LINK: &str = "Review the existing service link in Cradle → Projects → Environments. Add project cannot change a worktree-specific link.";
const PROVIDER: &str = "Ask the user to review and save the change in Cradle → Projects → Worktrees, then inspect the worktree again.";
const COMPOSE: &str = "If the project has no Compose file, draft compose.yaml at the Git root from its own scripts and README, and show the user. Otherwise fix the field it names. Then call stack_add again.";

/// A refusal whose text is safe to show to an agent.
#[derive(Debug)]
pub(super) struct Refusal {
    code: &'static str,
    text: String,
    next: &'static str,
}
impl Refusal {
    pub(super) fn new(code: &'static str, text: impl Into<String>, next: &'static str) -> Self {
        Self {
            code,
            text: text.into(),
            next,
        }
    }
}
impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.text)
    }
}
impl std::error::Error for Refusal {}

// Only the off state is stored. An unreadable setting counts as off.
fn setting(root: &Path) -> PathBuf {
    root.join("agents-add.off")
}
pub(super) fn agents_can_add(root: &Path) -> bool {
    matches!(setting(root).try_exists(), Ok(false))
}
pub(super) fn unregistered(root: &Path, who: &str, text: &str) -> Value {
    if who == "desktop" {
        return fail("UNREGISTERED", text);
    }
    let next = if agents_can_add(root) {
        "For a read-only review, report the missing registration and stop. For an explicit Add project request, call stack_add with scope project and this worktree. For ordinary worktree setup omit scope. Inspect the returned worktree."
    } else {
        TURNED_OFF
    };
    failure(
        "UNREGISTERED",
        "Cradle hasn't registered this worktree.",
        next,
    )
}
pub(super) fn changed(root: &Path, p: &Project) -> Value {
    let next = if !agents_can_add(root) {
        TURNED_OFF
    } else if !p.linkless() {
        LINK
    } else if p.live_reload() || p.compose.uses_existing() {
        PROJECT
    } else {
        "For a read-only review, report the change and stop. For Add project use stack_add with scope project. For ordinary setup call stack_add with this worktree, then plan again."
    };
    failure(
        "APPROVAL_REQUIRED",
        "The branch, Compose file or build files changed since this worktree was registered.",
        next,
    )
}

fn unsupported(err: &anyhow::Error) -> Refusal {
    let reason = if err.is::<std::io::Error>() && err.chain().count() == 1 {
        "Cradle couldn't read its Compose file.".to_owned()
    } else {
        format!("{err:#}").chars().take(300).collect()
    };
    Refusal::new("INVALID_POLICY", reason, COMPOSE)
}

impl Hub {
    pub(super) async fn set_agents_can_add(&self, allowed: bool) -> Result<()> {
        // Wait for an addition in progress, so none can land after this returns.
        let _changes = self.changes.lock().await;
        let file = setting(&self.root);
        if !allowed {
            crate::project::atomic(&file, b"off\n")?;
        } else if file.try_exists()? {
            std::fs::remove_file(file)?;
        }
        Ok(())
    }

    pub(super) async fn add(&self, who: &str, a: &Value) -> Value {
        // Serialize this decision with changes to agent access and project scans.
        let _changes = self.changes.lock().await;
        if !agents_can_add(&self.root) {
            return failure(
                "ACCESS_DENIED",
                "The “Agents can manage projects” setting is off.",
                TURNED_OFF,
            );
        }
        let path = Path::new(a["worktree"].as_str().unwrap_or(""));
        match self.add_selection(who, path, a["scope"] == "project").await {
            Ok(view) => ok(view),
            Err(err) => {
                if let Some(r) = err.downcast_ref::<Refusal>() {
                    return failure(r.code, &r.text, r.next);
                }
                eprintln!("Add project failed: {err:#}");
                if !matches!(crate::authority::status(&self.root), "existing" | "owned") {
                    return failure(
                        "HTTPS_TRUST_REQUIRED",
                        "Local HTTPS isn't set up, so Cradle can't create this environment's address.",
                        "Ask the user to choose Set up HTTPS in Cradle → Projects → Settings, then call stack_add again.",
                    );
                }
                failure(
                    "INTERNAL",
                    "Cradle couldn't register this worktree.",
                    "Check that its files aren't changing and call stack_add once more. If it fails again, check the project configuration in Cradle → Projects.",
                )
            }
        }
    }

    async fn add_selection(&self, who: &str, path: &Path, project: bool) -> Result<Value> {
        let not_git = |_| {
            Refusal::new(
                "AMBIGUOUS_ROOT",
                "That path isn't inside a local Git checkout.",
                "Call stack_add with the absolute path of the checkout you are working in.",
            )
        };
        let root = checkout_root(path).map_err(not_git)?;
        if project {
            return self.add_project(who, &root).await;
        }
        let repo = repository(&root)?;
        let siblings = registered(&self.root)?
            .into_iter()
            .filter(|p| p.present() && p.repository().is_ok_and(|id| id == repo))
            .collect::<Vec<_>>();
        let existing = siblings.iter().find(|p| p.root == root);
        let p = Project::discover(&root).map_err(|err| unsupported(&err))?;
        if p.compose.uses_existing() || existing.is_some_and(|old| old.compose.uses_existing()) {
            let old = existing.filter(|old| old.verify().is_ok()).ok_or_else(|| {
                Refusal::new(
                    "APPROVAL_REQUIRED",
                    "Use Add project to configure an existing provider from another project.",
                    PROJECT,
                )
            })?;
            return Ok(Self::added(old, false));
        }
        if let Some(old) = existing.filter(|old| !old.linkless()) {
            ensure!(
                old.verify().is_ok(),
                Refusal::new(
                    "APPROVAL_REQUIRED",
                    "This checkout uses a service linked from another checkout, and one of them changed.",
                    LINK,
                )
            );
            return Ok(Self::added(old, false));
        }
        if p.live_reload() || existing.is_some_and(Project::live_reload) {
            ensure!(
                existing.is_some_and(|old| p.same_policy(old)
                    && p.branch == old.branch
                    && old.verify().is_ok()),
                Refusal::new(
                    "APPROVAL_REQUIRED",
                    "Use Add project to configure live reload or change its approved build or policy.",
                    PROJECT,
                )
            );
        }
        ensure!(
            !(p.shares_machine() || p.shares_data())
                || siblings.iter().any(|approved| p.same_policy(approved)),
            Refusal::new(
                "APPROVAL_REQUIRED",
                "This configuration shares a service with other worktrees. Use Add project to authorize it for this repository.",
                PROJECT,
            )
        );
        // A checkout that someone approved already reads these files and names.
        let reads = p.compose.settings();
        ensure!(
            reads.within(&Default::default())
                || siblings
                    .iter()
                    .any(|approved| reads.within(&approved.compose.settings())),
            Refusal::new(
                "APPROVAL_REQUIRED",
                "This configuration reads settings that may contain secrets. Use Add project to authorize that access.",
                PROJECT,
            )
        );
        self.enroll(p).await?;
        let saved = resolve(&self.root, root.to_str().unwrap_or_default())?;
        if existing != Some(&saved) {
            self.record_add(who, &saved, existing.is_some(), "worktree")
                .await;
        }
        Ok(Self::added(&saved, existing.is_none()))
    }

    async fn add_project(&self, who: &str, root: &Path) -> Result<Value> {
        let (primary, _) = family::primary(root).map_err(|_| {
            Refusal::new(
                "AMBIGUOUS_ROOT",
                "Add project could not identify the main worktree.",
                "Check the selected Git worktree and reconnect its main folder.",
            )
        })?;
        let saved = registered(&self.root)?;
        let previous = |path: &Path| saved.iter().find(|p| p.root == path);
        let discover = |path: &Path| -> Result<Project> {
            let mut p = Project::discover_bound(&self.root, path).map_err(|e| unsupported(&e))?;
            ensure!(
                p.root == path,
                Refusal::new(
                    "AMBIGUOUS_ROOT",
                    "The selected worktree changed.",
                    "Inspect the original worktree again."
                )
            );
            if let Some(old) = previous(path) {
                ensure!(
                    old.identity == p.identity,
                    Refusal::new(
                        "AMBIGUOUS_ROOT",
                        "Another worktree occupied this folder.",
                        "Check the original worktree in Cradle."
                    )
                );
                ensure!(
                    old.linkless(),
                    Refusal::new(
                        "APPROVAL_REQUIRED",
                        "This worktree has a service link.",
                        LINK
                    )
                );
                p.compose
                    .preserve_bindings(&old.compose)
                    .map_err(|e| unsupported(&e))?;
                // An agent can't review a change that another project made.
                ensure!(
                    p.compose.same_definitions(&old.compose),
                    Refusal::new("APPROVAL_REQUIRED", PROVIDER_CHANGED, PROVIDER)
                );
            }
            Ok(p)
        };
        let main = discover(&primary)?;
        let defaults = family::Defaults::new(&main)?;
        // Validate a selected linked worktree before saving anything. Never
        // hand the agent the main environment in place of its selection.
        let selected = if root == primary {
            None
        } else {
            let p = discover(root)?;
            ensure!(
                p.same_policy(&main) && defaults.matches(&p),
                Refusal::new(
                    "INVALID_POLICY",
                    "The selected worktree has different settings from the main worktree.",
                    "Compare Compose, build files and service access with the main worktree before retrying Add project.",
                )
            );
            Some(p)
        };
        let configured = family::Defaults::load(&self.root, &main.repository()?)?;
        let view = self.configure_family(main).await?;
        let primary_saved = resolve(&self.root, primary.to_str().unwrap_or_default())?;
        if configured.as_ref() != Some(&defaults) || previous(&primary) != Some(&primary_saved) {
            self.record_add(who, &primary_saved, configured.is_some(), "project")
                .await;
        }
        // The background scanner handles all other matching worktrees. The
        // requested one must be inspectable as soon as stack_add returns.
        let target = if let Some(p) = selected {
            self.enroll_member(&defaults, &p).await?;
            let member = resolve(&self.root, root.to_str().unwrap_or_default())?;
            if previous(root) != Some(&member) {
                self.record_add(who, &member, previous(root).is_some(), "worktree")
                    .await;
            }
            member
        } else {
            primary_saved
        };
        let mut result = Self::added(&target, previous(root).is_none());
        result["project_id"] = view["id"].clone();
        result["worktree_count"] = view["worktree_count"].clone();
        Ok(result)
    }

    async fn record_add(&self, who: &str, p: &Project, update: bool, kind: &str) {
        let client = match who {
            "codex" => "Codex",
            "claude" => "Claude",
            _ => "Cradle",
        };
        let action = if update { "updated" } else { "added" };
        let entry = self.entry(&mut *self.entries.lock().await, p);
        let mut s = entry.state.lock().await;
        s.event(&format!("{client} {action} this {kind}."));
        entry.record(&mut s);
    }

    fn added(p: &Project, added: bool) -> Value {
        json!({"environment_id":p.env(),"worktree":p.root,"checks":p.checks(),"added":added})
    }
}
