//! A reviewed allowlist of runtime source files. These files are absent from
//! the Docker build, even on the initial launch. Only a private container can
//! receive them, at the same relative paths under its approved app directory.
use super::{Project, Recipe, inputs::write_staged};
use crate::project::{Snapshot, hash, read_file};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fs::Metadata, os::unix::fs::MetadataExt, path::Path};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LiveReload {
    pub target: String,
    pub files: Vec<String>,
}

fn segment(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('.')
        && !matches!(
            s.to_ascii_lowercase().as_str(),
            "build" | "vendor" | "node_modules" | "dist" | "target" | "credentials" | "secrets"
        )
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

fn source(s: &str) -> bool {
    let path = Path::new(s);
    let name = path
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let lower = s.to_ascii_lowercase();
    s.len() <= 256
        && s.split('/').all(segment)
        && ![
            ".env",
            "env.",
            "secret",
            "credential",
            "config.",
            ".lock",
            "private_key",
            "package.",
        ]
        .iter()
        .any(|part| lower.contains(part))
        && (s.starts_with("src/")
            || s.starts_with("app/")
            || matches!(name, "app" | "main" | "server" | "index") && !s.contains('/'))
        && matches!(
            path.extension().and_then(|s| s.to_str()),
            Some(
                "js" | "mjs"
                    | "cjs"
                    | "jsx"
                    | "ts"
                    | "mts"
                    | "cts"
                    | "tsx"
                    | "vue"
                    | "svelte"
                    | "astro"
                    | "css"
                    | "scss"
                    | "html"
                    | "py"
                    | "rb"
                    | "php"
            )
        )
}

impl LiveReload {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            self.target.len() <= 128
                && [
                    "/app",
                    "/srv",
                    "/workspace",
                    "/usr/src/app",
                    "/home/node/app"
                ]
                .iter()
                .any(|base| self.target == *base
                    || self
                        .target
                        .strip_prefix(base)
                        .and_then(|s| s.strip_prefix('/'))
                        .is_some_and(|path| path.split('/').all(segment))),
            "Choose a guest app directory under /app, /srv, /workspace, /usr/src/app or /home/node/app"
        );
        let mut paths = BTreeSet::new();
        ensure!(
            (1..=128).contains(&self.files.len())
                && self
                    .files
                    .iter()
                    .all(|s| source(s) && paths.insert(s.to_ascii_lowercase())),
            "Choose up to 128 distinct tracked source files in src/ or app/, or a root app, main, server or index module"
        );
        Ok(())
    }

    pub(super) fn includes(&self, name: &str) -> bool {
        self.files.iter().any(|file| file == name)
    }

    pub(super) fn check_file(meta: &Metadata, data: &[u8]) -> Result<()> {
        ensure!(
            meta.is_file()
                && meta.nlink() == 1
                && meta.mode() & 0o111 == 0
                && data.len() <= 4 * 1024 * 1024
                && !data.contains(&0)
                && std::str::from_utf8(data).is_ok(),
            "Live sources must be non-executable, unlinked UTF-8 files up to 4 MiB"
        );
        Ok(())
    }
}

impl Project {
    pub fn live_reload(&self) -> bool {
        !self.compose.live_reload.is_empty()
    }
}

impl Recipe {
    pub fn stage_live(
        &self,
        root: &Path,
        name: &str,
        new: &Snapshot,
        old: Option<&Snapshot>,
    ) -> Result<Option<tempfile::TempDir>> {
        let Some(live) = self.live_reload.get(name) else {
            return Ok(None);
        };
        let build = self.services[name]
            .build
            .as_ref()
            .context("Live reload needs a private build")?;
        let base = root.join(build.context());
        let mut stage = None;
        for file in &live.files {
            let key = format!("{name}/{file}");
            let digest = new.0.get(&key).context("Missing live input")?;
            if old.and_then(|snap| snap.0.get(&key)) == Some(digest) {
                continue;
            }
            let rel = Path::new(file);
            let data = read_file(&base, rel)?;
            LiveReload::check_file(&base.join(rel).symlink_metadata()?, &data)?;
            ensure!(&hash(&data) == digest, "Live source changed during staging");
            let folder = match &stage {
                Some(dir) => dir,
                None => stage.insert(tempfile::tempdir()?),
            };
            write_staged(folder.path(), rel, &data, 0o644)?;
        }
        Ok(stage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::git;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };

    const YAML: &str = "services:\n  web:\n    build: ./web\n    ports: ['3000']\n";
    const POLICY: &str = r#"
version = 1
project = "ledger"
entrypoints = ["web"]
compose = ["compose.yaml"]
[services.web]
scope = "worktree"
[services.web.live_reload]
target = "/app"
files = ["src/main.ts", "src/style.css"]
"#;

    fn checkout() -> Result<(tempfile::TempDir, Project)> {
        let parent = tempfile::tempdir()?;
        let root = parent.path().canonicalize()?.join("ledger");
        fs::create_dir_all(root.join("web/src"))?;
        git(&root, &["init", "-q", "-b", "main"])?;
        fs::write(root.join("compose.yaml"), YAML)?;
        fs::write(root.join("cradle.toml"), POLICY)?;
        fs::write(
            root.join("web/Dockerfile"),
            format!(
                "FROM example@sha256:{}\nWORKDIR /app\nCOPY . .\n",
                "a".repeat(64)
            ),
        )?;
        for name in [
            "package-lock.json",
            "package.json",
            "src/main.ts",
            "src/style.css",
            "src/other.ts",
            ".env",
        ] {
            fs::write(root.join("web").join(name), "original")?;
        }
        git(&root, &["add", "."])?;
        Ok((parent, Project::discover(&root)?))
    }

    #[test]
    fn source_edits_change_the_plan_only_and_never_reach_the_build() -> Result<()> {
        let (_dir, p) = checkout()?;
        let r = &p.compose;
        let snap = p.sources()?;
        let live = r.stage_live(&p.root, "web", &snap, None)?.unwrap();
        assert_eq!(fs::read(live.path().join("src/style.css"))?, b"original");
        assert_eq!(fs::read_dir(live.path().join("src"))?.count(), 2);
        assert!(!live.path().join(".env").exists());
        assert_eq!(p.describe()["compose"][0]["live_reload"]["target"], "/app");
        fs::write(p.root.join("web/src/main.ts"), "edited")?;
        let next = p.sources()?;
        assert_ne!(snap.key(), next.key());
        assert_eq!(Project::discover(&p.root)?, p);
        assert!(r.stage_live(&p.root, "web", &snap, None).is_err());
        let change = r.stage_live(&p.root, "web", &next, Some(&snap))?.unwrap();
        assert_eq!(fs::read(change.path().join("src/main.ts"))?, b"edited");
        assert_eq!(fs::read_dir(change.path().join("src"))?.count(), 1);
        assert!(r.stage_live(&p.root, "web", &next, Some(&next))?.is_none());
        let interrupted = Snapshot(Default::default());
        let retry = r
            .stage_live(&p.root, "web", &next, Some(&interrupted))?
            .unwrap();
        assert_eq!(fs::read_dir(retry.path().join("src"))?.count(), 2);
        let build = r.stage_build(&p.root, "web")?.unwrap();
        assert_eq!(fs::read_dir(build.path().join("src"))?.count(), 1);
        assert_eq!(fs::read(build.path().join("src/other.ts"))?, b"original");
        assert!(!build.path().join(".env").exists());
        Ok(())
    }

    #[test]
    fn changes_to_policy_or_the_dockerfile_still_require_review() -> Result<()> {
        let (_dir, p) = checkout()?;
        for name in ["web/Dockerfile", "compose.yaml", "cradle.toml"] {
            let path = p.root.join(name);
            let before = fs::read_to_string(&path)?;
            fs::write(&path, format!("{before}\n"))?;
            assert!(p.sources().is_err(), "{name}");
            fs::write(path, before)?;
        }
        p.verify()?;
        // Other files in the build need a new image instead.
        let before = p.sources()?;
        fs::write(p.root.join("web/src/other.ts"), "edited")?;
        let after = p.sources()?;
        assert_ne!(before, after);
        assert_eq!(after.clone().with_images_of(&before), before);
        git(&p.root, &["rm", "--cached", "web/src/main.ts"])?;
        assert!(p.sources().is_err());
        Ok(())
    }

    #[test]
    fn removed_or_unsafe_live_inputs_never_sync() -> Result<()> {
        let (_dir, p) = checkout()?;
        let src = p.root.join("web/src/main.ts");
        let other = p.root.join("web/.env");
        fs::set_permissions(&src, fs::Permissions::from_mode(0o755))?;
        assert!(p.sources().is_err());
        fs::remove_file(&src)?;
        assert!(p.sources().is_err());
        symlink(&other, &src)?;
        assert!(p.sources().is_err());
        fs::remove_file(&src)?;
        fs::hard_link(&other, &src)?;
        assert!(p.sources().is_err());
        fs::remove_file(&src)?;
        fs::write(&src, b"\0binary")?;
        assert!(p.sources().is_err());
        Ok(())
    }

    #[test]
    fn only_explicit_private_build_sources_can_be_mutable() {
        let valid =
            |yaml: &str, policy: &str| Recipe::parse(yaml, Some(policy), "ledger", "repo").is_ok();
        assert!(valid(YAML, POLICY));
        for name in [
            "../app.js",
            "src/../app.js",
            "src//foo.js",
            "src/.git/test.js",
            "**",
            "src/*.ts",
            "src/secret.js",
            "src/node_modules/a.js",
            "src/.env",
            "package.json",
            "src/password.key",
            "Dockerfile",
            "src/story.config.ts",
            "src/style.css",
        ] {
            assert!(!valid(YAML, &POLICY.replace("src/main.ts", name)), "{name}");
        }
        for path in [
            "/app/../../etc",
            "/app//src",
            "/app/.config",
            "/appx",
            "/etc",
            "app",
        ] {
            assert!(!valid(YAML, &POLICY.replace("/app", path)), "{path}");
        }
        assert!(!valid(YAML, &POLICY.replace("worktree", "machine")));
        assert!(!valid(
            &YAML.replace(
                "build: ./web",
                &format!("image: myweb@sha256:{}", "a".repeat(64))
            ),
            POLICY
        ));
        assert!(!valid(
            &format!("{YAML}    volumes: ['data:/state']\nvolumes:\n  data: {{}}\n"),
            POLICY
        ));
    }
}
