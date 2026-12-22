//! npm workspaces keep one lockfile at the Git root. A link is accepted only
//! when it points to a declared folder of this checkout. Every other package
//! must come from the npm registry with an integrity hash.
use crate::project::{hash, included, read_file, vite_config};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Workspace {
    /// Every folder in the lockfile. npm checks each manifest before installing.
    pub members: Vec<String>,
    /// Packages the app uses, directly or through another package.
    pub linked: Vec<String>,
    /// Where the lockfile puts Next.js, relative to the Git root.
    pub next: String,
    /// The one .npmrc setting that changes whether npm accepts the lockfile.
    pub legacy_peer_deps: bool,
}

// A plain relative path. Hidden and dependency folders are never members.
fn segments(path: &str) -> Option<Vec<&str>> {
    let parts: Vec<_> = path.split('/').collect();
    parts
        .iter()
        .all(|s| {
            !s.is_empty()
                && !s.starts_with('.')
                && *s != "node_modules"
                && !s.contains(|c: char| c.is_control() || c == '\\')
        })
        .then_some(parts)
}

struct Patterns(Vec<Vec<String>>);
impl Patterns {
    fn parse(manifest: &Value) -> Result<Option<Self>> {
        let list = match &manifest["workspaces"] {
            Value::Null => return Ok(None),
            Value::Object(o) => o.get("packages").unwrap_or(&Value::Null),
            other => other,
        };
        let patterns = list
            .as_array()
            .context("Unsupported workspaces setting")?
            .iter()
            .map(|v| {
                let text = v.as_str().unwrap_or_default();
                let text = text.strip_prefix("./").unwrap_or(text);
                segments(text.strip_suffix('/').unwrap_or(text))
                    .filter(|parts| {
                        parts
                            .iter()
                            .all(|s| *s == "*" || !s.contains(['*', '?', '[', ']', '{', '}', '!']))
                    })
                    .map(|parts| parts.into_iter().map(str::to_owned).collect())
                    .context("List workspaces as folders such as apps/web or packages/*")
            })
            .collect::<Result<_>>()?;
        Ok(Some(Self(patterns)))
    }
    fn declare(&self, path: &str) -> bool {
        segments(path).is_some_and(|parts| {
            self.0.iter().any(|pattern| {
                pattern.len() == parts.len()
                    && pattern.iter().zip(&parts).all(|(p, s)| p == "*" || p == s)
            })
        })
    }
}

// Split "apps/web/node_modules/a/node_modules/@b/c" into its folder and names.
fn installed(key: &str) -> Option<(&str, Vec<&str>)> {
    let (owner, rest) = match key.strip_prefix("node_modules/") {
        Some(rest) => ("", rest),
        None => key.split_once("/node_modules/")?,
    };
    let names: Vec<_> = rest.split("/node_modules/").collect();
    names
        .iter()
        .all(|name| {
            segments(name).is_some_and(|p| p.len() == if name.starts_with('@') { 2 } else { 1 })
        })
        .then_some((owner, names))
}
fn pinned(row: &Value) -> bool {
    row["resolved"]
        .as_str()
        .is_some_and(|url| url.starts_with("https://registry.npmjs.org/"))
        && row["integrity"]
            .as_str()
            .is_some_and(|digest| digest.starts_with("sha"))
}
// A bundled package ships inside the tarball of the package above it, so that
// tarball's hash covers it.
fn bundled(rows: &Map<String, Value>, key: &str) -> bool {
    let mut key = key;
    while rows[key]["inBundle"] == true && rows[key]["resolved"].is_null() {
        let Some((parent, _)) = key.rsplit_once("/node_modules/") else {
            return false;
        };
        let Some(row) = rows.get(parent) else {
            return false;
        };
        if pinned(row)
            && row["bundleDependencies"]
                .as_array()
                .is_some_and(|v| !v.is_empty())
        {
            return installed(parent).is_some();
        }
        key = parent;
    }
    false
}

/// The workspace that holds this app, with a digest of every manifest in it.
/// None means the app has its own lockfile or belongs to no workspace.
pub fn detect(root: &Path, app: &Path) -> Result<Option<(Workspace, String)>> {
    if app.as_os_str().is_empty()
        || root
            .join(app)
            .join("package-lock.json")
            .symlink_metadata()
            .is_ok()
        || !root.join("package.json").is_file()
        || !root.join("package-lock.json").is_file()
    {
        return Ok(None);
    }
    let app = app.to_str().context("Invalid app folder")?;
    let top = read_file(root, Path::new("package.json"))?;
    let Some(patterns) = Patterns::parse(&serde_json::from_slice(&top)?)? else {
        return Ok(None);
    };
    if !patterns.declare(app) {
        return Ok(None);
    }
    let lock = read_file(root, Path::new("package-lock.json"))?;
    let lock: Value = serde_json::from_slice(&lock)?;
    let rows = lock["packages"]
        .as_object()
        .context("Lockfile v2 or v3 required")?;

    let mut digest = hash(top);
    let mut members = BTreeMap::new();
    for (key, row) in rows.iter().filter(|(key, _)| installed(key).is_none()) {
        if key.is_empty() {
            continue;
        }
        ensure!(
            patterns.declare(key) && row["link"] != true && row["resolved"].is_null(),
            "The lockfile uses a folder outside the declared workspaces"
        );
        // Canonical paths only, so a symlinked folder cannot leave the checkout.
        let data = read_file(root, &Path::new(key).join("package.json"))
            .context("A workspace folder is missing, or reached through a symlink")?;
        digest = hash([digest, hash(key), hash(&data)].concat());
        members.insert(key.as_str(), serde_json::from_slice::<Value>(&data)?);
    }
    ensure!(
        members.contains_key(app),
        "Run npm install at the Git root to add this app to the lockfile"
    );

    let mut links = BTreeMap::new();
    for (key, row) in rows {
        let Some((owner, names)) = installed(key) else {
            continue;
        };
        ensure!(
            owner.is_empty() || members.contains_key(owner),
            "The lockfile uses a folder outside the declared workspaces"
        );
        if row["link"] == true {
            let target = row["resolved"].as_str().unwrap_or_default();
            let name = members.get(target).map(|pkg| {
                pkg["name"]
                    .as_str()
                    .unwrap_or_else(|| target.rsplit('/').next().unwrap_or_default())
            });
            ensure!(
                owner.is_empty() && names.len() == 1 && name == Some(names[0]),
                "Links must point to a declared workspace folder in this checkout"
            );
            links.insert(names[0], target);
        } else {
            ensure!(
                pinned(row) || bundled(rows, key),
                "Only integrity-pinned npm registry dependencies are permitted"
            );
        }
    }

    let mut linked = BTreeSet::new();
    let mut queue = vec![app];
    while let Some(folder) = queue.pop() {
        for group in [
            "dependencies",
            "devDependencies",
            "optionalDependencies",
            "peerDependencies",
        ] {
            let names = members[folder][group].as_object();
            for target in names
                .into_iter()
                .flat_map(Map::keys)
                .filter_map(|n| links.get(n.as_str()))
            {
                if *target != app && linked.insert((*target).to_owned()) {
                    queue.push(target);
                }
            }
        }
    }
    let next = [
        format!("{app}/node_modules/next"),
        "node_modules/next".into(),
    ]
    .into_iter()
    .find(|key| rows.get(key).is_some_and(|row| row["version"].is_string()))
    .filter(|_| members[app]["dependencies"]["next"].is_string())
    .context("Select a Next.js app in this npm workspace")?;
    Ok(Some((
        Workspace {
            members: members.into_keys().map(str::to_owned).collect(),
            linked: linked.into_iter().collect(),
            next,
            legacy_peer_deps: legacy_peer_deps(root)?,
        },
        digest,
    )))
}

// Read one flag. An .npmrc can hold registry tokens, so nothing else is kept
// and the file itself is never copied.
fn legacy_peer_deps(root: &Path) -> Result<bool> {
    if root.join(".npmrc").symlink_metadata().is_err() {
        return Ok(false);
    }
    let data = read_file(root, Path::new(".npmrc"))?;
    Ok(String::from_utf8_lossy(&data)
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once('=').unwrap_or((line, "true"));
            (key.trim() == "legacy-peer-deps").then(|| value.trim() == "true")
        })
        .next_back()
        .unwrap_or(false))
}

const ROOT_FILES: [&str; 4] = [
    "package.json",
    "package-lock.json",
    "tsconfig.json",
    "tsconfig.base.json",
];
impl Workspace {
    pub fn manifests(&self) -> impl Iterator<Item = String> + '_ {
        ["package.json", "package-lock.json"]
            .into_iter()
            .map(str::to_owned)
            .chain(self.members.iter().map(|m| format!("{m}/package.json")))
    }
    /// Whether the environment needs a file, named relative to the Git root.
    pub fn source(&self, app: &Path, name: &str) -> bool {
        let under = |dir: &str| name.strip_prefix(dir).and_then(|s| s.strip_prefix('/'));
        ROOT_FILES.contains(&name)
            || self
                .members
                .iter()
                .any(|m| under(m) == Some("package.json"))
            || app
                .to_str()
                .and_then(under)
                .is_some_and(|path| included(path) || vite_config(path))
            || self
                .linked
                .iter()
                .filter_map(|dir| under(dir))
                .any(package_source)
    }
}
// Packages have no fixed layout, so take code from any visible folder.
fn package_source(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or_default();
    included(path)
        || (segments(path).is_some()
            && (matches!(
                file.rsplit_once('.'),
                Some((
                    _,
                    "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "css"
                ))
            ) || (file.starts_with("tsconfig") && file.ends_with(".json"))))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::project::{Project, git};
    use serde_json::json;
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
        path::PathBuf,
    };

    /// A Git copy of the fixture, with the same folder name each time.
    pub(crate) fn fixture(dir: &Path) -> Result<PathBuf> {
        fn copy(from: &Path, to: &Path) -> Result<()> {
            fs::create_dir_all(to)?;
            for entry in fs::read_dir(from)? {
                let entry = entry?;
                let name = entry.file_name();
                if entry.file_type()?.is_dir() {
                    if name != "node_modules" && name != ".next" {
                        copy(&entry.path(), &to.join(name))?;
                    }
                } else {
                    fs::copy(entry.path(), to.join(name))?;
                }
            }
            Ok(())
        }
        let root = dir.canonicalize()?.join("shop-mono");
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/npm-workspace");
        copy(&source, &root)?;
        git(&root, &["init", "-q", "-b", "main"])?;
        Ok(root)
    }
    fn lockfile(root: &Path) -> Result<Value> {
        Ok(serde_json::from_slice(&fs::read(
            root.join("package-lock.json"),
        )?)?)
    }
    fn change(root: &Path, lock: &Value) -> Result<Project> {
        fs::write(root.join("package-lock.json"), lock.to_string())?;
        Project::discover(&root.join("apps/web"))
    }

    #[test]
    fn selects_one_app_and_the_packages_it_links() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = fixture(dir.path())?;
        let p = Project::discover(&root.join("apps/web"))?;
        let w = p.workspace.clone().unwrap();
        assert_eq!(
            w.members,
            [
                "apps/native",
                "apps/web",
                "packages/contracts",
                "packages/unused"
            ]
        );
        assert_eq!(w.linked, ["packages/contracts"]);
        assert_eq!(w.next, "node_modules/next");
        assert!(w.legacy_peer_deps && !p.tanstack);
        assert_eq!(p.qualified(), "shop.web");
        assert_eq!(p.checks(), ["shop.smoke", "shop.test"]);

        let files = p.sources()?;
        let has = |name: &str| files.0.contains_key(name);
        for name in [
            "package.json",
            "package-lock.json",
            "apps/web/src/app/page.tsx",
            "apps/web/next.config.ts",
            "packages/contracts/src/index.ts",
            "apps/native/package.json",
            "packages/unused/package.json",
        ] {
            assert!(has(name), "{name}");
        }
        for name in [
            ".npmrc",
            "apps/web/cradle.toml",
            "apps/native/src/index.ts",
            "packages/unused/src/index.ts",
        ] {
            assert!(!has(name), "{name}");
        }
        // Next.js runs unprivileged and must be able to write these.
        let stage = files.stage(&p, None)?;
        for (name, mode) in [
            ("apps/web", 0o777),
            ("apps/web/next-env.d.ts", 0o666),
            ("apps/web/tsconfig.json", 0o666),
            ("apps/web/src/app/page.tsx", 0o644),
            ("packages/contracts", 0o755),
        ] {
            let found = stage.path().join(name).metadata()?.permissions().mode();
            assert_eq!(found & 0o777, mode, "{name}");
        }
        // Edits reach the snapshot from the app and from a linked package.
        for name in ["apps/web/src/app/page.tsx", "packages/contracts/src/new.ts"] {
            let before = p.sources()?;
            fs::write(root.join(name), "export const edited = true")?;
            let stage = p.sources()?.stage(&p, Some(&before))?;
            assert!(stage.path().join(name).is_file(), "{name}");
            assert!(!stage.path().join("package.json").exists());
        }
        // The root itself is no Next.js app.
        assert!(Project::discover(&root).is_err());
        Ok(())
    }

    #[test]
    fn every_manifest_counts_toward_the_approval() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = fixture(dir.path())?;
        let p = Project::discover(&root.join("apps/web"))?;
        for name in [
            "package.json",
            "apps/web/package.json",
            "apps/native/package.json",
            "packages/contracts/package.json",
            "packages/unused/package.json",
        ] {
            let original = fs::read_to_string(root.join(name))?;
            fs::write(root.join(name), format!("{original}\n"))?;
            assert!(p.verify().is_err(), "{name}");
            assert!(!Project::discover(&root.join("apps/web"))?.same_policy(&p));
            fs::write(root.join(name), original)?;
            p.verify()?;
        }
        fs::write(root.join(".npmrc"), "//registry/:_authToken=tok3n\n")?;
        let changed = Project::discover(&root.join("apps/web"))?;
        assert!(!changed.workspace.as_ref().unwrap().legacy_peer_deps);
        assert!(p.verify().is_err());
        assert!(!serde_json::to_string(&changed)?.contains("tok3n"));
        Ok(())
    }

    #[test]
    fn links_outside_a_declared_folder_are_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = fixture(dir.path())?;
        let lock = lockfile(&root)?;
        let outside = dir.path().canonicalize()?.join("outside");
        fs::create_dir_all(outside.join("src"))?;
        let pkg = json!({"name":"@fixture/contracts"}).to_string();
        fs::write(outside.join("package.json"), &pkg)?;
        fs::create_dir_all(root.join("tools/helper"))?;
        fs::write(root.join("tools/helper/package.json"), &pkg)?;

        let link = "node_modules/@fixture/contracts";
        for target in [
            "../outside",
            "packages/../../outside",
            "packages/contracts/../contracts",
            "./packages/contracts",
            "/etc",
            "file:../outside",
            "tools/helper",
            "packages/unused",
            "packages/missing",
            "",
        ] {
            let mut bad = lock.clone();
            bad["packages"][link]["resolved"] = json!(target);
            assert!(change(&root, &bad).is_err(), "{target}");
            // Adding a matching lockfile row does not make the folder allowed.
            if target != "packages/unused" {
                bad["packages"][target] = json!({"name":"@fixture/contracts"});
                assert!(change(&root, &bad).is_err(), "{target} with a row");
            }
        }
        // A link cannot take the place of a registry package, or nest.
        for key in [
            "node_modules/react",
            "apps/web/node_modules/@fixture/contracts",
        ] {
            let mut bad = lock.clone();
            bad["packages"][key] = json!({"resolved":"packages/contracts","link":true});
            assert!(change(&root, &bad).is_err(), "{key}");
        }
        change(&root, &lock)?;
        Ok(())
    }

    #[test]
    fn symlinks_out_of_the_checkout_are_refused() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = fixture(dir.path())?;
        let app = root.join("apps/web");
        let package = root.join("packages/contracts");
        let outside = dir.path().canonicalize()?.join("outside");
        fs::rename(&package, &outside)?;
        symlink(&outside, &package)?;
        assert!(Project::discover(&app).is_err(), "package folder");
        fs::remove_file(&package)?;

        // Even a link that stays inside the checkout is not a plain folder.
        fs::rename(&outside, root.join("elsewhere"))?;
        symlink("../elsewhere", &package)?;
        assert!(Project::discover(&app).is_err(), "internal symlink");
        fs::remove_file(&package)?;
        fs::rename(root.join("elsewhere"), &package)?;

        let p = Project::discover(&app)?;
        p.sources()?;
        for name in ["src", "src/index.ts"] {
            let path = package.join(name);
            let moved = outside.with_extension("moved");
            fs::rename(&path, &moved)?;
            symlink(&moved, &path)?;
            assert!(p.sources().is_err(), "{name}");
            fs::remove_file(&path)?;
            fs::rename(&moved, &path)?;
        }
        p.sources()?;
        let manifest = package.join("package.json");
        fs::rename(&manifest, outside.with_extension("json"))?;
        symlink(outside.with_extension("json"), &manifest)?;
        assert!(Project::discover(&app).is_err(), "manifest");
        Ok(())
    }

    #[test]
    fn other_packages_need_the_registry_and_a_hash() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = fixture(dir.path())?;
        let lock = lockfile(&root)?;
        // Another app's packages count too, because npm reads the whole file.
        for key in [
            "node_modules/next",
            "node_modules/zod",
            "apps/native/node_modules/react",
        ] {
            for (field, value) in [
                ("integrity", Value::Null),
                ("integrity", json!("")),
                ("resolved", Value::Null),
                (
                    "resolved",
                    json!("https://registry.npmjs.org.evil.test/a.tgz"),
                ),
                ("resolved", json!("git+ssh://git@example.test/a.git")),
                ("resolved", json!("file:../a.tgz")),
                ("link", json!(true)),
            ] {
                let mut bad = lock.clone();
                bad["packages"][key][field] = value.clone();
                assert!(change(&root, &bad).is_err(), "{key} {field} {value}");
            }
        }
        let mut bundle = lock.clone();
        let inner = "node_modules/next/node_modules/inner";
        bundle["packages"][inner] = json!({"version":"1.0.0","inBundle":true});
        assert!(change(&root, &bundle).is_err(), "bundle without an owner");
        bundle["packages"]["node_modules/next"]["bundleDependencies"] = json!(["inner"]);
        change(&root, &bundle)?;
        bundle["packages"]["node_modules/loose"] = json!({"version":"1.0.0","inBundle":true});
        assert!(change(&root, &bundle).is_err(), "top-level bundle claim");

        for key in [
            "../outside",
            "node_modules/../../x",
            "apps/.hidden",
            "other/app",
        ] {
            let mut bad = lock.clone();
            bad["packages"][key] = json!({"version":"1.0.0"});
            assert!(change(&root, &bad).is_err(), "{key}");
        }
        Ok(())
    }

    #[test]
    fn nested_next_and_unsupported_layouts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = fixture(dir.path())?;
        let app = root.join("apps/web");
        let lock = lockfile(&root)?;
        let mut nested = lock.clone();
        nested["packages"]["apps/web/node_modules/next"] =
            lock["packages"]["node_modules/next"].clone();
        let p = change(&root, &nested)?;
        assert_eq!(p.workspace.unwrap().next, "apps/web/node_modules/next");
        change(&root, &lock)?;
        assert!(
            Project::discover(&root.join("apps/native")).is_err(),
            "no Next.js"
        );

        let manifest = fs::read_to_string(root.join("package.json"))?;
        for (list, ok) in [
            (json!(["apps/web", "./apps/native/", "packages/*"]), true),
            (json!({"packages":["apps/*","packages/*"]}), true),
            (json!(["apps/*"]), false),
            (json!(["apps/**", "packages/*"]), false),
            (json!(["apps/*", "packages/*", "!packages/unused"]), false),
            (json!(["apps/*", "../*"]), false),
            (json!("apps/*"), false),
        ] {
            let mut pkg: Value = serde_json::from_str(&manifest)?;
            pkg["workspaces"] = list.clone();
            fs::write(root.join("package.json"), pkg.to_string())?;
            assert_eq!(Project::discover(&app).is_ok(), ok, "{list}");
        }
        fs::write(root.join("package.json"), &manifest)?;

        // An app with its own lockfile keeps the standalone recipe.
        let own = json!({"packages":{"node_modules/next":lock["packages"]["node_modules/next"]}});
        fs::write(app.join("package-lock.json"), own.to_string())?;
        let p = Project::discover(&app)?;
        assert!(p.workspace.is_none() && p.base() == app);
        assert!(!serde_json::to_string(&p)?.contains("workspace"));
        Ok(())
    }
}
