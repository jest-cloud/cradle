//! Build from an immutable, checked set of tracked files. The Docker CLI
//! receives a fresh directory and never traverses the real worktree.
use super::{Map, Recipe, live::LiveReload, pinned};
use crate::project::{git, hash, read_file};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path},
};

fn safe_relative(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 512
        && !s.contains(['\0', '\r', '\n', '\\'])
        && Path::new(s)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

pub(super) fn write_staged(dest: &Path, rel: &Path, content: &[u8], mode: u32) -> Result<()> {
    use std::io::Write;
    let file = dest.join(rel);
    let parent = file.parent().unwrap();
    fs::create_dir_all(parent)?;
    // Daemons run with umask 077. Keep the staging root private but
    // make nested folders traversable by a non-root image USER.
    for folder in parent.ancestors().take_while(|dir| *dir != dest) {
        fs::set_permissions(folder, fs::Permissions::from_mode(0o755))?;
    }
    fs::File::create_new(&file)?.write_all(content)?;
    fs::set_permissions(file, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn copy_context(
    root: &Path,
    context: &str,
    dest: Option<&Path>,
    reload: Option<&LiveReload>,
) -> Result<(Map<String>, Map<String>)> {
    ensure!(
        safe_relative(context),
        "Choose a relative build context inside this checkout"
    );
    let base = root.join(context);
    ensure!(
        base.canonicalize()? == base && base.is_dir(),
        "Unsafe build context"
    );
    // Only the enrolled checkout's index can grant tracked status. Running
    // Git inside the context could silently select a nested repository.
    let files = git(root, &["ls-files", "--cached", "-z", "--", context])?;
    let mut snapshot = Map::new();
    let mut live = Map::new();
    let mut total = 0;
    for entry in files.split(|v| *v == 0).filter(|v| !v.is_empty()) {
        let name = std::str::from_utf8(entry)?;
        ensure!(safe_relative(name), "Unsupported build input");
        if name.split('/').any(|s| {
            let n = s.to_ascii_lowercase();
            n.starts_with('.') && n != ".dockerignore"
                || matches!(
                    n.as_str(),
                    "node_modules"
                        | "target"
                        | "dist"
                        | "credentials"
                        | "secrets"
                        | "id_rsa"
                        | "id_ed25519"
                )
                || [".pem", ".key", ".p12", ".pfx", ".env", ".kubeconfig"]
                    .iter()
                    .any(|ext| n.ends_with(ext))
        }) {
            continue;
        }
        // Apply exclusions to the entire checkout-relative path before
        // stripping the context, including when it is itself a hidden folder.
        let full = root.join(name);
        let rel = full.strip_prefix(&base)?;
        let name = rel.to_str().context("Unsupported build input")?;
        ensure!(!name.is_empty(), "Unsupported build context");
        let content =
            read_file(&base, rel).with_context(|| format!("Review build input {name}"))?;
        total += content.len();
        ensure!(
            total <= 128 * 1024 * 1024 && snapshot.len() < 8192,
            "Reduce build context to 128 MiB and 8192 files"
        );
        if name == "Dockerfile" {
            let dockerfile = std::str::from_utf8(&content)?;
            let mut seen = false;
            for line in dockerfile.lines().map(str::trim).filter(|s| !s.is_empty()) {
                let mut words = line.split_whitespace();
                let op = words.next().unwrap().to_ascii_uppercase();
                if op.starts_with('#') {
                    ensure!(
                        !line.contains('='),
                        "Dockerfile parser directives are unsupported"
                    );
                    continue;
                }
                ensure!(
                    !line.ends_with('\\'),
                    "Use one instruction per Dockerfile line"
                );
                if op == "FROM" {
                    let image = words.next().context("Missing build base image")?;
                    ensure!(
                        !seen && words.next().is_none() && pinned(image),
                        "Use one digest-pinned build base"
                    );
                    seen = true;
                } else {
                    ensure!(
                        seen && matches!(
                            op.as_str(),
                            "COPY"
                                | "RUN"
                                | "WORKDIR"
                                | "USER"
                                | "ENV"
                                | "EXPOSE"
                                | "CMD"
                                | "ENTRYPOINT"
                                | "LABEL"
                                | "STOPSIGNAL"
                        ) && !words.clone().any(|word| word.starts_with("--from")
                            || word.starts_with("--mount")
                            || word.starts_with("--network")
                            || word.starts_with("--security")),
                        "Unsupported build instruction or option in {op}"
                    );
                }
            }
            ensure!(seen, "Missing build base image");
        }
        let meta = base.join(rel).symlink_metadata()?;
        let mode = if meta.mode() & 0o111 != 0 {
            0o755
        } else {
            0o644
        };
        let dynamic = reload.is_some_and(|r| r.includes(name));
        let digest = if dynamic {
            LiveReload::check_file(&meta, &content)?;
            live.insert(name.to_owned(), hash(&content));
            "live".to_owned()
        } else {
            hash(&content)
        };
        ensure!(
            snapshot
                .insert(name.to_owned(), format!("{mode}:{digest}"))
                .is_none(),
            "Resolve duplicate build inputs before approval"
        );
        // Editable code must never be visible to COPY, RUN or build hooks.
        if !dynamic && let Some(dest) = dest {
            write_staged(dest, rel, &content, mode)?;
        }
    }
    ensure!(
        snapshot.contains_key("Dockerfile"),
        "Track Dockerfile in Git inside the build context"
    );
    ensure!(
        reload.is_none_or(|r| r.files.len() == live.len()),
        "Track each declared live source inside this build context"
    );
    Ok((snapshot, live))
}

impl Recipe {
    // Metadata for the desktop diff only. The build still receives the
    // separately verified, tracked snapshot from copy_context.
    pub fn review_path(&self, name: &str) -> bool {
        if matches!(name, "cradle.toml" | "compose.yaml") {
            return true;
        }
        if name.split('/').any(|part| {
            part.starts_with('.')
                || matches!(
                    part,
                    "node_modules" | "secrets" | "credentials" | "dist" | "target"
                )
                || [".key", ".pem", ".env", ".p12", ".pfx"]
                    .iter()
                    .any(|ext| part.to_ascii_lowercase().ends_with(ext))
        }) {
            return false;
        }
        self.services
            .values()
            .filter_map(|s| s.build.as_ref())
            .any(|b| {
                let context = b.context().trim_start_matches("./");
                context.is_empty() || context == "." || Path::new(name).starts_with(context)
            })
            || self.rules.patterns.values().flatten().any(|p| {
                p == name
                    || p.strip_suffix("**")
                        .is_some_and(|prefix| name.starts_with(prefix))
            })
    }
    pub fn capture(&mut self, root: &Path) -> Result<Map<String>> {
        self.detect_variants(root)?;
        let mut sources = Map::new();
        for (name, service) in &mut self.services {
            if let Some(build) = &service.build {
                let (snapshot, live) =
                    copy_context(root, build.context(), None, self.live_reload.get(name))
                        .with_context(|| format!("Review the build for {name}"))?;
                for (path, digest) in live {
                    sources.insert(format!("{name}/{path}"), digest);
                }
                service.inputs = Some(hash(serde_json::to_vec(&snapshot)?));
                service.count =
                    snapshot.len() - self.live_reload.get(name).map_or(0, |r| r.files.len());
            }
        }
        Ok(sources)
    }

    pub fn stage_build(&self, root: &Path, name: &str) -> Result<Option<tempfile::TempDir>> {
        let s = &self.services[name];
        let Some(build) = &s.build else {
            return Ok(None);
        };
        let stage = tempfile::tempdir()?;
        let (captured, _) = copy_context(
            self.linked_root(root, name),
            build.context(),
            Some(stage.path()),
            self.live_reload.get(name),
        )?;
        ensure!(
            s.inputs.as_ref() == Some(&hash(serde_json::to_vec(&captured)?)),
            "Source changed during build staging"
        );
        Ok(Some(stage))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selecting_a_subdirectory_preserves_checkout_boundaries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        git(&root, &["init", "-q"])?;
        let dockerfile = format!("FROM fixture@sha256:{}\n", "a".repeat(64));
        for folder in ["web", ".private", "secrets", "nested"] {
            let dir = root.join(folder);
            fs::create_dir(&dir)?;
            fs::write(dir.join("Dockerfile"), &dockerfile)?;
            if folder == "nested" {
                git(&dir, &["init", "-q"])?;
                git(&dir, &["add", "Dockerfile"])?;
            } else {
                git(&root, &["add", folder])?;
            }
        }
        let stage = tempfile::tempdir()?;
        let (files, _) = copy_context(&root, "./web", Some(stage.path()), None)?;
        assert_eq!(files.len(), 1);
        assert_eq!(
            fs::read_to_string(stage.path().join("Dockerfile"))?,
            dockerfile
        );
        for context in [".private", "secrets", "nested"] {
            assert!(
                copy_context(&root, context, None, None).is_err(),
                "{context}"
            );
        }
        Ok(())
    }

    #[test]
    fn build_only_tracks_the_reviewed_context() -> Result<()> {
        use std::{os::unix::fs::symlink, process::Command};
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let git = |args: &[&str]| {
            assert!(
                Command::new("/usr/bin/git")
                    .env_clear()
                    .current_dir(&root)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            )
        };
        git(&["init", "-q"]);
        let dockerfile = format!("FROM fixture@sha256:{}\nCOPY app.js /\n", "a".repeat(64));
        fs::write(root.join("Dockerfile"), &dockerfile)?;
        fs::write(root.join("app.js"), "reviewed")?;
        fs::write(root.join(".env"), "excluded")?;
        fs::write(root.join("cert.pem"), "excluded")?;
        git(&["add", "."]);
        fs::write(root.join("local"), "untracked")?;
        let mut r = Recipe::parse(
            "services:\n  web:\n    build: .\n    ports: ['80']\n",
            None,
            "app",
            "repo",
        )?;
        r.capture(&root)?;
        let stage = r.stage_build(&root, "web")?.unwrap();
        assert_eq!(fs::read_dir(stage.path())?.count(), 2);
        assert_eq!(fs::read(stage.path().join("app.js"))?, b"reviewed");
        assert!(copy_context(&root, "../", None, None).is_err());
        fs::write(root.join("app.js"), "changed")?;
        assert!(r.stage_build(&root, "web").is_err());
        for bad in [
            "FROM fixture:latest",
            "# syntax=elsewhere\nFROM scratch",
            "FROM scratch\nADD https://example.invalid /",
        ] {
            fs::write(root.join("Dockerfile"), bad)?;
            assert!(r.capture(&root).is_err());
        }
        fs::write(root.join("Dockerfile"), dockerfile)?;
        fs::remove_file(root.join("app.js"))?;
        symlink(root.join(".env"), root.join("app.js"))?;
        assert!(r.stage_build(&root, "web").is_err());
        Ok(())
    }
}
