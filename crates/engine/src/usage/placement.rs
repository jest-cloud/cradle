//! Map service ownership inside one private engine. A name alone is never
//! enough to authorize a control, including on a shared service.
use super::Container;
use crate::docker::Operation;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    hash::{DefaultHasher, Hash, Hasher},
};

// Bind a selection to a specific container incarnation and state. The
// manager always reauthorizes it against its current private bindings.
pub fn selection_key(id: &str, name: &str, c: &Container) -> Option<String> {
    if !c.exclusive_to(id)
        || !matches(c, id, &format!("{id}-{name}"))
        || !matches!(c.state.as_str(), "running" | "exited" | "paused")
    {
        return None;
    }
    let mut h = DefaultHasher::new();
    (id, name, &c.id, &c.state).hash(&mut h);
    Some(format!("{:016x}", h.finish()))
}

pub fn parse_selection(verb: &str) -> Option<(Operation, BTreeSet<&str>)> {
    let mut parts = verb.strip_prefix("unit")?.split('~');
    let op = match parts.next()? {
        "start" => Operation::Start,
        "stop" => Operation::Stop,
        "restart" => Operation::Restart,
        "pause" => Operation::Pause,
        "resume" => Operation::Resume,
        _ => return None,
    };
    let mut keys = BTreeSet::new();
    for part in parts {
        if part.len() != 16 || !part.bytes().all(|b| b.is_ascii_hexdigit()) || !keys.insert(part) {
            return None;
        }
    }
    (1..=128).contains(&keys.len()).then_some((op, keys))
}

type Placement = BTreeMap<String, (String, String)>;

/// Expected names for display when sleep has removed the containers.
/// Always verify labels and network membership against observed containers.
pub fn configured_services(project: &Value) -> Placement {
    let mut services = Placement::new();
    let Some(id) = project["id"].as_str() else {
        return services;
    };
    if let Some(rows) = project["instances"].as_array() {
        for row in rows {
            if let (Some(key), Some(name)) = (row["key"].as_str(), row["name"].as_str()) {
                let owner = if row["scope"] == "worktree" {
                    id
                } else {
                    "shared"
                };
                services.insert(key.into(), (owner.into(), name.into()));
            }
        }
    }
    services
}

fn matches(c: &Container, id: &str, key: &str) -> bool {
    c.attached(id)
        && c.labels.get("cradle.placement").is_some_and(|v| v == key)
        && c.names.iter().any(|n| n.strip_prefix('/') == Some(key))
}

/// Attribute each observed placement independently for the desktop. Stopping
/// one service must not make its neighbors disappear from the project filter.
/// Admission and resource accounting still require a complete running set.
pub fn visible_services(projects: &[Value], containers: &[Container]) -> Placement {
    let mut placements: BTreeMap<String, Option<(String, String)>> = BTreeMap::new();
    for p in projects
        .iter()
        .filter(|p| p["state"] == "ready" && p["missing"] != true)
    {
        let Some(id) = p["id"].as_str() else { continue };
        for (key, owner) in configured_services(p) {
            let mut found = containers.iter().filter(|c| matches(c, id, &key));
            let Some(c) = found.next() else { continue };
            if found.next().is_some() {
                continue;
            }
            placements
                .entry(c.id.clone())
                .and_modify(|existing| {
                    if existing.as_ref() != Some(&owner) {
                        *existing = None;
                    }
                })
                .or_insert(Some(owner));
        }
    }
    placements
        .into_iter()
        .filter_map(|(k, v)| Some((k, v?)))
        .collect()
}

pub fn match_services(projects: &[Value], containers: &[Container]) -> Result<Placement> {
    let mut result = Placement::new();
    let mut seen = std::collections::BTreeSet::new();
    for p in projects {
        match p["state"].as_str() {
            // A failed start leaves nothing of its own to match.
            Some("stopped" | "sleeping" | "failed") => continue,
            Some("ready") => {}
            _ => anyhow::bail!("Project state unsettled"),
        }
        let id = p["id"].as_str().context("Missing project ID")?;
        let rows = p["instances"].as_array().context("Missing placements")?;
        for row in rows {
            let key = row["key"].as_str().context("Missing placement")?;
            let mut found = containers
                .iter()
                .filter(|c| c.state == "running" && matches(c, id, key));
            let container = found.next().context("Service unavailable")?.id.clone();
            ensure!(found.next().is_none(), "Ambiguous Compose placement");
            if seen.insert(key) {
                let owner = if row["scope"] == "worktree" {
                    id
                } else {
                    "shared"
                };
                let name = row["name"].as_str().context("Missing service")?;
                ensure!(
                    result
                        .insert(container, (owner.into(), name.into()))
                        .is_none(),
                    "Ambiguous placement"
                );
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn container(name: &str, networks: &[&str]) -> Container {
        let networks: Value = networks
            .iter()
            .map(|n| (n.to_string(), json!({})))
            .collect();
        serde_json::from_value(
            json!({"Id":name,"Names":[format!("/{name}")],"State":"running",
          "NetworkSettings":{"Networks":networks},"Labels":{"cradle.placement":name}}),
        )
        .unwrap()
    }
    fn project(id: &str) -> Value {
        json!({"id":id,"state":"ready","instances":[
            {"key":"db","name":"Database","scope":"project"},
            {"key":"pdf","name":"PDF","scope":"machine"},
            {"key":format!("{id}-web"),"name":"Web","scope":"worktree"},
            {"key":format!("{id}-cache"),"name":"Cache","scope":"worktree"}
        ]})
    }
    fn inventory() -> Vec<Container> {
        let mut all = Vec::from(["db", "pdf"].map(|name| container(name, &["a", "b"])));
        for id in ["a", "b"] {
            all.extend(["web", "cache"].map(|s| container(&format!("{id}-{s}"), &[id])));
        }
        all.push(container("unrelated", &["a"]));
        all
    }
    #[test]
    fn shared_once_and_only_for_ready_worktrees() {
        let mut projects = ["a", "b"].map(project);
        let all = inventory();
        let two = match_services(&projects, &all).unwrap();
        assert_eq!(two.len(), 6);
        assert_eq!(
            two.values().filter(|(owner, _)| owner == "shared").count(),
            2
        );
        assert!(!two.contains_key("unrelated"));
        projects[1]["state"] = json!("sleeping");
        assert_eq!(match_services(&projects, &all).unwrap().len(), 4);
        projects[1]["state"] = json!("failed");
        assert_eq!(match_services(&projects, &all).unwrap().len(), 4);
        projects[0]["state"] = json!("sleeping");
        assert!(match_services(&projects, &all).unwrap().is_empty());
    }
    #[test]
    fn no_partial_or_ambiguous_totals() {
        let projects = [project("a")];
        let mut all = inventory();
        all.push(container("db", &["a"]));
        assert!(match_services(&projects, &all).is_err());
        all.pop();
        all[0] = container("db", &["unrelated"]);
        assert!(match_services(&projects, &all).is_err());
        all.remove(0);
        assert!(match_services(&projects, &all).is_err());
    }
}
