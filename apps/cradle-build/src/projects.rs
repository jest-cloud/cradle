//! Native folder selection or a freshly resolved Git row can initiate review.
//! The webview never supplies a path for approval.
mod containers;
mod controls;
mod inventory;
mod registration;
use crate::{update, worktrees};
use anyhow::{Context, Result, ensure};
pub(crate) use inventory::dashboard;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{io::AsyncWriteExt, process::Command};

pub fn bridge() -> Result<PathBuf> {
    let path = std::env::current_exe()?;
    let dir = path.parent().context("Missing executable directory")?;
    if let Some(app) = update::app() {
        return Ok(app.join("Contents/Helpers/devstack-mcp"));
    }
    let root = if dir.ends_with("Contents/MacOS") {
        path.ancestors()
            .nth(4)
            .context("Missing bundle directory")?
    } else {
        dir
    };
    let file = root.join("devstack-mcp");
    ensure!(
        file.is_file(),
        "Keep devstack-mcp next to Cradle Build.app. Rebuild both with tools/build-mac.sh."
    );
    Ok(file)
}

async fn call(args: &[&str]) -> Result<Value> {
    call_at(&bridge()?, args).await
}

pub async fn call_at(bridge: &Path, args: &[&str]) -> Result<Value> {
    let mut command = Command::new(bridge);
    // The linked manager may stop between discovery and the bridge connecting.
    // Only approval changes and explicit upgrades can require a restart.
    if !matches!(
        args.first().copied(),
        Some("--approve" | "--save-project" | "--save-environment" | "--activate")
    ) && self::bridge().as_deref().ok() != Some(bridge)
    {
        command.env("CRADLE_RUNNING_ONLY", "1");
    }
    let out = command
        .args(args)
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .output()
        .await?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
            .trim()
            .chars()
            .take(380)
            .collect::<String>()
    );
    let reply: Value = serde_json::from_slice(&out.stdout)?;
    ensure!(
        reply["ok"] != false,
        "{}",
        reply["error"]["message"]
            .as_str()
            .unwrap_or("Project operation failed")
    );
    Ok(reply)
}

pub async fn summary() -> Result<Value> {
    Ok(call(&["--summary"]).await?["data"].take())
}
/// Replace the manager of an earlier build. Stops its environments and says how
/// many. If that fails, the Environments page offers the same step.
pub async fn activate() -> Result<u64> {
    let reply = call(&["--activate"]).await?;
    Ok(reply["stopped"].as_u64().unwrap_or(0))
}
const UPDATED: &str = "Cradle was updated and your environments were stopped. Open a link or choose Start to run one again.";
pub async fn quit_all() -> Result<()> {
    call(&["--quit-all"]).await?;
    Ok(())
}

/// The same from an app that is already ending, so nothing can wait for it.
pub fn quit_later() {
    if let Ok(bridge) = bridge() {
        let _ = std::process::Command::new(bridge)
            .arg("--quit-all")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

pub async fn shutdown() -> Result<()> {
    call(&["--quit"]).await?;
    Ok(())
}

async fn registered(client: &str) -> bool {
    call(&["--connection", client])
        .await
        .is_ok_and(|r| r["connected"] == true)
}

async fn select(prompt: &str) -> Result<Option<String>> {
    let out = Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "POSIX path of (choose folder with prompt (item 1 of argv))",
            "-e",
            "end run",
            "--",
            prompt,
        ])
        .output()
        .await?;
    if String::from_utf8_lossy(&out.stderr).contains("(-128)") {
        return Ok(None);
    }
    ensure!(out.status.success(), "Could not open the folder picker.");
    Ok(Some(
        String::from_utf8(out.stdout)?
            .trim_end_matches('\n')
            .to_owned(),
    ))
}

async fn copy_text(text: &str) -> Result<()> {
    let mut pb = Command::new("/usr/bin/pbcopy")
        .env("LC_CTYPE", "UTF-8")
        .stdin(Stdio::piped())
        .spawn()?;
    pb.stdin
        .take()
        .context("Clipboard unavailable")?
        .write_all(text.as_bytes())
        .await?;
    ensure!(
        pb.wait().await?.success(),
        "Unable to copy to the clipboard."
    );
    Ok(())
}

// Never accept a URL from the view or a cached menu. The manager's fresh list
// has the address of every environment that it serves: `url` once it passed the
// HTTPS probe, and `wake_url` while it sleeps or waits for that probe.
pub fn verified_url(p: &Value) -> Result<&str> {
    let sleeping = p["state"] == "sleeping" && p["missing"] != true;
    let url = (if sleeping { &Value::Null } else { &p["url"] })
        .as_str()
        .or_else(|| p["wake_url"].as_str().filter(|_| p["missing"] != true))
        .context("Wait for Cradle to verify the app URL.")?;
    let host = p["host"].as_str().context("Missing app host")?;
    let port = p["port"].as_u64().context("Missing port")?;
    ensure!(
        (p["state"] == "ready" || sleeping)
            && host.ends_with(".localhost")
            && host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.'))
            && (1..=65535).contains(&port)
            && url
                == if port == 443 {
                    format!("https://{host}")
                } else {
                    format!("https://{host}:{port}")
                },
        "Refresh projects and verify local HTTPS."
    );
    Ok(url)
}

fn target_id<'a>(p: &'a Value, root: &'a str) -> Result<&'a str> {
    if p["can_retire"].is_boolean() {
        p["id"]
            .as_str()
            .filter(|id| valid_project_id(id))
            .context("Refresh the checkout identity.")
    } else {
        ensure!(p["missing"] != true, "Update this manager first.");
        Ok(root)
    }
}

async fn preview_action(bridge: &Path, verb: &str, p: &Value) -> Result<()> {
    let root = p["root"].as_str().context("Unknown checkout")?;
    match verb {
        "open" => {
            ensure!(
                Command::new("/usr/bin/open")
                    .arg(verified_url(p)?)
                    .status()
                    .await?
                    .success(),
                "Could not open the environment."
            );
        }
        "copyurl" => copy_text(verified_url(p)?).await?,
        "start" => {
            ensure!(
                matches!(p["state"].as_str(), Some("stopped" | "sleeping" | "failed")),
                "Environment state changed. Refresh Projects."
            );
            call_at(bridge, &["--start", root]).await?;
        }
        "sleep" => {
            ensure!(
                p["state"] == "ready"
                    && p["held"] == false
                    && p["requests"].as_u64().unwrap_or_default() == 0
                    && p["job"].is_null()
                    && p["pinned"] != true
                    && p["review_until"].is_null()
                    && p["leases"].as_u64().unwrap_or_default() == 0,
                "Environment is in use or its state changed. Refresh Projects."
            );
            call_at(bridge, &["--sleep", target_id(p, root)?]).await?;
        }
        _ => anyhow::bail!("Unknown environment action"),
    }
    Ok(())
}

fn checkout<'a>(list: &'a Value, id: &str, verb: &str) -> Result<&'a Value> {
    let p = list["projects"]
        .as_array()
        .context("Missing projects")?
        .iter()
        .find(|p| p["id"] == id)
        .context("Refresh the project list.")?;
    // A cached action may outlive a folder. Only allow cleanup and release
    // operations addressed by the old approval's ID, never its reused path.
    ensure!(
        p["missing"] != true
            || matches!(verb, "sleep" | "unpin" | "end" | "retire" | "moveproject"),
        "Checkout missing or replaced. Review Leftovers in Projects."
    );
    Ok(p)
}

/// Follow a start without taking a turn from the dashboard's own commands.
/// The view names an environment and, for a linked build, its manager.
pub async fn boot_log(target_env: &str) -> Value {
    let read = async {
        let (scope, id) = split_scope(target_env)?;
        ensure!(valid_project_id(id), "Invalid checkout");
        let reply = call_at(&target(scope).await?, &["--boot-log", id]).await?;
        ensure!(reply["ok"] == true, "The start log is unavailable.");
        anyhow::Ok(reply["data"].clone())
    };
    let log = read
        .await
        .unwrap_or_else(|e| json!({"state":"unavailable","reason":e.to_string(),"lines":[]}));
    json!({"kind":"boot-log","target":target_env,"log":log})
}

// Menu operations leave the current dashboard tab and any pending approval alone.
pub async fn menu_action(action: &str) -> Result<Value> {
    let bridge = bridge()?;
    menu_action_at(&bridge, action).await
}

pub async fn menu_action_at(bridge: &Path, action: &str) -> Result<Value> {
    let mut list = call_at(bridge, &["--list"]).await?["data"].take();
    if action != "refresh" {
        let (verb, id) = action.split_once('-').context("Unknown menu action")?;
        preview_action(bridge, verb, checkout(&list, id, verb)?).await?;
        if matches!(verb, "start" | "sleep") {
            list = call_at(bridge, &["--list"]).await?["data"].take();
        }
    }
    Ok(list)
}

fn valid_project_id(id: &str) -> bool {
    id.strip_prefix("env_").is_some_and(|key| {
        key.len() == 16
            && key
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

// Carry the reviewed job through refresh. A later start at the same
// checkout must never replace the one the operator saw.
fn cancel_job(verb: &str) -> Option<&str> {
    let job = verb.strip_prefix("cancel")?;
    let key = job.strip_prefix("job_")?;
    (key.len() == 40 && key.bytes().all(|b| b.is_ascii_hexdigit())).then_some(job)
}

// A scope is a worktree ID, never a path. No scoped action may resolve to
// the local manager if the approval, checkout or live manager disappeared.
fn link_selection(action: &str) -> Option<(&str, Vec<String>)> {
    let mut fields = action.strip_prefix("link-")?.split('~');
    let id = fields.next().filter(|s| valid_project_id(s))?;
    let rest = fields.map(String::from).collect::<Vec<_>>();
    let service = |s: &str| {
        !s.is_empty()
            && s.len() <= 32
            && s.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    };
    if rest.is_empty()
        || (rest.len() == 3 && service(&rest[0]) && valid_project_id(&rest[1]) && service(&rest[2]))
    {
        Some((id, rest))
    } else {
        None
    }
}
fn split_scope(action: &str) -> Result<(Option<&str>, &str)> {
    match action.strip_prefix("scope-") {
        None => Ok((None, action)),
        Some(rest) => {
            let (id, cmd) = rest.split_once(':').context("Missing scoped action")?;
            ensure!(!id.is_empty(), "Missing Cradle checkout");
            // Pairing and trust belong to the primary.
            // Approval always uses the candidate retained by native code.
            ensure!(
                matches!(cmd, "choose" | "activate")
                    || valid_project_id(cmd)
                    || registration::action(cmd).is_some()
                    || link_selection(cmd).is_some()
                    || cmd.split_once('-').is_some_and(|(verb, project)| {
                        valid_project_id(project)
                            && (verb.strip_prefix("removeproject").is_some_and(|r| {
                                r.len() == 64 && r.bytes().all(|b| b.is_ascii_hexdigit())
                            }) || controls::valid(verb)
                                || containers::parse(verb).is_some()
                                || cancel_job(verb).is_some()
                                || matches!(
                                    verb,
                                    "open"
                                        | "copyurl"
                                        | "start"
                                        | "sleep"
                                        | "pin"
                                        | "pin30"
                                        | "pin60"
                                        | "pin240"
                                        | "unpin"
                                        | "review"
                                        | "repair"
                                        | "retire"
                                        | "moveproject"
                                        | "end"
                                )
                                || verb
                                    .strip_prefix("check")
                                    .is_some_and(|n| n.parse::<usize>().is_ok()))
                    }),
                "Unknown worktree environment action"
            );
            Ok((Some(id), cmd))
        }
    }
}

async fn target(scope: Option<&str>) -> Result<PathBuf> {
    match scope {
        Some(id) => Ok(worktrees::manager(id).await?.bridge()),
        None => bridge(),
    }
}

struct Candidate {
    scope: Option<String>,
    manager: PathBuf,
    path: String,
    link: Vec<String>,
    project: Value,
}

mod configuration;
#[derive(Default)]
pub struct Projects {
    update: Option<update::Prepared>,
    placement: Option<controls::Review>,
    candidate: Option<Candidate>,
    /// An update stopped environments, and nobody has been told yet.
    pub stopped: bool,
}
impl Projects {
    pub async fn handle(&mut self, action: &str) -> Result<Value> {
        if action.starts_with("config-") {
            return self.configuration(action).await;
        }
        let feedback;
        let mut note = "";
        let mut preparing = false;
        let (scope, action) = split_scope(action)?;
        if !action.starts_with("applyprivate-") {
            self.placement = None;
        }
        match action {
            cmd if cmd.starts_with("shared~") && scope.is_none() => {
                let parts = cmd.split('~').collect::<Vec<_>>();
                let [_, revision, name, mode, image] = parts.as_slice() else {
                    anyhow::bail!("Invalid shared service.")
                };
                ensure!(matches!(*mode, "create_shared" | "always" | "auto"));
                call(&["--shared-setting", revision, name, mode, image]).await?;
                note = "Shared service settings saved.";
            }
            cmd if cmd.starts_with("dependency~") && scope.is_none() => {
                let parts = cmd.split('~').collect::<Vec<_>>();
                let [_, id, revision, service, placement, image, source] = parts.as_slice() else {
                    anyhow::bail!("Invalid dependency.")
                };
                ensure!(
                    valid_project_id(id)
                        && matches!(
                            *placement,
                            "connect" | "add_project" | "add_private" | "remove"
                        )
                );
                let manager = bridge()?;
                let current = call_at(&manager, &["--list"]).await?;
                let p = checkout(&current["data"], id, "dependency")?;
                ensure!(
                    p["project_main"] == *id && p["service_settings"]["revision"] == *revision,
                    "Settings changed. Refresh and try again."
                );
                call_at(
                    &manager,
                    &[
                        "--service-setting",
                        p["root"].as_str().context("Missing project")?,
                        revision,
                        service,
                        "project",
                        placement,
                        image,
                        source,
                    ],
                )
                .await?;
                note = "Project dependencies saved. Services will start on demand.";
            }
            cmd if cmd.starts_with("setting~") && scope.is_none() => {
                let parts = cmd.split('~').collect::<Vec<_>>();
                let [_, id, revision, service, level, placement] = parts.as_slice() else {
                    anyhow::bail!("Invalid service setting.")
                };
                ensure!(valid_project_id(id));
                let manager = bridge()?;
                let current = call_at(&manager, &["--list"]).await?;
                let p = checkout(&current["data"], id, "setting")?;
                ensure!(
                    p["service_settings"]["revision"] == *revision
                        && p["service_settings"]["options"]
                            .as_array()
                            .is_some_and(|v| v.iter().any(|o| o["service"] == *service)),
                    "Settings changed. Refresh and try again."
                );
                call_at(
                    &manager,
                    &[
                        "--service-setting",
                        p["root"].as_str().context("Missing worktree")?,
                        revision,
                        service,
                        level,
                        placement,
                    ],
                )
                .await?;
                note = "Service settings saved. Changes apply at the next start.";
            }
            "runtime-local" | "runtime-download" | "runtime-check" if scope.is_none() => {
                note = controls::setup(action).await?;
            }
            cmd if cmd.starts_with("lab-") && scope.is_none() => {
                let (verb, id) = cmd[4..]
                    .split_once('-')
                    .context("Missing Cradle checkout")?;
                ensure!(
                    matches!(verb, "start" | "restart" | "stop"),
                    "Unknown worktree action"
                );
                worktrees::desktop(verb, id).await?;
            }
            command if command.starts_with("limits-") && scope.is_none() => {
                let (values, restart) = match command[7..].strip_suffix("-restart") {
                    Some(values) => (values, true),
                    None => (&command[7..], false),
                };
                let mut args = vec!["--limits"];
                args.extend(limit_values(values)?);
                note = if restart {
                    args.push("--restart");
                    "The engine has its new size. Your environments are starting again."
                } else {
                    "Resource limits saved. Running environments are unchanged."
                };
                call(&args).await?;
            }
            "storage-choose" | "storage-default" | "storage-cancel" | "storage-delete-old"
                if scope.is_none() =>
            {
                let choice = match &action["storage-".len()..] {
                    "choose" => select("Choose a drive or folder for Cradle’s data").await?,
                    other => Some(other.to_owned()),
                };
                note = match choice {
                    None => "Cradle’s data stays where it is.",
                    Some(choice) => change_storage(&choice).await?,
                };
            }
            "trust" | "untrust" => {
                let message = if action == "trust" {
                    "Cradle will create a local certificate authority and ask macOS to trust it for TLS in your login keychain. Its private key can sign certificates trusted by your user account. Keep the local state directory private."
                } else {
                    "Remove this installation’s local HTTPS trust and signing key? Sleep all environments first. Cradle will leave other local authorities unchanged."
                };
                let output=Command::new("/usr/bin/osascript")
                    .args(["-e",&format!(r#"display dialog "{message}" with title "Cradle HTTPS" buttons {{"Cancel", "Continue"}} default button "Cancel" cancel button "Cancel" with icon caution"#)])
                    .output().await?;
                if output.status.success() {
                    call(&[&format!("--{action}"), "--confirmed-in-desktop"]).await?;
                    note = if action == "trust" {
                        "Local HTTPS verified."
                    } else {
                        "Cradle signing authority removed."
                    };
                } else {
                    note = "HTTPS settings unchanged.";
                }
            }
            "update" if scope.is_none() => {
                self.update = None;
                if let Some(release) = update::check().await? {
                    let version = release.version.clone();
                    self.update = Some(update::download(release).await?);
                    return Ok(json!({"kind":"update-ready","version":version}));
                }
                note = "Cradle is up to date.";
            }
            "install-update" if scope.is_none() => {
                let ready = self.update.take().context("Check for updates first.")?;
                ready.install().await?;
                return Ok(json!({"kind":"exit"}));
            }
            "defer-update" if scope.is_none() => {
                self.update = None;
                note = "Update postponed. You can download it again in Settings.";
            }
            "uninstall" if scope.is_none() => {
                return uninstall().await;
            }
            "agents-on" | "agents-off" => {
                let allow = action == "agents-on";
                let message = if allow {
                    "Let connected agents add, configure and remove projects in Cradle and change shared services? They can run project code in the private engine with network access. Removing a project keeps files and persistent data."
                } else {
                    "Stop agents from changing projects and shared services? Agents can still run configured projects."
                };
                let output=Command::new("/usr/bin/osascript")
                    .args(["-e",&format!(r#"display dialog "{message}" with title "Cradle · Agents" buttons {{"Cancel", "Continue"}} default button "Cancel" cancel button "Cancel" with icon caution"#)])
                    .output().await?;
                if output.status.success() {
                    let value = if allow { "on" } else { "off" };
                    call(&["--agents", value, "--confirmed-in-desktop"]).await?;
                    note = if allow {
                        "Agents can manage projects."
                    } else {
                        "Agents can no longer change project or shared service settings."
                    };
                } else {
                    note = "Agent settings unchanged.";
                }
            }
            "skills-codex" | "skills-claude" | "remove-codex" | "remove-claude"
            | "disconnect-codex" | "disconnect-claude" => {
                let (operation, client) = action.split_once('-').unwrap();
                let flag = match operation {
                    "skills" => "--skills",
                    "remove" => "--remove-skills",
                    _ => "--unpair",
                };
                call(&[flag, client]).await?;
                note = match operation {
                    "skills" => "Installed both personal skills. Reopen the client to load them.",
                    "remove" => "Removed unchanged skill files. Local edits are preserved.",
                    _ => "Disconnected this client. Personal skills can be removed separately.",
                };
            }
            "codex" | "claude" => {
                call(&["--pair", action]).await?;
                note = "Registered devstack. Reopen the client to load its tools.";
            }
            cmd if cmd.starts_with("link-") => {
                self.candidate = None;
                let (id, link) = link_selection(cmd).context("Invalid link selection")?;
                let manager = target(scope).await?;
                let list = call_at(&manager, &["--list"]).await?;
                let dest = checkout(&list["data"], id, "link")?;
                ensure!(
                    dest["compose"].is_array()
                        && dest["missing"] == false
                        && dest["can_retire"] == true
                        && dest["held"] != true
                        && dest["job"].is_null()
                        && dest["requests"].as_u64().unwrap_or_default() == 0
                        && matches!(dest["state"].as_str(), Some("stopped" | "sleeping")),
                    "Sleep the selected Compose checkout first."
                );
                let path = dest["root"]
                    .as_str()
                    .context("Missing checkout")?
                    .to_owned();
                let mut args = vec!["--discover", path.as_str()];
                args.extend(link.iter().map(String::as_str));
                let project = call_at(&manager, &args).await?;
                ensure!(
                    project["id"] == id,
                    "The checkout changed. Refresh Projects."
                );
                let review = json!({"kind":"candidate","project":project,"manager":scope.and_then(|_|manager.ancestors().nth(2))});
                self.candidate = Some(Candidate {
                    scope: scope.map(str::to_owned),
                    manager,
                    path,
                    link,
                    project,
                });
                return Ok(review);
            }
            cmd if cmd == "choose" || registration::action(cmd).is_some() => {
                self.candidate = None;
                let manager = target(scope).await?;
                let (verb, ticket) = registration::action(cmd).unwrap_or(("choose", ""));
                let selected = if verb == "choose" {
                    select("Select a project folder")
                        .await?
                        .map(|path| (path, String::new(), Value::Null))
                } else {
                    Some(registration::select_row(&manager, verb, ticket).await?)
                };
                if let Some((path, branch, source)) = selected {
                    ensure!(
                        target(scope).await? == manager,
                        "The selected manager changed."
                    );
                    if verb == "launch" {
                        let main = source["main"].as_str().context("Refresh Worktrees.")?;
                        call_at(&manager, &["--start-worktree", &path, &branch, main]).await?;
                    } else if verb == "repairproject" {
                        feedback = registration::repair(&manager, &path).await?;
                        note = &feedback;
                    } else {
                        let single = matches!(verb, "editenv" | "revealenv");
                        let discover = if single {
                            "--discover-environment"
                        } else {
                            "--discover-project"
                        };
                        let config = (verb != "choose").then(|| {
                            json!({
                                "ticket":ticket,"scope":scope,"source":source,"single":single
                            })
                        });
                        let mut project = match call_at(&manager, &[discover, &path]).await {
                            Ok(project) => project,
                            Err(error) => {
                                let root = Path::new(&path).canonicalize().ok();
                                let reason = error.to_string();
                                return Ok(json!({
                                    "kind":"checkout-error", "scope":scope, "root":root,"config":config,
                                    "error":reason.strip_prefix("Error: ").unwrap_or(&reason)
                                }));
                            }
                        };
                        if verb != "choose" {
                            ensure!(
                                project["root"] == path && project["branch"] == branch,
                                "The worktree changed. Refresh Worktrees."
                            );
                        }
                        if single {
                            project["setup"] = json!(ticket);
                            project["main"] = source["main"].clone();
                        }
                        project["config"] = json!(config);
                        let mut review = json!({"kind":"candidate","project":project});
                        if scope.is_some() {
                            review["manager"] = json!(manager.ancestors().nth(2));
                        }
                        self.candidate = Some(Candidate {
                            scope: scope.map(str::to_owned),
                            path,
                            link: vec![],
                            manager,
                            project,
                        });
                        return Ok(review);
                    }
                }
            }
            cmd if cmd == "approve" || cmd.starts_with("approve~") => {
                let Candidate {
                    scope,
                    path,
                    link,
                    manager,
                    project,
                } = self.candidate.take().context("Select the app again.")?;
                ensure!(
                    project["kind"] != "configuration",
                    "Use the separate file approval"
                );
                let token = project["approval"]
                    .as_str()
                    .context("Missing approval fingerprint")?;
                ensure!(
                    target(scope.as_deref()).await? == manager,
                    "The selected manager changed."
                );
                let whole = project["worktree_count"].is_number();
                let single = project["setup"].is_string();
                let mut args = vec![
                    if whole {
                        "--save-project"
                    } else if single {
                        "--save-environment"
                    } else {
                        "--approve"
                    },
                    &path,
                    token,
                ];
                let changes;
                if single {
                    changes = registration::placements(&project, cmd)?;
                    args.push(&changes);
                } else {
                    ensure!(cmd == "approve", "Reopen project settings.");
                }
                args.extend(link.iter().map(String::as_str));
                let saved = call_at(&manager, &args).await?;
                preparing = saved["worktree_count"].as_u64().unwrap_or(1) > 1;
                note = if single {
                    "Environment saved. Changes apply at the next start."
                } else if preparing {
                    "Project saved. Cradle is setting up addresses for worktrees with matching settings."
                } else if whole {
                    "Project saved. Open a worktree URL or choose Start."
                } else {
                    "Worktree settings saved."
                };
            }
            "refresh" if scope.is_none() => {
                self.candidate = None;
                let reply = call(&["--refresh-projects"]).await?;
                if reply["data"]["requested"] == true {
                    note = "Checking configured projects for worktree changes…";
                }
            }
            "list" => {
                self.candidate = None;
                if std::mem::take(&mut self.stopped) {
                    note = UPDATED;
                }
            }
            cmd if cmd.starts_with("unit") => {
                let (verb, id) = cmd.split_once('-').context("Missing checkout")?;
                ensure!(valid_project_id(id), "Invalid checkout");
                let (op, _) = containers::parse(verb).context("Invalid container selection")?;
                note = containers::apply(&target(scope).await?, id, verb, op).await?;
            }
            "activate" => {
                call_at(&target(scope).await?, &["--activate"]).await?;
                note = "The updated manager is running. Open a link or choose Start to run an environment again.";
            }
            _ => {
                let (verb, id) = action.split_once('-').context("Unknown project action")?;
                let manager = target(scope).await?;
                let list = call_at(&manager, &["--list"]).await?;
                if scope.is_some() {
                    ensure!(
                        target(scope).await? == manager,
                        "The selected manager changed."
                    );
                }
                let p = checkout(&list["data"], id, verb)?;
                let root = p["root"].as_str().context("Unknown checkout")?;
                match verb {
                    "open" | "copyurl" | "start" | "sleep" => {
                        preview_action(&manager, verb, p).await?;
                        if verb == "copyurl" {
                            note = "Verified URL copied.";
                        }
                    }
                    v if let Some(job) = cancel_job(v) => {
                        ensure!(
                            p["state"] == "starting" && p["cancel_start"] == job,
                            "This start changed or is now in use. Refresh Projects."
                        );
                        call_at(
                            &manager,
                            &["--cancel-start", id, job, "--confirmed-in-desktop"],
                        )
                        .await?;
                        note = "Cancellation requested. Cradle will finish the current engine operation first.";
                    }
                    cmd if cmd.starts_with("removeproject") => {
                        let revision = p["family"]["revision"]
                            .as_str()
                            .context("Choose the main worktree.")?;
                        ensure!(
                            cmd.strip_prefix("removeproject") == Some(revision),
                            "Project changed. Refresh and try again."
                        );
                        call_at(
                            &manager,
                            &["--remove-project", id, revision, "--confirmed-in-desktop"],
                        )
                        .await?;
                        note =
                            "Project removed. Git files, worktrees and stored data are unchanged.";
                    }
                    "retire" => {
                        ensure!(
                            p["can_retire"] == true && p["held"] != true && p["job"].is_null(),
                            "Refresh and clear active holds first."
                        );
                        call_at(&manager, &["--retire", id, "--confirmed-in-desktop"]).await?;
                        note = "Cleaning up Cradle settings. Git files and persistent data will be kept.";
                    }
                    "moveproject" => {
                        note = move_project(&manager, p, id).await?;
                    }
                    "applyprivate" => {
                        let review = self.placement.take().context("Review this change again.")?;
                        review.apply(&manager, id).await?;
                        note = "Private placement saved. Follow progress in Environments.";
                    }
                    v if controls::valid(v) => {
                        return controls::inspect(
                            verb,
                            p,
                            id,
                            &manager,
                            scope,
                            &mut self.placement,
                        )
                        .await;
                    }
                    "pin30" | "pin60" | "pin240" => {
                        ensure!(
                            list["data"]["desktop_revision"].as_u64().unwrap_or(0) >= 4,
                            "Update this manager to use timed pins."
                        );
                        call_at(&manager, &["--timed-pin", id, &verb[3..]]).await?;
                    }
                    "pin" | "unpin" => {
                        call_at(&manager, &[&format!("--{verb}"), target_id(p, root)?]).await?;
                    }
                    "review" | "repair" => {
                        call_at(&manager, &[&format!("--{verb}"), root]).await?;
                    }
                    v if v.starts_with("check") => {
                        let index = v[5..].parse::<usize>()?;
                        let check = p["checks"][index]
                            .as_str()
                            .context("Refresh available checks.")?;
                        call_at(&manager, &["--check", root, check]).await?;
                        note = "Check started. It keeps this checkout awake until completion.";
                    }
                    "end" => {
                        call_at(&manager, &["--end-review", target_id(p, root)?]).await?;
                        note = "Review ended. Active leases still protect this environment.";
                    }
                    _ => anyhow::bail!("Unknown project action"),
                }
                if matches!(verb, "open" | "copyurl") {
                    return Ok(json!({"kind":"project-note","note":note}));
                }
            }
        }
        let local = bridge()?;
        let (projects, codex, claude, trust, linked) = tokio::join!(
            dashboard(&local),
            registered("codex"),
            registered("claude"),
            call(&["--https-status"]),
            worktrees::list(true)
        );
        let trust = trust?;
        let discovery_error = linked.is_err();
        let (primary, labs) = linked.unwrap_or_default();
        let mut reply = json!({
            "kind":"projects","development":worktrees::development(),"primary":primary,
            "labs":labs, "discovery_error":discovery_error, "trust":trust["trust"],"readiness":trust["readiness"],"limits":trust["limits"],"storage":trust["storage"],
            "engine_active":trust["engine_active"],"max_cpus":trust["max_cpus"],"max_engine_mib":trust["max_engine_mib"],"default_cpus":trust["default_cpus"],"codex":codex,"claude":claude,"note":note,"refreshing":action=="refresh","preparing":preparing,
            "app":{"version":update::label(),"installed":update::app().is_some(),
                "updates":update::enabled(),"available":update::available().map(|r|r.version)}
        });
        for (key, value) in projects {
            reply[key] = value;
        }
        worktrees::repositories(&mut reply).await;
        registration::annotate(&mut reply);
        worktrees::dates(&mut reply).await;
        Ok(reply)
    }
}

async fn confirm(message: &str, button: &str) -> Result<bool> {
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", "on run argv", "-e", r#"display dialog (item 1 of argv) with title "Cradle" buttons {"Cancel", item 2 of argv} default button "Cancel" cancel button "Cancel" with icon caution"#, "-e", "end run", "--", message, button])
        .output()
        .await?;
    Ok(output.status.success())
}

/// Tell Cradle where a project went. The manager checks that it is the same
/// repository, and only this native dialog can approve the result.
async fn move_project(manager: &Path, p: &Value, id: &str) -> Result<&'static str> {
    ensure!(
        p["missing"] == true,
        "This worktree is still where Cradle expects it."
    );
    let folder = match p["leads_to"].as_str() {
        Some(target) => Some(target.to_owned()),
        None => select("Select the project’s main folder in its new place").await?,
    };
    const KEPT: &str = "Nothing changed.";
    let Some(folder) = folder else {
        return Ok(KEPT);
    };
    let found = call_at(manager, &["--move-project", id, &folder]).await?["data"].take();
    if !confirm(&move_question(&found)?, "Move Project").await? {
        return Ok(KEPT);
    }
    let token = found["token"].as_str().context("Review the move again.")?;
    call_at(
        manager,
        &[
            "--move-project",
            id,
            &folder,
            token,
            "--confirmed-in-desktop",
        ],
    )
    .await?;
    Ok("Cradle uses the project’s new place. Its environments, data and addresses are the same.")
}
fn move_question(found: &Value) -> Result<String> {
    let text = |key: &str| found[key].as_str().context("Review the move again.");
    let count = found["worktrees"]
        .as_array()
        .context("Review the move again.")?
        .len();
    Ok(format!(
        "Did you move {} here?\n\nFrom {}\nTo {}\n\nIts Git history matches. {} the same environments, data and addresses. Cradle moves no files.",
        text("name")?,
        text("from")?,
        text("to")?,
        if count == 1 {
            "Its worktree keeps".to_owned()
        } else {
            format!("Its {count} worktrees keep")
        }
    ))
}

/// Move Cradle's data, stop a move or delete the copy that one left behind.
async fn change_storage(choice: &str) -> Result<&'static str> {
    let now = call(&["--https-status"]).await?["storage"].take();
    let gb = |n: &Value| format!("{:.1} GB", n.as_f64().unwrap_or_default() / 1e9);
    let old = &now["previous"];
    let (question, button, done) = match choice {
        "cancel" => (None, "", "Cancelling the move."),
        "delete-old" => {
            let folder = old["folder"].as_str().context("There is no old copy.")?;
            let question = if old["available"] == true {
                format!(
                    "Delete the old copy in {folder}? This frees up to {}. You can’t undo it. First check that your environments work from the new place.",
                    gb(&old["bytes"])
                )
            } else {
                format!(
                    "Forget the old copy in {folder}? Its drive isn’t connected, so the files stay on it."
                )
            };
            (Some(question), "Delete", "The old copy is gone.")
        }
        _ => {
            let place = if choice == "default" {
                "its default folder on this Mac".to_owned()
            } else {
                choice.trim_end_matches('/').to_owned()
            };
            (
                Some(format!(
                    "Move Cradle’s data to {place}? Cradle stops your running environments, copies {} and starts them again. Your old copy stays until you delete it.",
                    gb(&now["used_bytes"])
                )),
                "Move",
                "Moving Cradle’s data. You can keep this window open or close it.",
            )
        }
    };
    if let Some(question) = question
        && !confirm(&question, button).await?
    {
        return Ok("Cradle’s data stays where it is.");
    }
    call(&["--storage", choice, "--confirmed-in-desktop"]).await?;
    Ok(done)
}

async fn uninstall() -> Result<Value> {
    let app = update::app().context("Remove a development build with its checkout.")?;
    let message = "Uninstall Cradle? This disconnects Codex and Claude, removes unchanged skills and local HTTPS trust, then moves the app to the Trash. Your Git files stay as they are.\n\nDelete Data also permanently deletes every database and volume in Cradle’s private engine.";
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", "on run argv", "-e", r#"display dialog (item 1 of argv) with title "Uninstall Cradle" buttons {"Cancel", "Delete Data", "Keep Data"} default button "Cancel" cancel button "Cancel" with icon caution"#, "-e", "end run", "--", message])
        .output()
        .await?;
    let answer = String::from_utf8_lossy(&output.stdout);
    let data = match answer.trim() {
        "button returned:Keep Data" => "keep",
        "button returned:Delete Data" => "delete",
        _ => return Ok(json!({"kind":"project-note","note":"Cradle was not uninstalled."})),
    };
    call(&["--uninstall", data, "--confirmed-in-desktop"]).await?;
    ensure!(
        Command::new("/usr/bin/trash")
            .arg(&app)
            .status()
            .await?
            .success(),
        "Cradle’s settings are removed. Quit Cradle and move the app to the Trash."
    );
    Ok(json!({"kind":"exit"}))
}

fn limit_values(text: &str) -> Result<Vec<&str>> {
    let values: Vec<_> = text.splitn(5, '-').collect();
    ensure!(
        matches!(values.len(), 3 | 4) && values.iter().all(|s| s.parse::<u64>().is_ok()),
        "Enter whole numbers for active environments, workload, memory and CPUs."
    );
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_limits_keep_workload_and_engine_in_order() {
        assert_eq!(limit_values("3-6144-8192").unwrap(), ["3", "6144", "8192"]);
        assert_eq!(
            limit_values("3-6144-8192-6").unwrap(),
            ["3", "6144", "8192", "6"]
        );
        for invalid in [
            "3-6144-8192-6-1",
            "3-6144",
            "3--6144-8192",
            "3-6144-8.5",
            "4-500-8192-extra",
        ] {
            assert!(limit_values(invalid).is_err());
        }
    }

    #[test]
    fn stale_actions_cannot_retarget_a_replaced_checkout() {
        let id = "env_0123456789abcdef";
        let list = json!({"projects":[
            {"id":id,"missing":true,"root":"/sample","can_retire":true},
            {"id":"env_123456789abcdef0","missing":false,"root":"/sample"}
        ]});
        for verb in [
            "start", "check0", "repair", "link", "open", "copyurl", "review", "pin",
        ] {
            assert!(checkout(&list, id, verb).is_err());
        }
        for verb in ["sleep", "end", "unpin", "retire", "moveproject"] {
            let p = checkout(&list, id, verb).unwrap();
            assert_eq!(target_id(p, "/sample").unwrap(), id);
        }
    }

    #[test]
    fn a_move_names_both_places_before_anyone_confirms_it() {
        let mut found = json!({"name":"shop","from":"/old/shop","to":"/new/shop","worktrees":[{}]});
        let question = move_question(&found).unwrap();
        assert!(question.contains("From /old/shop\nTo /new/shop"));
        assert!(question.contains("Its worktree keeps"));
        found["worktrees"] = json!([{}, {}]);
        assert!(
            move_question(&found)
                .unwrap()
                .contains("Its 2 worktrees keep")
        );
        found["to"] = Value::Null;
        assert!(move_question(&found).is_err());
    }

    #[tokio::test]
    async fn a_stale_or_malformed_scope_never_falls_back_to_the_primary() {
        let id = "env_0123456789abcdef";
        let cancel = format!("canceljob_{}", "a".repeat(40));
        for cmd in [
            "open",
            "copyurl",
            "check0",
            "pin",
            "review",
            "sleep",
            "retire",
            "moveproject",
            &cancel,
        ] {
            let action = format!("scope-a-b:{cmd}-{id}");
            let (scope, verb) = split_scope(&action).unwrap();
            assert_eq!(scope, Some("a-b"));
            assert_eq!(verb, format!("{cmd}-{id}"));
            assert!(target(scope).await.is_err());
        }
        for cmd in [
            "approve",
            "codex",
            "trust",
            "agents-on",
            "agents-off",
            "disconnect-codex",
            "lab-stop-a-b",
            "install-update",
            "defer-update",
            "limits-3-1024",
            "limits-3-6144-8192",
            "link-env_0123456789abcdef~pdf~../other~web",
            "start-/tmp/path",
            "unknown-env_0123456789abcdef",
            "canceljob_stale-env_0123456789abcdef",
        ] {
            assert!(split_scope(&format!("scope-a-b:{cmd}")).is_err());
        }
        let mut projects = Projects {
            candidate: Some(Candidate {
                scope: Some("a-b".into()),
                manager: "stale".into(),
                path: "never".into(),
                link: vec![],
                project: json!({"approval":"token"}),
            }),
            ..Default::default()
        };
        assert!(projects.handle("install-update").await.is_err());
        assert!(projects.handle("approve").await.is_err());
        assert!(projects.candidate.is_none());
    }

    #[tokio::test]
    async fn protected_previews_are_rejected_before_invoking_the_bridge() {
        for reason in [
            json!({"held":true}),
            json!({"job":"check"}),
            json!({"pinned":true}),
            json!({"leases":1}),
            json!({"requests":1}),
            json!({"review_until":"later"}),
        ] {
            let mut p = json!({"root":"/sample","state":"ready","held":false});
            p.as_object_mut()
                .unwrap()
                .extend(reason.as_object().unwrap().clone());
            let err = preview_action(Path::new("/unavailable"), "sleep", &p)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("in use"));
        }
    }
}
