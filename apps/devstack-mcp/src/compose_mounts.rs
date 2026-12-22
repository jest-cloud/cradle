//! Folders and files that a project mounts from its own checkout. The private
//! VM never sees the Mac's disk, so Cradle copies them in and repeats that for
//! each change. Nothing a container writes comes back to the checkout.
use super::{
    Map, Recipe,
    inputs::{content_hash, left_out},
};
use crate::profile::Profile;
use crate::project::{Project, Snapshot, git, hash, read_file};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
};

pub(super) const FILES: usize = 20_000;
pub(super) const BYTES: u64 = 512 * 1024 * 1024;

/// What to change in one container.
pub struct Upload {
    /// Laid out from the container's root.
    pub stage: Option<tempfile::TempDir>,
    /// Every path that the checkout provides now.
    pub paths: BTreeSet<String>,
}

fn key(service: &str, index: usize, file: &str) -> String {
    format!("{service}:{index}:{file}")
}

/// A link may point only at something in the same mounted folder.
fn link(base: &Path, file: &Path) -> Result<Option<PathBuf>> {
    let target = fs::read_link(base.join(file))?;
    let mut depth = file.components().count() as i64 - 1;
    for part in target.components() {
        match part {
            Component::Normal(_) => depth += 1,
            Component::ParentDir => depth -= 1,
            Component::CurDir => {}
            _ => return Ok(None),
        }
        if depth < 0 {
            return Ok(None);
        }
    }
    Ok(Some(target))
}

/// Names and metadata only. An empty name stands for a single mounted file.
fn list(root: &Path, source: &str) -> Result<Map<String>> {
    let base = root.join(source);
    let Ok(meta) = base.symlink_metadata() else {
        // Docker creates a missing folder, which often holds data that Git
        // ignores. A name with a dot was probably meant to be a file.
        let name = Path::new(source).file_name().unwrap_or_default();
        ensure!(
            !name.to_string_lossy().contains('.'),
            "Add {source} to the checkout. The Compose file mounts it."
        );
        return Ok(Map::new());
    };
    ensure!(
        base.canonicalize()? == root.join(source.trim_start_matches("./")).canonicalize()?
            && !meta.is_symlink()
            && base.canonicalize()?.starts_with(root),
        "{source} leads outside this checkout"
    );
    let listed = git(
        root,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
            "--",
            source,
        ],
    )?;
    let base = base.canonicalize()?;
    let mut files = Map::new();
    let mut bytes = 0;
    for raw in listed.split(|b| *b == 0).filter(|raw| !raw.is_empty()) {
        let name = std::str::from_utf8(raw).context("Use UTF-8 file names")?;
        if left_out(root, name) {
            continue;
        }
        let full = root.join(name);
        // Git still lists a file that someone deleted.
        let Ok(meta) = full.symlink_metadata() else {
            continue;
        };
        let rel = full.strip_prefix(&base)?;
        let digest = if meta.is_symlink() {
            match link(&base, rel)? {
                Some(target) => format!("link:{}", target.display()),
                None => continue,
            }
        } else if meta.is_file() {
            bytes += meta.len();
            format!(
                "{}-{}-{}-{}-{}",
                meta.ino(),
                meta.size(),
                meta.mtime(),
                meta.mtime_nsec(),
                meta.mode() & 0o111
            )
        } else {
            // A nested repository has its own rules.
            continue;
        };
        files.insert(rel.to_str().context("Use UTF-8 file names")?.into(), digest);
        ensure!(
            files.len() <= FILES && bytes <= BYTES,
            "{source} has over {FILES} files or 512 MiB. Mount a smaller folder, or add what the app doesn't need to .gitignore."
        );
    }
    ensure!(
        !meta.is_file() || !files.is_empty(),
        "Cradle doesn't copy {source}, because Git ignores it or its name suggests a secret. List it under secrets or configs instead of volumes."
    );
    Ok(files)
}

/// Copying sets the access of a folder that the image already has, so use what
/// images normally have.
fn usual_mode(stage: &Path, dir: &Path) -> u32 {
    if dir == stage.join("tmp") {
        0o1777
    } else if dir == stage.join("root") {
        0o700
    } else {
        0o755
    }
}

/// Lay out one file from `secrets` or `configs` for copying.
pub fn place(stage: &Path, target: &str, data: &[u8]) -> Result<()> {
    let to = stage.join(target.trim_start_matches('/'));
    let parent = to.parent().context("Missing folder")?;
    fs::create_dir_all(parent)?;
    for dir in parent.ancestors().take_while(|dir| *dir != stage) {
        fs::set_permissions(dir, fs::Permissions::from_mode(usual_mode(stage, dir)))?;
    }
    fs::write(&to, data)?;
    // Compose lets every user in the container read these.
    fs::set_permissions(to, fs::Permissions::from_mode(0o644))?;
    Ok(())
}

fn write(root: &Path, base: &Path, file: &str, to: &Path, local: Option<&Profile>) -> Result<()> {
    let from = if file.is_empty() {
        base.to_owned()
    } else {
        base.join(file)
    };
    let rel = from.strip_prefix(root)?;
    let edit = local.filter(|p| p.edits(rel));
    if from.symlink_metadata()?.is_symlink() {
        ensure!(edit.is_none(), "A locally edited source became a link");
        let target = link(base, Path::new(file))?.context("Link changed during copying")?;
        std::os::unix::fs::symlink(target, to)?;
        return Ok(());
    }
    let data = read_file(root, rel)?;
    let data = match edit {
        Some(p) => p.transform(rel, data)?,
        None => data,
    };
    let run = from.symlink_metadata()?.mode() & 0o111 != 0;
    fs::write(to, data)?;
    // The image decides which user runs, and that user may need to write here.
    fs::set_permissions(
        to,
        fs::Permissions::from_mode(if run { 0o777 } else { 0o666 }),
    )?;
    Ok(())
}

impl Project {
    pub fn mounts_code(&self) -> bool {
        self.compose.services.values().any(|s| !s.mounts.is_empty())
    }
}

impl Recipe {
    #[cfg(test)]
    pub(super) fn capture_mounts(&mut self, root: &Path, sources: &mut Map<String>) -> Result<()> {
        self.capture_mounts_using(root, sources, None)
    }
    pub(super) fn capture_mounts_using(
        &mut self,
        root: &Path,
        sources: &mut Map<String>,
        local: Option<&Profile>,
    ) -> Result<()> {
        // Several dev servers can mount the same package tree. List it once
        // per capture, but keep each service's destination and digest separate.
        let mut folders = Map::new();
        for (name, service) in &mut self.services {
            let shared = self.sharing.contains_key(name);
            let mut contents = Vec::new();
            for (index, (source, _)) in service.mounts.iter().enumerate() {
                let base = root.join(source).canonicalize();
                if !folders.contains_key(source) {
                    folders.insert(source.clone(), list(root, source)?);
                }
                for (file, digest) in &folders[source] {
                    if shared {
                        let base = base.as_ref().ok().context("Missing mounted folder")?;
                        let path = if file.is_empty() {
                            base.clone()
                        } else {
                            base.join(file)
                        };
                        let meta = path.symlink_metadata()?;
                        let content = if meta.is_symlink() {
                            digest.clone()
                        } else {
                            let rel = path.strip_prefix(root)?;
                            match local.filter(|p| p.edits(rel)) {
                                Some(p) => hash(p.transform(rel, read_file(root, rel)?)?),
                                None => content_hash(root, rel, &meta)?,
                            }
                        };
                        contents.push((index, file.clone(), meta.mode() & 0o111 != 0, content));
                    }
                    sources.insert(key(name, index, file), digest.clone());
                }
            }
            if shared && !service.mounts.is_empty() {
                service.mounted = Some(hash(serde_json::to_vec(&contents)?));
            }
        }
        Ok(())
    }

    /// Copy what changed since `old` to a folder shaped like the container.
    pub fn stage_mounts(
        &self,
        root: &Path,
        name: &str,
        new: &Snapshot,
        old: Option<&Snapshot>,
    ) -> Result<Option<Upload>> {
        let mounts = &self.services[name].mounts;
        if mounts.is_empty() {
            return Ok(None);
        }
        let profile = Profile::checked(root, self)?;
        let mut upload = Upload {
            stage: None,
            paths: BTreeSet::new(),
        };
        for (index, (source, target)) in mounts.iter().enumerate() {
            let prefix = key(name, index, "");
            if !root.join(source).exists() {
                continue;
            }
            let base = root.join(source).canonicalize()?;
            ensure!(
                base.starts_with(root),
                "{source} leads outside this checkout"
            );
            for (id, digest) in new.0.range(prefix.clone()..) {
                let Some(file) = id.strip_prefix(&prefix) else {
                    break;
                };
                let path = if file.is_empty() {
                    target.clone()
                } else {
                    format!("{target}/{file}")
                };
                upload.paths.insert(path.clone());
                if old.and_then(|snap| snap.0.get(id)) == Some(digest) {
                    continue;
                }
                let stage = match &upload.stage {
                    Some(dir) => dir,
                    None => upload.stage.insert(tempfile::tempdir()?),
                };
                let to = stage.path().join(&path[1..]);
                let parent = to.parent().context("Missing folder")?;
                fs::create_dir_all(parent)?;
                // Folders above the mount belong to the image. Keep their
                // usual access. The project's own folders must be writable.
                let top = stage.path().join(&target[1..]);
                for dir in parent.ancestors().take_while(|dir| *dir != stage.path()) {
                    let mode = if !file.is_empty() && dir.starts_with(&top) {
                        0o777
                    } else {
                        usual_mode(stage.path(), dir)
                    };
                    fs::set_permissions(dir, fs::Permissions::from_mode(mode))?;
                }
                match write(root, &base, file, &to, profile.as_ref()) {
                    // An editor can replace a file while it's being copied.
                    // The next check sees the difference and sends it again.
                    Err(_) if !base.join(file).exists() => {}
                    other => other.with_context(|| format!("Could not copy {source}/{file}"))?,
                }
            }
        }
        Ok(Some(upload))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recipe(volumes: &str) -> Result<Recipe> {
        Recipe::parse(
            &format!(
                "services:\n  web:\n    image: any\n    ports: ['80']\n    volumes: {volumes}\n"
            ),
            None,
            "app",
            "repo",
        )
    }

    #[test]
    fn repeated_mounts_follow_edits_and_deletions_in_each_service() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        git(&root, &["init", "-q"])?;
        fs::create_dir(root.join("lib"))?;
        let file = root.join("lib/main.js");
        fs::write(&file, "one")?;
        let mut r = Recipe::parse(
            "services:\n  web:\n    image: any\n    ports: ['80']\n    volumes: ['./lib:/web/lib']\n  api:\n    image: any\n    volumes: ['./lib:/api/lib']\n",
            None,
            "app",
            "repo",
        )?;
        let mut read = || -> Result<Snapshot> {
            let mut files = Map::new();
            r.capture_mounts(&root, &mut files)?;
            Ok(Snapshot(files))
        };
        let first = read()?;
        fs::write(&file, "two updated")?;
        let next = read()?;
        for service in ["web", "api"] {
            let id = key(service, 0, "main.js");
            assert_ne!(first.0[&id], next.0[&id]);
        }
        fs::remove_file(file)?;
        assert!(read()?.0.is_empty());
        Ok(())
    }

    #[test]
    fn mounted_files_follow_the_checkout_and_leave_secrets_behind() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        git(&root, &["init", "-q"])?;
        for (name, text) in [
            (".gitignore", "ignored\n"),
            ("main.any", "one"),
            ("lib/new-language.xyz", "two"),
            (".env.local", "secret"),
            ("key.pem", "secret"),
            ("ignored", "large"),
            ("server.conf", "conf"),
        ] {
            let file = root.join(name);
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, text)?;
        }
        std::os::unix::fs::symlink("lib/new-language.xyz", root.join("inside"))?;
        std::os::unix::fs::symlink("/etc/hosts", root.join("outside"))?;
        std::os::unix::fs::symlink("../elsewhere", root.join("lib/above"))?;
        git(&root, &["add", "main.any"])?;
        let r = recipe("['.:/app', './server.conf:/etc/tool/server.conf:ro']")?;
        let read = || -> Result<Snapshot> {
            let mut files = Map::new();
            r.clone().capture_mounts(&root, &mut files)?;
            Ok(Snapshot(files))
        };
        let first = read()?;
        let all = r.stage_mounts(&root, "web", &first, None)?.unwrap();
        let expected = [
            "/app/.gitignore",
            "/app/inside",
            "/app/lib/above",
            "/app/lib/new-language.xyz",
            "/app/main.any",
            "/app/server.conf",
            "/etc/tool/server.conf",
        ];
        assert_eq!(
            all.paths.iter().map(String::as_str).collect::<Vec<_>>(),
            expected
        );
        let stage = all.stage.unwrap();
        assert_eq!(
            fs::read(stage.path().join("etc/tool/server.conf"))?,
            b"conf"
        );
        let mode = |path: &str| fs::metadata(stage.path().join(path)).unwrap().mode() & 0o7777;
        assert_eq!(
            (mode("etc"), mode("app/lib"), mode("app/main.any")),
            (0o755, 0o777, 0o666)
        );

        fs::write(root.join("main.any"), "changed")?;
        fs::remove_file(root.join("lib/new-language.xyz"))?;
        let second = read()?;
        let next = r
            .stage_mounts(&root, "web", &second, Some(&first))?
            .unwrap();
        assert!(!next.paths.contains("/app/lib/new-language.xyz"));
        let stage = next.stage.unwrap();
        assert_eq!(fs::read(stage.path().join("app/main.any"))?, b"changed");
        assert!(!stage.path().join("etc").exists());
        let same = r
            .stage_mounts(&root, "web", &second, Some(&second))?
            .unwrap();
        assert!(same.stage.is_none());

        std::os::unix::fs::symlink("/private/tmp", root.join("escape"))?;
        let mut bad = recipe("['./escape:/app']")?;
        assert!(bad.capture_mounts(&root, &mut Map::new()).is_err());
        assert!(recipe("['../other:/app']").is_err());
        let try_one = |source: &str| {
            let mut r = recipe(&format!("['./{source}:/x']")).unwrap();
            r.capture_mounts(&root, &mut Map::new())
        };
        try_one("data/not-yet")?;
        assert!(try_one("gone.conf").is_err());
        for hidden in ["ignored", "key.pem"] {
            let error = try_one(hidden).unwrap_err().to_string();
            assert!(error.contains("under secrets or configs"), "{error}");
        }
        Ok(())
    }

    #[test]
    fn a_shared_service_is_new_when_its_files_change() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        git(&root, &["init", "-q"])?;
        fs::create_dir(root.join("db"))?;
        fs::write(root.join("db/Dockerfile"), "FROM any\n")?;
        fs::write(root.join("first.sql"), "one")?;
        git(&root, &["add", "."])?;
        let find = |db: &str| -> Result<(Recipe, String)> {
            let yaml = format!(
                "services:\n  web: {{image: any, ports: ['80']}}\n  db: {{{db}, x-cradle: {{share: project}}}}\n"
            );
            let mut r = Recipe::parse(&yaml, None, "app", "repo")?;
            r.capture(&root)?;
            let key = r.provider["db"].1.clone();
            // Reading the files again changes nothing.
            r.capture(&root)?;
            assert_eq!(r.provider["db"].1, key);
            Ok((r, key))
        };
        for (db, file) in [
            (
                "image: any, volumes: ['./first.sql:/first.sql']",
                "first.sql",
            ),
            ("build: db", "db/Dockerfile"),
        ] {
            let (before, first) = find(db)?;
            let text = fs::read_to_string(root.join(file))?;
            fs::write(root.join(file), format!("{text}# changed\n"))?;
            let (after, second) = find(db)?;
            assert!(before != after && first != second, "{file}");
            fs::write(root.join(file), text)?;
            assert_eq!(find(db)?.1, first, "{file}");
        }
        Ok(())
    }
}
