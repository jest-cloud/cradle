//! Read-only inventory from the same private engine as the selected manager.
//! The dashboard never sends container IDs or engine commands back to Rust.
use anyhow::Result;
use cradle_engine::usage::{
    Container, Meter, configured_services, lighter_footprint, match_services,
};
use futures_util::StreamExt;
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::time::timeout;

fn rows(
    projects: &[Value],
    before: &[Container],
    after: &[Container],
    memory: &BTreeMap<String, u64>,
    disk: &BTreeMap<String, u64>,
) -> Vec<Value> {
    // Attribute only a complete, stable placement. Still list every
    // container if a service is starting or a placement cannot be verified.
    let ready: Vec<_> = projects
        .iter()
        .filter(|p| p["state"] == "ready")
        .cloned()
        .collect();
    let slots = match_services(&ready, before)
        .ok()
        .filter(|slots| match_services(&ready, after).as_ref().ok() == Some(slots))
        .unwrap_or_default();
    after
        .iter()
        .map(|c| {
            let container = c
                .names
                .first()
                .map(|n| n.trim_start_matches('/'))
                .unwrap_or("Unnamed");
            let service = slots.get(&c.id);
            json!({
                "container":container, "name":service.map(|s| &s.1), "owner":service.map(|s| &s.0),
                "state":c.state, "bytes":memory.get(&c.id).filter(|_| c.state == "running"),
                "disk":disk.get(&c.id)
            })
        })
        .collect()
}

// Sleep removes containers and can shut down the whole VM. Include the
// configured service without inventing a container or reusing past readings.
fn include_inactive(projects: &[Value], services: &mut Vec<Value>) {
    let mut seen: BTreeMap<_, _> = services
        .iter()
        .enumerate()
        .filter_map(|(i, s)| Some((s["container"].as_str()?.to_owned(), i)))
        .collect();
    let mut consumers = BTreeMap::new();
    // A shared row belongs in every consuming project's filter, but appears
    // only once per engine. Never grant controls based on a container name.
    for project in projects.iter().filter(|p| p["missing"] != true) {
        let state = &project["state"];
        let inactive = matches!(state.as_str(), Some("sleeping" | "stopped"));
        for (key, (owner, name)) in configured_services(project) {
            let i = match seen.get(&key) {
                Some(&i) => i,
                None if inactive => {
                    let i = services.len();
                    seen.insert(key, i);
                    services.push(json!({"name":name, "owner":owner, "state":state}));
                    i
                }
                None => continue,
            };
            let row = &mut services[i];
            if owner == "shared" && row["owner"] == "shared" {
                if row["container"].is_null() && state == "sleeping" {
                    row["state"] = json!("sleeping");
                }
                consumers
                    .entry(i)
                    .or_insert_with(Vec::new)
                    .push(&project["id"]);
            }
        }
    }
    for (i, ids) in consumers {
        services[i]["consumers"] = json!(ids);
    }
}

async fn measure(engine: &Path, projects: &[Value]) -> Result<Value> {
    let meter = Meter::new(engine)?;
    let before = timeout(Duration::from_secs(1), meter.all_containers()).await??;
    let ids: Vec<_> = before
        .iter()
        .filter(|c| c.state == "running")
        .map(|c| c.id.clone())
        .collect();
    let mut memory = BTreeMap::new();
    let limit = Duration::from_secs(2);
    let (_, disk, host) = tokio::join!(
        timeout(limit, async {
            let mut samples = meter.memory_samples(&ids);
            while let Some(sample) = samples.next().await {
                if let Ok((id, bytes)) = sample {
                    memory.insert(id, bytes);
                }
            }
        }),
        meter.writable_bytes(),
        lighter_footprint(engine)
    );
    let disk = disk.unwrap_or_default();
    let services = match timeout(Duration::from_secs(1), meter.all_containers()).await {
        Ok(Ok(after)) => rows(projects, &before, &after, &memory, &disk),
        // Without a second observation we cannot safely link any owners.
        _ => rows(&[], &before, &before, &memory, &disk),
    };
    Ok(json!({"services":services,"host_bytes":host}))
}

// One unavailable manager must not hide its peers or a readable engine.
// Keep the legacy totals only for complete samples, including real zeros.
pub(crate) async fn dashboard(bridge: &Path) -> Map<String, Value> {
    let mut data = Map::new();
    let mut projects = vec![];
    // The manager verifies every ready checkout and its HTTPS endpoint.
    // A cold scan of a monorepo can take longer than seven seconds.
    let list = timeout(Duration::from_secs(20), super::call_at(bridge, &["--list"])).await;
    if let Ok(Ok(mut reply)) = list
        && let Some(rows) = reply["data"]["projects"].as_array_mut()
        && rows
            .iter()
            .all(|p| p["id"].as_str().is_some_and(super::valid_project_id) && p["root"].is_string())
    {
        projects = std::mem::take(rows);
        for p in &mut projects {
            if super::verified_url(p).is_err() {
                p["url"] = Value::Null;
            }
        }
        for field in ["retained", "needs_compose"] {
            if reply["data"][field].is_array() {
                data.insert(field.into(), reply["data"][field].take());
            }
        }
        if reply["data"]["agents_can_add"].is_boolean() {
            data.insert(
                "agents_can_add".into(),
                reply["data"]["agents_can_add"].take(),
            );
        }
        data.insert(
            "updated".into(),
            json!(
                reply["data"]["manager_version"] == 1 && reply["data"]["update_required"] != true
            ),
        );
    } else {
        data.insert("unavailable".into(), json!(true));
    }
    // Resolve the same private engine as the selected manager. Installed
    // helpers keep their data outside the app bundle.
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut resources = inventory(bridge, home.as_deref(), &projects)
        .await
        .unwrap_or_else(|_| json!({"services":[], "unavailable":true}));
    let unavailable = resources["unavailable"] == true;
    if let Some(rows) = resources.get_mut("services").and_then(Value::as_array_mut) {
        let total = |key: &str| {
            rows.iter()
                .filter(|row| row["state"] == "running")
                .try_fold(0u64, |sum, row| sum.checked_add(row[key].as_u64()?))
        };
        let (memory, disk) = if unavailable {
            (None, None)
        } else {
            (total("bytes"), total("disk"))
        };
        include_inactive(&projects, rows);
        resources["container_bytes"] = json!(memory);
        resources["disk_bytes"] = json!(disk);
        resources["at"] = json!(time::OffsetDateTime::now_utc().unix_timestamp());
    }
    data.insert("projects".into(), Value::Array(projects));
    data.insert("resources".into(), resources);
    data
}

async fn inventory(bridge: &Path, home: Option<&Path>, projects: &[Value]) -> Result<Value> {
    let engine = cradle_engine::state::state_dir(bridge, home)?.join("engine");
    if !engine.join("docker.sock").exists()
        && projects
            .iter()
            .all(|p| matches!(p["state"].as_str(), Some("stopped" | "sleeping")))
    {
        return Ok(json!({"services":[],"host_bytes":null}));
    }
    measure(&engine, projects).await
}

#[cfg(test)]
mod tests {
    use super::*;
    fn container(name: &str, network: &str) -> Container {
        serde_json::from_value(
            json!({"Id":name, "Names":[format!("/{name}")], "State":"running",
        "Labels":{"cradle.placement":name}, "NetworkSettings":{"Networks":{(network):{}}}}),
        )
        .unwrap()
    }
    #[test]
    fn includes_unmatched_containers_and_does_not_guess_costs_or_ownership() {
        let projects = [
            json!({"id":"a","state":"ready","instances":[{"key":"web","name":"Web","scope":"worktree"}]}),
            json!({"id":"b","state":"starting"}),
        ];
        let inventory = [container("web", "a"), container("another", "b")];
        let memory = BTreeMap::from([("web".to_string(), 100)]);
        let disk = BTreeMap::from([("another".to_string(), 0)]);
        let snapshot = rows(&projects, &inventory, &inventory, &memory, &disk);
        assert_eq!(snapshot.len(), 2);
        assert_eq!(snapshot[0]["owner"], "a");
        assert_eq!(snapshot[0]["bytes"], 100);
        assert!(snapshot[0]["disk"].is_null());
        assert_eq!(snapshot[1]["container"], "another");
        assert!(snapshot[1]["owner"].is_null() && snapshot[1]["bytes"].is_null());
        assert_eq!(snapshot[1]["disk"], 0);
        let changed = [container("changed", "a")];
        let snapshot = rows(&projects, &inventory, &changed, &memory, &disk);
        assert!(snapshot[0]["owner"].is_null() && snapshot[0]["bytes"].is_null());
    }

    #[test]
    fn offline_projects_list_private_services_and_shared_providers_once() {
        let projects =
            [("a", "stopped"), ("b", "sleeping"), ("c", "sleeping")].map(|(id, state)| {
                json!({"id":id,"state":state,"instances":[
                    {"key":"db","name":"DB","scope":"project"},
                    {"key":"pdf","name":"PDF","scope":"machine"},
                    {"key":format!("{id}-web"),"name":"Web","scope":"worktree"},
                    {"key":format!("{id}-cache"),"name":"Cache","scope":"worktree"}
                ]})
            });
        let mut list = vec![];
        include_inactive(&projects, &mut list);
        assert_eq!(list.len(), 8);
        assert_eq!(list.iter().filter(|s| s["owner"] == "shared").count(), 2);
        assert_eq!(list.iter().filter(|s| s["state"] == "stopped").count(), 2);
        assert!(
            list.iter()
                .filter(|s| s["owner"] == "shared")
                .all(|s| s["consumers"] == json!(["a", "b", "c"]) && s["state"] == "sleeping")
        );
        assert!(
            list.iter()
                .all(|s| s["container"].is_null() && s["bytes"].is_null() && s["disk"].is_null())
        );
    }

    #[test]
    fn one_live_shared_service_can_match_multiple_projects_without_controls() {
        let projects = ["ready", "sleeping", "stopped"].map(|state| {
            json!({"id":state,"state":state,"instances":[{"key":"db","name":"DB","scope":"machine"}]})
        });
        let mut list = vec![json!({"container":"db","state":"running","owner":"shared"})];
        include_inactive(&projects, &mut list);
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0]["consumers"],
            json!(["ready", "sleeping", "stopped"])
        );
        assert_eq!(list[0]["state"], "running");
        assert_eq!(list[0]["owner"], "shared");
    }

    #[test]
    fn observed_containers_win_without_granting_ownership_by_name() {
        let projects = [
            json!({"id":"a","state":"sleeping","instances":[
                {"key":"db","name":"DB","scope":"project"},
                {"key":"a-web","name":"Web","scope":"worktree"}
            ]}),
            json!({"id":"b","state":"stopped","instances":[{"key":"b-web","name":"Web","scope":"worktree"}]}),
            json!({"id":"c","state":"sleeping","missing":true}),
            json!({"id":"d","state":"ready"}),
        ];
        let mut list = vec![
            json!({"container":"db","state":"running","owner":null}),
            json!({"container":"a-web","state":"exited","owner":null}),
        ];
        include_inactive(&projects, &mut list);
        assert_eq!(list.len(), 3);
        assert!(list[0]["owner"].is_null() && list[1]["owner"].is_null());
        assert_eq!(list[2], json!({"name":"Web","owner":"b","state":"stopped"}));
    }

    #[tokio::test]
    #[ignore = "requires an installed, running Cradle with a ready Compose checkout"]
    async fn installed_dashboard_lists_the_active_environment_and_its_containers() {
        let data = dashboard(Path::new(
            "/Applications/Cradle.app/Contents/Helpers/devstack-mcp",
        ))
        .await;
        assert!(!data.contains_key("unavailable"));
        let project = data["projects"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["state"] == "ready" && p["url"].is_string())
            .expect("Open a running environment first");
        let resources = &data["resources"];
        assert_ne!(resources["unavailable"], true);
        let running = resources["services"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|s| {
                s["state"] == "running"
                    && (s["owner"] == project["id"]
                        || s["consumers"]
                            .as_array()
                            .is_some_and(|owners| owners.contains(&project["id"])))
            })
            .count();
        println!("Running services attributed to the ready checkout: {running}");
        assert!(running > 0);
    }

    #[tokio::test]
    async fn private_socket_recovers_zero_disk_and_rejects_unverified_metrics() {
        use std::{fs, os::unix::fs::PermissionsExt};
        use tokio::{
            io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
            net::UnixListener,
        };
        // Keep the simulated home short enough for a macOS Unix socket.
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let engine = home
            .path()
            .join("Library/Application Support/Cradle/engine");
        fs::create_dir_all(&engine).unwrap();
        fs::set_permissions(&engine, fs::Permissions::from_mode(0o700)).unwrap();
        let listener = UnixListener::bind(engine.join("docker.sock")).unwrap();
        let server = tokio::spawn(async move {
            let web = "a".repeat(64);
            let other = "b".repeat(64);
            let exited = "c".repeat(64);
            // Two inventory reads, one bulk disk request, two missing sizes
            // and two stats requests. Never use a malformed ID as a path.
            for _ in 0..7 {
                let mut conn = BufReader::new(listener.accept().await.unwrap().0);
                let mut request = String::new();
                conn.read_line(&mut request).await.unwrap();
                let mut line = String::new();
                while conn.read_line(&mut line).await.unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                assert!(request.starts_with("GET /v1.41/containers/"));
                assert!(
                    !request.contains(&exited),
                    "inactive containers have no memory sample"
                );
                let payload=if request.starts_with("GET /v1.41/containers/json?all=true&size=true ") {
                    json!([{"Id":web,"SizeRootFs":12345},{"Id":other},{"Id":"../bad"},{"Id":exited,"SizeRw":42}])
                } else if request.contains(&format!("/{web}/json?size=true ")) {
                    json!({"Id":web,"SizeRw":0,"Config":{"Env":["private"]}})
                } else if request.contains(&format!("/{other}/json?size=true ")) {
                    json!({"Id":web,"SizeRw":1000})
                } else if request.contains("/json?all=true ") {
                    json!([
                        {"Id":web,"Names":["/web"],"State":"running","Labels":{"cradle.placement":"web"},
                         "NetworkSettings":{"Networks":{"app":{}}}},
                        {"Id":other,"Names":["/other"],"State":"running","Labels":null,
                         "NetworkSettings":null},
                        {"Id":exited,"Names":["/old"],"State":"exited"}
                    ])
                } else if request.contains(&web) {
                    json!({"memory_stats":{"usage":100,"stats":{"inactive_file":20}}})
                } else { json!({}) }.to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                conn.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let data = inventory(Path::new("/Applications/Cradle.app/Contents/Helpers/devstack-mcp"), Some(home.path()), &[json!({"id":"app","state":"ready","instances":[{"key":"web","name":"Web","scope":"worktree"}]})])
            .await
            .unwrap();
        timeout(Duration::from_secs(1), server)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            data["services"][0],
            json!({"container":"web","state":"running","owner":"app","name":"Web","bytes":80,"disk":0})
        );
        assert_eq!(
            data["services"][1],
            json!({"container":"other","state":"running","owner":null,"name":null,"bytes":null,"disk":null})
        );
        assert_eq!(
            data["services"][2],
            json!({"container":"old","state":"exited","owner":null,"name":null,"bytes":null,"disk":42})
        );
    }
}
