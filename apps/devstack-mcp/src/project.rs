//! Enrollment comes from the desktop or stack_add. A client can only use a
//! registered Git checkout. No manifest in that checkout grants permissions.
use crate::workspace::Workspace;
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
    let output = Command::new("/usr/bin/git")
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
fn identity(root: &Path) -> Result<String> {
    ensure!(gitdir(root, "--show-toplevel")? == root, "Checkout moved");
    let git_dir = gitdir(root, "--absolute-git-dir")?;
    let common = gitdir(root, "--git-common-dir")?;
    let registry = git(root, &["worktree", "list", "--porcelain", "-z"])?;
    ensure!(
        registry
            .split(|b| *b == 0)
            .any(|x| x.strip_prefix(b"worktree ") == Some(root.as_os_str().as_encoded_bytes())),
        "Git checkout is no longer registered"
    );
    let m = fs::metadata(&git_dir)?;
    Ok(hash(format!(
        "{root:?}|{common:?}|{git_dir:?}|{}|{}",
        m.dev(),
        m.ino()
    )))
}
pub fn repository(root: &Path) -> Result<String> {
    let common = gitdir(root, "--git-common-dir")?;
    let meta = common.metadata()?;
    Ok(hash(format!("{common:?}|{}|{}", meta.dev(), meta.ino())))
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
    pub app: PathBuf,
    pub identity: String,
    pub name: String,
    pub service: String,
    pub manifest: String,
    pub tests: bool,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub branch: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tanstack: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compose: Option<crate::compose::Recipe>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<Workspace>,
    /// Names the app declares. Values never enter an approval.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settings: Vec<String>,
}
impl Serialize for Project {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, s)
    }
}
/// Older records say whether they used a project type that no longer exists.
/// Reject those instead of treating them as ordinary apps.
pub fn unsupported(saved: &Value) -> bool {
    saved["full"] == true
}
impl<'de> Deserialize<'de> for Project {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut saved = Value::deserialize(d)?;
        if unsupported(&saved) {
            return Err(D::Error::custom("This project type is no longer supported"));
        }
        if let Some(fields) = saved.as_object_mut() {
            fields.remove("full");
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
        self.compose.as_ref().is_none_or(|c| c.link.is_none())
    }
    // A machine-wide provider joins the networks of unrelated projects.
    pub fn shares_machine(&self) -> bool {
        self.compose.as_ref().is_some_and(|c| c.shares_machine())
    }
    pub fn shares_data(&self) -> bool {
        self.compose.as_ref().is_some_and(|c| c.shares_data())
    }
    // Compare everything an approval covers apart from the checkout itself.
    // A linked service names another folder, so it is never carried over.
    pub fn same_policy(&self, approved: &Project) -> bool {
        self.linkless()
            && approved.linkless()
            && self.app == approved.app
            && self.service == approved.service
            && self.manifest == approved.manifest
            && self.tests == approved.tests
            && self.tanstack == approved.tanstack
            && self.compose == approved.compose
            && self.workspace == approved.workspace
            && self.settings == approved.settings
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
    // Only a second approved checkout of this same repository may use the
    // main checkout's app settings. Never follow a path
    // supplied by .env.
    pub fn approved_main(&self, state: &Path) -> Result<Project> {
        let common = gitdir(&self.root, "--git-common-dir")?;
        let root = common.parent().context("No main checkout")?;
        let main = resolve(state, root.to_str().context("Invalid checkout")?)?;
        ensure!(main.app == self.app && main.root != self.root && main.root.join(".git") == common);
        main.verify()?;
        Ok(main)
    }
    pub fn url(&self) -> String {
        if self.port == 443 {
            format!("https://{}", self.host)
        } else {
            format!("https://{}:{}", self.host, self.port)
        }
    }
    pub fn base(&self) -> PathBuf {
        if self.workspace.is_some() {
            self.root.clone()
        } else {
            self.root.join(&self.app)
        }
    }
    pub fn qualified(&self) -> String {
        format!("{}.{}", self.name, self.service)
    }
    pub fn services(&self) -> Vec<Value> {
        if let Some(recipe) = &self.compose {
            return recipe.describe(self);
        }
        let mut paths = vec![if self.app.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            self.app.display().to_string()
        }];
        paths.extend(self.workspace.iter().flat_map(|w| w.linked.iter().cloned()));
        vec![
            json!({"service":self.qualified(),"scope":"worktree","depends_on":[],"private_available":true,"source_paths":paths}),
        ]
    }
    pub fn checks(&self) -> Vec<String> {
        if let Some(recipe) = &self.compose
            && !recipe.rules.checks.is_empty()
        {
            return recipe
                .rules
                .checks
                .keys()
                .map(|key| format!("{}.{key}", self.name))
                .collect();
        }
        let mut result = vec![format!("{}.smoke", self.name)];
        if self.tests {
            result.push(format!("{}.test", self.name))
        }
        result
    }
    pub fn config(&self, state: &Path) -> PathBuf {
        state.join(format!("{}.json", self.env()))
    }
    pub fn discover(folder: &Path) -> Result<Self> {
        Self::discover_with_sources(folder, &mut BTreeMap::new())
    }
    fn discover_with_sources(folder: &Path, live: &mut BTreeMap<String, String>) -> Result<Self> {
        let folder = folder.canonicalize()?;
        let root = gitdir(&folder, "--show-toplevel")?;
        let ident = identity(&root)?;
        if folder == root
            && root.join("compose.yaml").is_file()
            && (root.join("cradle.toml").exists() || !root.join("package-lock.json").exists())
        {
            let slug = |s: &str| {
                s.to_ascii_lowercase()
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
                    .take(20)
                    .collect::<String>()
                    .trim_matches('-')
                    .to_owned()
            };
            let common = gitdir(&root, "--git-common-dir")?;
            let primary = common.parent().context("Missing repository")?;
            let name = compose_name(primary)?;
            let mut branch = String::from_utf8(git(&root, &["branch", "--show-current"])?)?
                .trim()
                .to_owned();
            if branch.is_empty() {
                branch = "detached".into();
            }
            let label = slug(branch.rsplit('/').next().unwrap_or("branch"));
            let host = format!(
                "{name}-{}-{}.localhost",
                if label.is_empty() { "branch" } else { &label },
                &ident[..4]
            );
            let yaml = String::from_utf8(read_file(&root, Path::new("compose.yaml"))?)?;
            let policy = if root.join("cradle.toml").try_exists()? {
                Some(String::from_utf8(read_file(
                    &root,
                    Path::new("cradle.toml"),
                )?)?)
            } else {
                None
            };
            let repo = hash(
                gitdir(&root, "--git-common-dir")?
                    .as_os_str()
                    .as_encoded_bytes(),
            );
            let mut recipe =
                crate::compose::catalog::discover(&yaml, policy.as_deref(), &name, &repo)?;
            *live = recipe.capture(&root)?;
            let manifest = hash(serde_json::to_vec(&(yaml, policy))?);
            return Ok(Self {
                root,
                app: PathBuf::new(),
                identity: ident,
                name,
                service: recipe.web.clone(),
                manifest,
                tests: false,
                host,
                port: 0,
                tanstack: false,
                branch,
                compose: Some(recipe),
                workspace: None,
                settings: Vec::new(),
            });
        }
        let mut selected = folder.clone();
        if selected == root
            && !root.join("package.json").exists()
            && root.join("apps/landing/package-lock.json").is_file()
        {
            selected = root.join("apps/landing");
        }
        ensure!(
            selected.canonicalize()? == selected && selected.starts_with(&root),
            "Select a directory inside the checkout"
        );
        let app = selected.strip_prefix(&root)?.to_owned();
        let pkg = read_file(&selected, Path::new("package.json"))?;
        let workspace = crate::workspace::detect(&root, &app)?;
        let lock_dir = if workspace.is_some() {
            &root
        } else {
            &selected
        };
        let lock = read_file(lock_dir, Path::new("package-lock.json"))?;
        let mut manifest = hash([hash(&pkg), hash(&lock)].concat());
        let workspace = workspace.map(|(found, manifests)| {
            manifest = hash([manifest.as_str(), &manifests].concat());
            found
        });
        let package: Value = serde_json::from_slice(&pkg)?;
        let deps: Value = serde_json::from_slice(&lock)?;
        let next = workspace.is_some()
            || package["dependencies"]["next"].is_string()
                && deps["packages"]["node_modules/next"]["version"].is_string();
        let locked = |name: &str| {
            let row = &deps["packages"][format!("node_modules/{name}")];
            (package["dependencies"][name].is_string()
                || package["devDependencies"][name].is_string())
                && row["version"].is_string()
                && row["resolved"].is_string()
                && row["integrity"].is_string()
        };
        let tanstack = !next && locked("@tanstack/react-start") && locked("vite");
        ensure!(
            next || tanstack,
            "Select a Next.js or TanStack Start (Vite) app with a package-lock.json"
        );
        for row in deps["packages"]
            .as_object()
            .context("Lockfile v2 or v3 required")?
            .values()
            // A workspace has already checked every row, including its links.
            .filter(|_| workspace.is_none())
        {
            if let Some(url) = row["resolved"].as_str() {
                ensure!(
                    url.starts_with("https://registry.npmjs.org/") && row["integrity"].is_string(),
                    "Only integrity-pinned npm registry dependencies are permitted"
                );
            }
            ensure!(
                row["link"] != true,
                "Workspace links require a different recipe"
            );
        }
        let slug = |s: &str| -> String {
            s.to_ascii_lowercase()
                .chars()
                .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
                .take(20)
                .collect::<String>()
                .trim_matches('-')
                .to_owned()
        };
        let name = slug(
            root.file_name()
                .unwrap()
                .to_str()
                .context("invalid name")?
                .trim_end_matches("-mono"),
        );
        let service = if app.as_os_str().is_empty() {
            "web".to_owned()
        } else {
            slug(
                app.file_name()
                    .unwrap()
                    .to_str()
                    .context("invalid service")?,
            )
        };
        ensure!(!name.is_empty() && !service.is_empty());
        let mut branch = String::from_utf8(git(&root, &["branch", "--show-current"])?)?
            .trim()
            .to_owned();
        if branch.is_empty() {
            branch = "detached".into();
        }
        let label = slug(branch.rsplit('/').next().unwrap_or("branch"));
        let host = format!(
            "{name}-{}-{}.localhost",
            if label.is_empty() { "branch" } else { &label },
            &ident[..4]
        );
        let settings = crate::settings::declared(&selected)?;
        ensure!(
            settings.is_empty() || next,
            "App settings need a Next.js app"
        );
        Ok(Self {
            root,
            app,
            identity: ident,
            compose: None,
            workspace,
            settings,
            name,
            service,
            manifest,
            host,
            port: 0,
            tanstack,
            branch,
            tests: package["scripts"]["test"].is_string(),
        })
    }
    pub fn verify(&self) -> Result<()> {
        self.verify_with_sources(&mut BTreeMap::new())
    }
    fn verify_with_sources(&self, live: &mut BTreeMap<String, String>) -> Result<()> {
        let mut current = Self::discover_with_sources(&self.root.join(&self.app), live)?;
        current.port = self.port;
        self.apply_link(&mut current)?;
        ensure!(
            *self == current,
            "Checkout or dependency policy changed. Review it in Cradle."
        );
        Ok(())
    }
    pub fn describe(&self) -> Value {
        json!({"members":self.members(),"compose":self.compose.as_ref().map(|c|c.review(self)),"tanstack":self.tanstack,"linked":self.workspace.as_ref().map(|w|&w.linked),"settings":self.settings,"branch":self.branch,"root":self.root,"app":self.app,"service":self.qualified(),"id":self.env(),"checks":self.checks(),"host":self.host,"port":self.port})
    }
    pub fn sources(&self) -> Result<Snapshot> {
        let mut live = BTreeMap::new();
        self.verify_with_sources(&mut live)?;
        if self.compose.is_some() {
            live.insert(
                "compose.yaml".to_owned(),
                hash(serde_json::to_vec(&(&self.manifest, &self.compose))?),
            );
            return Ok(Snapshot(live));
        }
        self.file_snapshot()
    }
    // Used for desktop change hints even if a lockfile edit invalidated approval.
    // The result is metadata only. Launch still requires a verified sources().
    pub(super) fn file_snapshot(&self) -> Result<Snapshot> {
        let base = self.base();
        ensure!(base.canonicalize()? == base && base.starts_with(&self.root));
        let listed = git(
            &base,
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
            if !(if let Some(recipe) = &self.compose {
                recipe.review_path(name)
            } else if let Some(w) = &self.workspace {
                w.source(&self.app, name)
            } else {
                included(name) || (self.tanstack && vite_config(name))
            }) {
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
        // The desktop uses this snapshot only for a Compose change list.
        // Its Docker and policy inputs are verified by Recipe::capture.
        if self.compose.is_some() {
            return Ok(Snapshot(entries));
        }
        let manifests = match &self.workspace {
            Some(w) => w.manifests().collect(),
            None => ["package.json", "package-lock.json"]
                .map(str::to_owned)
                .to_vec(),
        };
        for key in manifests {
            ensure!(entries.contains_key(&key), "Missing application manifest");
        }
        if self.tanstack {
            ensure!(
                entries
                    .keys()
                    .any(|path| path.starts_with("vite.config.") && vite_config(path)),
                "Select the app with its Vite configuration"
            );
        }
        Ok(Snapshot(entries))
    }
}
pub(crate) fn vite_config(s: &str) -> bool {
    matches!(
        s.rsplit_once('.'),
        Some((
            "vite.config" | "vitest.config",
            "ts" | "js" | "mts" | "mjs" | "cts" | "cjs"
        ))
    )
}
pub(crate) fn included(s: &str) -> bool {
    if s.split('/').any(|part| {
        part.is_empty()
            || part.starts_with('.')
            || part == "node_modules"
            || part.contains(['\r', '\n'])
    }) {
        return false;
    }
    if [".pem", ".key", ".p12", ".pfx", ".sqlite", ".log"]
        .iter()
        .any(|suffix| s.to_ascii_lowercase().ends_with(suffix))
    {
        return false;
    }
    matches!(
        s.split('/').next().unwrap(),
        "app"
            | "src"
            | "pages"
            | "components"
            | "public"
            | "content"
            | "styles"
            | "lib"
            | "utils"
            | "hooks"
            | "types"
            | "assets"
            | "fonts"
            | "tests"
    ) || matches!(
        s,
        "package.json"
            | "package-lock.json"
            | "tsconfig.json"
            | "jsconfig.json"
            | "next-env.d.ts"
            | "middleware.ts"
            | "middleware.js"
            | "next.config.js"
            | "next.config.mjs"
            | "next.config.ts"
            | "postcss.config.js"
            | "postcss.config.mjs"
            | "tailwind.config.js"
            | "tailwind.config.ts"
    )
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
    pub fn stage(&self, p: &Project, old: Option<&Self>) -> Result<tempfile::TempDir> {
        let stage = tempfile::tempdir()?;
        let mut uploads = vec![];
        for (name, meta) in &self.0 {
            if old.and_then(|o| o.0.get(name)) == Some(meta) {
                continue;
            }
            // The locked image already contains the two immutable npm manifests.
            if p.tanstack && !matches!(name.as_str(), "package.json" | "package-lock.json") {
                uploads.push(name);
            }
            let data = read_file(&p.base(), Path::new(name))?;
            let path = stage.path().join(name);
            fs::create_dir_all(path.parent().unwrap())?;
            for dir in path
                .ancestors()
                .skip(1)
                .take_while(|dir| *dir != stage.path())
            {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
            }
            fs::write(&path, data)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o644))?;
        }
        let app = stage.path().join(&p.app);
        if p.workspace.is_some() && app.is_dir() {
            // Copied files belong to root. The guest user writes .next here, and
            // Next.js rewrites these two files when it starts.
            for name in ["next-env.d.ts", "tsconfig.json"] {
                let file = app.join(name);
                if file.is_file() {
                    fs::set_permissions(file, fs::Permissions::from_mode(0o666))?;
                }
            }
            fs::set_permissions(app, fs::Permissions::from_mode(0o777))?;
        }
        if p.tanstack {
            // The unprivileged guest copies just the changed files into its writable Vite tree.
            let list = stage.path().join(".cradle-files");
            fs::write(&list, serde_json::to_vec(&uploads)?)?;
            fs::set_permissions(list, fs::Permissions::from_mode(0o644))?;
        }
        ensure!(p.sources()? == *self, "Source changed during staging");
        Ok(stage)
    }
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
    /// An approved TanStack checkout under `dir`.
    pub(crate) fn landing(dir: &Path) -> Result<Project> {
        let (root, app, _) = unfinished_landing(dir)?;
        fs::write(app.join("vite.config.mts"), "vite")?;
        Project::discover(&root)
    }
    #[test]
    fn hashes_keep_the_form_saved_by_earlier_versions() {
        assert_eq!(
            hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
    fn unfinished_landing(dir: &Path) -> Result<(PathBuf, PathBuf, Value)> {
        let root = dir.canonicalize()?.join("cradle-mono");
        let app = root.join("apps/landing");
        fs::create_dir_all(app.join("src"))?;
        git(&root, &["init", "-q", "-b", "main"])?;
        let manifest = json!({
            "dependencies": {"@tanstack/react-start": "1.0.0"},
            "devDependencies": {"vite": "8.0.0"},
            "scripts": {"test": "vitest run"}
        });
        let locked = |package: &str, version: &str| {
            json!({
                "version": version,
                "resolved": format!("https://registry.npmjs.org/{package}/-/{version}.tgz"),
                "integrity": "sha512-test"
            })
        };
        let lock = json!({"packages": {
            "node_modules/@tanstack/react-start": locked("@tanstack/react-start", "1.0.0"),
            "node_modules/vite": locked("vite", "8.0.0")
        }});
        fs::write(app.join("package.json"), manifest.to_string())?;
        fs::write(app.join("package-lock.json"), lock.to_string())?;
        fs::write(app.join("src/router.tsx"), "router")?;
        fs::write(app.join("vitest.config.ts"), "tests")?;
        fs::write(app.join(".env"), "ignored")?;
        fs::write(app.join("src/local.key"), "ignored")?;
        fs::write(root.join("sibling.ts"), "ignored")?;
        Ok((root, app, lock))
    }
    #[test]
    fn tanstack_selection_snapshot_and_policy_changes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (root, app, lock) = unfinished_landing(dir.path())?;
        let p = Project::discover(&root)?;
        assert!(p.tanstack && p.compose.is_none());
        assert_eq!(p, Project::discover(&app)?);
        assert_eq!(p.qualified(), "cradle.landing");
        assert_eq!(p.checks(), ["cradle.smoke", "cradle.test"]);
        assert!(p.sources().is_err(), "Vitest alone is not a Vite config");
        fs::write(app.join("vite.config.mts"), "vite")?;
        let snapshot = p.sources()?;
        assert_eq!(snapshot.0.len(), 5);
        let uploads = |snap: &Snapshot, old| -> Result<Vec<String>> {
            let staged = snap.stage(&p, old)?;
            Ok(serde_json::from_slice(&fs::read(
                staged.path().join(".cradle-files"),
            )?)?)
        };
        assert_eq!(
            uploads(&snapshot, None)?,
            ["src/router.tsx", "vite.config.mts", "vitest.config.ts"]
        );
        fs::write(app.join("src/router.tsx"), "edited")?;
        assert_eq!(uploads(&p.sources()?, Some(&snapshot))?, ["src/router.tsx"]);

        let mut changed = lock.clone();
        changed["packages"]["node_modules/vite"]["version"] = json!("8.0.1");
        fs::write(app.join("package-lock.json"), changed.to_string())?;
        assert!(p.verify().is_err(), "approval must bind the lockfile");
        for (field, value) in [
            ("integrity", Value::Null),
            ("resolved", json!("file:../local")),
            ("link", json!(true)),
            ("version", Value::Null),
        ] {
            let mut invalid = lock.clone();
            invalid["packages"]["node_modules/vite"][field] = value;
            fs::write(app.join("package-lock.json"), invalid.to_string())?;
            assert!(Project::discover(&root).is_err(), "{field}");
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
        let manifest = |version: &str| {
            json!({"packages": {"node_modules/next": {
                "version": version,
                "resolved": "https://registry.npmjs.org/next/-/next.tgz",
                "integrity": "sha512-test"
            }}})
            .to_string()
        };
        git(&main, &["init", "-q", "-b", "main"])?;
        fs::write(
            main.join("package.json"),
            json!({"dependencies": {"next": "1.0.0"}}).to_string(),
        )?;
        fs::write(main.join("package-lock.json"), manifest("1.0.0"))?;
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

        // Source edits keep the policy. A dependency or check change does not.
        fs::write(child.join("page.tsx"), "edited")?;
        assert!(Project::discover(&child)?.same_policy(&approved));
        fs::write(child.join("package-lock.json"), manifest("1.0.1"))?;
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
        assert!(error.to_string().contains("no longer supported"));
        assert_eq!(registered(state.path())?, [kept]);
        assert!(old.config(state.path()).is_file());
        Ok(())
    }
    #[test]
    fn source_policy() {
        for bad in [
            ".env",
            "../x",
            "app/.env.local",
            "app/../secret",
            "public/id.key",
            "node_modules/a",
            "public/test.pem",
            "app/node_modules/x",
            "token.json",
            ".npmrc",
        ] {
            assert!(!included(bad), "{bad}");
        }
        for good in [
            "app/page.tsx",
            "public/a.png",
            "package-lock.json",
            "app/[id]/page.tsx",
        ] {
            assert!(included(good));
        }
    }
}
