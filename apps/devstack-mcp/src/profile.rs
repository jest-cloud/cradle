//! A local profile belongs to a Git repository, outside all its checkouts.
//! Only the desktop user's private state can opt in. A checkout cannot point
//! the manager at another directory. Take a bounded snapshot, then include its
//! digest in approval and recheck before staging any of its contents.
use crate::{
    compose::{
        Recipe,
        inputs::{private_name, safe_relative},
    },
    project::{self, hash, read_file},
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub const PREFIX: &str = "cradle-local/";
const LIMIT: u64 = 4 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    find: String,
    replace: String,
}

pub struct Profile {
    pub folder: PathBuf,
    pub yaml: String,
    pub policy: Option<String>,
    pub files: BTreeMap<String, String>,
    edits: BTreeMap<String, Vec<Edit>>,
    pub(crate) retired_checks: BTreeMap<String, crate::compose::Health>,
    digest: String,
}

// Only a manager-owned record can move a profile out of its original
// directory. Its file name identifies the repository, not just its basename.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Relocation {
    name: String,
    pub original: PathBuf,
    pub identity: String,
    pub device: u64,
    pub inode: u64,
}

pub(crate) fn workspace(state: &Path) -> PathBuf {
    if let Some(home) = state.ancestors().nth(3)
        && cradle_engine::state::installed_state(home) == state
    {
        return home.join(".cradle");
    }
    state.join(".cradle")
}

fn relocation(state: &Path, repo: &str) -> Result<Option<Relocation>> {
    let parent = state.join("profiles");
    let file = format!("{repo}.home");
    if !exists(&parent.join(&file))? {
        return Ok(None);
    }
    private_folder(&parent)?;
    let moved: Relocation = serde_json::from_str(&text(&parent, &file, &mut 0)?)?;
    ensure!(
        moved.original.is_absolute()
            && moved.identity.len() == 64
            && moved.name.len() <= 128
            && moved.name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && moved
                .name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c)),
        "Check the managed worktree registration."
    );
    Ok(Some(moved))
}

pub fn location(state: &Path, root: &Path) -> Result<PathBuf> {
    let folder = project_folder(state, root)?;
    // A private profile for one Git worktree can use a different set of
    // services without changing the project's providers or another branch.
    if exists(&folder)? {
        private_folder(&folder)?;
        let overrides = folder.join("worktrees");
        if exists(&overrides)? {
            private_folder(&overrides)?;
            let path = overrides.join(format!("env_{}", &project::identity(root)?[..16]));
            if exists(&path)? {
                private_folder(&path)?;
                return Ok(path);
            }
        }
    }
    Ok(folder)
}

fn project_folder(state: &Path, root: &Path) -> Result<PathBuf> {
    let repo = project::repository(root)?;
    let legacy = state.join("profiles").join(&repo);
    let Some(moved) = relocation(state, &repo)? else {
        return Ok(legacy);
    };
    let base = workspace(state);
    let profiles = base.join("profiles");
    let folder = profiles.join(&moved.name);
    private_folder(&base)?;
    private_folder(&profiles)?;
    private_folder(&folder)?;
    ensure!(
        !exists(&legacy)? && text(&folder, ".repository", &mut 0)?.trim() == repo,
        "The managed profile does not uniquely match this repository."
    );
    Ok(folder)
}

pub(crate) fn moved_checkout(
    state: &Path,
    root: &Path,
    repo: &str,
    saved: Option<&project::place::Tree>,
) -> Result<Relocation> {
    let base = workspace(state);
    let parent = base.join("worktrees");
    private_folder(&base)?;
    private_folder(&parent)?;
    let moved = relocation(state, repo)?.context("Missing managed worktree registration")?;
    let metadata = root.symlink_metadata()?;
    ensure!(
        parent.join(&moved.name) == root
            && !exists(&moved.original)?
            && metadata.is_dir()
            // The device number is only good until the volume is mounted again.
            && (metadata.dev() == moved.device
                || saved.is_some_and(|tree| tree.is_at(root)))
            && metadata.ino() == moved.inode,
        "The managed checkout changed. Review its Git worktree and registration."
    );
    Ok(moved)
}

pub(crate) fn private_folder(path: &Path) -> Result<()> {
    let m = path.symlink_metadata()?;
    ensure!(
        m.is_dir()
            && path.canonicalize()? == path
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o022 == 0,
        "Use a local profile folder owned by you. Check its permissions and remove symbolic links."
    );
    Ok(())
}

fn text(base: &Path, name: &str, total: &mut u64) -> Result<String> {
    let path = base.join(name);
    let m = path
        .symlink_metadata()
        .with_context(|| format!("The local Cradle profile requires {name}"))?;
    ensure!(
        m.is_file()
            && m.nlink() == 1
            && m.uid() == unsafe { libc::geteuid() }
            && m.mode() & 0o022 == 0
            && m.len() <= LIMIT,
        "Use a regular, private file for {name} in the local profile."
    );
    let data = read_file(base, Path::new(name))?;
    *total += data.len() as u64;
    ensure!(*total <= LIMIT, "Keep the local profile under 4 MiB.");
    String::from_utf8(data).context("Use UTF-8 text in the local profile")
}

fn exists(p: &Path) -> Result<bool> {
    match p.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

impl Profile {
    pub fn load(state: &Path, root: &Path) -> Result<Option<Self>> {
        let parent = state.join("profiles");
        if !exists(&parent)? {
            return Ok(None);
        }
        private_folder(&parent)?;
        let folder = location(state, root)?;
        if !exists(&folder)? {
            return Ok(None);
        }
        private_folder(&folder)?;
        let mut total = 0;
        let yaml = text(&folder, "compose.yaml", &mut total)?;
        let mut optional = |name: &str| -> Result<Option<String>> {
            if exists(&folder.join(name))? {
                Ok(Some(text(&folder, name, &mut total)?))
            } else {
                Ok(None)
            }
        };
        let policy = optional("cradle.toml")?;
        let rules = optional("edits.json")?;
        let retired = optional("retired-healthchecks.json")?;
        let retired_checks = serde_json::from_str(retired.as_deref().unwrap_or("{}"))
            .context("Review retired-healthchecks.json in the local Cradle profile")?;
        let mut files = BTreeMap::new();
        let build = folder.join("build");
        if exists(&build)? {
            private_folder(&build)?;
            for item in fs::read_dir(&build)? {
                let filename = item?
                    .file_name()
                    .into_string()
                    .map_err(|_| anyhow::anyhow!("Use UTF-8 filenames in the local profile"))?;
                ensure!(
                    files.len() < 128
                        && !filename.starts_with('.')
                        && !private_name(&filename)
                        && filename
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
                    "Use up to 128 ordinary build files in the local profile. Keep settings and credentials separate."
                );
                files.insert(
                    format!("{PREFIX}{filename}"),
                    text(&build, &filename, &mut total)?,
                );
            }
        }
        let digest = hash(serde_json::to_vec(&(&yaml, &policy, &rules, &files))?);
        // Profiles without a storage migration keep their existing approval.
        let digest = match retired {
            Some(text) => hash(serde_json::to_vec(&(digest, text))?),
            None => digest,
        };
        let edits: BTreeMap<String, Vec<Edit>> =
            serde_json::from_str(rules.as_deref().unwrap_or("{}"))
                .context("Review edits.json in the local Cradle profile")?;
        ensure!(edits.len() <= 128, "Too many files in edits.json");
        for (name, entries) in &edits {
            ensure!(
                safe_relative(name)
                    && name
                        .split('/')
                        .all(|s| !s.is_empty() && !s.starts_with('.') && !private_name(s))
                    && !name.starts_with(PREFIX)
                    && (1..=64).contains(&entries.len())
                    && entries.iter().all(|e| !e.find.is_empty()
                        && !e.find.contains('\0')
                        && !e.replace.contains('\0')),
                "Use relative source filenames and nonempty matches in edits.json"
            );
        }
        Ok(Some(Self {
            folder,
            yaml,
            policy,
            files,
            edits,
            retired_checks,
            digest,
        }))
    }

    pub fn bind(&self, recipe: &mut Recipe) {
        recipe.profile = Some(self.digest.clone());
        recipe.notes.push(format!("Using this Mac’s local Cradle profile for this repository. {} build files and {} source files with local edits. The checkout stays unchanged.",self.files.len(),self.edits.len()));
    }

    pub fn checked(root: &Path, recipe: &Recipe) -> Result<Option<Self>> {
        let Some(expected) = &recipe.profile else {
            return Ok(None);
        };
        let local = Self::load(&crate::state()?, root)?
            .context("Local Cradle profile missing. Review this checkout again.")?;
        ensure!(
            &local.digest == expected,
            "Local Cradle profile changed. Review this checkout again."
        );
        Ok(Some(local))
    }

    pub fn edits(&self, path: &Path) -> bool {
        path.to_str()
            .is_some_and(|name| self.edits.contains_key(name))
    }

    // Apply exact substitutions only to the bytes already selected for copying.
    // Never execute a command or use a profile-provided destination on the host.
    pub fn transform(&self, path: &Path, data: Vec<u8>) -> Result<Vec<u8>> {
        let Some(edits) = path.to_str().and_then(|s| self.edits.get(s)) else {
            return Ok(data);
        };
        let mut current =
            String::from_utf8(data).context("Local edits require UTF-8 source files")?;
        for (i, edit) in edits.iter().enumerate() {
            ensure!(
                current.match_indices(&edit.find).take(2).count() == 1,
                "Local Cradle edit {} needs exactly one match in {}. Review edits.json for this checkout.",
                i + 1,
                path.display()
            );
            current = current.replacen(&edit.find, &edit.replace, 1);
        }
        Ok(current.into_bytes())
    }

    pub fn validate(&self, root: &Path) -> Result<()> {
        if self.edits.is_empty() {
            return Ok(());
        }
        let mut args = vec!["ls-files", "--cached", "-z", "--"];
        args.extend(self.edits.keys().map(String::as_str));
        let listing = project::git(root, &args)?;
        let tracked: std::collections::BTreeSet<_> = listing.split(|b| *b == 0).collect();
        for name in self.edits.keys() {
            let rel = Path::new(name);
            ensure!(
                tracked.contains(name.as_bytes())
                    && root
                        .join(rel)
                        .symlink_metadata()
                        .is_ok_and(|m| m.is_file() && m.len() <= 16 * 1024 * 1024),
                "Local Cradle edits need the tracked file {name}. Check edits.json."
            );
            self.transform(rel, read_file(root, rel)?)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{Project, git};
    use serde_json::json;

    struct Remove(PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn private_profile_follows_worktrees_and_only_changes_copied_bytes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path().canonicalize()?;
        let root = dir.join("shop");
        fs::create_dir_all(root.join("src"))?;
        git(&root, &["init", "-q", "-b", "main"])?;
        fs::write(root.join("src/app.js"), "host=plain\n")?;
        fs::write(root.join("config.json"), "plain")?;
        fs::write(root.join("docker-compose.yml"), "invalid default")?;
        fs::write(root.join("cradle.toml"), "untouched")?;
        fs::write(root.join("blocked"), "not copied")?;
        git(&root, &["add", "."])?;
        git(
            &root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "demo",
            ],
        )?;
        let peer = dir.join("peer");
        git(
            &root,
            &["worktree", "add", "-qb", "peer", peer.to_str().unwrap()],
        )?;
        let state = crate::state()?;
        let profile = location(&state, &root)?;
        assert_eq!(profile, location(&state, &peer)?);
        assert!(Profile::load(&state, &root)?.is_none());
        project::private_dir(profile.parent().unwrap())?;
        fs::create_dir(&profile)?;
        let _cleanup = Remove(profile.clone());
        let build = profile.join("build");
        fs::create_dir(&build)?;
        fs::write(
            profile.join("compose.yaml"),
            "services:\n  web:\n    build: {context: ., dockerfile: cradle-local/web.Dockerfile}\n    volumes: ['./src:/app/src']\n    ports: ['80']\n",
        )?;
        let file = build.join("web.Dockerfile");
        fs::write(&file, "FROM scratch\nCOPY config.json /config.json\n")?;
        fs::write(
            build.join("web.Dockerfile.dockerignore"),
            "*\n!config.json\n!cradle-local/setup.sh\n",
        )?;
        fs::write(build.join("setup.sh"), "echo ok")?;
        fs::write(build.join("other.sh"), "exclude")?;
        let change = json!([{"find":"plain","replace":"secure"}]);
        fs::write(
            profile.join("edits.json"),
            json!({"src/app.js":change,"config.json":change}).to_string(),
        )?;
        let p = Project::discover(&root)?;
        assert!(p.compose.profile.is_some());
        assert!(p.same_policy(&Project::discover(&peer)?));
        let own = profile
            .join("worktrees")
            .join(Project::discover(&peer)?.env());
        fs::create_dir_all(&own)?;
        fs::write(
            own.join("compose.yaml"),
            "services:\n  demo:\n    image: nginx\n    ports: ['80']\n",
        )?;
        assert_eq!(location(&state, &peer)?, own);
        assert_eq!(location(&state, &root)?, profile);
        assert!(!p.same_policy(&Project::discover(&peer)?));
        fs::remove_dir_all(&own)?;
        assert!(p.same_policy(&Project::discover(&peer)?));
        let snap = p.sources()?;
        let stage = p.compose.stage_build(&root, "web")?.unwrap();
        assert_eq!(
            fs::read_to_string(stage.path().join("config.json"))?,
            "secure"
        );
        assert!(stage.path().join("cradle-local/setup.sh").is_file());
        for name in [
            "blocked",
            "src",
            "cradle-local/other.sh",
            "edits.json",
            "compose.yaml",
        ] {
            assert!(!stage.path().join(name).exists());
        }
        let copy = |old: Option<&crate::project::Snapshot>| -> Result<String> {
            let upload = p
                .compose
                .stage_mounts(&root, "web", &p.sources()?, old)?
                .unwrap();
            Ok(fs::read_to_string(
                upload.stage.unwrap().path().join("app/src/app.js"),
            )?)
        };
        assert_eq!(copy(None)?, "host=secure\n");
        let mut args = vec!["project".into(), root.to_str().unwrap().to_owned()];
        let view = crate::configuration::edit(&state, &args)?;
        assert_eq!(view["path"], json!(profile.join("cradle.toml")));
        args.extend([
            view["revision"].as_str().unwrap().into(),
            view["draft"].as_str().unwrap().into(),
        ]);
        let review = crate::configuration::edit(&state, &args)?;
        args.push(review["approval"].as_str().unwrap().into());
        assert_eq!(crate::configuration::edit(&state, &args)?["saved"], true);
        assert!(profile.join("cradle.toml").is_file());
        assert!(p.sources().is_err());
        fs::remove_file(profile.join("cradle.toml"))?;
        assert!(git(&root, &["status", "--porcelain"])?.is_empty());
        assert!(!root.join("compose.yaml").exists() && !root.join("cradle-local").exists());
        fs::write(root.join("src/app.js"), "changed host=plain\n")?;
        assert_eq!(copy(Some(&snap))?, "changed host=secure\n");
        assert_eq!(
            fs::read_to_string(root.join("src/app.js"))?,
            "changed host=plain\n"
        );
        for invalid in ["gone", "plain plain"] {
            fs::write(root.join("src/app.js"), invalid)?;
            assert!(p.sources().is_err());
        }
        fs::write(root.join("src/app.js"), "plain")?;
        fs::write(build.join("setup.sh"), "changed")?;
        assert!(p.verify().is_err());
        assert!(p.compose.stage_build(&root, "web").is_err());
        assert!(p.compose.stage_mounts(&root, "web", &snap, None).is_err());
        fs::write(&file, "FROM scratch\nRUN --network=host echo no\n")?;
        assert!(Project::discover(&root).is_err());
        Ok(())
    }

    #[test]
    fn profiles_reject_links_escape_and_private_inputs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        git(&root, &["init", "-q"])?;
        let state = root.join("state");
        let folder = location(&state, &root)?;
        fs::create_dir_all(&folder)?;
        fs::write(folder.join("compose.yaml"), "services: {}")?;
        for bad in [
            "/tmp/a",
            "../a",
            "a/../b",
            ".env",
            "key.pem",
            "conf/.aws/info",
            "a//b",
        ] {
            fs::write(
                folder.join("edits.json"),
                json!({(bad):[{"find":"x","replace":"y"}]}).to_string(),
            )?;
            assert!(Profile::load(&state, &root).is_err());
        }
        fs::remove_file(folder.join("edits.json"))?;
        let dir = folder.join("build");
        fs::create_dir(&dir)?;
        std::os::unix::fs::symlink(folder.join("compose.yaml"), dir.join("web.Dockerfile"))?;
        assert!(Profile::load(&state, &root).is_err());
        fs::remove_dir_all(&dir)?;
        fs::remove_file(folder.join("compose.yaml"))?;
        std::os::unix::fs::symlink(root.join("file"), folder.join("compose.yaml"))?;
        assert!(Profile::load(&state, &root).is_err());
        Ok(())
    }
}
