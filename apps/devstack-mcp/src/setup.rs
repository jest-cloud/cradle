//! Local operator actions only. Refuse conflicting registrations and compare
//! the original bytes before replacing any settings. Backups are owner-only.
use crate::project::{atomic, id, private_dir};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use toml_edit::{Array, DocumentMut, Item, Table, value};

fn codex(data: &str, exe: &str, action: &str) -> Result<(String, bool)> {
    let mut d = data.parse::<DocumentMut>()?;
    let exists = d.get("mcp_servers").and_then(|s| s.get("devstack"));
    let matches = exists.is_some_and(|item| {
        item.get("command").and_then(Item::as_str) == Some(exe)
            && item.get("args").and_then(Item::as_array).is_some_and(|a| {
                a.len() == 2
                    && a.get(0).and_then(|v| v.as_str()) == Some("--client")
                    && a.get(1).and_then(|v| v.as_str()) == Some("codex")
            })
    });
    if action == "--connection" {
        return Ok((data.to_owned(), matches));
    }
    // Extra fields still point to this bridge, so keep Disconnect available.
    // Revoke that grant without deleting the user's custom settings.
    let unedited = matches
        && exists
            .and_then(Item::as_table_like)
            .is_some_and(|table| table.len() == 2);
    if action == "--unpair" && !unedited {
        return Ok((data.to_owned(), false));
    }
    ensure!(
        exists.is_none() || unedited,
        "The devstack entry has local edits or belongs to another installation."
    );
    if action == "--pair" && matches {
        return Ok((data.to_owned(), matches));
    }
    if action == "--pair" {
        if d.get("mcp_servers").is_none() {
            d["mcp_servers"] = Item::Table(Table::new());
        }
        let mut t = Table::new();
        t["command"] = value(exe);
        let mut a = Array::new();
        a.push("--client");
        a.push("codex");
        t["args"] = value(a);
        d["mcp_servers"]
            .as_table_mut()
            .context("Unsupported inline configuration")?
            .insert("devstack", Item::Table(t));
    } else {
        d["mcp_servers"]
            .as_table_mut()
            .context("Unsupported inline configuration")?
            .remove("devstack");
    }
    Ok((d.to_string(), action == "--pair"))
}

fn claude(data: &str, exe: &str, action: &str) -> Result<(String, bool)> {
    let mut config: Value = serde_json::from_str(data)?;
    ensure!(config.is_object());
    let ours = json!({"command":exe,"args":["--client","claude"]});
    let old = config["mcpServers"].get("devstack");
    let matched = old == Some(&ours);
    if action == "--connection" {
        let points_here = old
            .is_some_and(|item| item["command"] == ours["command"] && item["args"] == ours["args"]);
        return Ok((data.to_owned(), points_here));
    }
    if action == "--unpair" && !matched {
        return Ok((data.to_owned(), false));
    }
    ensure!(
        old.is_none() || matched,
        "The devstack entry has local edits or belongs to another installation."
    );
    if action == "--pair" && matched {
        return Ok((data.to_owned(), matched));
    }
    if config.get("mcpServers").is_none() {
        config["mcpServers"] = json!({});
    }
    let servers = config["mcpServers"]
        .as_object_mut()
        .context("Expected a server map")?;
    if action == "--pair" {
        servers.insert("devstack".into(), ours);
    } else {
        servers.remove("devstack");
    }
    // Preserve all unrelated bytes, including arbitrary-precision application settings.
    let replacement = serde_json::to_string_pretty(&servers)?;
    if let Some((_, tail)) = data.split_once("\"mcpServers\"") {
        let after = tail
            .trim_start()
            .strip_prefix(':')
            .context("Expected a server object")?
            .trim_start();
        let start = data.len() - after.len();
        let mut iter = serde_json::Deserializer::from_str(after).into_iter::<Value>();
        let _ = iter.next().context("Missing server map")??;
        let changed = format!(
            "{}{}{}",
            &data[..start],
            replacement,
            &data[start + iter.byte_offset()..]
        );
        ensure!(
            serde_json::from_str::<Value>(&changed)? == config,
            "Unrelated settings changed"
        );
        return Ok((changed, action == "--pair"));
    }
    let (pre, post) = data.split_once('{').context("Expected an object")?;
    let comma = if post.trim_start().starts_with('}') {
        ""
    } else {
        ","
    };
    let changed = format!("{pre}{{\"mcpServers\":{replacement}{comma}{post}");
    ensure!(serde_json::from_str::<Value>(&changed)? == config);
    Ok((changed, action == "--pair"))
}
pub fn client(state: &Path, client: &str, action: &str) -> Result<bool> {
    let home = PathBuf::from(std::env::var_os("HOME").context("Missing user profile")?);
    let path = match client {
        "claude" => home.join("Library/Application Support/Claude/claude_desktop_config.json"),
        "codex" => home.join(".codex/config.toml"),
        _ => anyhow::bail!("Unknown desktop client"),
    };
    // Revoke first, even if the client has edited or removed its registration.
    let grant = state.join(format!("{client}.grant"));
    if action == "--unpair" {
        match fs::remove_file(&grant) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    // Check every ancestor even when the settings file already exists.
    let parent = path.parent().context("No settings directory")?;
    let mut dir = home.clone();
    for component in parent.strip_prefix(&home)?.components() {
        dir.push(component);
        if !dir.try_exists()? {
            if action != "--pair" {
                return Ok(false);
            }
            fs::create_dir(&dir)?;
        }
        ensure!(ordinary(&dir), "Unsafe client settings directory");
    }
    if path
        .symlink_metadata()
        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        if action != "--pair" {
            return Ok(false);
        }
        use std::io::Write;
        let mut staged = tempfile::NamedTempFile::new_in(parent)?;
        if client == "claude" {
            staged.write_all(b"{}\n")?;
        }
        staged.as_file().sync_all()?;
        staged.persist_noclobber(&path)?;
    }
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == unsafe { libc::geteuid() },
        "Expected a local, user-owned settings file"
    );
    let exe = std::env::current_exe()?;
    let exe = exe.to_str().context("Invalid executable path")?;
    let before = fs::read_to_string(&path)?;
    let (after, enabled) = if client == "codex" {
        codex(&before, exe, action)?
    } else {
        claude(&before, exe, action)?
    };
    if before != after {
        let backup = state.join("backups");
        private_dir(&backup)?;
        atomic(&backup.join(id(client)), before.as_bytes())?;
        ensure!(
            fs::read_to_string(&path)? == before,
            "Settings changed during pairing. Retry."
        );
        atomic(&path, after.as_bytes())?;
        ensure!(
            fs::read_to_string(&path)? == after,
            "The client updated its settings. Retry."
        );
    }
    // A rejected merge or failed settings write must never authorize the client.
    if action == "--pair" && crate::grant(state, client).is_err() {
        atomic(&grant, id("grant").as_bytes())?;
    }
    Ok(enabled && crate::grant(state, client).is_ok())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn merge_preserves_existing_clients() {
        let before =
            "{\"test\":123456789012345678901, \"mcpServers\": {\"keep\":{\"command\":\"xyz\"}}}";
        let after = claude(before, "/tmp/tool", "--pair").unwrap().0;
        assert!(after.contains("123456789012345678901"));
        assert!(claude(&after, "/other", "--pair").is_err());
        let undo = claude(&after, "/tmp/tool", "--unpair").unwrap().0;
        assert_eq!(
            serde_json::from_str::<Value>(&undo).unwrap(),
            serde_json::from_str::<Value>(before).unwrap()
        );
        let c = "# retained\n[mcp_servers.example]\ncommand='keep'\n";
        let new = codex(c, "/tmp/my file", "--pair").unwrap().0;
        assert!(new.contains(c));
        assert!(codex(&new, "/tmp/my file", "--connection").unwrap().1);
        assert!(codex(&new, "/other", "--pair").is_err());
    }
}

// Installation is a separate desktop decision. A receipt outside the skill
// folder tracks each file so edited files and unrelated entries survive removal.
type Files = std::collections::BTreeMap<String, String>;
fn content(client: &str) -> Result<Vec<(&'static str, &'static str)>> {
    Ok(match client {
        "codex" => vec![
            (
                "devstack-onboard/SKILL.md",
                include_str!("../../../skills/codex/devstack-onboard/SKILL.md"),
            ),
            (
                "devstack-onboard/agents/openai.yaml",
                include_str!("../../../skills/codex/devstack-onboard/agents/openai.yaml"),
            ),
            (
                "devstack-worktree/SKILL.md",
                include_str!("../../../skills/codex/devstack-worktree/SKILL.md"),
            ),
            (
                "devstack-worktree/agents/openai.yaml",
                include_str!("../../../skills/codex/devstack-worktree/agents/openai.yaml"),
            ),
        ],
        "claude" => vec![
            (
                "devstack-onboard/SKILL.md",
                include_str!("../../../skills/claude/devstack-onboard/SKILL.md"),
            ),
            (
                "devstack-worktree/SKILL.md",
                include_str!("../../../skills/claude/devstack-worktree/SKILL.md"),
            ),
        ],
        _ => anyhow::bail!("Unknown client"),
    })
}
fn ordinary(dir: &Path) -> bool {
    dir.symlink_metadata()
        .is_ok_and(|m| m.is_dir() && m.uid() == unsafe { libc::geteuid() })
}
pub fn skills(home: &Path, state: &Path, client: &str, install: bool) -> Result<usize> {
    use crate::project::hash;
    let contents = content(client)?;
    let receipt = state.join(format!("skills-{client}.json"));
    let root = home.join(if client == "codex" {
        ".agents"
    } else {
        ".claude"
    });
    let base = root.join("skills");
    if !install && !receipt.exists() {
        return Ok(0);
    }
    for dir in [&root, &base] {
        if install && !dir.try_exists()? {
            fs::create_dir(dir)?;
        }
        ensure!(ordinary(dir), "Unsafe skill folder");
    }
    let mut owned: Files = if receipt.is_file() {
        serde_json::from_slice(&fs::read(&receipt)?)?
    } else {
        Files::new()
    };
    let mut changed = 0;
    for folder in ["devstack-onboard", "devstack-worktree"] {
        let path = base.join(folder);
        if install && path.symlink_metadata().is_ok() {
            ensure!(
                ordinary(&path) && owned.keys().any(|k| k.starts_with(folder)),
                "Existing skill folder belongs to the user. No files overwritten."
            );
        }
    }
    for (rel, data) in contents {
        let file = base.join(rel);
        let folder = base.join(rel.split('/').next().unwrap());
        let parent = file.parent().unwrap();
        if install {
            for dir in [folder.as_path(), parent] {
                if !dir.try_exists()? {
                    fs::create_dir(dir)?;
                }
                ensure!(ordinary(dir), "Unsafe skill path");
            }
            if let Some(digest) = owned.get(rel) {
                ensure!(
                    file.symlink_metadata()?.is_file() && hash(fs::read(&file)?) == *digest,
                    "A managed skill has local edits. Preserving it."
                );
                if hash(data) == *digest {
                    continue;
                }
                atomic(&file, data.as_bytes())?;
            } else {
                use std::io::Write;
                let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
                tmp.write_all(data.as_bytes())?;
                tmp.persist_noclobber(&file)?;
            }
            owned.insert(rel.into(), hash(data));
            atomic(&receipt, &serde_json::to_vec(&owned)?)?;
            changed += 1;
        } else if ordinary(&folder)
            && ordinary(parent)
            && file.symlink_metadata().is_ok_and(|m| m.is_file())
            && owned.get(rel) == Some(&hash(fs::read(&file)?))
        {
            fs::remove_file(&file)?;
            let _ = fs::remove_dir(parent);
            let _ = fs::remove_dir(&folder);
            changed += 1;
        }
    }
    if !install {
        fs::remove_file(receipt)?;
    }
    Ok(changed)
}

#[cfg(test)]
mod skill_tests {
    use super::*;
    #[test]
    fn disconnect_preserves_local_skills_and_edits() {
        let home = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let manage = |client: &str, add| skills(home.path(), state.path(), client, add);
        assert_eq!(manage("codex", true).unwrap(), 4);
        assert_eq!(manage("codex", true).unwrap(), 0);
        let edited = home
            .path()
            .join(".agents/skills/devstack-worktree/SKILL.md");
        fs::write(&edited, "local edits").unwrap();
        assert_eq!(manage("codex", false).unwrap(), 3);
        assert_eq!(fs::read_to_string(&edited).unwrap(), "local edits");
        assert!(manage("codex", true).is_err());
        assert_eq!(manage("claude", true).unwrap(), 2);
        assert_eq!(manage("claude", false).unwrap(), 2);
    }
}
