//! Desktop-only operations. The view can echo an opaque selection, never a
//! path, service name, engine ID, Docker command or arbitrary endpoint.
pub(super) use cradle_engine::usage::parse_selection as parse;
use cradle_engine::{
    docker::Operation,
    usage::{Container, selection_key},
};
use serde_json::Value;
use std::path::Path;

// The HTTP entry point owns a dynamically allocated port in the manager.
// Replacing that port behind its back would strand the entire environment.
pub(super) fn ticket(p: &Value, name: &str, c: &Container) -> Option<String> {
    let id = p["id"].as_str()?;
    let key = format!("{id}-{name}");
    if p["state"] != "ready"
        || p["missing"] == true
        || p["service"].as_str()?.rsplit('.').next()? == name
        || !p["instances"]
            .as_array()?
            .iter()
            .any(|r| r["scope"] == "worktree" && r["name"] == name && r["key"] == key)
        || !p["compose"]
            .as_array()?
            .iter()
            .any(|r| r["service"] == name && r["once"] != true)
    {
        return None;
    }
    selection_key(id, name, c)
}

pub(super) async fn apply(
    bridge: &Path,
    id: &str,
    verb: &str,
    op: Operation,
) -> anyhow::Result<&'static str> {
    super::call_at(
        bridge,
        &["--containers", id, verb, "--confirmed-in-desktop"],
    )
    .await?;
    Ok(match op {
        Operation::Start => "Started the selected containers.",
        Operation::Stop => {
            "Stopped the selection. Start it again from All. A fresh environment start restores the full stack."
        }
        Operation::Restart => "Restarted the selected containers.",
        Operation::Pause => "Paused the selection. Paused containers still use memory.",
        Operation::Resume => "Resumed the selected containers.",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_private_compose_services_get_controls() {
        let p = json!({"id":"app","state":"ready","service":"store.web",
            "instances":[{"key":"app-worker","name":"worker","scope":"worktree"}],
            "compose":[{"service":"worker","once":false}]});
        let mut c:Container=serde_json::from_value(json!({"Id":"a".repeat(64),"Names":["/app-worker"],
            "Labels":{"cradle.placement":"app-worker"},"State":"running","NetworkSettings":{"Networks":{"app":{}}}})).unwrap();
        let running = ticket(&p, "worker", &c).unwrap();
        assert!(parse(&format!("unitstop~{running}")).is_some());
        for bad in [
            "unitkill",
            "unitstart~",
            "unitstop~../path",
            &format!("unitstop~{running}~{running}"),
        ] {
            assert!(parse(bad).is_none());
        }
        c.state = "exited".into();
        assert_ne!(ticket(&p, "worker", &c).unwrap(), running);
        for (path, value) in [
            ("/service", json!("store.worker")),
            ("/instances/0/scope", json!("project")),
            ("/state", json!("sleeping")),
            ("/compose/0/once", json!(true)),
        ] {
            let mut other = p.clone();
            *other.pointer_mut(path).unwrap() = value;
            assert!(ticket(&other, "worker", &c).is_none());
        }
        c.labels.clear();
        assert!(ticket(&p, "worker", &c).is_none());
    }
}
