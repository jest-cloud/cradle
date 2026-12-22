//! Map service ownership inside one private engine. A name alone is never
//! enough to authorize a control, including on a shared service.
use super::Container;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::BTreeMap;

type Placement = BTreeMap<String, (String, String)>;

fn web_label(project: &Value) -> &'static str {
    if project["tanstack"] == true {
        "TanStack Start"
    } else {
        "Next.js"
    }
}

/// Expected names for display when sleep has removed the containers.
/// Only match_services can establish ownership of an observed container.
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
    } else if project["compose"].is_null() {
        services.insert(id.into(), (id.into(), web_label(project).into()));
    }
    services
}

pub fn match_services(projects: &[Value], containers: &[Container]) -> Result<Placement> {
    let mut result = Placement::new();
    let mut add = |owner: &str, label: &str, name: Option<String>, network: &str| -> Result<()> {
        let mut found = containers.iter().filter(|c| {
            c.state == "running"
                && c.attached(network)
                && match &name {
                    Some(expected) => c
                        .names
                        .iter()
                        .any(|n| n.strip_prefix('/') == Some(expected.as_str())),
                    None => c
                        .labels
                        .get("cradle.environment")
                        .is_some_and(|v| v == owner),
                }
        });
        let id = found.next().context("Service unavailable")?.id.clone();
        ensure!(
            found.next().is_none()
                && result
                    .insert(id, (owner.to_owned(), label.to_owned()))
                    .is_none(),
            "Ambiguous placement"
        );
        Ok(())
    };
    let mut seen = std::collections::BTreeSet::new();
    for p in projects {
        match p["state"].as_str() {
            Some("stopped" | "sleeping") => continue,
            Some("ready") => {}
            _ => anyhow::bail!("Project state unsettled"),
        }
        let id = p["id"].as_str().context("Missing project ID")?;
        if let Some(rows) = p["instances"].as_array() {
            for row in rows {
                let key = row["key"].as_str().context("Missing placement")?;
                let count = containers
                    .iter()
                    .filter(|c| {
                        c.state == "running"
                            && c.attached(id)
                            && c.labels.get("cradle.placement").is_some_and(|v| v == key)
                            && c.names.iter().any(|n| n.strip_prefix('/') == Some(key))
                    })
                    .count();
                ensure!(count == 1, "Ambiguous Compose placement");
                if seen.insert(key) {
                    let owner = if row["scope"] == "worktree" {
                        id
                    } else {
                        "shared"
                    };
                    add(
                        owner,
                        row["name"].as_str().context("Missing service")?,
                        Some(key.to_string()),
                        id,
                    )?;
                }
            }
        } else {
            add(id, web_label(p), None, id)?;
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
            {"key":"mongo","name":"MongoDB","scope":"project"},
            {"key":"pdf","name":"PDF","scope":"machine"},
            {"key":format!("{id}-web"),"name":"Web","scope":"worktree"},
            {"key":format!("{id}-redis"),"name":"Redis","scope":"worktree"}
        ]})
    }
    fn inventory() -> Vec<Container> {
        let mut all = Vec::from(["mongo", "pdf"].map(|name| container(name, &["a", "b"])));
        for id in ["a", "b"] {
            all.extend(["web", "redis"].map(|s| container(&format!("{id}-{s}"), &[id])));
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
        projects[0]["state"] = json!("sleeping");
        assert!(match_services(&projects, &all).unwrap().is_empty());
    }
    #[test]
    fn no_partial_or_ambiguous_totals() {
        let projects = [project("a")];
        let mut all = inventory();
        all.push(container("mongo", &["a"]));
        assert!(match_services(&projects, &all).is_err());
        all.pop();
        all[0] = container("mongo", &["unrelated"]);
        assert!(match_services(&projects, &all).is_err());
        all.remove(0);
        assert!(match_services(&projects, &all).is_err());
    }
    #[test]
    fn standalone_requires_matching_label_and_network() {
        let projects = [json!({"id":"a","state":"ready"})];
        let mut all = [container("random", &["a"]), container("other", &["b"])];
        all[1]
            .labels
            .insert("cradle.environment".into(), "a".into());
        assert!(match_services(&projects, &all).is_err());
        all[0]
            .labels
            .insert("cradle.environment".into(), "a".into());
        assert_eq!(match_services(&projects, &all).unwrap().len(), 1);
    }
}
