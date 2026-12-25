//! The webview selects a Git row by opaque key. Resolve it again against
//! the selected manager's current registrations before reviewing or repairing.
use super::*;
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    os::unix::fs::MetadataExt,
};

pub(super) fn action(cmd: &str) -> Option<(&str, &str)> {
    let (verb, key) = cmd.split_once('-')?;
    (matches!(
        verb,
        "launch" | "editenv" | "revealenv" | "configure" | "reveal" | "repairproject"
    ) && key.len() == 16
        && key.bytes().all(|b| b.is_ascii_hexdigit()))
    .then_some((verb, key))
}

fn key(main: &str, row: &Value) -> Option<String> {
    let path = Path::new(row["root"].as_str()?);
    if !path.is_absolute() || path.canonicalize().ok()? != path {
        return None;
    }
    let git = path.join(".git").symlink_metadata().ok()?;
    if !git.is_dir() && !git.is_file() {
        return None;
    }
    let mut hash = DefaultHasher::new();
    (main, path, row["branch"].as_str()?, git.dev(), git.ino()).hash(&mut hash);
    Some(format!("{:016x}", hash.finish()))
}

pub(super) fn annotate(dashboard: &mut Value) {
    let build = dashboard["primary"]["root"].clone();
    for group in dashboard["repositories"]
        .as_array_mut()
        .into_iter()
        .flatten()
    {
        let Some(main) = group[0]["root"].as_str().map(str::to_owned) else {
            continue;
        };
        if main == build {
            continue;
        }
        for row in group.as_array_mut().into_iter().flatten() {
            if let Some(id) = key(&main, row) {
                row["setup"] = json!(id);
            }
        }
    }
}

fn resolve(data: &Value, verb: &str, ticket: &str) -> Result<(String, String, String)> {
    for group in data["repositories"].as_array().into_iter().flatten() {
        let main = group[0]["root"].as_str().context("Missing main worktree")?;
        for (index, row) in group.as_array().into_iter().flatten().enumerate() {
            if key(main, row).as_deref() == Some(ticket) {
                ensure!(
                    matches!(verb, "launch" | "editenv" | "revealenv") || index == 0,
                    "Choose the project again."
                );
                return Ok((
                    main.to_owned(),
                    row["root"].as_str().unwrap().into(),
                    row["branch"].as_str().unwrap().into(),
                ));
            }
        }
    }
    anyhow::bail!("The worktree changed. Refresh Worktrees.")
}

pub(super) async fn select_row(
    manager: &Path,
    verb: &str,
    ticket: &str,
) -> Result<(String, String, Value)> {
    let mut data = call_at(manager, &["--list"]).await?["data"].take();
    ensure!(
        data["update_required"] != true,
        "Update this manager first."
    );
    worktrees::repositories(&mut data).await;
    let (main, path, branch) = resolve(&data, verb, ticket)?;
    let source = call_at(manager, &["--setup-source", &path]).await?;
    ensure!(
        source["main"] == main,
        "This worktree changed projects. Refresh Worktrees."
    );
    if verb == "reveal" || (verb == "revealenv" && source["local"] != true) {
        let dir = Path::new(
            source["folder"]
                .as_str()
                .context("Missing configuration folder")?,
        );
        ensure!(dir.is_absolute() && dir.is_dir() && dir.canonicalize()? == dir);
        ensure!(
            Command::new("/usr/bin/open")
                .arg("-a")
                .arg("Finder")
                .arg(dir)
                .status()
                .await?
                .success(),
            "Could not open the configuration folder."
        );
    }
    Ok((path, branch, source))
}

// Names and the original placement are from the native review, never from
// the webview. A changed preference is scoped to this worktree by the manager.
pub(super) fn placements(project: &Value, action: &str) -> Result<String> {
    let options = project["service_settings"]["options"]
        .as_array()
        .context("Reopen Configure environment.")?;
    let selected = action.split('~').skip(1).collect::<Vec<_>>();
    ensure!(
        selected.len() == options.len(),
        "Choose a setting for each service."
    );
    let mut changes = json!({});
    for (option, mode) in options.iter().zip(selected) {
        ensure!(
            matches!(mode, "inherit" | "private" | "configured"),
            "Invalid service setting."
        );
        if option["worktree"] != mode {
            changes[option["service"].as_str().context("Missing service name")?] = json!(mode);
        }
    }
    Ok(changes.to_string())
}

pub(super) async fn repair(manager: &Path, path: &str) -> Result<String> {
    let reply = call_at(manager, &["--repair-project", path]).await?;
    let data = &reply["data"];
    let restored = data["restored"].as_u64().context("Refresh Worktrees.")?;
    let blocked = data["blocked"]
        .as_array()
        .context("Refresh Worktrees.")?
        .len();
    let skipped = data["skipped"].as_u64().context("Refresh Worktrees.")?;
    Ok(if blocked > 0 {
        format!("Repaired {restored} environments. Cradle couldn’t restore {blocked}.")
    } else if skipped > 0 {
        format!(
            "Repaired {restored} environments. Left {skipped} incompatible or unavailable worktrees unchanged."
        )
    } else {
        "Project repaired.".into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preferences_use_only_the_reviewed_worktree_services() {
        let review = json!({"service_settings":{"options":[
            {"service":"db","worktree":"inherit"},{"service":"cache","worktree":"private"}
        ]}});
        assert_eq!(
            placements(&review, "approve~private~private").unwrap(),
            r#"{"db":"private"}"#
        );
        assert_eq!(
            placements(&review, "approve~inherit~inherit").unwrap(),
            r#"{"cache":"inherit"}"#
        );
        assert!(placements(&review, "approve~inherit").is_err());
        assert!(placements(&review, "approve~offer~inherit").is_err());
    }

    #[test]
    fn tickets_require_a_current_worktree_in_the_same_project() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().canonicalize().unwrap();
        let peer = main.join("peer");
        std::fs::create_dir_all(main.join(".git")).unwrap();
        std::fs::create_dir_all(peer.join(".git")).unwrap();
        let mut data = json!({"projects":[{"root":main}],"repositories":[[
            {"root":main,"branch":"main"},{"root":peer,"branch":"item"}
        ]]});
        annotate(&mut data);
        let ticket = data["repositories"][0][1]["setup"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(action(&format!("launch-{ticket}")).is_some());
        assert!(action("configure-../../path").is_none());
        assert!(resolve(&data, "launch", &ticket).is_ok());
        assert!(resolve(&data, "repairproject", &ticket).is_err());
        data["repositories"][0][1]["branch"] = json!("other");
        assert!(resolve(&data, "launch", &ticket).is_err());
        data["repositories"][0][1]["branch"] = json!("item");
        std::fs::rename(peer.join(".git"), peer.join("old")).unwrap();
        std::fs::create_dir(peer.join(".git")).unwrap();
        assert!(resolve(&data, "launch", &ticket).is_err());
    }
}
