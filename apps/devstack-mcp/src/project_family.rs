//! Project membership comes from Git. A project setting can extend an exact
//! configuration to a sibling, but cannot authorize a different recipe.
use super::*;
use crate::profile::{private_folder, workspace};

pub fn members(folder: &Path) -> Result<Vec<(PathBuf, String)>> {
    let list = String::from_utf8(git(folder, &["worktree", "list", "--porcelain", "-z"])?)?;
    let mut paths = Vec::new();
    for row in list.split("\0\0").filter(|r| !r.is_empty()) {
        let mut fields = row.split('\0');
        let path = fields
            .next()
            .and_then(|s| s.strip_prefix("worktree "))
            .context("Invalid Git worktree list")?;
        ensure!(
            !fields.clone().any(|s| s == "bare"),
            "Choose a project with a main worktree."
        );
        ensure!(
            Path::new(path).is_absolute(),
            "Use absolute Git worktree paths."
        );
        let branch = fields
            .find_map(|s| s.strip_prefix("branch refs/heads/"))
            .unwrap_or("detached");
        paths.push((PathBuf::from(path), branch.to_string()));
    }
    ensure!(!paths.is_empty(), "Git did not report a main worktree.");
    Ok(paths)
}

pub fn primary(folder: &Path) -> Result<(PathBuf, usize)> {
    let root = checkout_root(&folder.canonicalize()?)?;
    let paths = members(&root)?;
    let main = &paths[0].0;
    ensure!(
        paths.iter().any(|(p, _)| p == &root)
            && main.canonicalize()? == *main
            && gitdir(main, "--absolute-git-dir")? == gitdir(&root, "--git-common-dir")?,
        "The main worktree is unavailable. Reconnect this project."
    );
    Ok((main.clone(), paths.len()))
}

pub(super) fn hostname(
    name: &str,
    branch: &str,
    id: &str,
    main: bool,
    saved: &[Project],
) -> Result<String> {
    if let Some(old) = saved.iter().find(|p| p.identity == id) {
        let label = old
            .host
            .strip_suffix(".localhost")
            .context("Invalid local address")?;
        ensure!(
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-'),
            "Invalid local address"
        );
        return Ok(old.host.clone());
    }
    let branch = branch
        .replace('/', "--")
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>();
    let branch = branch.trim_matches('-');
    let mut label = if main {
        name.into()
    } else {
        format!(
            "{name}-{}",
            if branch.is_empty() {
                "worktree"
            } else {
                branch
            }
        )
    };
    label.truncate(63);
    for n in [0, 6, 10, 16] {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{}", &id[..n])
        };
        label.truncate(63 - suffix.len());
        let host = format!("{}{suffix}.localhost", label.trim_end_matches('-'));
        if host != "cradle-trust.localhost" && !saved.iter().any(|p| p.host == host) {
            return Ok(host);
        }
    }
    anyhow::bail!("Local address conflict. Check existing projects.")
}

/// Preview files without a header are version one. Unknown versions must
/// never be interpreted as defaults or overwritten by an older editor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Version;
impl From<Version> for u8 {
    fn from(_: Version) -> Self {
        1
    }
}
impl TryFrom<u8> for Version {
    type Error = &'static str;
    fn try_from(value: u8) -> std::result::Result<Self, Self::Error> {
        if value == 1 {
            Ok(Version)
        } else {
            Err("Unsupported configuration version")
        }
    }
}

// Only the version and fingerprints are stored here. Runtime inputs, including
// private environment values, must never be copied into the project defaults.
#[derive(Serialize, Deserialize, PartialEq, Debug)]
#[serde(deny_unknown_fields)]
pub struct Defaults {
    version: u8,
    repository: String,
    pub main: String,
    policy: String,
    #[serde(default)]
    pub removing: bool,
}

impl Defaults {
    pub fn new(p: &Project) -> Result<Self> {
        ensure!(
            p.linkless(),
            "Linked service settings belong to one worktree."
        );
        Ok(Self {
            version: 1,
            removing: false,
            repository: p.repository()?,
            main: p.identity.clone(),
            policy: hash(serde_json::to_vec(&(&p.service, &p.manifest, &p.compose))?),
        })
    }
    pub fn matches(&self, p: &Project) -> bool {
        Self::new(p).is_ok_and(|d| d.repository == self.repository && d.policy == self.policy)
    }
    fn path(state: &Path, repo: &str, create: bool) -> Result<Option<PathBuf>> {
        ensure!(repo.len() == 64 && repo.bytes().all(|b| b.is_ascii_hexdigit()));
        let mut dir = workspace(state);
        for part in ["", "projects", repo] {
            if !part.is_empty() {
                dir.push(part)
            }
            match dir.symlink_metadata() {
                Ok(_) => (),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(None);
                    }
                    private_dir(&dir)?;
                }
                Err(e) => return Err(e.into()),
            }
            private_folder(&dir)?;
        }
        Ok(Some(dir.join("config.yaml")))
    }
    pub fn policy_path(state: &Path, root: &Path, create: bool) -> Result<Option<PathBuf>> {
        Ok(Self::path(state, &repository(root)?, create)?.map(|p| p.with_file_name("cradle.toml")))
    }
    pub fn load(state: &Path, repo: &str) -> Result<Option<Self>> {
        let Some(file) = Self::path(state, repo, false)? else {
            return Ok(None);
        };
        if !file.try_exists()? {
            return Ok(None);
        }
        let m = file.symlink_metadata()?;
        ensure!(
            m.is_file() && m.len() <= 65536,
            "Invalid project configuration file."
        );
        let v: Self = serde_yaml_ng::from_slice(&fs::read(file)?)?;
        ensure!(
            v.version == 1 && v.repository == repo,
            "Project configuration does not match this repository."
        );
        Ok(Some(v))
    }
    pub fn save(&self, state: &Path) -> Result<()> {
        Self::load(state, &self.repository)?;
        atomic(
            &Self::path(state, &self.repository, true)?.unwrap(),
            serde_yaml_ng::to_string(self)?.as_bytes(),
        )
    }
}
/// Preserve the original name used in the legacy identity digest. A real
/// Git move preserves the admin directory. Recreating a worktree does not.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Member {
    #[serde(default)]
    version: Version,
    pub(super) original: PathBuf,
    pub(super) identity: String,
    admin: PathBuf,
}

fn member_directory(state: &Path, repo: &str, create: bool) -> Result<Option<PathBuf>> {
    let Some(config) = Defaults::path(state, repo, create)? else {
        return Ok(None);
    };
    let folder = config.with_file_name("environments");
    if !folder.try_exists()? {
        if !create {
            return Ok(None);
        }
        private_dir(&folder)?;
    }
    private_folder(&folder)?;
    Ok(Some(folder))
}

fn member_path(dir: &Path, admin: &Path) -> Result<PathBuf> {
    Ok(dir.join(format!("{}.yaml", place::Spot::of(admin)?.key())))
}

/// The path that a worktree's identity was made from, if Git moved it since.
pub(super) fn original(state: &Path, repo: &str, identity: &str) -> Option<PathBuf> {
    let dir = member_directory(state, repo, false).ok()??;
    fs::read_dir(dir)
        .ok()?
        .filter_map(|file| read_member(&file.ok()?.path()).ok())
        .find(|member| member.identity == identity)
        .map(|member| member.original)
}

/// Records keep working after a volume is mounted again or a project moves.
pub(super) fn rename_members(state: &Path, repo: &str, trees: &[place::Tree]) -> Result<()> {
    let Some(dir) = member_directory(state, repo, false)? else {
        return Ok(());
    };
    for file in fs::read_dir(&dir)? {
        let path = file?.path();
        if !path.extension().is_some_and(|e| e == "yaml") {
            continue;
        }
        let mut member = read_member(&path)?;
        let Some(tree) = trees.iter().find(|t| t.identity == member.identity) else {
            continue;
        };
        let wanted = dir.join(format!("{}.yaml", tree.git.key()));
        if path == wanted && member.admin == tree.git.path {
            continue;
        }
        member.admin = tree.git.path.clone();
        atomic(&wanted, serde_yaml_ng::to_string(&member)?.as_bytes())?;
        if path != wanted {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn read_member(path: &Path) -> Result<Member> {
    let meta = path.symlink_metadata()?;
    ensure!(meta.is_file() && meta.len() <= 16384);
    Ok(serde_yaml_ng::from_slice(&fs::read(path)?)?)
}

pub(super) fn tracked(state: &Path, common: &Path, admin: &Path) -> Result<Option<Member>> {
    let Some(dir) = member_directory(state, &repository_id(state, common)?, false)? else {
        return Ok(None);
    };
    let mut file = member_path(&dir, admin)?;
    if !file.try_exists()? {
        // Earlier versions named the record after the device number.
        let meta = admin.metadata()?;
        let key = hash(format!("{admin:?}|{}|{}", meta.dev(), meta.ino()));
        file = dir.join(format!("{key}.yaml"));
        if !file.try_exists()? {
            return Ok(None);
        }
    }
    let member = read_member(&file)?;
    ensure!(member.admin == admin && member.original.is_absolute());
    Ok(Some(member))
}

impl Defaults {
    pub fn archive(&self, state: &Path) -> Result<()> {
        let config =
            Self::path(state, &self.repository, false)?.context("Missing project settings")?;
        let dir = config.parent().unwrap();
        ensure!(self.removing && Self::load(state, &self.repository)?.as_ref() == Some(self));
        // A settings directory can contain user-created files. Keep these
        // recoverable outside the active registry, without following links.
        fs::rename(dir, dir.with_file_name(id("removed")))?;
        Ok(())
    }

    pub fn remember(&self, state: &Path, p: &Project) -> Result<()> {
        if p.identity == self.main {
            return Ok(());
        }
        let admin = gitdir(&p.root, "--absolute-git-dir")?;
        let common = gitdir(&p.root, "--git-common-dir")?;
        ensure!(
            repository_id(state, &common)? == self.repository
                && admin.parent() == Some(common.join("worktrees").as_path())
        );
        if let Some(member) = tracked(state, &common, &admin)? {
            ensure!(member.identity == p.identity);
            return Ok(());
        }
        let dir = member_directory(state, &self.repository, true)?.unwrap();
        let file = member_path(&dir, &admin)?;
        let member = Member {
            version: Version,
            identity: p.identity.clone(),
            original: p.root.clone(),
            admin,
        };
        ensure!(p.present());
        atomic(&file, serde_yaml_ng::to_string(&member)?.as_bytes())
    }

    // Neither a missing folder nor an unavailable Git inventory proves
    // deletion. Also require Git to have removed its own registration.
    pub fn removed(
        &self,
        state: &Path,
        main: &Project,
        saved: &[Project],
    ) -> Result<Vec<(Project, PathBuf)>> {
        let Some(dir) = member_directory(state, &self.repository, false)? else {
            return Ok(vec![]);
        };
        let mut result = Vec::new();
        for file in fs::read_dir(dir)? {
            let path = file?.path();
            if !path.extension().is_some_and(|e| e == "yaml") {
                continue;
            }
            let record = read_member(&path)?;
            if record.admin.parent() != Some(main.root.join(".git/worktrees").as_path())
                || record.admin.try_exists()?
            {
                continue;
            }
            if let Some(p) = saved
                .iter()
                .find(|p| p.identity == record.identity && p.identity != main.identity)
                && matches!(p.root.symlink_metadata(),Err(e) if e.kind()==std::io::ErrorKind::NotFound)
                && p.linkless()
                && main.present()
                && self.matches(main)
                && !members(&main.root)?.iter().any(|(root, _)| root == &p.root)
                && !record.admin.try_exists()?
            {
                result.push((p.clone(), path));
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn git_order_and_defaults_are_repository_specific() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let base = temp.path().canonicalize()?;
        let root = base.join("demo");
        fs::create_dir(&root)?;
        git(&root, &["init", "-q", "-b", "trunk"])?;
        fs::write(
            root.join("compose.yaml"),
            "services:\n  web: {image: nginx, ports: ['80']}\n",
        )?;
        git(&root, &["add", "compose.yaml"])?;
        git(
            &root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "initial",
            ],
        )?;
        git(&root, &["branch", "no-folder"])?;
        let linked = base.join("with space");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "feat/new-view",
                linked.to_str().unwrap(),
            ],
        )?;
        git(&root, &["worktree", "add", "-q", "--detach", "../other"])?;
        assert_eq!(primary(&linked)?, (root.clone(), 3));
        let main = Project::discover(&root)?;
        let child = Project::discover(&linked)?;
        assert_eq!(main.host, "demo.localhost");
        assert_eq!(child.host, "demo-feat--new-view.localhost");
        let cfg = Defaults::new(&main)?;
        cfg.save(&base)?;
        assert_eq!(Defaults::load(&base, &main.repository()?)?.unwrap(), cfg);
        assert!(cfg.matches(&child));
        assert!(cfg.matches(&Project::discover(&base.join("other"))?));
        fs::write(
            linked.join("compose.yaml"),
            "services:\n  web: {image: other, ports: ['80']}\n",
        )?;
        assert!(!cfg.matches(&Project::discover(&linked)?));
        let clone = base.join("another/demo");
        fs::create_dir_all(&clone)?;
        git(&clone, &["init", "-q"])?;
        fs::copy(root.join("compose.yaml"), clone.join("compose.yaml"))?;
        assert!(!cfg.matches(&Project::discover(&clone)?));
        assert!(Defaults::load(&base, &repository(&clone)?)?.is_none());
        Ok(())
    }
    #[test]
    fn urls_reserve_only_collisions_and_preserve_assigned_names() -> Result<()> {
        let old = crate::preview::testing::project("demo-feat--a-b.localhost");
        let id = hash("new");
        let existing = std::slice::from_ref(&old);
        assert_eq!(hostname("demo", "feat/a-b", &id, false, &[])?, old.host);
        assert_eq!(
            hostname("demo", "FEAT--a-b", &id, false, existing)?,
            format!("demo-feat--a-b-{}.localhost", &id[..6])
        );
        assert_ne!(hostname("demo", "fix/a-b", &id, false, existing)?, old.host);
        assert_eq!(
            hostname("demo", "renamed", &old.identity, false, existing)?,
            old.host
        );
        assert_eq!(
            hostname("demo", &"z".repeat(100), &id, false, existing)?
                .split('.')
                .next()
                .unwrap()
                .len(),
            63
        );
        Ok(())
    }
}
