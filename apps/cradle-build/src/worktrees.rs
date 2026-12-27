//! Native Cradle development builds. The primary checkout controls only
//! explicitly started, linked builds. No paths or PIDs come from the webview.
use anyhow::{Context, Result, bail, ensure};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    process::Command,
    time::{sleep, timeout},
};

const APP: &str = "dist/Cradle Build.app";
const CONTROL: &str = "dist/state/lab.sock";
const MANAGER: &str = "dist/state/cradle.sock";
const MARKER: &str = "dist/.cradle-worktree";

fn checkout() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let root = exe.ancestors().nth(5)?;
    exe.ends_with("dist/Cradle Build.app/Contents/MacOS/cradle-build")
        .then(|| root.to_owned())
}

pub fn development() -> Option<PathBuf> {
    checkout().filter(|root| root.join(MARKER).is_file())
}

fn lock(path: &Path) -> Result<File> {
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    file.try_lock().context("This worktree is already in use")?;
    Ok(file)
}

// Only development dashboards listen here, inside their private manager
// directory. Hold the lock before clearing a socket left by a crashed build.
pub struct Controls {
    _lock: File,
    listener: UnixListener,
    path: PathBuf,
}
impl Drop for Controls {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
impl Controls {
    pub async fn bind(test: bool) -> Result<Option<Self>> {
        let Some(root) = development().filter(|_| !test) else {
            return Ok(None);
        };
        let guard = lock(&root.join("dist/lab.lock"))?;
        crate::projects::summary().await?;
        let path = root.join(CONTROL);
        if path.try_exists()? {
            fs::remove_file(&path)?;
        }
        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok(Some(Self {
            _lock: guard,
            listener,
            path,
        }))
    }
    pub async fn accept(controls: &Option<Self>) -> Result<UnixStream> {
        match controls {
            Some(c) => Ok(c.listener.accept().await?.0),
            None => std::future::pending().await,
        }
    }
}

// The controller serializes requests with its ordinary desktop commands.
// A busy or unresponsive dashboard is never force-quit.
pub async fn handle(mut client: UnixStream, show: impl FnOnce()) -> bool {
    let Ok(Ok(op)) = timeout(Duration::from_secs(1), client.read_u8()).await else {
        return false;
    };
    match op {
        b'?' => {}
        b'+' => show(),
        b'-' => {
            // After a long test the caller may already have timed out. Require
            // a live confirmation before touching the development manager.
            if client.write_u8(b'-').await.is_err()
                || !matches!(
                    timeout(Duration::from_secs(1), client.read_u8()).await,
                    Ok(Ok(b'-'))
                )
            {
                return false;
            }
            if crate::projects::shutdown().await.is_err() {
                let _ = client.write_u32(0).await;
                return false;
            }
        }
        _ => return false,
    }
    let _ = client.write_u32(std::process::id()).await;
    op == b'-'
}

pub struct Build {
    pub root: PathBuf,
    pub branch: String,
    pub id: String,
    approval: PathBuf,
}

impl Build {
    async fn request(&self, op: u8) -> Result<Option<u32>> {
        let exchange = async {
            let mut socket = match UnixStream::connect(self.root.join(CONTROL)).await {
                Ok(s) => s,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(e.into()),
            };
            socket.write_u8(op).await?;
            if op == b'-' {
                ensure!(
                    socket.read_u8().await? == op,
                    "Unexpected dashboard response"
                );
                socket.write_u8(op).await?;
            }
            let pid = socket.read_u32().await?;
            ensure!(
                pid != 0,
                "Sleep this development build’s active environments before stopping it."
            );
            Ok(Some(pid))
        };
        timeout(
            Duration::from_secs(if op == b'?' { 1 } else { 6 }),
            exchange,
        )
        .await
        .context("Development dashboard busy. Retry after its current operation.")?
    }
    fn approved(&self) -> bool {
        fs::read_to_string(&self.approval).is_ok_and(|path| Path::new(&path) == self.root)
    }
    pub fn label(&self) -> String {
        let folder = self.root.file_name().unwrap_or_default().to_string_lossy();
        folder
            .strip_prefix("cradle-")
            .filter(|name| !name.is_empty())
            .unwrap_or(&folder)
            .to_owned()
    }
    pub fn bridge(&self) -> PathBuf {
        self.root.join("dist/devstack-mcp")
    }
    async fn has_manager(&self) -> bool {
        UnixStream::connect(self.root.join(MANAGER)).await.is_ok()
    }
    async fn status(&self) -> Value {
        let pid = self.request(b'?').await;
        let manager = self.has_manager().await;
        let state = match pid {
            Ok(Some(_)) if manager => "running",
            Ok(Some(_)) => "dashboard only",
            Ok(None) if manager => "manager only",
            Ok(None) => "stopped",
            Err(_) => "busy",
        };
        json!({"root":self.root,"id":self.id,"branch":self.branch,"state":state,
            "pid":pid.ok().flatten(),"manager":manager})
    }
    async fn stop(&self) -> Result<()> {
        if self.request(b'-').await?.is_none() && self.has_manager().await {
            // The user may have quit the dashboard and kept environments alive.
            let out = Command::new(self.bridge()).arg("--quit").output().await?;
            ensure!(
                out.status.success() && serde_json::from_slice::<Value>(&out.stdout)?["ok"] == true,
                "Open this development build and sleep its active environments first."
            );
        }
        for _ in 0..100 {
            if lock(&self.root.join("dist/lab.lock")).is_ok()
                && (!self.root.join(MANAGER).exists()
                    || lock(&self.root.join("dist/state/service.lock")).is_ok())
            {
                return Ok(());
            }
            sleep(Duration::from_millis(50)).await;
        }
        bail!("The development build is still stopping.")
    }
    async fn run(&self, action: &str) -> Result<()> {
        let _guard = lock(&self.root.join("dist/control.lock"))?;
        if matches!(action, "restart" | "stop") {
            self.stop().await?;
            if action == "stop" {
                return Ok(());
            }
        }
        ensure!(
            matches!(action, "start" | "restart" | "show"),
            "Unknown worktree action"
        );
        let op = if action == "show" { b'+' } else { b'?' };
        if self.request(op).await?.is_some() {
            return Ok(());
        }
        ensure!(action != "show", "Start the worktree first.");
        ensure!(
            Command::new("/usr/bin/open")
                .args(["-g", "-n"])
                .arg(self.root.join(APP))
                .status()
                .await?
                .success(),
            "Could not open the development bundle."
        );
        for _ in 0..120 {
            sleep(Duration::from_millis(100)).await;
            if self.request(b'?').await?.is_some() {
                return Ok(());
            }
        }
        bail!("The development dashboard did not become ready. Rebuild this checkout and retry.")
    }
}

// A Git entry is display metadata, never authority to run a binary. Keep
// unbuilt and unavailable paths out of every operation that accepts an ID.
#[derive(Default)]
struct Catalog {
    primary: Option<Value>,
    builds: Vec<Build>,
    read_only: Vec<Value>,
}

// Only the native build catalog below can grant controls. Project discovery
// reads Git metadata without probing any listed worktree for binaries.
fn entries(porcelain: &str) -> impl Iterator<Item = (&str, &str)> {
    porcelain.split("\0\0").filter_map(|entry| {
        let mut fields = entry.split('\0');
        let path = fields.next()?.strip_prefix("worktree ")?;
        if fields.clone().any(|s| s == "bare") {
            return None;
        }
        let branch = fields
            .find_map(|s| s.strip_prefix("branch refs/heads/"))
            .unwrap_or("detached");
        Some((path, branch))
    })
}

fn catalog(host: &Path, porcelain: &str) -> Catalog {
    let mut result = Catalog::default();
    for (path, branch) in entries(porcelain) {
        let root = PathBuf::from(path);
        let mut row = json!({"root":root,"branch":branch});
        if root == host {
            result.primary = Some(row);
            continue;
        }
        let meta = root.join(".git").symlink_metadata();
        if let Ok(meta) = meta
            && meta.is_file()
        {
            if valid_layout(&root)
                && root
                    .join(MARKER)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() == path.len() as u64 + 1)
                && fs::read_to_string(root.join(MARKER)).ok().as_deref()
                    == Some(&format!("{path}\n"))
            {
                let Ok(volume) = cradle_engine::volume::id(&root.join(".git")) else {
                    continue;
                };
                let approvals = host.join("dist/state/worktrees");
                let id = format!("{volume}-{:x}", meta.ino());
                let approval = approvals.join(&id);
                // Earlier builds used the device number, which can change each
                // time a drive connects.
                let earlier = approvals.join(format!("{:x}-{:x}", meta.dev(), meta.ino()));
                if earlier.is_file() && !approval.exists() {
                    let _ = fs::rename(earlier, &approval);
                }
                result.builds.push(Build {
                    root,
                    branch: branch.into(),
                    id,
                    approval,
                });
                continue;
            }
            row["state"] = json!("unbuilt");
        } else {
            row["state"] = json!("unavailable");
        }
        result.read_only.push(row);
    }
    result
}

async fn git_worktrees(root: &Path) -> Result<String> {
    let output = Command::new("/usr/bin/git")
        .env_clear()
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(root)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(["worktree", "list", "--porcelain", "-z"])
        .kill_on_drop(true)
        .output()
        .await?;
    ensure!(
        output.status.success(),
        "Could not list linked Git worktrees"
    );
    Ok(String::from_utf8(output.stdout)?)
}

async fn discover() -> Result<Catalog> {
    let Some(host) = checkout().filter(|root| root.join(".git").is_dir()) else {
        return Ok(Catalog::default());
    };
    Ok(catalog(&host, &git_worktrees(&host).await?))
}

// An enrolled linked checkout is enough to discover the primary and its
// siblings. Git lists the primary first, even when invoked from a sibling.
// Never pass these entries to catalog(), or run commands in discovered paths.
pub(crate) async fn repositories(dashboard: &mut Value) {
    let mut known = BTreeSet::new();
    let mut groups = Vec::new();
    let labs = dashboard["labs"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if dashboard["primary"]["root"].is_string() {
        let rows: Vec<_> = std::iter::once(&dashboard["primary"])
            .chain(labs)
            .filter_map(|row| {
                let root = row["root"].as_str()?;
                known.insert(root.to_owned());
                Some(json!({"root":root,"branch":row["branch"]}))
            })
            .collect();
        groups.push(Value::Array(rows));
    }
    let seeds: BTreeSet<_> = std::iter::once(&*dashboard)
        .chain(labs)
        .filter_map(|manager| manager["projects"].as_array())
        .flatten()
        .filter(|p| p["missing"] != true)
        .filter_map(|p| p["root"].as_str())
        .collect();
    let mut incomplete = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    for root in seeds {
        if known.contains(root) {
            continue;
        }
        if tokio::time::Instant::now() >= deadline {
            incomplete = true;
            break;
        }
        let path = Path::new(root);
        if !path.is_absolute() || !path.canonicalize().is_ok_and(|p| p == path) {
            incomplete = true;
            continue;
        }
        let Ok(Ok(list)) = tokio::time::timeout_at(deadline, git_worktrees(path)).await else {
            incomplete = true;
            continue;
        };
        if !entries(&list).any(|(p, _)| p == root) {
            incomplete = true;
            continue;
        }
        let rows = entries(&list)
            .filter(|(p, _)| known.insert((*p).to_owned()))
            .map(|(root, branch)| json!({"root":root,"branch":branch}))
            .collect();
        groups.push(Value::Array(rows));
    }
    dashboard["repositories"] = Value::Array(groups);
    if incomplete {
        dashboard["discovery_error"] = json!(true);
    }
}

/// Add the date of the last work to each checkout.
pub(crate) async fn dates(dashboard: &mut Value) {
    let rows = || dashboard["repositories"].as_array().into_iter().flatten();
    let roots = rows()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|row| Some(PathBuf::from(row["root"].as_str()?)))
        .collect();
    let times = crate::edited::times(roots, Duration::from_secs(30)).await;
    let groups = dashboard["repositories"].as_array_mut();
    for row in groups
        .into_iter()
        .flatten()
        .filter_map(Value::as_array_mut)
        .flatten()
    {
        let at = row["root"].as_str().and_then(|r| times.get(Path::new(r)));
        row["edited"] = json!(at);
    }
}

async fn builds() -> Result<Vec<Build>> {
    Ok(discover().await?.builds)
}

fn valid_layout(root: &Path) -> bool {
    [
        "dist",
        "dist/devstack-mcp",
        "dist/Cradle Build.app/Contents/MacOS/cradle-build",
    ]
    .iter()
    .all(|name| {
        let path = root.join(name);
        path.canonicalize().is_ok_and(|p| p == path)
            && (if *name == "dist" {
                path.is_dir()
            } else {
                path.is_file()
            })
    }) && !root.join("dist/state").is_symlink()
}

impl Catalog {
    async fn rows(self, with_projects: bool) -> Vec<Value> {
        let mut rows: Vec<Value> = stream::iter(self.builds)
            .map(|build| async move {
                if !build.approved() {
                    return json!({"root":build.root,"branch":build.branch,"state":"not approved"});
                }
                let mut row = build.status().await;
                if with_projects && row["manager"] == true {
                    let data = crate::projects::dashboard(&build.bridge()).await;
                    for (key, value) in data {
                        row[key] = value;
                    }
                }
                row
            })
            .buffered(6)
            .collect()
            .await;
        rows.extend(self.read_only);
        rows
    }
}

pub async fn list(with_projects: bool) -> Result<(Option<Value>, Vec<Value>)> {
    let mut catalog = discover().await?;
    Ok((catalog.primary.take(), catalog.rows(with_projects).await))
}

// Browsing the menu or dashboard must not launch stopped development managers.
// Include a live manager even if its development window has been closed.
pub async fn running() -> Result<Vec<Build>> {
    let mut running = vec![];
    for build in builds().await?.into_iter().filter(Build::approved) {
        if build.has_manager().await {
            running.push(build);
        }
    }
    Ok(running)
}

async fn approved(id: &str) -> Result<Build> {
    builds()
        .await?
        .into_iter()
        .find(|b| b.id == id && b.approved())
        .context("Refresh the list of Cradle worktrees.")
}

// Resolve again at click time. An ID from a stale view must never fall
// through to the primary manager, even when project IDs are identical.
pub async fn manager(id: &str) -> Result<Build> {
    let build = approved(id).await?;
    ensure!(
        build.has_manager().await,
        "This Cradle manager is no longer running."
    );
    Ok(build)
}

pub async fn desktop(action: &str, id: &str) -> Result<()> {
    approved(id).await?.run(action).await
}

pub async fn cli(mut args: impl Iterator<Item = String>) -> Result<()> {
    let action = args
        .next()
        .context("Expected list, start, status, show, restart or stop")?;
    if action == "list" {
        println!("{}", json!(list(false).await?.1));
        return Ok(());
    }
    let root = PathBuf::from(args.next().context("Expected a worktree path")?).canonicalize()?;
    let build = builds()
        .await?
        .into_iter()
        .find(|b| b.root == root)
        .context("Select a linked Cradle worktree built with tools/build-mac.sh.")?;
    if action != "status" {
        ensure!(
            action == "start" || build.approved(),
            "Start this worktree first."
        );
        build.run(&action).await?;
        if action == "start" && !build.approved() {
            fs::create_dir_all(build.approval.parent().unwrap())?;
            fs::write(&build.approval, build.root.as_os_str().as_encoded_bytes())?;
        }
    }
    println!("{}", build.status().await);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn enrolled_sibling_discovers_one_repository_without_build_authority() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().canonicalize().unwrap();
        let primary = dir.join("store");
        let linked = dir.join("other folder");
        let detached = dir.join("detached");
        for args in [
            &["init", "-b", "main", "store"][..],
            &[
                "-C",
                "store",
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--allow-empty",
                "-m",
                "test",
            ],
            &[
                "-C",
                "store",
                "worktree",
                "add",
                "-b",
                "item",
                "../other folder",
            ],
            &["-C", "store", "worktree", "add", "--detach", "../detached"],
        ] {
            let output = Command::new("/usr/bin/git")
                .env_clear()
                .current_dir(&dir)
                .args(args)
                .output()
                .await
                .unwrap();
            assert!(output.status.success(), "{:?}", output.stderr);
        }
        let mut dashboard = json!({
            "primary":{"root":"/lab","branch":"main"},
            "labs":[{"root":"/lab-2","branch":"test","id":"a-b","projects":[{"root":linked}]}],
            "projects":[{"root":"/lab-2"},{"root":linked},{"root":primary,"missing":true}]
        });
        repositories(&mut dashboard).await;
        assert!(dashboard["discovery_error"].is_null());
        assert_eq!(
            dashboard["repositories"],
            json!([
                [{"root":"/lab","branch":"main"},{"root":"/lab-2","branch":"test"}],
                [{"root":primary,"branch":"main"},{"root":detached,"branch":"detached"},{"root":linked,"branch":"item"}]
            ])
        );
        dashboard["projects"] = json!([{"root":dir.join("gone")},{"root":primary}]);
        repositories(&mut dashboard).await;
        assert_eq!(dashboard["repositories"].as_array().unwrap().len(), 2);
        assert_eq!(dashboard["discovery_error"], true);
    }

    #[tokio::test]
    async fn only_an_approved_running_checkout_is_queried() {
        let base = tempfile::tempdir().unwrap();
        let base_path = base.path().canonicalize().unwrap();
        let host = base_path.join("primary");
        let root = base_path.join("lab");
        let porcelain = format!(
            "worktree {}\0branch refs/heads/main\0\0worktree {}\0detached\0\0",
            host.display(),
            root.display()
        );
        let scan = || catalog(&host, &porcelain);
        let view = scan();
        assert_eq!(view.primary.unwrap()["branch"], "main");
        assert_eq!(view.read_only[0]["state"], "unavailable");
        fs::create_dir_all(root.join("dist/state")).unwrap();
        fs::write(root.join(".git"), "gitdir: lab").unwrap();
        assert_eq!(scan().read_only[0]["state"], "unbuilt");
        fs::create_dir_all(root.join(APP).join("Contents/MacOS")).unwrap();
        fs::write(root.join(APP).join("Contents/MacOS/cradle-build"), "").unwrap();
        fs::write(root.join(MARKER), format!("{}\n", root.display())).unwrap();
        let bridge = root.join("dist/devstack-mcp");
        fs::write(
            &bridge,
            r#"#!/bin/sh
echo "$1" >> "$0.calls"
echo '{"data":{"manager_version":1,"projects":[]}}'
"#,
        )
        .unwrap();
        fs::set_permissions(&bridge, fs::Permissions::from_mode(0o700)).unwrap();

        let mut view = scan();
        let build = view.builds.pop().unwrap();
        let calls = root.join("dist/devstack-mcp.calls");
        let listener = UnixListener::bind(root.join(MANAGER)).unwrap();
        let rows = scan().rows(true).await;
        assert_eq!(rows[0]["branch"], "detached");
        assert_eq!(rows[0]["state"], "not approved");
        assert!(rows[0].get("id").is_none() && !calls.exists());

        fs::create_dir_all(build.approval.parent().unwrap()).unwrap();
        fs::write(&build.approval, host.to_str().unwrap()).unwrap();
        assert_eq!(scan().rows(true).await[0]["state"], "not approved");
        fs::write(&build.approval, root.to_str().unwrap()).unwrap();
        let rows = scan().rows(true).await;
        assert_eq!(rows[0]["state"], "manager only");
        assert_eq!(rows[0]["updated"], true);
        assert_eq!(rows[0]["projects"], json!([]));
        assert_eq!(rows[0]["resources"]["services"], json!([]));

        drop(listener);
        assert_eq!(scan().rows(true).await[0]["state"], "stopped");
        assert_eq!(fs::read_to_string(calls).unwrap(), "--list\n");

        // A symlink to another executable cannot reuse approval.
        fs::remove_file(&bridge).unwrap();
        std::os::unix::fs::symlink("/bin/true", &bridge).unwrap();
        assert!(scan().builds.is_empty());
        assert_eq!(scan().read_only[0]["state"], "unbuilt");
    }

    #[tokio::test]
    async fn show_only_activates_the_addressed_dashboard() {
        for (op, expected) in [(b'?', false), (b'+', true)] {
            let (mut host, lab) = UnixStream::pair().unwrap();
            let mut shown = false;
            host.write_u8(op).await.unwrap();
            assert!(!handle(lab, || shown = true).await);
            assert_eq!(host.read_u32().await.unwrap(), std::process::id());
            assert_eq!(shown, expected);
        }
    }

    #[tokio::test]
    async fn stale_stop_and_unknown_requests_do_not_close_the_dashboard() {
        for op in *b"-x" {
            let (mut host, lab) = UnixStream::pair().unwrap();
            host.write_u8(op).await.unwrap();
            drop(host);
            assert!(!handle(lab, || panic!("unexpected activation")).await);
        }
    }
}
