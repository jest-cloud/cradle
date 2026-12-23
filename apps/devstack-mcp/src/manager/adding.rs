//! Agents add the checkout they work in. This runs the same discovery and
//! enrollment as the desktop. Linked services, HTTPS trust and new machine-wide sharing still need a desktop decision.
use super::*;
use crate::project::{checkout_root, repository};
use std::{
    fmt,
    path::{Path, PathBuf},
};

const TURNED_OFF: &str = "Ask the user to choose Add checkout in Cradle → Projects, or to turn on Agents can manage projects under Settings there.";
const DESKTOP: &str = "Ask the user to choose Add checkout in Cradle → Projects and review it.";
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
        "For a read-only review, report the missing registration and stop. Otherwise call stack_add with this worktree, then use the Git root it returns."
    } else {
        TURNED_OFF
    };
    failure("UNREGISTERED", "Cradle doesn't have this checkout.", next)
}
pub(super) fn changed(root: &Path, p: &Project) -> Value {
    let next = if agents_can_add(root)
        && p.linkless()
        && !p.live_reload()
        && !p.compose.uses_existing()
    {
        "For a read-only review, report the change and stop. Otherwise call stack_add with this worktree to update it, then plan again."
    } else {
        DESKTOP
    };
    failure(
        "APPROVAL_REQUIRED",
        "This checkout's branch, Compose file or build files changed since it was added.",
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
        // Enrollment fails rather than waits when another is in progress.
        let _changes = self.changes.lock().await;
        if !agents_can_add(&self.root) {
            return failure(
                "ACCESS_DENIED",
                "Adding checkouts from agents is turned off.",
                TURNED_OFF,
            );
        }
        let path = Path::new(a["worktree"].as_str().unwrap_or(""));
        match self.add_checkout(who, path).await {
            Ok(view) => ok(view),
            Err(err) => {
                if let Some(r) = err.downcast_ref::<Refusal>() {
                    return failure(r.code, &r.text, r.next);
                }
                eprintln!("Could not add a checkout: {err:#}");
                if !matches!(crate::authority::status(&self.root), "existing" | "owned") {
                    return failure(
                        "HTTPS_TRUST_REQUIRED",
                        "Local HTTPS isn't set up, so Cradle can't create this environment's address.",
                        "Ask the user to choose Set up HTTPS in Cradle → Projects → Settings, then call stack_add again.",
                    );
                }
                failure(
                    "INTERNAL",
                    "Cradle couldn't add this checkout.",
                    "Check that its files aren't changing and call stack_add once more. If it fails again, ask the user to add it in Cradle → Projects.",
                )
            }
        }
    }

    async fn add_checkout(&self, who: &str, path: &Path) -> Result<Value> {
        let not_git = |_| {
            Refusal::new(
                "AMBIGUOUS_ROOT",
                "That path isn't inside a local Git checkout.",
                "Call stack_add with the absolute path of the checkout you are working in.",
            )
        };
        let root = checkout_root(path).map_err(not_git)?;
        let repo = repository(&root)?;
        let siblings = registered(&self.root)?
            .into_iter()
            .filter(|p| p.present() && p.repository().is_ok_and(|id| id == repo))
            .collect::<Vec<_>>();
        let existing = siblings.iter().find(|p| p.root == root);
        let p = Project::discover(&root).map_err(|err| unsupported(&err))?;
        if p.compose.uses_existing() || existing.is_some_and(|old| old.compose.uses_existing()) {
            let old = existing.filter(|old| old.verify().is_ok()).ok_or_else(|| Refusal::new(
                "APPROVAL_REQUIRED",
                "Using an existing provider from another project requires desktop review for this checkout.",
                DESKTOP,
            ))?;
            return Ok(Self::added(old, false));
        }
        if let Some(old) = existing.filter(|old| !old.linkless()) {
            ensure!(
                old.verify().is_ok(),
                Refusal::new(
                    "APPROVAL_REQUIRED",
                    "This checkout uses a service linked from another checkout, and one of them changed.",
                    "Ask the user to review the link in Cradle → Projects → Environments.",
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
                    "Live reload and changes to its approved build or policy require a checkout review.",
                    DESKTOP,
                )
            );
        }
        ensure!(
            !(p.shares_machine() || p.shares_data())
                || siblings.iter().any(|approved| p.same_policy(approved)),
            Refusal::new(
                "APPROVAL_REQUIRED",
                "This Compose setup shares a service with other checkouts, and no checkout of this repository has the same setup approved.",
                DESKTOP,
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
                "This project gives its services settings from files that can hold secrets, and nobody has approved that for this repository.",
                DESKTOP,
            )
        );
        self.enroll(p.clone()).await?;
        let saved = resolve(&self.root, root.to_str().unwrap_or_default())?;
        if existing != Some(&saved) {
            let client = match who {
                "codex" => "Codex",
                "claude" => "Claude",
                _ => "Cradle",
            };
            let summary = match existing {
                None => format!("{client} added this checkout."),
                Some(_) => format!("{client} updated this checkout after it changed."),
            };
            let entry = self.entry(&mut *self.entries.lock().await, &saved);
            let mut s = entry.state.lock().await;
            s.event(&summary);
            entry.record(&mut s);
        }
        Ok(Self::added(&saved, existing.is_none()))
    }

    fn added(p: &Project, added: bool) -> Value {
        json!({"environment_id":p.env(),"worktree":p.root,"checks":p.checks(),"added":added})
    }
}
