//! When someone last worked in a checkout: its newest uncommitted edit, commit
//! or branch change. Opening an app or starting an environment doesn't count.
use futures_util::{StreamExt, stream};
use std::{
    collections::HashMap,
    fs,
    io::{Read, Seek, SeekFrom},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{process::Command, time::timeout};

/// When each checkout was read, and what the reading found.
type Seen = HashMap<PathBuf, (Instant, Option<i64>)>;
static SEEN: Mutex<Option<Seen>> = Mutex::new(None);

/// Seconds since 1970 for each readable checkout. Readings younger than `fresh`
/// are reused, since a large repository takes Git a moment.
pub async fn times(roots: Vec<PathBuf>, fresh: Duration) -> HashMap<PathBuf, i64> {
    let known = SEEN.lock().unwrap().clone().unwrap_or_default();
    let read = |root: PathBuf| {
        let earlier = known.get(&root).copied();
        async move {
            let entry = match earlier {
                Some(entry) if entry.0.elapsed() < fresh => entry,
                _ => (Instant::now(), time(&root).await),
            };
            (root, entry)
        }
    };
    let entries: Vec<_> = stream::iter(roots.into_iter().map(read))
        .buffer_unordered(4)
        .collect()
        .await;
    let mut seen = SEEN.lock().unwrap();
    let seen = seen.get_or_insert_default();
    entries
        .into_iter()
        .filter_map(|(root, entry)| {
            seen.insert(root.clone(), entry);
            Some((root, entry.1?))
        })
        .collect()
}

async fn time(root: &Path) -> Option<i64> {
    let git = git_dir(root)?;
    // Neither command compares contents, so no filter from the project runs.
    let (changed, added) = tokio::join!(
        list(root, &["diff-files", "--name-only", "-z"]),
        list(root, &["ls-files", "--others", "--exclude-standard", "-z"])
    );
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || {
        [changed, added]
            .concat()
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .take(5000)
            .filter_map(|name| {
                let path = root.join(std::ffi::OsStr::from_bytes(name));
                seconds(path.symlink_metadata().ok()?.modified().ok()?)
            })
            .chain(moved(&git))
            .max()
    })
    .await
    .ok()?
}

fn seconds(time: SystemTime) -> Option<i64> {
    let time = time.duration_since(UNIX_EPOCH).ok()?.as_secs();
    i64::try_from(time).ok()
}

fn git_dir(root: &Path) -> Option<PathBuf> {
    let git = root.join(".git");
    if git.symlink_metadata().ok()?.is_dir() {
        return Some(git);
    }
    let text = fs::read_to_string(&git).ok()?;
    Some(root.join(text.strip_prefix("gitdir: ")?.trim_end()))
}

/// The time of the last commit, checkout, merge or reset. Git's cleanup
/// rewrites the file, so its own date says nothing.
fn moved(git: &Path) -> Option<i64> {
    let mut file = fs::File::open(git.join("logs/HEAD")).ok()?;
    let size = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(8192))).ok()?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).ok()?;
    let tail = String::from_utf8_lossy(&tail);
    let entry = tail.lines().last()?.split('\t').next()?;
    entry.rsplit(' ').nth(1)?.parse().ok()
}

async fn list(root: &Path, args: &[&str]) -> Vec<u8> {
    let read = Command::new("/usr/bin/git")
        .env_clear()
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(root)
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .kill_on_drop(true)
        .output();
    match timeout(Duration::from_secs(4), read).await {
        Ok(Ok(out)) if out.status.success() => out.stdout,
        _ => Vec::new(),
    }
}

/// A date for the menu, which can stay up for days without a change. Only
/// today's edits need a time.
pub fn label(at: i64) -> String {
    let local = |at: i64| {
        // SAFETY: an all-zero tm is valid, and both pointers outlive the call.
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        unsafe { libc::localtime_r(&at, &mut tm) };
        tm
    };
    let now = seconds(SystemTime::now()).unwrap_or(at);
    let (then, today) = (local(at), local(now));
    let same = |a: &libc::tm, b: &libc::tm| (a.tm_year, a.tm_yday) == (b.tm_year, b.tm_yday);
    if same(&then, &today) {
        let hour = (then.tm_hour + 11) % 12 + 1;
        let half = if then.tm_hour < 12 { "AM" } else { "PM" };
        return format!("Today {hour}:{:02} {half}", then.tm_min);
    }
    if same(&then, &local(now - 86400)) {
        return "Yesterday".into();
    }
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let day = format!("{} {}", MONTHS[then.tm_mon as usize % 12], then.tm_mday);
    if then.tm_year == today.tm_year {
        day
    } else {
        format!("{day}, {}", then.tm_year + 1900)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn edits_and_commits_count_but_ignored_files_and_git_cleanup_do_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let git = |args: &'static [&'static str], date: &'static str| {
            let ok = std::process::Command::new("/usr/bin/git")
                .env_clear()
                .env("GIT_COMMITTER_DATE", date)
                .current_dir(&root)
                .args(["-c", "user.name=Test", "-c", "user.email=test@example.org"])
                .args(args)
                .output()
                .unwrap();
            assert!(ok.status.success(), "{ok:?}");
        };
        let touch = |name: &str, at: u64| {
            fs::write(root.join(name), name).unwrap();
            let file = fs::File::options()
                .write(true)
                .open(root.join(name))
                .unwrap();
            file.set_modified(UNIX_EPOCH + Duration::from_secs(at))
                .unwrap();
        };
        assert_eq!(time(&root).await, None);
        git(&["init", "-b", "main"], "");
        touch(".gitignore", 1000);
        touch("app.js", 1000);
        git(&["add", "."], "");
        git(&["commit", "-m", "a\tb 9 9"], "1700000000 +0000");
        assert_eq!(time(&root).await, Some(1_700_000_000));
        fs::write(root.join(".git/info/exclude"), "cache\n").unwrap();
        touch("cache", 1_800_000_000);
        git(&["reflog", "expire", "--expire=never", "--all"], "");
        assert_eq!(time(&root).await, Some(1_700_000_000));
        touch("new.js", 1_700_000_100);
        assert_eq!(time(&root).await, Some(1_700_000_100));
        touch("app.js", 1_700_000_200);
        assert_eq!(time(&root).await, Some(1_700_000_200));
        // Several windows and the menu share a reading.
        let day = Duration::from_secs(86400);
        let first = times(vec![root.clone()], day).await;
        touch("app.js", 1_700_000_300);
        assert_eq!(times(vec![root.clone()], day).await, first);
        assert_eq!(
            times(vec![root.clone()], Duration::ZERO).await[&root],
            1_700_000_300
        );
    }

    #[test]
    fn only_a_recent_date_is_relative() {
        let now = seconds(SystemTime::now()).unwrap();
        assert!(label(now).starts_with("Today "));
        assert_eq!(label(now - 86400), "Yesterday");
        assert_eq!(label(1_600_000_000).split(", ").nth(1), Some("2020"));
    }
}
