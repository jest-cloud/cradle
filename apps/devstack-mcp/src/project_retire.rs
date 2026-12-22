//! Read-only evidence for retiring a linked checkout. Use only local Git refs.
//! Refuse custom drivers. Isolate temporary merge objects from the real repo.
use super::{Project, git, gitdir};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

fn read(path: &Path, args: &[&str]) -> Result<String, &'static str> {
    git(path, args)
        .ok()
        .and_then(|v| String::from_utf8(v).ok())
        .map(|s| s.trim_end_matches('\n').to_owned())
        .ok_or("NOT_MERGED")
}

pub fn evidence(p: &Project, into: Option<&str>) -> Result<Value, &'static str> {
    let dir = &p.root;
    if !p.present() {
        return Err("UNREGISTERED");
    }
    let common = gitdir(dir, "--git-common-dir").map_err(|_| "ACCESS_DENIED")?;
    let mine = gitdir(dir, "--absolute-git-dir").map_err(|_| "ACCESS_DENIED")?;
    if mine.parent() != Some(common.join("worktrees").as_path()) {
        return Err("ACCESS_DENIED");
    }
    let mut other = Vec::new();
    let registry = read(dir, &["worktree", "list", "--porcelain", "-z"])?;
    let mut primary = None;
    for (index, row) in registry.split("\0\0").enumerate() {
        let Some(path) = row
            .split('\0')
            .next()
            .and_then(|v| v.strip_prefix("worktree "))
        else {
            continue;
        };
        if Path::new(path) == dir.as_path() || !Path::new(path).is_dir() {
            continue;
        }
        if let Some(name) = row
            .split('\0')
            .find_map(|s| s.strip_prefix("branch refs/heads/"))
        {
            if index == 0 {
                primary = Some(name)
            }
            other.push(name);
        }
    }
    let branch = read(dir, &["branch", "--show-current"])?;
    if branch.is_empty() || branch != p.branch {
        return Err("NOT_MERGED");
    }
    let target = into.or(primary).ok_or("ACCESS_DENIED")?;
    if target.starts_with('-')
        || target.is_empty()
        || git(dir, &["check-ref-format", &format!("refs/heads/{target}")]).is_err()
    {
        return Err("ACCESS_DENIED");
    }
    let reference = if other.contains(&target) {
        format!("refs/heads/{target}")
    } else if target
        .split_once('/')
        .is_some_and(|(remote, name)| !remote.is_empty() && other.contains(&name))
    {
        format!("refs/remotes/{target}")
    } else {
        return Err("ACCESS_DENIED");
    };
    let config = read(dir, &["config", "--name-only", "--list"])?;
    if config
        .lines()
        .any(|k| k.starts_with("filter.") || k.starts_with("merge.") && k.ends_with(".driver"))
    {
        return Err("ACCESS_DENIED");
    }
    if !read(
        dir,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=normal",
            "--ignore-submodules=none",
        ],
    )?
    .is_empty()
    {
        return Err("UNCOMMITTED_WORK");
    }
    let head = read(dir, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let base = read(
        dir,
        &["rev-parse", "--verify", &format!("{reference}^{{commit}}")],
    )?;
    // A newly-created worktree can be an ancestor without ever having been used.
    let history = read(
        dir,
        &[
            "reflog",
            "show",
            "--format=%H",
            "-n",
            "2",
            &format!("refs/heads/{branch}"),
        ],
    )?;
    if !history.lines().any(|h| h != head) {
        return Err("NOT_MERGED");
    }
    let merged = if git(dir, &["merge-base", "--is-ancestor", &head, &base]).is_ok() {
        "ancestor"
    } else {
        let stage = tempfile::tempdir().map_err(|_| "NOT_MERGED")?;
        let objects = common.join("objects");
        if objects.as_os_str().as_encoded_bytes().contains(&b':') {
            return Err("NOT_MERGED");
        }
        let result = Command::new("/usr/bin/git")
            .current_dir(dir)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .env("GIT_OBJECT_DIRECTORY", stage.path())
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", objects)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "merge-tree",
                "--write-tree",
                &base,
                &head,
            ])
            .output()
            .map_err(|_| "NOT_MERGED")?;
        if !result.status.success()
            || String::from_utf8_lossy(&result.stdout).trim()
                != read(dir, &["rev-parse", &format!("{base}^{{tree}}")])?
        {
            return Err("NOT_MERGED");
        }
        "content"
    };
    if !p.present()
        || read(dir, &["rev-parse", "HEAD"])? != head
        || read(dir, &["rev-parse", &reference])? != base
    {
        return Err("NOT_MERGED");
    }
    Ok(json!({"branch":branch,"commit":head,"into":target,"into_commit":base,"merged":merged}))
}
