//! Enrollment comes from the desktop or stack_add. A client can only use a
//! registered Git checkout. No manifest in that checkout grants permissions.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

#[path = "project_family.rs"]
pub mod family;
#[path = "project_place.rs"]
pub mod place;
#[path = "project_retire.rs"]
pub mod retire;

pub fn hash(data: impl AsRef<[u8]>) -> String {
    use std::fmt::Write;
    Sha256::digest(data)
        .iter()
        .fold(String::new(), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}
pub fn id(prefix: &str) -> String {
    let mut data = [0; 24];
    getrandom::fill(&mut data).expect("OS randomness unavailable");
    format!("{prefix}_{}", &hash(data)[..40])
}
pub fn private_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path)?;
    let meta = path.symlink_metadata()?;
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() },
        "state directory ownership mismatch"
    );
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}
pub fn atomic(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut staged = tempfile::NamedTempFile::new_in(path.parent().context("missing parent")?)?;
    staged.write_all(data)?;
    staged.as_file().sync_all()?;
    staged.persist(path)?;
    Ok(())
}
pub(crate) fn git(folder: &Path, args: &[&str]) -> Result<Vec<u8>> {
    // Resolve Apple's developer-tool shim once. Running the shim for each
    // worktree can trigger hundreds of redundant toolchain lookups.
    static GIT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let binary = GIT.get_or_init(|| {
        Command::new("/usr/bin/xcrun")
            .current_dir("/")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .args(["--find", "git"])
            .output()
            .ok()
            .filter(|s| s.status.success())
            .and_then(|s| String::from_utf8(s.stdout).ok())
            .map(|s| PathBuf::from(s.trim()))
            .filter(|p| p.is_absolute() && p.ends_with("usr/bin/git") && p.is_file())
            .unwrap_or_else(|| PathBuf::from("/usr/bin/git"))
    });
    let output = Command::new(binary)
        .current_dir(folder)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .args([
            "--no-pager",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()?;
    ensure!(output.status.success(), "Select a local Git checkout");
    Ok(output.stdout)
}
fn gitdir(path: &Path, flag: &str) -> Result<PathBuf> {
    let out = git(path, &["rev-parse", "--path-format=absolute", flag])?;
    Ok(Path::new(std::str::from_utf8(&out)?.trim_end()).canonicalize()?)
}
pub(crate) fn identity(root: &Path) -> Result<String> {
    Ok(git_identity(&crate::state()?, root)?.identity)
}

struct Checkout {
    identity: String,
    common: PathBuf,
    git_dir: PathBuf,
}
impl Checkout {
    fn main(&self) -> bool {
        self.git_dir == self.common
    }
}

fn git_identity(state: &Path, root: &Path) -> Result<Checkout> {
    let output = String::from_utf8(git(
        root,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--absolute-git-dir",
            "--git-common-dir",
        ],
    )?)?;
    let mut paths = output.lines();
    let mut next = || -> Result<PathBuf> {
        Ok(Path::new(paths.next().context("Invalid Git path")?).canonicalize()?)
    };
    ensure!(next()? == root, "Checkout moved");
    let git_dir = next()?;
    let common = next()?;
    ensure!(paths.next().is_none(), "Unexpected Git paths");
    let registry = git(root, &["worktree", "list", "--porcelain", "-z"])?;
    ensure!(
        registry
            .split(|b| *b == 0)
            .any(|x| x.strip_prefix(b"worktree ") == Some(root.as_os_str().as_encoded_bytes())),
        "Git checkout is no longer registered"
    );
    let identity = checkout_identity(state, root, &common, &git_dir)?;
    Ok(Checkout {
        identity,
        common,
        git_dir,
    })
}

fn checkout_identity(state: &Path, root: &Path, common: &Path, git_dir: &Path) -> Result<String> {
    let place = place::at(state, common)?;
    let main = git_dir == common;
    let spot = place::Spot::of(git_dir)?;
    let saved = place
        .as_ref()
        .and_then(|p| p.tree(&spot))
        .filter(|tree| !main || tree.root == root);
    let device = fs::metadata(git_dir)?.dev();
    let at = |path: &Path| place::first_identity(path, common, git_dir, device, spot.inode);
    if root
        .parent()
        .is_some_and(|p| p.ends_with(".cradle/worktrees"))
    {
        let repo = repository_id(state, common)?;
        let moved = crate::profile::moved_checkout(state, root, &repo, saved)?;
        // Git worktree move preserves the administration directory. Prove
        // this is the original Git checkout before retaining its URL and data.
        ensure!(
            !main
                && (saved.is_some_and(|tree| tree.identity == moved.identity)
                    || at(&moved.original) == moved.identity),
            "The original Git worktree identity does not match."
        );
        return Ok(moved.identity);
    }
    if let Some(tree) = saved {
        return Ok(tree.identity.clone());
    }
    if !main && let Some(member) = family::tracked(state, common, git_dir)? {
        ensure!(
            at(&member.original) == member.identity,
            "The Git worktree identity changed."
        );
        return Ok(member.identity);
    }
    place::unclaimed(state, at(root), &spot)
}
pub fn repository(root: &Path) -> Result<String> {
    let common = gitdir(root, "--git-common-dir")?;
    repository_id(&crate::state()?, &common)
}
fn repository_id(state: &Path, common: &Path) -> Result<String> {
    if let Some(place) = place::at(state, common)? {
        return Ok(place.repository);
    }
    let meta = common.metadata()?;
    let first = place::first_repository(common, meta.dev(), meta.ino());
    place::unclaimed(state, first, &place::Spot::of(common)?)
}
/// What a project is called, and the key that its shared services derive from.
/// Both came from the repository's path, and a confirmed move keeps them.
pub(crate) fn names(root: &Path) -> Result<(String, String)> {
    place::names(&crate::state()?, &gitdir(root, "--git-common-dir")?)
}
// The Git root that holds a folder. A path with .. could name another checkout
// once its symlinks resolve.
pub fn checkout_root(folder: &Path) -> Result<PathBuf> {
    ensure!(
        folder.is_absolute()
            && !folder
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
    );
    // Reject the alias before Git or app detection can select its target.
    // This includes a symlink at the root itself and in any parent directory.
    ensure!(
        folder.canonicalize()? == folder,
        "Use the real checkout path."
    );
    gitdir(folder, "--show-toplevel")
}
#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct Project {
    pub root: PathBuf,
    pub identity: String,
    pub name: String,
    pub service: String,
    pub manifest: String,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub branch: String,
    pub compose: crate::compose::Recipe,
}
impl Serialize for Project {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, s)
    }
}
/// Older versions also ran some apps without a Compose file, and set up two
/// kinds of database themselves. Leave those records alone, unread.
pub fn unsupported(saved: &Value) -> bool {
    let old = |field: &str| !saved["compose"][field].is_null();
    saved["full"] == true || saved["compose"].is_null() || old("adapters") || old("bindings")
}
impl<'de> Deserialize<'de> for Project {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut saved = Value::deserialize(d)?;
        if unsupported(&saved) {
            return Err(D::Error::custom(
                "Add this project again. It needs a Compose file, and older settings no longer apply.",
            ));
        }
        if let Some(fields) = saved.as_object_mut() {
            for old in ["full", "app", "tests"] {
                fields.remove(old);
            }
        }
        Self::deserialize(saved).map_err(D::Error::custom)
    }
}
pub fn compose_name(primary: &Path) -> Result<String> {
    let name = primary
        .file_name()
        .and_then(|s| s.to_str())
        .context("Invalid project")?
        .trim_end_matches("-mono")
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(20)
        .collect::<String>()
        .trim_matches('-')
        .to_owned();
    ensure!(!name.is_empty(), "Missing project name");
    Ok(name)
}
impl Project {
    // A Git checkout can be removed and another one created at the same path.
    // Source availability is independent of manifest freshness.
    pub fn present(&self) -> bool {
        self.root.canonicalize().is_ok_and(|p| p == self.root)
            && identity(&self.root).is_ok_and(|id| id == self.identity)
    }
    pub fn repository(&self) -> Result<String> {
        repository(&self.root)
    }
    pub fn linkless(&self) -> bool {
        self.compose.link.is_none()
    }
    // A machine-wide provider joins the networks of unrelated projects.
    pub fn shares_machine(&self) -> bool {
        self.compose.shares_machine()
    }
    pub fn shares_data(&self) -> bool {
        self.compose.shares_data()
    }
    // Compare everything an approval covers apart from the checkout itself.
    // A linked service names another folder, so it is never carried over.
    pub fn same_policy(&self, approved: &Project) -> bool {
        self.linkless()
            && approved.linkless()
            && self.service == approved.service
            && self.manifest == approved.manifest
            && self.compose == approved.compose
    }
    /// Unique to this worktree and safe as a database, user or topic name.
    pub fn scoped_name(&self) -> String {
        format!(
            "cradle_{}_{}",
            self.name.replace('-', "_"),
            &self.identity[..10]
        )
    }
    pub fn env(&self) -> String {
        format!("env_{}", &self.identity[..16])
    }
    pub fn url(&self) -> String {
        if self.port == 443 {
            format!("https://{}", self.host)
        } else {
            format!("https://{}:{}", self.host, self.port)
        }
    }
    pub fn qualified(&self) -> String {
        format!("{}.{}", self.name, self.service)
    }
    pub fn services(&self) -> Vec<Value> {
        self.compose.describe(self)
    }
    pub fn checks(&self) -> Vec<String> {
        let checks = &self.compose.rules.checks;
        if checks.is_empty() {
            return vec![format!("{}.smoke", self.name)];
        }
        checks
            .keys()
            .map(|key| format!("{}.{key}", self.name))
            .collect()
    }
    pub fn config(&self, state: &Path) -> PathBuf {
        state.join(format!("{}.json", self.env()))
    }
    pub fn discover(folder: &Path) -> Result<Self> {
        Self::discover_with_sources(folder, &mut BTreeMap::new(), None)
    }
    /// Resolve cross-project aliases only during configuration. Regular
    /// source verification replays the saved keys instead of following names.
    pub fn discover_bound(state: &Path, folder: &Path) -> Result<Self> {
        let mut p = Self::discover(folder)?;
        if p.compose.uses_existing() {
            p.compose
                .bind_existing(&crate::offers::sources(state, registered(state)?)?)?;
        }
        Ok(p)
    }
    pub fn with_dependencies(
        folder: &Path,
        deps: &crate::compose::dependencies::Dependencies,
    ) -> Result<Self> {
        Self::discover_with_sources(folder, &mut BTreeMap::new(), Some(deps))
    }
    fn discover_with_sources(
        folder: &Path,
        live: &mut BTreeMap<String, String>,
        overrides: Option<&crate::compose::dependencies::Dependencies>,
    ) -> Result<Self> {
        let root = gitdir(&folder.canonicalize()?, "--show-toplevel")?;
        let state = crate::state()?;
        let found = git_identity(&state, &root)?;
        let main = found.main();
        let ident = found.identity;
        let local = crate::profile::Profile::load(&state, &root)?;
        let file = if local.is_some() {
            "compose.yaml"
        } else {
            crate::compose::file(&root)?
        };
        let (name, repo) = place::names(&state, &found.common)?;
        let mut branch = String::from_utf8(git(&root, &["branch", "--show-current"])?)?
            .trim()
            .to_owned();
        if branch.is_empty() {
            branch = "detached".into();
        }
        let host = family::hostname(&name, &branch, &ident, main, &registered(&crate::state()?)?)?;
        let yaml = match &local {
            Some(profile) => profile.yaml.clone(),
            None => String::from_utf8(read_file(&root, Path::new(file))?)?,
        };
        let policy = if let Some(profile) = &local {
            profile.policy.clone()
        } else if let Some(policy) = family::Defaults::policy_path(&crate::state()?, &root, false)?
            && policy.try_exists()?
        {
            Some(String::from_utf8(read_file(
                policy.parent().unwrap(),
                Path::new("cradle.toml"),
            )?)?)
        } else if root.join("cradle.toml").try_exists()? {
            Some(String::from_utf8(read_file(
                &root,
                Path::new("cradle.toml"),
            )?)?)
        } else {
            None
        };
        let settings = crate::compose::settings::Settings::load(&root)?;
        let mut recipe =
            crate::compose::catalog::discover(&yaml, policy.as_deref(), &name, &repo, &settings)?;
        if let Some(deps) = overrides {
            deps.apply(&mut recipe)?;
        } else {
            crate::compose::dependencies::Dependencies::read(&crate::state()?, &root)?
                .apply(&mut recipe)?;
        }
        recipe.file = file.to_owned();
        if let Some(profile) = &local {
            profile.bind(&mut recipe);
        }
        *live = recipe.capture_using(&root, local.as_ref())?;
        let manifest = hash(serde_json::to_vec(&(yaml, policy))?);
        Ok(Self {
            root,
            identity: ident,
            name,
            service: recipe.web.clone(),
            manifest,
            host,
            port: 0,
            branch,
            compose: recipe,
        })
    }
    pub fn verify(&self) -> Result<()> {
        self.verify_with_sources(&mut BTreeMap::new())
    }
    fn verify_with_sources(&self, live: &mut BTreeMap<String, String>) -> Result<()> {
        let mut current = Self::discover_with_sources(&self.root, live, None)?;
        current.port = self.port;
        current.compose.replay_existing(&self.compose)?;
        self.apply_link(&mut current)?;
        current.compose.capture_linked(&self.root, live)?;
        ensure!(
            *self == current,
            "Checkout or dependency policy changed. Review it in Cradle."
        );
        Ok(())
    }
    pub fn describe(&self) -> Value {
        json!({"members":self.members(),"compose":self.compose.review(self),"settings":self.compose.settings(),"notes":self.compose.notes,"branch":self.branch,"root":self.root,"service":self.qualified(),"id":self.env(),"checks":self.checks(),"host":self.host,"port":self.port})
    }
    pub fn sources(&self) -> Result<Snapshot> {
        let mut live = BTreeMap::new();
        self.verify_with_sources(&mut live)?;
        live.insert(
            "compose.yaml".to_owned(),
            hash(serde_json::to_vec(&(&self.manifest, &self.compose))?),
        );
        Ok(Snapshot(live))
    }
    // Used for desktop change hints even if an edit invalidated the approval.
    // The result is metadata only. Launch still requires a verified sources(),
    // and Recipe::capture verifies the build and policy inputs.
    pub(super) fn file_snapshot(&self) -> Result<Snapshot> {
        let base = &self.root;
        ensure!(base.canonicalize()? == *base);
        let listed = git(
            base,
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                ".",
            ],
        )?;
        let mut entries = BTreeMap::new();
        let mut total = 0;
        for raw in listed.split(|x| *x == 0).filter(|x| !x.is_empty()) {
            let name = std::str::from_utf8(raw)?;
            if !self.compose.review_path(name) {
                continue;
            }
            let path = Path::new(name);
            if !base.join(path).try_exists()? {
                continue;
            }
            let meta = fs::symlink_metadata(base.join(path))?;
            ensure!(
                meta.is_file() && base.join(path).canonicalize()? == base.join(path),
                "Symlink or special file in the app source"
            );
            total += meta.len();
            ensure!(
                total <= 512 * 1024 * 1024 && entries.len() < 20000,
                "App exceeds the environment snapshot limit"
            );
            entries.insert(
                name.to_owned(),
                format!(
                    "{}-{}-{}-{}-{}",
                    meta.ino(),
                    meta.size(),
                    meta.mtime(),
                    meta.mtime_nsec(),
                    meta.ctime_nsec()
                ),
            );
        }
        Ok(Snapshot(entries))
    }
}
pub(crate) fn read_file(base: &Path, part: &Path) -> Result<Vec<u8>> {
    let path = base.join(part);
    ensure!(
        path.canonicalize()? == path,
        "Paths must stay inside the selected app"
    );
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(
        f.metadata()?.is_file() && f.metadata()?.len() <= 128 * 1024 * 1024,
        "Unsupported source file"
    );
    let mut data = Vec::new();
    f.take(128 * 1024 * 1024 + 1).read_to_end(&mut data)?;
    ensure!(data.len() <= 128 * 1024 * 1024);
    Ok(data)
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot(pub BTreeMap<String, String>);
impl Snapshot {
    pub fn key(&self) -> String {
        hash(serde_json::to_vec(&self.0).unwrap())
    }
    fn is_build(name: &str) -> bool {
        name.starts_with(crate::compose::inputs::BUILD)
    }
    /// These files with the images that `running` was started with.
    pub fn with_images_of(mut self, running: &Self) -> Self {
        self.0.retain(|name, _| !Self::is_build(name));
        let images = running.0.iter().filter(|(name, _)| Self::is_build(name));
        self.0
            .extend(images.map(|(name, digest)| (name.clone(), digest.clone())));
        self
    }
    /// Copy every file again next time. The images stay as they are.
    pub fn forget(&mut self) {
        self.0.retain(|name, _| Self::is_build(name));
    }
}
/// Checkouts from older versions that still have to be added again.
pub fn older(state: &Path) -> Vec<String> {
    let mut found = std::collections::BTreeSet::new();
    let mut current = std::collections::BTreeSet::new();
    for entry in fs::read_dir(state).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("env_") && name.ends_with(".json")) {
            continue;
        }
        let saved = fs::read(entry.path()).unwrap_or_default();
        let saved: Value = serde_json::from_slice(&saved).unwrap_or_default();
        let Some(root) = saved["root"].as_str().filter(|r| Path::new(r).is_dir()) else {
            continue;
        };
        let list = if unsupported(&saved) {
            &mut found
        } else {
            &mut current
        };
        list.insert(root.to_owned());
    }
    found.difference(&current).cloned().collect()
}
pub fn registered(state: &Path) -> Result<Vec<Project>> {
    let mut result = vec![];
    for e in fs::read_dir(state)? {
        let e = e?;
        if e.file_type()?.is_file()
            && e.file_name()
                .to_str()
                .is_some_and(|s| s.starts_with("env_") && s.ends_with(".json"))
        {
            let saved: Value = serde_json::from_slice(&fs::read(e.path())?)?;
            if unsupported(&saved) {
                continue;
            }
            let p: Project = serde_json::from_value(saved)?;
            ensure!(p.config(state) == e.path());
            result.push(p)
        }
    }
    Ok(result)
}
pub fn resolve(state: &Path, worktree: &str) -> Result<Project> {
    let path = Path::new(worktree);
    ensure!(
        path.is_absolute()
            && !path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
    );
    ensure!(path.canonicalize()? == path, "Checkout path changed");
    let current = identity(path)?;
    registered(state)?
        .into_iter()
        .find(|p| p.root == path && p.identity == current)
        .context("Unregistered checkout or identity changed")
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    /// A Git checkout with the smallest Compose project under `dir`.
    pub(crate) fn shop(dir: &Path) -> Result<Project> {
        let root = dir.canonicalize()?.join("shop");
        fs::create_dir_all(root.join("public"))?;
        fs::write(root.join("public/index.html"), "hello")?;
        git(&root, &["init", "-q", "-b", "main"])?;
        fs::write(root.join("compose.yaml"), COMPOSE)?;
        Project::discover(&root)
    }
    const COMPOSE: &str = "services:\n  web:\n    image: nginx:1.29\n    ports: ['8080:80']\n    volumes: ['./public:/srv']\n";
    #[test]
    fn hashes_keep_the_form_saved_by_earlier_versions() {
        assert_eq!(
            hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
    #[test]
    fn every_project_needs_a_compose_file_under_a_standard_name() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let p = shop(dir.path())?;
        assert_eq!(
            (p.name.as_str(), p.qualified().as_str()),
            ("shop", "shop.web")
        );
        assert_eq!(p.checks(), ["shop.smoke"]);
        // A folder inside the checkout selects the same project.
        assert_eq!(Project::discover(&p.root.join("public"))?, p);
        let text = fs::read(p.root.join("compose.yaml"))?;
        fs::remove_file(p.root.join("compose.yaml"))?;
        // A package manifest alone says nothing about how to run the project.
        fs::write(p.root.join("package.json"), "{}")?;
        fs::write(p.root.join("package-lock.json"), "{}")?;
        let error = Project::discover(&p.root).unwrap_err().to_string();
        assert!(error.contains("compose.yaml"), "{error}");
        assert!(p.verify().is_err());
        for name in ["docker-compose.yaml", "docker-compose.yml", "compose.yml"] {
            fs::write(p.root.join(name), &text)?;
            let found = Project::discover(&p.root)?;
            assert_eq!(found.compose.file, name, "Docker's own order");
        }
        Ok(())
    }

    #[test]
    fn only_checkouts_of_one_repository_share_a_policy() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let base = dir.path().canonicalize()?;
        let main = base.join("shop");
        fs::create_dir(&main)?;
        let commit = |path: &Path, text: &str| {
            git(path, &["add", "."])?;
            git(
                path,
                &[
                    "-c",
                    "user.name=Cradle",
                    "-c",
                    "user.email=test@example.invalid",
                    "commit",
                    "-qm",
                    text,
                ],
            )
        };
        fs::create_dir(main.join("public"))?;
        fs::write(main.join("public/index.html"), "hello")?;
        git(&main, &["init", "-q", "-b", "main"])?;
        fs::write(main.join("compose.yaml"), COMPOSE)?;
        commit(&main, "Base")?;
        let child = base.join("shop-returns");
        let add = ["worktree", "add", "-q", "-b", "returns"];
        git(&main, &[&add[..], &[child.to_str().unwrap()]].concat())?;

        let approved = Project::discover(&main)?;
        let linked = Project::discover(&child)?;
        assert_eq!(repository(&child)?, approved.repository()?);
        assert_eq!(checkout_root(&child)?, child);
        assert!(linked.same_policy(&approved));
        assert!(linked.host != approved.host && linked.env() != approved.env());
        assert!(checkout_root(&child.join("missing")).is_err());
        assert!(checkout_root(&child.join("../shop")).is_err());
        assert!(checkout_root(&base).is_err(), "outside Git");

        // Source edits keep the policy. A change to the Compose file does not.
        fs::write(child.join("public/index.html"), "edited")?;
        assert!(Project::discover(&child)?.same_policy(&approved));
        fs::write(child.join("compose.yaml"), COMPOSE.replace("1.29", "1.30"))?;
        assert!(!Project::discover(&child)?.same_policy(&approved));

        // A separate clone is a different repository.
        let clone = base.join("clone");
        git(
            &base,
            &[
                "clone",
                "-q",
                main.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        )?;
        assert_ne!(
            Project::discover(&clone)?.repository()?,
            approved.repository()?
        );
        Ok(())
    }

    #[test]
    fn records_of_a_removed_project_type_are_skipped() -> Result<()> {
        let state = tempfile::tempdir()?;
        let mut kept = crate::preview::testing::project("kept.localhost");
        kept.identity = "b".repeat(32);
        let save = |p: &Project, full: bool| -> Result<Value> {
            let mut saved = serde_json::to_value(p)?;
            assert!(saved.get("full").is_none());
            saved["full"] = json!(full);
            saved["app"] = json!("");
            saved["tests"] = json!(false);
            fs::write(p.config(state.path()), saved.to_string())?;
            Ok(saved)
        };
        // Every older approval has this field. Only true names the old type.
        assert_eq!(
            serde_json::from_value::<Project>(save(&kept, false)?)?,
            kept
        );
        let old = crate::preview::testing::project("old.localhost");
        let error = serde_json::from_value::<Project>(save(&old, true)?).unwrap_err();
        assert!(error.to_string().contains("Add this project again"));
        let mut without = serde_json::to_value(&old)?;
        without.as_object_mut().unwrap().remove("compose");
        without["tanstack"] = json!(true);
        assert!(serde_json::from_value::<Project>(without.clone()).is_err());
        assert_eq!(registered(state.path())?, [kept.clone()]);
        fs::write(old.config(state.path()), without.to_string())?;
        let mut managed = serde_json::to_value(&old)?;
        managed["compose"]["adapters"] = json!({"db":"mongo_database"});
        assert!(unsupported(&managed));
        assert_eq!(registered(state.path())?, [kept]);
        // One that is gone from the disk has nothing left to add.
        assert!(older(state.path()).is_empty());
        without["root"] = json!(state.path());
        fs::write(old.config(state.path()), without.to_string())?;
        assert_eq!(older(state.path()), [state.path().to_str().unwrap()]);
        assert!(old.config(state.path()).is_file());
        Ok(())
    }
}
