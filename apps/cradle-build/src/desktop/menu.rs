//! The menu controls the same approved projects as the dashboard. Keep these
//! requests separate so opening an environment cannot cancel a study or a review.
use super::Ui;
use crate::{projects, worktrees};
use anyhow::{Context, Result};
use futures_util::future::join_all;
use serde_json::Value;
use std::{path::Path, time::Duration};
use tao::event_loop::EventLoopProxy;
use tokio::{sync::mpsc, time::timeout};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};

const PRIMARY: &str = "primary";

pub(super) struct StatusMenu {
    icon: tray_icon::TrayIcon,
    details: MenuItem,
    commands: mpsc::Sender<Request>,
}

pub(super) enum Request {
    Dashboard(Value),
    Action(String),
    Poll,
}

// Managers may own the same checkout. Keep both the summary cache and each
// action scoped to the manager, even when the project IDs match.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct Host {
    id: String,
    name: String,
    rows: Vec<Value>,
    summaries: bool,
    unavailable: bool,
}

fn is_active(p: &Value) -> bool {
    matches!(
        p["state"].as_str(),
        Some("ready" | "starting" | "waking" | "stopping")
    )
}

impl Host {
    fn dashboard_list<'a>(&self, value: &'a Value) -> Option<&'a Value> {
        if self.id == PRIMARY {
            return Some(value);
        }
        value["labs"]
            .as_array()?
            .iter()
            .find(|lab| lab["id"] == self.id && lab["projects"].is_array())
    }

    fn load(&mut self, list: &Value) -> Result<()> {
        anyhow::ensure!(list["unavailable"] != true, "Manager unavailable");
        self.rows
            .clone_from(list["projects"].as_array().context("Missing projects")?);
        self.summaries = list["manager_version"] == 1 || list["updated"] == true;
        self.unavailable = false;
        Ok(())
    }

    async fn read(&mut self, bridge: &Path, full: bool) -> Result<()> {
        if !full && !self.unavailable {
            if !self.summaries {
                return Ok(());
            }
            let reply = projects::call_at(bridge, &["--summary"]).await?;
            let updates = reply["data"]["projects"]
                .as_array()
                .context("Missing summary")?;
            if !merge_summary(&mut self.rows, updates) {
                return Ok(());
            }
        }
        self.load(&projects::menu_action_at(bridge, "refresh").await?)
    }

    fn active(&self) -> usize {
        self.rows.iter().filter(|p| is_active(p)).count()
    }

    fn flagged(&self) -> usize {
        self.rows
            .iter()
            .filter(|p| {
                p["missing"] == true
                    || p["state"] == "failed"
                    || p["blocker"].is_string()
                    || p["attention"] == true
            })
            .count()
    }
}

async fn refresh(hosts: &mut Vec<Host>, dashboard: Option<&Value>, full: bool) -> Result<bool> {
    let mut managers = vec![(PRIMARY.to_owned(), "Cradle".to_owned(), projects::bridge()?)];
    // A failed Git query must not disable the primary manager's own menu.
    match worktrees::running().await {
        Ok(builds) => {
            for build in builds {
                let label = build.label();
                let bridge = build.bridge();
                managers.push((build.id, label, bridge));
            }
        }
        Err(e) => eprintln!("Cradle worktree discovery failed: {e}"),
    }
    // New hosts need a full list. Existing hosts can reuse the dashboard's
    // list or poll just the lightweight summary, independently of their peers.
    let old = hosts.as_slice();
    let reads = managers.into_iter().map(|(id, name, bridge)| async move {
        let previous = old.iter().find(|h| h.id == id);
        let mut host = Host {
            id,
            name,
            ..previous.cloned().unwrap_or_default()
        };
        let cached = dashboard.and_then(|v| host.dashboard_list(v));
        let result = if let Some(list) = cached {
            host.load(list)
        } else {
            timeout(
                Duration::from_secs(5),
                host.read(&bridge, full || previous.is_none()),
            )
            .await
            .context("Manager timed out")
            .and_then(|r| r)
        };
        if let Err(e) = result {
            eprintln!("Could not read {} projects: {e}", host.name);
            host.rows.clear();
            host.unavailable = true;
        }
        host
    });
    let next = join_all(reads).await;
    if !full && dashboard.is_none() && next == *hosts {
        return Ok(false);
    }
    *hosts = next;
    Ok(true)
}

async fn perform(hosts: &mut [Host], action: &str) -> Result<()> {
    let (id, command) = action.split_once(':').context("Missing host")?;
    let host = hosts
        .iter_mut()
        .find(|h| h.id == id)
        .context("Refresh Projects.")?;
    let list = if id == PRIMARY {
        projects::menu_action(command).await?
    } else {
        let build = worktrees::manager(id).await?;
        projects::menu_action_at(&build.bridge(), command).await?
    };
    host.load(&list)
}

pub(super) async fn run(mut requests: mpsc::Receiver<Request>, proxy: EventLoopProxy<Ui>) {
    let mut hosts = Vec::new();
    // Reuse the small manager summaries for the dashboard, including wakes
    // initiated by a browser. Only transitions need a new dashboard inventory.
    let states = |hosts: &[Host]| {
        hosts
            .iter()
            .map(|host| {
                let rows = host
                    .rows
                    .iter()
                    .map(|p| {
                        serde_json::json!([
                            p["id"],
                            p["state"],
                            p["missing"],
                            p["held"],
                            p["attention"]
                        ])
                    })
                    .collect::<Vec<_>>();
                (host.id.clone(), host.unavailable, rows)
            })
            .collect::<Vec<_>>()
    };
    loop {
        let changing = hosts.iter().any(|host: &Host| {
            host.rows.iter().any(|p| {
                matches!(
                    p["state"].as_str(),
                    Some("starting" | "stopping" | "waking" | "retiring")
                )
            })
        });
        let delay = Duration::from_millis(if changing { 2500 } else { 15000 });
        let request = tokio::select! {
            r = requests.recv() => match r { Some(r) => r, None => break },
            _ = tokio::time::sleep(delay) => Request::Poll,
        };
        let before = (!matches!(request, Request::Dashboard(_))).then(|| states(&hosts));
        let result = match request {
            Request::Dashboard(value) => refresh(&mut hosts, Some(&value), false).await,
            Request::Poll => refresh(&mut hosts, None, false).await,
            Request::Action(action) if action == "refresh" => refresh(&mut hosts, None, true).await,
            Request::Action(action) => perform(&mut hosts, &action).await.map(|_| true),
        };
        let reply = match result {
            Ok(false) => continue,
            Ok(true) => Ok(hosts.clone()),
            Err(e) => Err(e.to_string()),
        };
        if reply.is_ok() && before.is_some_and(|previous| previous != states(&hosts)) {
            let _ = proxy.send_event(Ui::Reply(serde_json::json!({"kind":"project-changed"})));
        }
        if proxy.send_event(Ui::MenuResult(reply)).is_err() {
            break;
        }
    }
}

fn commands(p: &Value) -> Vec<(&'static str, &'static str)> {
    if p["missing"] == true {
        return vec![("", "Checkout missing · Review Leftovers")];
    }
    let mut items = Vec::new();
    match p["state"].as_str() {
        Some("ready") => {
            if projects::verified_url(p).is_ok() {
                items.push(("open", "Open in Browser"));
                items.push(("copyurl", "Copy URL"));
            } else {
                items.push(("", "Waiting for verified HTTPS"));
            }
            if p["held"] == true || p["requests"].as_u64().unwrap_or(0) > 0 {
                items.push(("", "Sleep unavailable while in use"));
            } else {
                items.push(("sleep", "Sleep"));
            }
        }
        Some("stopped" | "sleeping" | "failed") => {
            if p["blocker"].is_string() {
                items.push(("", "Start blocked · See Projects"));
            } else {
                items.push((
                    "start",
                    if p["state"] == "sleeping" {
                        "Wake"
                    } else {
                        "Start"
                    },
                ));
            }
        }
        _ => items.push(("", "In progress…")),
    }
    items
}

fn active_environments(count: usize) -> String {
    match count {
        1 => "1 active environment".into(),
        n => format!("{n} active environments"),
    }
}

fn submenu(host: &Host) -> Result<Submenu> {
    let name = host.name.replace('&', "&&");
    let flagged = host.flagged();
    let status = if host.unavailable {
        "unavailable".to_owned()
    } else if flagged > 0 {
        format!("{} · ⚠ {flagged}", active_environments(host.active()))
    } else {
        active_environments(host.active())
    };
    let menu = Submenu::new(format!("{name} · {status}"), true);
    if host.rows.is_empty() {
        let message = if host.unavailable {
            "Manager unavailable. Refresh Projects."
        } else {
            "No approved checkouts"
        };
        menu.append(&MenuItem::new(message, false, None))?;
    }
    if let Some(left) = host.rows.iter().find_map(|p| p["headroom_mib"].as_u64()) {
        menu.append(&MenuItem::new(format!("{left} MiB available"), false, None))?;
        menu.append(&PredefinedMenuItem::separator())?;
    }
    for p in &host.rows {
        let Some(id) = p["id"].as_str() else { continue };
        let root = Path::new(p["root"].as_str().unwrap_or(""))
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Project");
        let branch = p["branch"]
            .as_str()
            .filter(|b| !b.is_empty())
            .map(|b| format!(" · {b}"))
            .unwrap_or_default();
        let title = format!(
            "{root}{branch} — {}",
            p["state"].as_str().unwrap_or("unknown")
        );
        let group = Submenu::new(title.replace('&', "&&"), true);
        for (verb, label) in commands(p) {
            let item = if verb.is_empty() {
                MenuItem::new(label, false, None)
            } else {
                MenuItem::with_id(format!("{}:{verb}-{id}", host.id), label, true, None)
            };
            group.append(&item)?;
        }
        menu.append(&group)?;
    }
    Ok(menu)
}

fn dropdown(details: &MenuItem, hosts: &[Host]) -> Result<Menu> {
    let menu = Menu::new();
    menu.append(details)?;
    for host in hosts {
        menu.append(&submenu(host)?)?;
    }
    menu.append_items(&[
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id("show", "Show Cradle", true, None),
        &MenuItem::with_id("refresh", "Refresh Projects", true, None),
    ])?;
    if crate::update::enabled() {
        let label = crate::update::available().map_or_else(
            || "Check for Updates…".to_owned(),
            |r| format!("Download Cradle {}…", r.version),
        );
        menu.append(&MenuItem::with_id("update", label, true, None))?;
    }
    menu.append_items(&[
        &PredefinedMenuItem::separator(),
        &MenuItem::with_id("quit", "Quit Cradle", true, None),
    ])?;
    Ok(menu)
}

// Summaries omit stopped checkouts. Match by ID rather than by list position.
// Only a fresh list can supply a URL after the environment becomes ready.
fn merge_summary(rows: &mut [Value], summary: &[Value]) -> bool {
    // A restarted manager can forget a previously active environment altogether.
    let mut refresh = rows
        .iter()
        .any(|p| is_active(p) && !summary.iter().any(|update| update["id"] == p["id"]));
    for update in summary {
        let Some(id) = update["id"].as_str() else {
            continue;
        };
        let Some(p) = rows.iter_mut().find(|p| p["id"] == id) else {
            refresh = true;
            continue;
        };
        if let Some(missing) = update["missing"].as_bool() {
            if !missing && p["missing"] == true {
                refresh = true;
            }
            p["missing"] = Value::Bool(missing);
        }
        if p["missing"] == true || update["state"] != "ready" || update["attention"] == true {
            p["url"] = Value::Null;
        } else if p["state"] != "ready" || p["attention"] == true {
            refresh = true;
        }
        for key in ["state", "attention", "headroom_mib", "held", "requests"] {
            p[key] = update[key].clone();
        }
    }
    refresh
}

impl StatusMenu {
    pub(super) fn install(
        proxy: EventLoopProxy<Ui>,
        commands: mpsc::Sender<Request>,
    ) -> Result<Self> {
        let details = MenuItem::new("Reading projects…", false, None);
        let menu = dropdown(&details, &[])?;
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event| {
            let _ = proxy.send_event(Ui::Menu(event.id.0));
        })));
        let icon = tray_icon::TrayIconBuilder::new()
            .with_id("cradle")
            .with_native_icon(tray_icon::NativeIcon::from_name("NSApplicationIcon"))
            .with_tooltip("Cradle")
            .with_menu(Box::new(menu))
            .build()?;
        Ok(Self {
            icon,
            details,
            commands,
        })
    }

    pub(super) fn request(&self, request: Request) {
        let action = matches!(request, Request::Action(_));
        if self.commands.try_send(request).is_err() {
            self.error("Busy. Try again.");
        } else if action {
            self.details.set_text("Updating projects…");
        }
    }

    pub(super) fn quitting(&self) {
        self.details.set_text("Stopping environments…");
    }

    pub(super) fn error(&self, message: &str) {
        self.details.set_text(format!(
            "⚠ {}",
            message.chars().take(90).collect::<String>()
        ));
    }

    pub(super) fn update(&self, result: Result<Vec<Host>, String>) {
        let hosts = match result {
            Ok(hosts) => hosts,
            Err(message) => return self.error(&message),
        };
        let active = active_environments(hosts.iter().map(Host::active).sum());
        let flagged: usize = hosts
            .iter()
            .map(|h| h.flagged() + usize::from(h.unavailable))
            .sum();
        let summary = match flagged {
            0 => active,
            1 => format!("{active} · 1 needs attention"),
            n => format!("{active} · {n} need attention"),
        };
        self.details.set_text(&summary);
        self.icon
            .set_tooltip(Some(format!("Cradle · {summary}")))
            .ok();
        match dropdown(&self.details, &hosts) {
            Ok(menu) => self.icon.set_menu(Some(Box::new(menu))),
            Err(_) => self.error("Menu update failed. Refresh Projects."),
        }
    }
}

// AppKit menus must be built and inspected on the main thread.
pub(super) fn ui_test() -> Result<()> {
    use anyhow::ensure;
    use serde_json::json;
    let details = MenuItem::new("Testing", false, None);
    let hosts = [
        ("primary", "Cradle", "sleeping"),
        ("a-b", "landing", "ready"),
    ]
    .map(|(id, name, state)| Host {
        id: id.into(),
        name: name.into(),
        rows: vec![json!({"id":"env_same","root":"/shop","branch":"main","state":state})],
        ..Host::default()
    });
    let menu = dropdown(&details, &hosts)?;
    let commands = menu.items();
    let quit: Vec<_> = commands
        .iter()
        .filter_map(|item| item.as_menuitem())
        .filter(|item| item.text().starts_with("Quit"))
        .collect();
    ensure!(quit.len() == 1 && quit[0].text() == "Quit Cradle" && quit[0].id().0 == "quit");
    let groups = menu
        .items()
        .into_iter()
        .filter_map(|item| item.as_submenu().cloned())
        .collect::<Vec<_>>();
    ensure!(groups.len() == 2);
    ensure!(groups[0].text() == "Cradle · 0 active environments");
    ensure!(groups[1].text() == "landing · 1 active environment");
    for (group, expected) in groups
        .iter()
        .zip(["primary:start-env_same", "a-b:sleep-env_same"])
    {
        let entries = group.items();
        let project = entries[0].as_submenu().context("Missing project menu")?;
        ensure!(project.items().last().is_some_and(|i| i.id().0 == expected));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ready() -> Value {
        json!({"id":"env_1234567890abcdef","state":"ready","host":"shop.localhost",
            "port":443,"url":"https://shop.localhost","held":false,"requests":0})
    }

    fn verbs(p: &Value) -> Vec<&'static str> {
        commands(p)
            .into_iter()
            .map(|(verb, _)| verb)
            .filter(|v| !v.is_empty())
            .collect()
    }

    #[tokio::test]
    async fn stale_or_unqualified_action_does_not_reach_the_primary_host() {
        let mut hosts = [Host {
            id: PRIMARY.to_owned(),
            name: "Cradle".into(),
            rows: vec![ready()],
            ..Host::default()
        }];
        let original = hosts.clone();
        for action in [
            "sleep-env_1234567890abcdef",
            "a-b:sleep-env_1234567890abcdef",
        ] {
            assert!(perform(&mut hosts, action).await.is_err());
            assert_eq!(hosts, original);
        }
    }

    #[test]
    fn dashboard_rows_are_scoped_to_their_manager() {
        let v = json!({"projects":[ready()], "updated":true, "labs":[
            {"id":"a-b","projects":[{"id":ready()["id"],"state":"sleeping"}]},
            {"id":"c-d","unavailable":true,"projects":[]}
        ]});
        let mut host = Host {
            id: "a-b".to_owned(),
            ..Host::default()
        };
        host.load(host.dashboard_list(&v).unwrap()).unwrap();
        assert_eq!(host.active(), 0);
        assert_eq!(verbs(&host.rows[0]), ["start"]);
        host.id = "c-d".to_owned();
        assert!(host.load(host.dashboard_list(&v).unwrap()).is_err());
        host.id = "missing".to_owned();
        assert!(host.dashboard_list(&v).is_none());
        host.id = PRIMARY.to_owned();
        host.load(host.dashboard_list(&v).unwrap()).unwrap();
        assert_eq!(host.active(), 1);
        assert!(host.summaries);
        assert!(merge_summary(&mut host.rows, &[]));
    }

    #[test]
    fn browser_actions_require_a_verified_local_origin() {
        let mut p = ready();
        assert_eq!(verbs(&p), ["open", "copyurl", "sleep"]);
        p["port"] = json!(42351);
        assert_eq!(verbs(&p), ["sleep"]);
        p["url"] = json!("https://shop.localhost:42351");
        assert_eq!(verbs(&p), ["open", "copyurl", "sleep"]);
        for invalid in [
            Value::Null,
            json!("http://shop.localhost:42351"),
            json!("https://shop.localhost:42351/foo"),
            json!("https://other.localhost:42351"),
        ] {
            p["url"] = invalid;
            assert_eq!(verbs(&p), ["sleep"]);
        }
        p["host"] = json!("shop.example");
        p["url"] = json!("https://shop.example:42351");
        assert!(projects::verified_url(&p).is_err());
    }

    #[test]
    fn menu_respects_lifecycle_and_protection() {
        let mut p = ready();
        p["held"] = json!(true);
        assert_eq!(verbs(&p), ["open", "copyurl"]);
        p["held"] = json!(false);
        p["requests"] = json!(1);
        assert_eq!(verbs(&p), ["open", "copyurl"]);
        for state in ["starting", "stopping", "waking"] {
            p["state"] = json!(state);
            assert!(verbs(&p).is_empty());
        }
        for state in ["stopped", "sleeping", "failed"] {
            p["state"] = json!(state);
            assert_eq!(verbs(&p), ["start"]);
        }
        p["blocker"] = json!("Insufficient memory");
        assert!(verbs(&p).is_empty());
    }

    #[test]
    fn missing_checkout_clears_cached_actions_until_a_fresh_list() {
        let mut rows = [ready()];
        let mut update = json!({"id":rows[0]["id"], "state":"ready", "missing":true});
        assert!(!merge_summary(&mut rows, &[update.clone()]));
        assert!(verbs(&rows[0]).is_empty());
        assert!(rows[0]["url"].is_null());
        update["missing"] = json!(false);
        assert!(merge_summary(&mut rows, &[update]));
        assert!(rows[0]["url"].is_null());
    }

    #[test]
    fn summaries_match_ids_and_never_reuse_a_url_after_sleep() {
        let stopped = json!({"id":"env_1111111111111111","state":"stopped"});
        let mut rows = [stopped.clone(), ready()];
        let mut update = json!({"id":rows[1]["id"],"state":"ready","held":true,"requests":0});
        assert!(!merge_summary(&mut rows, &[update.clone()]));
        assert_eq!(verbs(&rows[1]), ["open", "copyurl"]);
        update["state"] = json!("sleeping");
        assert!(!merge_summary(&mut rows, &[update.clone()]));
        assert!(rows[1]["url"].is_null());
        update["state"] = json!("ready");
        assert!(merge_summary(&mut rows, &[update]));
        assert!(rows[1]["url"].is_null());
        assert_eq!(rows[0], stopped);
    }
}
