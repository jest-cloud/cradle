//! Build from an immutable, checked set of tracked files. The Docker CLI
//! receives a fresh directory and never traverses the real worktree.
use super::{Map, Recipe, live::LiveReload};
use crate::profile::{PREFIX, Profile};
use crate::project::{git, hash, read_file};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path},
};

pub(crate) fn safe_relative(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 512
        && !s.starts_with('~')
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

/// Files that usually hold secrets, even when someone committed them.
pub(crate) fn private_name(part: &str) -> bool {
    let n = part.to_ascii_lowercase();
    n.starts_with(".env")
        || matches!(
            n.as_str(),
            ".git"
                | ".ssh"
                | ".aws"
                | ".gnupg"
                | ".docker"
                | ".kube"
                | ".netrc"
                | ".npmrc"
                | ".pypirc"
                | "node_modules"
                | "credentials"
                | "secrets"
                | "id_rsa"
                | "id_ed25519"
        )
        || [".pem", ".key", ".p12", ".pfx", ".env", ".kubeconfig"]
            .iter()
            .any(|ext| n.ends_with(ext))
}

/// Whether Cradle leaves a file out. Some files with private names are made to
/// be shared, such as a template, or npm settings without a password.
pub(super) fn left_out(root: &Path, name: &str) -> bool {
    let (folder, file) = name.rsplit_once('/').unwrap_or(("", name));
    if folder.split('/').any(private_name) {
        return true;
    }
    let lower = file.to_ascii_lowercase();
    let template = lower.starts_with(".env")
        && [".example", ".sample", ".template", ".dist"]
            .iter()
            .any(|end| lower.ends_with(end));
    if template || !private_name(file) {
        return false;
    }
    let secret = |line: &str| {
        let line = line.trim().to_ascii_lowercase();
        !line.starts_with(['#', ';'])
            && ["_auth", "_password", "//", "token"]
                .iter()
                .any(|word| line.contains(word) && line.contains('='))
            && !line.contains("${")
            && !line.starts_with("registry")
            && !line.contains(":registry")
    };
    lower != ".npmrc"
        || !read_file(root, Path::new(name))
            .ok()
            .and_then(|data| String::from_utf8(data).ok())
            .is_some_and(|text| !text.lines().any(secret))
}

/// The build runs inside the private VM and gets only the copied files, so a
/// Dockerfile can use anything except what reaches outside of the build.
fn check_dockerfile(text: &str) -> Result<()> {
    let mut stages = 0;
    let mut joined = String::new();
    let mut until: Vec<String> = Vec::new();
    for line in text.lines() {
        if let Some(end) = until.first() {
            if line.trim_start_matches('\t') == end {
                until.remove(0);
            }
            continue;
        }
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some(part) = line.strip_suffix('\\') {
            joined.push_str(part);
            joined.push(' ');
            continue;
        }
        joined.push_str(line);
        let instruction = std::mem::take(&mut joined);
        let mut words = instruction.split_whitespace();
        let op = words.next().unwrap_or_default().to_ascii_uppercase();
        for option in words.take_while(|word| word.starts_with("--")) {
            let outside = ["--network=host", "--security=insecure"].contains(&option)
                || option.starts_with("--mount=")
                    && ["type=secret", "type=ssh"]
                        .iter()
                        .any(|t| option.contains(t));
            ensure!(!outside, "Cradle can't run a build step with {option}.");
            ensure!(
                !option.starts_with("--platform") || !option.contains("amd64"),
                "Services run on Apple silicon. Remove {option}."
            );
        }
        if matches!(op.as_str(), "RUN" | "COPY" | "ADD") {
            until = instruction
                .split_whitespace()
                .filter_map(|word| word.split_once("<<").map(|(_, rest)| rest))
                .map(|rest| rest.trim_start_matches('-').trim_matches(['"', '\'']))
                .filter(|end| {
                    end.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                        && end.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                })
                .map(str::to_owned)
                .collect();
        }
        stages += usize::from(op == "FROM");
    }
    ensure!(stages > 0, "Add a FROM line to the Dockerfile");
    Ok(())
}

/// What each file held when it was last read. An unchanged file isn't read
/// again, because this runs every few seconds.
pub(super) fn content_hash(base: &Path, rel: &Path, meta: &fs::Metadata) -> Result<String> {
    type Seen = std::collections::HashMap<std::path::PathBuf, ([i64; 6], String)>;
    static SEEN: std::sync::Mutex<Option<Seen>> = std::sync::Mutex::new(None);
    let full = base.join(rel);
    let now = [
        meta.ino() as i64,
        meta.size() as i64,
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    ];
    let known = SEEN
        .lock()
        .unwrap()
        .get_or_insert_default()
        .get(&full)
        .filter(|(then, _)| *then == now)
        .map(|(_, digest)| digest.clone());
    if let Some(digest) = known.filter(|_| meta.is_file()) {
        return Ok(digest);
    }
    let digest = hash(read_file(base, rel)?);
    let mut seen = SEEN.lock().unwrap();
    let seen = seen.get_or_insert_default();
    if seen.len() > 100_000 {
        seen.clear();
    }
    seen.insert(full, (now, digest.clone()));
    Ok(digest)
}

/// The files that Docker would leave out of the build anyway. Reading them first
/// lets a small image build from the root of a large repository.
struct Ignored(Vec<(bool, Vec<u8>)>);

impl Ignored {
    /// Docker reads the rules next to the Dockerfile, or else those at the top
    /// of the build folder. Without rules that Cradle can read, nothing is left
    /// out here, and Docker reports what is wrong.
    fn read(base: &Path, tracked: &[u8], root: &Path, own: &str) -> Result<Self> {
        let folder = base.strip_prefix(root)?;
        for name in [own, ".dockerignore"] {
            let path = folder.join(name);
            let listed = tracked
                .split(|v| *v == 0)
                .any(|v| v == path.as_os_str().as_encoded_bytes());
            if listed && base.join(name).is_file() {
                return Ok(Self::parse(&String::from_utf8_lossy(&read_file(
                    base,
                    Path::new(name),
                )?)));
            }
        }
        Ok(Self(Vec::new()))
    }

    fn parse(text: &str) -> Self {
        let mut rules = Vec::new();
        for line in text.trim_start_matches('\u{feff}').lines() {
            if line.starts_with('#') {
                continue;
            }
            let line = line.trim();
            let (keep, line) = match line.strip_prefix('!') {
                Some(rest) => (true, rest.trim()),
                None => (false, line),
            };
            let parts: Vec<_> = line
                .split('/')
                .filter(|part| !matches!(*part, "" | "."))
                .collect();
            if parts.is_empty() {
                continue;
            }
            // Character sets, escapes and parent folders are rare. Leave files
            // with those to Docker.
            if line.contains(['[', '\\']) || parts.contains(&"..") {
                rules.clear();
                break;
            }
            rules.push((keep, parts.join("/").into_bytes()));
        }
        Self(rules)
    }

    /// The last rule that matches the file or a folder above it decides.
    fn contains(&self, name: &str) -> bool {
        let mut ignored = false;
        for (keep, rule) in &self.0 {
            if *keep == ignored && covers(rule, name.as_bytes()) {
                ignored = !keep;
            }
        }
        ignored
    }
}

/// Whether a rule matches this path or a folder that holds it.
fn covers(rule: &[u8], path: &[u8]) -> bool {
    match rule {
        [] => matches!(path, [] | [b'/', ..]),
        [b'*', b'*'] => true,
        [b'*', b'*', b'/', rest @ ..] | [b'*', b'*', rest @ ..] => {
            covers(rest, path)
                || (0..path.len()).any(|i| path[i] == b'/' && covers(rest, &path[i + 1..]))
        }
        [b'*', rest @ ..] => {
            let end = path.iter().position(|b| *b == b'/').unwrap_or(path.len());
            (0..=end).any(|i| covers(rest, &path[i..]))
        }
        [b'?', rest @ ..] => {
            // One character, which can take several bytes.
            let len = path
                .iter()
                .skip(1)
                .take_while(|b| **b & 0xc0 == 0x80)
                .count()
                + 1;
            !path.is_empty() && path[0] != b'/' && covers(rest, &path[len..])
        }
        [first, rest @ ..] => path.first() == Some(first) && covers(rest, &path[1..]),
    }
}

#[cfg(test)]
fn copy_context(
    root: &Path,
    context: &str,
    dest: Option<&Path>,
    reload: Option<&LiveReload>,
    dockerfile: &str,
) -> Result<(Map<String>, Map<String>)> {
    context_files(root, context, dest, reload, dockerfile, None)
}

fn context_files(
    root: &Path,
    context: &str,
    dest: Option<&Path>,
    reload: Option<&LiveReload>,
    dockerfile: &str,
    local: Option<&Profile>,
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
    let own = format!("{dockerfile}.dockerignore");
    let rules = [dockerfile, &own, ".dockerignore"];
    let managed = local.filter(|_| dockerfile.starts_with(PREFIX));
    let ignored = match managed.and_then(|p| p.files.get(&own)) {
        Some(text) => Ignored::parse(text),
        None => Ignored::read(&base, &files, root, &own)?,
    };
    let mut snapshot = Map::new();
    let mut live = Map::new();
    let mut total = 0;
    if let Some(p) = managed {
        ensure!(
            p.files.contains_key(dockerfile),
            "Missing {dockerfile} in the local profile’s build folder."
        );
        ensure!(
            !base.join(PREFIX).try_exists()?,
            "The local profile reserves the cradle-local folder. Choose a different build context."
        );
        for (name, body) in &p.files {
            if !rules.contains(&name.as_str()) && ignored.contains(name) {
                continue;
            }
            if name == dockerfile {
                check_dockerfile(body)?;
            }
            total += body.len() as u64;
            snapshot.insert(name.clone(), format!("{}:{}", 0o644, hash(body)));
            if let Some(dest) = dest {
                write_staged(dest, Path::new(name), body.as_bytes(), 0o644)?;
            }
        }
    }
    for entry in files.split(|v| *v == 0).filter(|v| !v.is_empty()) {
        let name = std::str::from_utf8(entry)?;
        // Docker always sends the files that say how to build.
        let inside = root.join(name);
        let inside = inside.strip_prefix(&base)?.to_str().unwrap_or_default();
        if !rules.contains(&inside) && ignored.contains(inside) {
            continue;
        }
        ensure!(safe_relative(name), "Unsupported build input");
        if left_out(root, name) {
            continue;
        }
        // Apply exclusions to the entire checkout-relative path before
        // stripping the context, including when it is itself a hidden folder.
        let full = root.join(name);
        let rel = full.strip_prefix(&base)?;
        let name = rel.to_str().context("Unsupported build input")?;
        ensure!(!name.is_empty(), "Unsupported build context");
        // Git still lists a file that someone deleted and hasn't committed.
        let Ok(meta) = full.symlink_metadata() else {
            continue;
        };
        total += meta.size();
        ensure!(
            total <= super::mounts::BYTES && snapshot.len() < super::mounts::FILES,
            "The build folder has over {} files or 512 MiB. Add what the image doesn't need to .dockerignore.",
            super::mounts::FILES
        );
        let dynamic = reload.is_some_and(|r| r.includes(name));
        let source = full.strip_prefix(root)?;
        let edit = local.filter(|p| p.edits(source));
        ensure!(
            !dynamic || edit.is_none(),
            "Use mounted files for local edits to live sources."
        );
        ensure!(
            edit.is_none() || !rules.contains(&name),
            "Use the local profile build folder for build rules."
        );
        let content = if dynamic || dest.is_some() || name == dockerfile || edit.is_some() {
            let data =
                read_file(&base, rel).with_context(|| format!("Review build input {name}"))?;
            Some(match edit {
                Some(p) => p.transform(source, data)?,
                None => data,
            })
        } else {
            None
        };
        if let Some(content) = content.as_ref().filter(|_| name == dockerfile) {
            check_dockerfile(
                std::str::from_utf8(content).context("Save the Dockerfile as UTF-8 text")?,
            )?;
        }
        let mode = if meta.mode() & 0o111 != 0 {
            0o755
        } else {
            0o644
        };
        let digest = match &content {
            Some(content) if dynamic => {
                LiveReload::check_file(&meta, content)?;
                live.insert(name.to_owned(), hash(content));
                "live".to_owned()
            }
            Some(content) => hash(content),
            None => content_hash(&base, rel, &meta)
                .with_context(|| format!("Review build input {name}"))?,
        };
        ensure!(
            snapshot
                .insert(name.to_owned(), format!("{mode}:{digest}"))
                .is_none(),
            "Resolve duplicate build inputs before approval"
        );
        // Editable code must never be visible to COPY, RUN or build hooks.
        if !dynamic && let (Some(dest), Some(content)) = (dest, &content) {
            write_staged(dest, rel, content, mode)?;
        }
    }
    ensure!(
        snapshot.contains_key(dockerfile),
        "Add {dockerfile} to Git. It must be inside the build folder."
    );
    ensure!(
        reload.is_none_or(|r| r.files.len() == live.len()),
        "Track each declared live source inside this build context"
    );
    Ok((snapshot, live))
}

pub struct StagedImage {
    folder: tempfile::TempDir,
    pub digest: String,
}
impl StagedImage {
    pub fn path(&self) -> &Path {
        self.folder.path()
    }
}

/// Marks the digest of an image's own files among a checkout's sources.
pub const BUILD: &str = "\u{1}build:";

/// A review covers how a private image is built, not each version of the code
/// in it. Everyone who shares an image must have built it from the same files.
fn reviewed(files: &Map<String>, dockerfile: &str, shared: bool) -> Result<String> {
    if shared {
        return Ok(hash(serde_json::to_vec(files)?));
    }
    let own = format!("{dockerfile}.dockerignore");
    let rules: Vec<_> = [dockerfile, &own, ".dockerignore"]
        .iter()
        .map(|name| files.get(*name))
        .collect();
    Ok(hash(serde_json::to_vec(&rules)?))
}
/// The files that only a new build can bring into the container. Cradle keeps
/// the ones in mounted folders up to date by itself.
fn image_files(service: &super::Service, files: &Map<String>) -> Result<String> {
    let plain = |path: &str| path.trim_start_matches("./").trim_matches('/').to_owned();
    let context = plain(service.build.as_ref().map_or("", |b| b.context()));
    let context = if context == "." { "" } else { &context };
    let mounted: Vec<_> = service.mounts.iter().map(|(from, _)| plain(from)).collect();
    let own: Vec<_> = files
        .iter()
        .filter(|(name, _)| {
            let path = Path::new(context).join(name);
            !mounted
                .iter()
                .any(|from| matches!(from.as_str(), "" | ".") || path.starts_with(from))
        })
        .collect();
    Ok(hash(serde_json::to_vec(&own)?))
}

impl Recipe {
    // Metadata for the desktop diff only. The build still receives the
    // separately verified, tracked snapshot from copy_context.
    pub fn review_path(&self, name: &str) -> bool {
        if name == "cradle.toml" || name == self.file {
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
            .flat_map(|s| &s.mounts)
            .any(|(source, _)| {
                let source = source.trim_start_matches("./");
                matches!(source, "" | ".") || Path::new(name).starts_with(source)
            })
            || self
                .services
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
    #[cfg(test)]
    pub fn capture(&mut self, root: &Path) -> Result<Map<String>> {
        self.capture_using(root, None)
    }
    pub fn capture_using(&mut self, root: &Path, local: Option<&Profile>) -> Result<Map<String>> {
        if let Some(p) = local {
            p.validate(root)?;
        }
        self.detect_variants(root)?;
        let mut sources = Map::new();
        // Services often build from the same files with other arguments. This
        // runs every few seconds, so read those files once.
        let mut read = std::collections::BTreeMap::new();
        for (name, service) in &mut self.services {
            if let Some(build) = &service.build {
                let reload = self.live_reload.get(name);
                let files = (build.context().to_owned(), build.dockerfile().to_owned());
                let (snapshot, live) = match read.get(&files).filter(|_| reload.is_none()) {
                    Some(seen) => Clone::clone(seen),
                    None => context_files(
                        root,
                        build.context(),
                        None,
                        reload,
                        build.dockerfile(),
                        local,
                    )
                    .with_context(|| format!("Review the build for {name}"))?,
                };
                if reload.is_none() {
                    read.entry(files)
                        .or_insert_with(|| (snapshot.clone(), live.clone()));
                }
                for (path, digest) in live {
                    sources.insert(format!("{name}/{path}"), digest);
                }
                let shared = self.provider.contains_key(name);
                service.inputs = Some(reviewed(&snapshot, build.dockerfile(), shared)?);
                if !shared {
                    sources.insert(format!("{BUILD}{name}"), image_files(service, &snapshot)?);
                }
            }
        }
        self.capture_mounts_using(root, &mut sources, local)?;
        self.identify_with_retired_checks(local.map(|profile| &profile.retired_checks))?;
        Ok(sources)
    }

    /// Follow the files of an image that is built from a linked checkout.
    pub fn capture_linked(&self, root: &Path, sources: &mut Map<String>) -> Result<()> {
        let Some(name) = self.link.as_ref().map(|link| &link.slot) else {
            return Ok(());
        };
        sources.remove(&format!("{BUILD}{name}"));
        let service = &self.services[name];
        if let Some(build) = &service.build {
            let from = self.linked_root(root, name);
            let (snapshot, _) = context_files(
                from,
                build.context(),
                None,
                None,
                build.dockerfile(),
                self.service_profile(root, name)?.as_ref(),
            )?;
            sources.insert(format!("{BUILD}{name}"), image_files(service, &snapshot)?);
        }
        Ok(())
    }

    /// Tracked files that a failed build may have needed.
    pub fn left_out_of_build(&self, root: &Path, name: &str) -> Vec<String> {
        let root = self.linked_root(root, name);
        let Some(build) = &self.services[name].build else {
            return Vec::new();
        };
        let base = root.join(build.context());
        let base = base.canonicalize().unwrap_or(base);
        let listed =
            git(root, &["ls-files", "--cached", "-z", "--", build.context()]).unwrap_or_default();
        let own = format!("{}.dockerignore", build.dockerfile());
        // The project left these out itself.
        let ignored = Ignored::read(&base, &listed, root, &own).unwrap_or(Ignored(Vec::new()));
        String::from_utf8_lossy(&listed)
            .split('\0')
            .filter(|name| !name.is_empty() && left_out(root, name))
            .filter(|name| {
                let full = root.join(name);
                let inside = full.strip_prefix(&base).ok().and_then(Path::to_str);
                !inside.is_some_and(|inside| ignored.contains(inside))
            })
            .take(5)
            .map(str::to_owned)
            .collect()
    }

    fn service_profile(&self, root: &Path, name: &str) -> Result<Option<Profile>> {
        if let Some(peer) = self.link.as_ref().filter(|link| link.slot == name) {
            let source = crate::project::Project::discover(&peer.root)?;
            ensure!(
                source.identity == peer.identity
                    && source.manifest == peer.manifest
                    && super::links::peer_approval(&source)? == peer.approval,
                "Review the linked checkout again"
            );
            return Profile::checked(&peer.root, &source.compose);
        }
        Profile::checked(root, self)
    }
    pub fn stage_build(&self, root: &Path, name: &str) -> Result<Option<StagedImage>> {
        let s = &self.services[name];
        let Some(build) = &s.build else {
            return Ok(None);
        };
        let stage = tempfile::tempdir()?;
        let (captured, _) = context_files(
            self.linked_root(root, name),
            build.context(),
            Some(stage.path()),
            self.live_reload.get(name),
            build.dockerfile(),
            self.service_profile(root, name)?.as_ref(),
        )?;
        ensure!(
            s.inputs.as_ref()
                == Some(&reviewed(
                    &captured,
                    build.dockerfile(),
                    self.provider.contains_key(name)
                )?),
            "Source changed during build staging"
        );
        // Include everything the builder can read, even dependency files
        // that will also be present in a source mount at runtime.
        Ok(Some(StagedImage {
            folder: stage,
            digest: hash(serde_json::to_vec(&(build, captured))?),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [&str; 6] = [
        "a.md",
        "app/b/test.md",
        "app/main.go",
        "app/node_modules/x.js",
        "docs/a.txt",
        "node_modules/y.js",
    ];

    /// Rules, and the files that a Docker build with them still receives.
    /// Checked against Docker 28.3.3.
    const KEPT: [(&str, &[usize]); 12] = [
        ("docs", &[0, 1, 2, 3, 5]),
        ("/docs/ \n# app\n", &[0, 1, 2, 3, 5]),
        ("node_modules", &[0, 1, 2, 3, 4]),
        ("**/node_modules", &[0, 1, 2, 4]),
        ("*.md", &[1, 2, 3, 4, 5]),
        ("**/*.md\n!app/b/test.md", &[1, 2, 3, 4, 5]),
        ("*\n!app/\n**/node_modules", &[1, 2]),
        ("app/*.go\n?.md", &[1, 3, 4, 5]),
        ("app/**", &[0, 4, 5]),
        ("app/**/test.md", &[0, 2, 3, 4, 5]),
        ("!a.md\n*", &[]),
        ("**/b\n./app//main.go", &[0, 3, 4, 5]),
    ];

    #[test]
    fn dockerignore_rules_leave_out_what_docker_would() {
        let kept = |rules: &str| -> Vec<usize> {
            let ignored = Ignored::parse(rules);
            (0..NAMES.len())
                .filter(|i| !ignored.contains(NAMES[*i]))
                .collect()
        };
        for (rules, expected) in KEPT {
            assert_eq!(kept(rules), expected, "{rules}");
        }
        // Docker decides about rules that Cradle doesn't read.
        assert_eq!(kept("docs\n[a-c].md").len(), NAMES.len());
        assert_eq!(kept("../x\ndocs").len(), NAMES.len());
    }

    #[test]
    fn selecting_a_subdirectory_preserves_checkout_boundaries() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        git(&root, &["init", "-q"])?;
        let dockerfile = format!("FROM fixture@sha256:{}\n", "a".repeat(64));
        for folder in ["web", ".ssh", "secrets", "nested"] {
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
        let (files, _) = copy_context(&root, "./web", Some(stage.path()), None, "Dockerfile")?;
        assert_eq!(files.len(), 1);
        assert_eq!(
            fs::read_to_string(stage.path().join("Dockerfile"))?,
            dockerfile
        );
        for context in [".ssh", "secrets", "nested"] {
            assert!(
                copy_context(&root, context, None, None, "Dockerfile").is_err(),
                "{context}"
            );
        }
        Ok(())
    }

    #[test]
    fn only_shared_files_with_private_names_are_copied() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        for (name, text, out) in [
            (".env.example", "KEY=", false),
            (".env", "KEY=", true),
            (".env.local", "KEY=", true),
            ("key.pem", "", true),
            ("app.js", "", false),
        ] {
            fs::write(root.join(name), text)?;
            assert_eq!(left_out(&root, name), out, "{name}");
        }
        assert!(left_out(&root, "secrets/app.js"));
        for (text, out) in [
            (
                "legacy-peer-deps=true\nregistry=https://npm.example.test/",
                false,
            ),
            ("@me:registry=https://npm.example.test/", false),
            ("//npm.example.test/:_authToken=${NPM_TOKEN}", false),
            ("//npm.example.test/:_authToken=abc", true),
            ("_password = abc", true),
        ] {
            fs::write(root.join(".npmrc"), text)?;
            assert_eq!(left_out(&root, ".npmrc"), out, "{text}");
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
        let digest = stage.digest.clone();
        fs::write(root.join("local"), "still ignored")?;
        assert_eq!(r.stage_build(&root, "web")?.unwrap().digest, digest);
        assert_eq!(fs::read_dir(stage.path())?.count(), 2);
        assert_eq!(fs::read(stage.path().join("app.js"))?, b"reviewed");
        assert!(copy_context(&root, "../", None, None, "Dockerfile").is_err());
        // Code changes need a new build, not a new review.
        let before = r.capture(&root)?;
        let reviewed = r.clone();
        fs::write(root.join("app.js"), "changed")?;
        assert_ne!(r.capture(&root)?, before);
        assert_eq!(r, reviewed);
        let stage = r.stage_build(&root, "web")?.unwrap();
        assert_ne!(stage.digest, digest);
        assert_eq!(fs::read(stage.path().join("app.js"))?, b"changed");
        fs::write(root.join(".dockerignore"), "*.md")?;
        git(&["add", ".dockerignore"]);
        assert!(r.stage_build(&root, "web").is_err());
        // A failed build doesn't mention files that the project left out itself.
        assert_eq!(r.left_out_of_build(&root, "web"), [".env", "cert.pem"]);
        fs::write(root.join(".dockerignore"), "*.pem")?;
        assert_eq!(r.left_out_of_build(&root, "web"), [".env"]);
        // The rules themselves always reach the build, like the Dockerfile.
        fs::write(root.join(".dockerignore"), "*")?;
        let (files, _) = copy_context(&root, ".", None, None, "Dockerfile")?;
        assert_eq!(
            files.keys().collect::<Vec<_>>(),
            [".dockerignore", "Dockerfile"]
        );
        git(&["rm", "-qf", ".dockerignore"]);
        // A mounted folder keeps its own files current.
        let mut mounted = Recipe::parse(
            "services:\n  web:\n    build: .\n    ports: ['80']\n    volumes: ['.:/app']\n",
            None,
            "app",
            "repo",
        )?;
        let key = format!("{BUILD}web");
        let before = mounted.capture(&root)?;
        fs::write(root.join("app.js"), "edited")?;
        let after = mounted.capture(&root)?;
        assert_eq!(before[&key], after[&key]);
        assert_ne!(before, after);
        for bad in [
            "RUN echo no base",
            "FROM --platform=linux/amd64 any",
            "FROM any\nRUN --mount=type=secret,id=a cat /run/secrets/a",
            "FROM any\nRUN --network=host \\\n  true",
        ] {
            fs::write(root.join("Dockerfile"), bad)?;
            assert!(r.capture(&root).is_err());
        }
        let ordinary = "# syntax=docker/dockerfile:1\nARG V=22\nFROM node:${V}-alpine AS build\nRUN npm ci \\\n  # why\n  && npm run build\nFROM nginx:alpine\nCOPY --from=build --chown=1 /a /b\nHEALTHCHECK --interval=5s CMD true\nRUN --mount=type=cache,target=/c <<EOF\nFROM --platform=linux/amd64 text\nEOF\n";
        fs::write(root.join("Dockerfile"), ordinary)?;
        r.capture(&root)?;
        fs::write(root.join("Dockerfile"), dockerfile)?;
        fs::remove_file(root.join("app.js"))?;
        symlink(root.join(".env"), root.join("app.js"))?;
        assert!(r.stage_build(&root, "web").is_err());
        Ok(())
    }
}
