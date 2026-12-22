//! Agents add the checkout they work in. This runs the same discovery and
//! enrollment as the desktop. Linked services, HTTPS trust and new machine-wide sharing still need a desktop decision.
use super::*;
use crate::project::{checkout_root, repository};
use std::{
    fmt,
    path::{Path, PathBuf},
};

const TURNED_OFF: &str = "Ask the user to choose Add checkout in Cradle → Projects, or to turn on Agents can add checkouts under Settings there.";
const DESKTOP: &str = "Ask the user to choose Add checkout in Cradle → Projects and review it.";
const PASS_APP: &str = "Call stack_add again with app set to the app's directory, relative to worktree. It needs its own package-lock.json, or one at the Git root of an npm workspace.";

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
    let next = if agents_can_add(root) && p.linkless() && !p.live_reload() {
        "For a read-only review, report the change and stop. Otherwise call stack_add with this worktree to update it, then plan again."
    } else {
        DESKTOP
    };
    failure(
        "APPROVAL_REQUIRED",
        "This checkout's branch, app settings or dependencies changed since it was added.",
        next,
    )
}

fn label(app: &Path) -> String {
    if app.as_os_str().is_empty() {
        ".".into()
    } else {
        app.display().to_string()
    }
}
fn unsupported(folder: &str, err: &anyhow::Error) -> Refusal {
    let reason = if err.is::<std::io::Error>() {
        "Cradle found no supported app there.".to_owned()
    } else {
        err.to_string().chars().take(300).collect()
    };
    Refusal::new(
        "INVALID_POLICY",
        format!("Couldn't add {folder}. {reason}"),
        PASS_APP,
    )
}

// An explicit choice comes first, then the app this checkout already uses,
// then the Git root, then the app of another checkout of the repository.
fn select(
    path: &Path,
    root: &Path,
    app: Option<&str>,
    existing: Option<&Project>,
    siblings: &[Project],
) -> Result<Project> {
    if let Some(app) = app {
        return Project::discover(&path.join(app)).map_err(|err| unsupported(app, &err).into());
    }
    if path != root
        && let Ok(p) = Project::discover(path)
    {
        return Ok(p);
    }
    if let Some(old) = existing {
        return Project::discover(&root.join(&old.app))
            .map_err(|err| unsupported(&label(&old.app), &err).into());
    }
    let err = match Project::discover(root) {
        Ok(p) => return Ok(p),
        Err(err) => err,
    };
    let mut apps = siblings.iter().map(|p| &p.app).collect::<Vec<_>>();
    apps.sort();
    apps.dedup();
    match apps[..] {
        [] => Err(unsupported("the Git root", &err).into()),
        [app] => {
            Project::discover(&root.join(app)).map_err(|err| unsupported(&label(app), &err).into())
        }
        _ => Err(Refusal::new(
            "INVALID_POLICY",
            format!(
                "Other checkouts of this repository use several apps: {}.",
                apps.iter()
                    .map(|app| label(app))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            PASS_APP,
        )
        .into()),
    }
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
        match self.add_checkout(who, path, a["app"].as_str()).await {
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

    async fn add_checkout(&self, who: &str, path: &Path, app: Option<&str>) -> Result<Value> {
        let not_git = |_| {
            Refusal::new(
                "AMBIGUOUS_ROOT",
                "That path isn't inside a local Git checkout.",
                "Call stack_add with the absolute path of the checkout you are working in.",
            )
        };
        let root = checkout_root(path).map_err(not_git)?;
        if let Some(app) = app {
            let target = path.join(app);
            ensure!(
                target
                    .canonicalize()
                    .is_ok_and(|real| real == target && real.starts_with(&root)),
                Refusal::new(
                    "AMBIGUOUS_ROOT",
                    "Select the app by its real directory inside this checkout.",
                    PASS_APP
                )
            );
        }
        let repo = repository(&root)?;
        let siblings = registered(&self.root)?
            .into_iter()
            .filter(|p| p.present() && p.repository().is_ok_and(|id| id == repo))
            .collect::<Vec<_>>();
        let existing = siblings.iter().find(|p| p.root == root);
        let p = select(path, &root, app, existing, &siblings)?;
        // A symlink or nested repository can lead to another checkout.
        ensure!(
            p.root == root,
            Refusal::new(
                "AMBIGUOUS_ROOT",
                "That app belongs to a different Git checkout.",
                "Call stack_add with the checkout that contains the app.",
            )
        );
        if let Some(old) = existing.filter(|old| !old.linkless()) {
            ensure!(
                p.app == old.app && old.verify().is_ok(),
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
                Some(old) if old.app != saved.app => format!(
                    "{client} changed the app from {} to {}.",
                    label(&old.app),
                    label(&saved.app)
                ),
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
        json!({"environment_id":p.env(),"worktree":p.root,"app":label(&p.app),"checks":p.checks(),"added":added})
    }
}
