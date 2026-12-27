//! Cradle's desktop controller and stdio MCP bridge share a single user-private
//! service. Only the stdio branch processes model-controlled input.
mod admission;
mod authority;
mod boot;
mod compose;
mod configuration;
mod file_lock;
mod installation;
mod journal;
mod manager;
mod offers;
mod preview;
mod profile;
mod project;
mod resources;
mod rpc;
mod runtime;
mod setup;
mod storage;
mod uninstall;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::{fs::PermissionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};

use cradle_engine::state::{installed_state, state_dir};
fn state() -> Result<PathBuf> {
    #[cfg(test)]
    if let Some(path) = TEST_STATE.with_borrow(Clone::clone) {
        return Ok(path);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let base = state_dir(&std::env::current_exe()?, home.as_deref())?;
    if let Some(parent) = base.parent() {
        fs::create_dir_all(parent)?;
    }
    project::private_dir(&base)?;
    Ok(base)
}
#[cfg(test)]
thread_local! {
    /// Lets one test keep its own approvals and settings.
    static TEST_STATE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}
// A worktree build can use the existing HTTPS authority. Machine-wide
// registrations and trust changes belong to the host.
fn development(state: &Path) -> bool {
    state
        .parent()
        .is_some_and(|dir| dir.join(".cradle-worktree").is_file())
}
// Keep manager_version compatible with older menu clients. A freshly
// installed bridge can detect when its daemon still needs an update.
const DESKTOP_REVISION: u64 = 32;
// Release builds carry a number. A manager from another build keeps running
// after an update until its environments are asleep.
const BUILD: &str = match option_env!("CRADLE_BUILD") {
    Some(build) => build,
    None => "0",
};
fn pending_update(list: &Value) -> bool {
    list["projects"].is_array()
        && (list["desktop_revision"].as_u64().unwrap_or(0) < DESKTOP_REVISION
            || list["build"].as_str().unwrap_or("0") != BUILD)
}

fn check_action(state: &Path, action: &str) -> Result<()> {
    // Even a list request normally launches a manager. Keep old state
    // untouched, including when a replaced app tries to activate at launch.
    ensure!(
        action == "--https-status"
            || !cradle_engine::machine::Machine::lighter_storage(&state.join("engine"))?,
        "This data belongs to Lighter. Reopen the previous Cradle app to use it. For a fresh dmx setup, use a separate macOS account."
    );
    ensure!(
        !development(state)
            || !matches!(
                action,
                "--pair" | "--unpair" | "--skills" | "--remove-skills" | "--trust" | "--untrust"
            ),
        "Use the host Cradle installation for machine-wide settings."
    );
    Ok(())
}
fn grant(state: &Path, client: &str) -> Result<String> {
    ensure!(
        matches!(client, "codex" | "claude" | "desktop"),
        "Unsupported desktop client"
    );
    let file = state.join(format!("{client}.grant"));
    if !file.exists() && client == "desktop" {
        project::atomic(&file, project::id("grant").as_bytes())?;
    }
    use std::os::unix::fs::MetadataExt;
    let meta = file
        .symlink_metadata()
        .context("Cradle is not paired with this client")?;
    ensure!(
        meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "Expected a private, user-owned grant"
    );
    let key = fs::read_to_string(file).context("Cradle is not paired with this client")?;
    ensure!(key.starts_with("grant_") && key.len() > 32);
    Ok(key)
}
fn spawn(state: &Path) -> Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("--daemon")
        .env_clear()
        .env("HOME", std::env::var_os("HOME").context("missing home")?)
        .env(
            "PATH",
            "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
        )
        .current_dir(state)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe and executes before exec, with no locks.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = cmd.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}
async fn request(state: &Path, secret: &str, method: &str, args: Value) -> Result<Value> {
    let path = state.join("cradle.sock");
    let mut socket = UnixStream::connect(&path).await;
    if socket.is_err() {
        ensure!(
            std::env::var_os("CRADLE_RUNNING_ONLY").is_none(),
            "This Cradle manager is no longer running."
        );
        spawn(state)?;
        for _ in 0..80 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            socket = UnixStream::connect(&path).await;
            if socket.is_ok() {
                break;
            }
        }
    }
    send_request(socket?, secret, method, args).await
}
async fn send_request(
    mut socket: UnixStream,
    secret: &str,
    method: &str,
    args: Value,
) -> Result<Value> {
    ensure!(socket.peer_cred()?.uid() == unsafe { libc::geteuid() });
    let msg = json!({"key":secret,"tool":method,"args":args});
    socket.write_all(format!("{msg}\n").as_bytes()).await?;
    let mut reader = BufReader::new(socket);
    let seconds = if matches!(method, "desktop_repair_project" | "desktop_move_project") {
        600
    } else if method == "desktop_quit" && args["stop_environments"] == true
        || method == "desktop_limits" && args["restart"] == true
    {
        1800
    } else {
        75
    };
    let answer = tokio::time::timeout(Duration::from_secs(seconds), rpc::line(&mut reader))
        .await??
        .context("Manager closed the connection")?;
    Ok(serde_json::from_slice(&answer)?)
}

async fn connection(stream: UnixStream, hub: Arc<manager::Hub>, state: PathBuf) -> Result<()> {
    ensure!(stream.peer_cred()?.uid() == unsafe { libc::geteuid() });
    let mut stream = BufReader::new(stream);
    let line = tokio::time::timeout(Duration::from_secs(4), rpc::line(&mut stream))
        .await??
        .context("Missing request")?;
    let mut req: Value = serde_json::from_slice(&line)?;
    let who = ["codex", "claude", "desktop"]
        .into_iter()
        .find(|client| grant(&state, client).is_ok_and(|v| req["key"] == v))
        .context("Unpaired client")?;
    let args = req["args"].take();
    let method = req["tool"].as_str().context("method")?;
    ensure!(
        rpc::valid(method, &args)
            || (who == "desktop"
                && matches!(
                    method,
                    "desktop_enroll"
                        | "desktop_environment"
                        | "desktop_repair_project"
                        | "desktop_project"
                        | "desktop_move_project"
                        | "desktop_shared"
                        | "desktop_remove_project"
                        | "desktop_agents"
                        | "desktop_limits"
                        | "desktop_storage"
                        | "desktop_retire"
                        | "desktop_check"
                        | "desktop_review"
                        | "desktop_listener"
                        | "desktop_repair"
                        | "desktop_diagnose"
                        | "desktop_retry"
                        | "desktop_containers"
                        | "desktop_impact"
                        | "desktop_apply"
                        | "desktop_pin"
                        | "desktop_unpin"
                        | "desktop_summary"
                        | "desktop_list"
                        | "desktop_sleep"
                        | "desktop_cancel_start"
                        | "desktop_boot_log"
                        | "desktop_end_review"
                        | "desktop_quit"
                ))
    );
    let answer = hub.request(who, method, args).await;
    let sent = stream
        .get_mut()
        .write_all(format!("{answer}\n").as_bytes())
        .await;
    if method == "desktop_quit" && answer["ok"] == true {
        hub.quit.notify_one();
    }
    sent?;
    Ok(())
}
fn service_lock(state: &Path) -> Result<fs::File> {
    Ok(fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state.join("service.lock"))?)
}

// Quit the manager and hold its lock. The quit reply can precede listener
// teardown, and a second daemon must not start while its files are changing.
async fn stop_manager(state: &Path) -> Result<fs::File> {
    if state.join("cradle.sock").exists() {
        let key = grant(state, "desktop")?;
        let result = request(state, &key, "desktop_quit", json!({})).await?;
        ensure!(
            result["ok"] == true,
            "{}",
            result["error"]["message"]
                .as_str()
                .unwrap_or("The manager still has active work.")
        );
    }
    let lock = service_lock(state)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while let Err(error) = lock.try_lock() {
        ensure!(
            matches!(error, fs::TryLockError::WouldBlock) && tokio::time::Instant::now() < deadline,
            "The manager is still running. Retry after it stops."
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(lock)
}

async fn update_limits(state: &Path, change: admission::LimitsUpdate) -> Result<Value> {
    let legacy = change.engine_mib.is_none();
    // Preserve offline settings edits without racing a concurrent daemon boot.
    // A running daemon must serialize edits with its own pending reservations.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let mut data = loop {
        match file_lock::FileLock::try_acquire(service_lock(state)?) {
            Ok(_guard) => {
                let limits = admission::Admission::new(state)
                    .update_limits(change)
                    .await?;
                break serde_json::to_value(limits)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error.into()),
        }
        // A competing offline writer can own the lock without a socket.
        // Retry before sending anything and never start a daemon for a settings edit.
        let socket = match UnixStream::connect(state.join("cradle.sock")).await {
            Ok(socket) => socket,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                ) =>
            {
                ensure!(
                    tokio::time::Instant::now() < deadline,
                    "Resource settings are busy. Try again after the manager finishes starting or stopping."
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let mut result = send_request(
            socket,
            &grant(state, "desktop")?,
            "desktop_limits",
            serde_json::to_value(change)?,
        )
        .await
        .context("Update the running manager before changing resource limits.")?;
        ensure!(
            result["ok"] == true,
            "{}",
            result["error"]["message"]
                .as_str()
                .unwrap_or("Could not save resource limits.")
        );
        break result["data"].take();
    };
    if legacy {
        data.as_object_mut()
            .context("Missing resource limits.")?
            .remove("engine_mib");
        data.as_object_mut().unwrap().remove("engine_cpus");
    }
    Ok(data)
}

async fn daemon(state: PathBuf) -> Result<()> {
    let lock = service_lock(&state)?;
    if lock.try_lock().is_err() {
        return Ok(());
    }
    if let Err(error) = storage::tidy(&state) {
        eprintln!("Could not remove an unfinished copy: {error:#}");
    }
    if let Err(error) = runtime::recover_sockets(&state) {
        // Continue to normal recovery, which withholds unverified routes.
        eprintln!("Could not verify stale engine sockets: {error:#}");
    }
    let socket = state.join("cradle.sock");
    if socket.exists() {
        fs::remove_file(&socket)?;
    }
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    let executable = std::env::current_exe()?;
    let installed = fs::metadata(&executable)?;
    let mut check_engine = tokio::time::interval(Duration::from_secs(3));
    let hub = Arc::new(manager::Hub::new(state.clone()).await?);
    tokio::spawn(hub.clone().maintenance());
    tokio::spawn(hub.clone().watch_families());
    tokio::spawn(hub.clone().watch_moves());
    let mut sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let permits = Arc::new(tokio::sync::Semaphore::new(32));
    loop {
        tokio::select! {
            _=sig.recv()=>break,
            _=hub.quit.notified()=>break,
            _=check_engine.tick()=>{
                use std::os::unix::fs::MetadataExt;
                if hub.lost_active_vm() &&
                   fs::metadata(&executable).is_ok_and(|m|m.ino()==installed.ino() && m.dev()==installed.dev()){
                    // No in-process reset can safely keep old route tasks alive.
                    // Re-enter the same binary without starting a competing daemon.
                    let error=Command::new(&executable).arg("--daemon").exec();
                    eprintln!("Could not restart the manager after VM loss: {error}");
                }
            },
            next=listener.accept()=>{
                let (s,_)=next?;
                let Ok(permit)=permits.clone().try_acquire_owned() else{continue};
                let hub=hub.clone();let base=state.clone();
                tokio::spawn(async move{let _permit=permit;let _=connection(s,hub,base).await;});
            }
        }
    }
    fs::remove_file(socket)?;
    Ok(())
}

async fn desktop_start(state: &Path, root: &str) -> Result<Value> {
    let key = grant(state, "desktop")?;
    let plan = request(state, &key, "stack_plan", json!({"worktree":root})).await?;
    if plan["ok"] != true {
        return Ok(plan);
    }
    if let Some(blocker) = plan["data"]["blockers"].get(0) {
        anyhow::bail!(
            "Can't start yet. {}",
            blocker["message"].as_str().unwrap_or("Check the plan.")
        );
    }
    let started = request(state, &key, "stack_start",
        json!({"worktree":root,"plan_id":plan["data"]["plan_id"],"request_id":project::id("start")})).await?;
    if started["ok"] != true {
        return Ok(started);
    }
    // The in-flight job protects startup. Desktop launches need no agent lease.
    let released=request(state, &key, "stack_release",
        json!({"worktree":root,"lease_id":started["data"]["lease_id"],"request_id":project::id("release")})).await?;
    // A fast startup failure clears its leases before the desktop can release
    // its temporary one. Report the actual job failure when available.
    if released["error"]["code"] == "LEASE_EXPIRED"
        && let Ok(status) = request(
            state,
            &key,
            "stack_status",
            json!({"worktree":root,"job_id":started["data"]["job_id"]}),
        )
        .await
    {
        return Ok(desktop_start_error(released, &status));
    }
    Ok(released)
}

fn desktop_start_error(released: Value, status: &Value) -> Value {
    let job = &status["data"]["job"];
    if status["ok"] == true
        && job["kind"] == "start"
        && job["state"] == "failed"
        && let Some(message) = job["summary"].as_str()
    {
        return rpc::failure(
            "START_FAILED",
            message,
            "Review the failed environment in Cradle → Projects.",
        );
    }
    released
}

#[tokio::main(flavor = "multi_thread", worker_threads = 3)]
async fn main() -> Result<()> {
    // SAFETY: called before creating any persistent data, restricted to this process.
    unsafe {
        libc::umask(0o077);
    }
    let state = state()?;
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let arg = |n: usize| args.get(n).map(String::as_str).context("Missing argument");
    let action = arg(0)?;
    check_action(&state, action)?;
    match action {
        "--client" => {
            let client = arg(1)?;
            ensure!(matches!(client, "codex" | "claude"));
            rpc::serve(&state, &grant(&state, client)?).await
        }
        "--daemon" => daemon(state).await,
        "--profile-path" => {
            let root = project::checkout_root(Path::new(arg(1)?))?;
            project::place::reserve(&state, &root)?;
            println!("{}", profile::location(&state, &root)?.display());
            Ok(())
        }
        "--configuration" => {
            println!("{}", configuration::edit(&state, &args[1..])?);
            Ok(())
        }
        "--setup-source" => {
            let root = project::checkout_root(Path::new(arg(1)?))?;
            let main = project::family::primary(&root)?.0;
            let profile = profile::location(&state, &root)?;
            let local = profile.try_exists()?;
            let dir = if local { profile } else { root };
            ensure!(
                dir.is_dir() && dir.canonicalize()? == dir,
                "Check the configuration folder."
            );
            let file = if local {
                "compose.yaml"
            } else {
                compose::file(&dir).unwrap_or("compose.yaml")
            };
            println!(
                "{}",
                json!({"main":main,"folder":dir,"local":local,"file":file})
            );
            Ok(())
        }
        "--repair-project" => {
            let root = project::checkout_root(Path::new(arg(1)?))?;
            ensure!(args.len() == 2 && project::family::primary(&root)?.0 == root);
            let reply = request(
                &state,
                &grant(&state, "desktop")?,
                "desktop_repair_project",
                json!({"root":root}),
            )
            .await?;
            println!("{reply}");
            Ok(())
        }
        "--start-worktree" | "--discover-environment" | "--save-environment" => {
            let root = arg(1)?;
            ensure!(
                project::checkout_root(Path::new(root))? == Path::new(root),
                "Refresh Worktrees."
            );
            let request_args = match action {
                "--start-worktree" => {
                    json!({"action":"prepare","root":root,"branch":arg(2)?,"main":arg(3)?})
                }
                "--save-environment" => json!({"action":"save","root":root,"approval":arg(2)?,
                    "placements":serde_json::from_str::<Value>(arg(3)?)?}),
                _ => json!({"action":"review","root":root}),
            };
            let reply = request(
                &state,
                &grant(&state, "desktop")?,
                "desktop_environment",
                request_args,
            )
            .await?;
            ensure!(
                reply["ok"] == true,
                "{}",
                reply["error"]["message"]
                    .as_str()
                    .unwrap_or("Could not prepare this worktree.")
            );
            if action == "--start-worktree" {
                println!("{}", desktop_start(&state, root).await?);
            } else {
                println!("{}", reply["data"]);
            }
            Ok(())
        }
        "--discover" | "--approve" | "--discover-project" | "--save-project" => {
            let folder = Path::new(arg(1)?);
            let whole = action.ends_with("-project");
            let saving = matches!(action, "--approve" | "--save-project");
            let (root, count) = if whole {
                ensure!(
                    args.len() == if saving { 3 } else { 2 },
                    "Choose a project and save its current configuration."
                );
                project::family::primary(folder)?
            } else {
                (folder.to_path_buf(), 1)
            };
            let mut p = project::Project::discover_bound(&state, &root)?;
            if p.compose.uses_existing() {
                ensure!(
                    action != "--approve" || args.get(2).is_some(),
                    "Review this existing provider before approval."
                );
            }
            let start = if saving { 3 } else { 2 };
            if args.len() > start {
                ensure!(
                    args.len() == start + 3,
                    "Choose the local service, linked checkout and source service."
                );
                let peer = project::registered(&state)?
                    .into_iter()
                    .find(|peer| peer.env() == args[start + 1])
                    .context("Choose another approved checkout")?;
                peer.verify()?;
                p.import(arg(start)?, &peer, arg(start + 2)?)?;
            }
            let snap = p.sources()?;
            let approval = project::hash(serde_json::to_vec(&p)?);
            let mut view = p.describe();
            view["approval"] = json!(approval);
            view["source_files"] = json!(snap.0.len());
            if whole {
                view["worktree_count"] = json!(count);
                view["suggestions"] = json!(
                    offers::Directory::read(&state)?.suggestions(&p, &project::registered(&state)?)
                );
            }
            if saving {
                ensure!(
                    args.get(2).is_none_or(|a| a == &approval),
                    "The checkout or dependency policy changed. Review the app again."
                );
                let reply = request(
                    &state,
                    &grant(&state, "desktop")?,
                    if whole {
                        "desktop_project"
                    } else {
                        "desktop_enroll"
                    },
                    serde_json::to_value(p)?,
                )
                .await
                .context("Update the running manager before enrolling this checkout.")?;
                ensure!(
                    reply["ok"] == true,
                    "{}",
                    reply["error"]["message"]
                        .as_str()
                        .unwrap_or("Approval failed")
                );
                view = reply["data"].clone();
            }
            println!("{view}");
            Ok(())
        }
        "--skills" | "--remove-skills" => {
            let client = arg(1)?;
            let home = PathBuf::from(std::env::var_os("HOME").context("Missing home")?);
            let files = setup::skills(&home, &state, client, action == "--skills")?;
            println!("{}", json!({"files":files}));
            Ok(())
        }
        "--pair" | "--unpair" | "--connection" => {
            let client = arg(1)?;
            let enabled = !development(&state) && setup::client(&state, client, action)?;
            println!("{}", json!({"client":client,"connected":enabled}));
            Ok(())
        }
        "--limits" => {
            let restart = args.last().is_some_and(|last| last == "--restart");
            let args = &args[..args.len() - usize::from(restart)];
            ensure!(
                matches!(args.len(), 3..=5),
                "Expected environment count, workload MiB and optional engine MiB and CPU count."
            );
            let settings = admission::LimitsUpdate {
                environments: arg(1)?.parse()?,
                workload_mib: arg(2)?.parse()?,
                engine_mib: args.get(3).map(|s| s.parse()).transpose()?,
                engine_cpus: args.get(4).map(|s| s.parse()).transpose()?,
                restart,
            };
            println!("{}", update_limits(&state, settings).await?);
            Ok(())
        }
        "--storage" => {
            ensure!(
                arg(2)? == "--confirmed-in-desktop",
                "Choose where Cradle keeps its data in Settings."
            );
            let choice = match arg(1)? {
                "delete-old" => {
                    storage::discard(&state)?;
                    println!("{}", storage::info(&state));
                    return Ok(());
                }
                "cancel" => json!({"cancel":true}),
                "default" => json!({"folder":null}),
                folder => json!({"folder":folder}),
            };
            let key = grant(&state, "desktop")?;
            let reply = request(&state, &key, "desktop_storage", choice).await?;
            println!("{reply}");
            Ok(())
        }
        "--setup-runtime" => {
            ensure!(
                arg(2)? == "--confirmed-in-desktop",
                "Review the runtime in Settings."
            );
            let mode = arg(1)?;
            let result = installation::setup(&state, mode, args.get(3).map(Path::new)).await?;
            println!("{}", result);
            Ok(())
        }
        "--https-status" => {
            println!(
                "{}",
                json!({"trust":authority::status(&state),
                    "readiness":installation::readiness(&state),
                    "engine_active":cradle_engine::machine::Machine::active(&state.join("engine")).unwrap_or(true),
                    "max_cpus":cradle_engine::machine::max_managed_cpus(),
                    "max_engine_mib":cradle_engine::machine::max_managed_mib(),
                    "default_cpus":cradle_engine::machine::default_managed_cpus(),
                    "limits":admission::Limits::read(&state).ok(),
                    "storage":storage::info(&state)
                })
            );
            Ok(())
        }
        "--trust" | "--untrust" => {
            ensure!(
                arg(1)? == "--confirmed-in-desktop",
                "Review HTTPS changes in the desktop."
            );
            let _stopped = if action == "--untrust" {
                Some(
                    stop_manager(&state)
                        .await
                        .context("Sleep active environments before removing local HTTPS trust.")?,
                )
            } else {
                None
            };
            authority::change(&state, action == "--untrust")?;
            println!("{}", json!({"trust":authority::status(&state)}));
            Ok(())
        }
        "--uninstall" => {
            ensure!(
                arg(2)? == "--confirmed-in-desktop" && matches!(arg(1)?, "keep" | "delete"),
                "Uninstall Cradle from its Settings."
            );
            println!("{}", uninstall::run(&state, arg(1)? == "keep").await?);
            Ok(())
        }
        "--activate" => {
            let key = grant(&state, "desktop")?;
            let list = request(&state, &key, "desktop_list", json!({})).await?;
            ensure!(list["ok"] == true, "Cannot verify running manager");
            let mut stopped = 0;
            if pending_update(&list["data"]) {
                let rows = list["data"]["projects"]
                    .as_array()
                    .context("Cannot read active projects")?;
                // The app says that an update stops what is running. Data and
                // links stay, and opening a link starts it again.
                let running = |p: &&Value| {
                    !matches!(p["state"].as_str(), Some("stopped" | "sleeping" | "failed"))
                };
                stopped = rows.iter().filter(running).count();
                // One that failed can still have running containers.
                let busy = stopped > 0
                    || rows.iter().any(|p| {
                        p["state"] == "failed"
                            || p["held"] == true
                            || !p["job"].is_null()
                            || p["requests"].as_u64().unwrap_or(0) > 0
                    });
                let sleeping: Vec<_> = rows
                    .iter()
                    .filter(|p| p["state"] == "sleeping" || running(p))
                    .map(|p| &p["id"])
                    .collect();
                project::atomic(
                    &state.join("sleeping-upgrade.json"),
                    &serde_json::to_vec(&sleeping)?,
                )?;
                let how = if busy {
                    json!({"stop_environments":true})
                } else {
                    json!({})
                };
                let mut result = request(&state, &key, "desktop_quit", how).await?;
                if result["ok"] != true && busy && stopped == 0 {
                    // The old manager can't verify a failed one, so it can't stop
                    // it. Without it the engine shuts down, and the new manager
                    // checks and restores what was there.
                    result = request(&state, &key, "desktop_quit", json!({})).await?;
                    for _ in 0..300 {
                        if result["ok"] != true
                            || !cradle_engine::machine::Machine::active(&state.join("engine"))?
                        {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
                ensure!(
                    result["ok"] == true,
                    "{}",
                    result["error"]["message"]
                        .as_str()
                        .unwrap_or("The running manager still has active work.")
                );
                for _ in 0..60 {
                    if !state.join("cradle.sock").exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                ensure!(
                    !state.join("cradle.sock").exists(),
                    "The old manager is still shutting down."
                );
                let new = request(&state, &key, "desktop_list", json!({})).await?;
                ensure!(
                    new["data"]["manager_version"] == 1 && !pending_update(&new["data"]),
                    "Manager did not restart."
                );
            }
            println!("{}", json!({"active":true,"stopped":stopped}));
            Ok(())
        }
        "--agents" => {
            ensure!(
                arg(2)? == "--confirmed-in-desktop" && matches!(arg(1)?, "on" | "off"),
                "Change this setting in Cradle."
            );
            let response = request(
                &state,
                &grant(&state, "desktop")?,
                "desktop_agents",
                json!({"allowed":arg(1)? == "on","confirmed":true}),
            )
            .await?;
            println!("{response}");
            Ok(())
        }
        "--shared-setting" => {
            let a = json!({"revision":arg(1)?,"service":arg(2)?,"placement":arg(3)?,"image":args.get(4)});
            println!(
                "{}",
                request(&state, &grant(&state, "desktop")?, "desktop_shared", a).await?
            );
            Ok(())
        }
        "--service-setting" => {
            let mut settings = json!({"worktree":arg(1)?,"revision":arg(2)?,"service":arg(3)?,"scope":arg(4)?,"placement":arg(5)?,"action":"save"});
            if let Some(image) = args.get(6).filter(|s| !s.is_empty()) {
                settings["image"] = json!(image);
            }
            if let Some(source) = args.get(7).filter(|s| !s.is_empty()) {
                settings["from"] = json!(source);
            }
            ensure!(
                rpc::valid("stack_configure", &settings),
                "Check service settings."
            );
            let response = request(
                &state,
                &grant(&state, "desktop")?,
                "stack_configure",
                settings,
            )
            .await?;
            println!("{response}");
            Ok(())
        }
        "--remove-project" => {
            ensure!(
                arg(3)? == "--confirmed-in-desktop",
                "Confirm project removal in Cradle."
            );
            let response = request(
                &state,
                &grant(&state, "desktop")?,
                "desktop_remove_project",
                json!({"environment_id":arg(1)?,"revision":arg(2)?,"confirmed":true}),
            )
            .await?;
            println!("{response}");
            Ok(())
        }
        "--move-project" => {
            let token = args.get(3);
            ensure!(
                token.is_none() || arg(4)? == "--confirmed-in-desktop",
                "Confirm the move in Cradle."
            );
            let reply = request(
                &state,
                &grant(&state, "desktop")?,
                "desktop_move_project",
                json!({"environment_id":arg(1)?,"folder":arg(2)?,"token":token,"confirmed":token.is_some()}),
            )
            .await?;
            println!("{reply}");
            Ok(())
        }
        "--retire" => {
            ensure!(
                arg(2)? == "--confirmed-in-desktop",
                "Confirm retirement in Cradle."
            );
            let key = grant(&state, "desktop")?;
            let response=request(&state,&key,"desktop_retire",json!({"environment_id":arg(1)?,"confirmed":true,"request_id":project::id("retire")})).await?;
            println!("{response}");
            Ok(())
        }
        "--check" | "--review" => {
            let root = arg(1)?;
            let key = grant(&state, "desktop")?;
            let action = if action == "--review" {
                "desktop_review"
            } else {
                "desktop_check"
            };
            let reply = request(
                &state,
                &key,
                action,
                json!({"worktree":root,"check":args.get(2)}),
            )
            .await?;
            println!("{reply}");
            Ok(())
        }
        "--containers" => {
            ensure!(
                arg(3)? == "--confirmed-in-desktop"
                    && cradle_engine::usage::parse_selection(arg(2)?).is_some(),
                "Review the container selection in Cradle."
            );
            let key = grant(&state, "desktop")?;
            println!(
                "{}",
                request(
                    &state,
                    &key,
                    "desktop_containers",
                    json!({"environment_id":arg(1)?,"selection":arg(2)?})
                )
                .await?
            );
            Ok(())
        }
        "--diagnose" | "--retry-service" | "--impact" | "--apply-private" => {
            let key = grant(&state, "desktop")?;
            let cmd = match action {
                "--diagnose" => "desktop_diagnose",
                "--impact" => "desktop_impact",
                "--retry-service" => {
                    ensure!(arg(3)? == "--confirmed-in-desktop");
                    "desktop_retry"
                }
                _ => {
                    ensure!(arg(4)? == "--confirmed-in-desktop");
                    "desktop_apply"
                }
            };
            let a = json!({"environment_id":arg(1)?,"service":args.get(2),"token":args.get(3)});
            println!("{}", request(&state, &key, cmd, a).await?);
            Ok(())
        }
        "--timed-pin" => {
            let key = grant(&state, "desktop")?;
            let minutes = arg(2)?.parse::<u64>()?;
            println!(
                "{}",
                request(
                    &state,
                    &key,
                    "desktop_pin",
                    json!({"environment_id":arg(1)?,"minutes":minutes})
                )
                .await?
            );
            Ok(())
        }
        "--cancel-start" => {
            ensure!(
                arg(3)? == "--confirmed-in-desktop",
                "Confirm cancellation in Cradle."
            );
            let key = grant(&state, "desktop")?;
            let args = json!({"environment_id":arg(1)?,"job_id":arg(2)?,"confirmed":true});
            println!(
                "{}",
                request(&state, &key, "desktop_cancel_start", args).await?
            );
            Ok(())
        }
        "--boot-log" => {
            let key = grant(&state, "desktop")?;
            let args = json!({"environment_id":arg(1)?});
            println!("{}", request(&state, &key, "desktop_boot_log", args).await?);
            Ok(())
        }
        "--start" => {
            println!("{}", desktop_start(&state, arg(1)?).await?);
            Ok(())
        }
        "--refresh-projects" => {
            let key = grant(&state, "desktop")?;
            println!(
                "{}",
                request(
                    &state,
                    &key,
                    "desktop_list",
                    json!({"refresh_members":true})
                )
                .await?
            );
            Ok(())
        }
        "--quit-all" => {
            let key = grant(&state, "desktop")?;
            let reply = request(
                &state,
                &key,
                "desktop_quit",
                json!({"stop_environments":true}),
            )
            .await?;
            println!("{reply}");
            Ok(())
        }
        "--summary" | "--repair" | "--pin" | "--unpin" | "--list" | "--sleep" | "--end-review"
        | "--quit" => {
            let cmd = match action {
                "--repair" => "desktop_repair",
                "--pin" => "desktop_pin",
                "--unpin" => "desktop_unpin",
                "--summary" => "desktop_summary",
                "--list" => "desktop_list",
                "--quit" => "desktop_quit",
                "--end-review" => "desktop_end_review",
                _ => "desktop_sleep",
            };
            let key = grant(&state, "desktop")?;
            let target = if args.get(1).is_some_and(|v| v.starts_with("env_")) {
                json!({"environment_id":args.get(1)})
            } else {
                json!({"worktree":args.get(1)})
            };
            let mut response = request(&state, &key, cmd, target).await?;
            if action == "--list" && pending_update(&response["data"]) {
                response["data"]["update_required"] = json!(true);
            }
            // Also support managers running from before the Projects view was added.
            if action == "--list"
                && let Some(rows) = response["data"]["projects"].as_array_mut()
            {
                for row in rows
                    .iter_mut()
                    .filter(|r| r["held"] == true && r.get("latest_event").is_none())
                {
                    let status = request(
                        &state,
                        &key,
                        "stack_status",
                        json!({"worktree":row["root"]}),
                    )
                    .await?;
                    row["review_until"] = status["data"]["review_until"].clone();
                }
            }
            if action == "--list"
                && args.get(1).is_some_and(|arg| arg == "--resources")
                && let Some(projects) = response["data"]["projects"].as_array()
            {
                let usage = resources::snapshot(&state, projects).await;
                response["data"]["resources"] = json!(usage);
            }
            println!("{response}");
            Ok(())
        }
        _ => anyhow::bail!("Use the Projects view in Cradle."),
    }
}

#[cfg(test)]
mod worktree_tests {
    use super::*;

    #[test]
    fn installed_builds_keep_state_with_the_user() {
        let home = Path::new("/Users/sam");
        let at = |exe: &str| state_dir(Path::new(exe), Some(home));
        assert_eq!(
            at("/src/cradle/dist/devstack-mcp").unwrap(),
            Path::new("/src/cradle/dist/state")
        );
        for app in ["/Applications", "/Users/sam/Applications"] {
            assert_eq!(
                at(&format!("{app}/Cradle.app/Contents/Helpers/devstack-mcp")).unwrap(),
                installed_state(home)
            );
        }
        for app in [
            "/Volumes/Cradle",
            "/private/var/folders/x/T/AppTranslocation/1/d",
        ] {
            assert!(at(&format!("{app}/Cradle.app/Contents/Helpers/devstack-mcp")).is_err());
        }
    }

    #[test]
    fn a_manager_from_another_build_needs_activation() {
        let list =
            |build: &str| json!({"projects":[],"desktop_revision":DESKTOP_REVISION,"build":build});
        assert!(!pending_update(&list(BUILD)));
        assert!(pending_update(&list("999999")));
    }

    #[tokio::test]
    async fn competing_offline_limit_edits_do_not_spawn_a_manager() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let file = service_lock(root)?;
        let _inherited = file.try_clone()?;
        let writer = file_lock::FileLock::try_acquire(file)?;
        let change = admission::LimitsUpdate {
            environments: 2,
            workload_mib: 4096,
            engine_mib: Some(6144),
            engine_cpus: None,
            restart: false,
        };
        let mut pending = std::pin::pin!(update_limits(root, change));
        assert!(
            tokio::time::timeout(Duration::from_millis(40), &mut pending)
                .await
                .is_err()
        );
        assert!(!root.join("desktop.grant").exists());
        drop(writer);
        assert_eq!(pending.await?["engine_mib"], 6144);
        assert!(!root.join("cradle.sock").exists());
        Ok(())
    }

    #[tokio::test]
    async fn running_manager_receives_limit_update_instead_of_an_offline_write() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let _manager = file_lock::FileLock::try_acquire(service_lock(root)?)?;
        let listener = UnixListener::bind(root.join("cradle.sock"))?;
        let change = admission::LimitsUpdate {
            environments: 2,
            workload_mib: 4096,
            engine_mib: Some(6144),
            engine_cpus: None,
            restart: false,
        };
        let manager = async {
            let (mut stream, _) = listener.accept().await?;
            let bytes = rpc::line(&mut BufReader::new(&mut stream)).await?.unwrap();
            let message: Value = serde_json::from_slice(&bytes)?;
            assert_eq!(message["tool"], "desktop_limits");
            assert_eq!(message["args"]["engine_mib"], 6144);
            assert_eq!(message["key"], grant(root, "desktop")?);
            stream
                .write_all(b"{\"ok\":false,\"error\":{\"message\":\"reserved\"}}\n")
                .await?;
            Ok::<_, anyhow::Error>(())
        };
        let (reply, mock) = tokio::join!(update_limits(root, change), manager);
        mock?;
        assert_eq!(reply.unwrap_err().to_string(), "reserved");
        assert!(!root.join("limits.json").exists());
        Ok(())
    }

    #[tokio::test]
    async fn legacy_limit_edits_preserve_engine_size_without_starting_a_daemon() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let change = |engine_mib| admission::LimitsUpdate {
            environments: 3,
            workload_mib: 6144,
            engine_mib,
            engine_cpus: None,
            restart: false,
        };
        let full = update_limits(root, change(Some(8192))).await?;
        assert_eq!(full["engine_mib"], 8192);
        assert_eq!(
            update_limits(root, change(None)).await?,
            json!({"environments":3,"workload_mib":6144})
        );
        assert_eq!(admission::Limits::read(root)?.engine_mib, 8192);
        assert!(!root.join("cradle.sock").exists());
        Ok(())
    }

    #[test]
    fn desktop_reports_an_early_start_failure_instead_of_an_expired_lease() {
        let released = rpc::failure("LEASE_EXPIRED", "Lease expired", "Review the lease.");
        let mut status = json!({"ok":true,"data":{"job":{"kind":"start","state":"failed","summary":"Insufficient disk space."}}});
        let failure = desktop_start_error(released.clone(), &status);
        assert_eq!(failure["error"]["code"], "START_FAILED");
        assert_eq!(failure["error"]["message"], "Insufficient disk space.");
        status["data"]["job"]["state"] = json!("passed");
        assert_eq!(desktop_start_error(released.clone(), &status), released);
        assert_eq!(
            desktop_start_error(released.clone(), &Value::Null),
            released
        );
    }

    #[test]
    fn activation_targets_only_outdated_managers() {
        assert!(pending_update(&json!({"projects":[],"desktop_revision":9})));
        assert!(pending_update(&json!({"projects":[]})));
        assert!(pending_update(&json!({"projects":[],"manager_version":1})));
        assert!(!pending_update(
            &json!({"projects":[],"desktop_revision":DESKTOP_REVISION,"build":BUILD})
        ));
        assert!(!pending_update(
            &json!({"projects":[],"desktop_revision":DESKTOP_REVISION+1,"build":BUILD})
        ));
        assert!(!pending_update(&Value::Null));
    }

    #[test]
    fn development_preserves_host_settings() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        assert!(check_action(&state, "--pair").is_ok());
        fs::write(dir.path().join(".cradle-worktree"), "checkout").unwrap();
        for action in [
            "--pair",
            "--unpair",
            "--skills",
            "--remove-skills",
            "--trust",
            "--untrust",
        ] {
            assert!(check_action(&state, action).is_err());
        }
        for action in ["--list", "--start", "--sleep", "--quit"] {
            assert!(check_action(&state, action).is_ok());
        }
    }
}
