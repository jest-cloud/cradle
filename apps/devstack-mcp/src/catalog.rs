//! Machine providers come only from the manager's private catalog. A project
//! may ask for a provider by name, never supply its shared build or command.
use super::*;
use crate::{project::git, tenants::Adapter};
use std::path::Path;

pub const EXAMPLE: &str = include_str!("../../../examples/machine.toml");

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    version: u16,
    engine: Engine,
    budget: Budget,
    time: Timers,
    providers: Map<Provider>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Engine {
    context: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Budget {
    soft_mib: u64,
    headroom_mib: u64,
    max_active: usize,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Timers {
    idle_seconds: u64,
    last_consumer_seconds: u64,
    lease_seconds: u64,
    review_seconds: u64,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Provider {
    image: String,
    port: u16,
    ready: String,
    state: String,
    estimate_mib: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Check {
    pub service: String,
    pub argv: Vec<String>,
    pub timeout_seconds: u64,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Rules {
    pub catalog_images: Map<String>,
    pub probes: Map<(u16, String)>,
    private_probes: Map<(u16, String)>,
    pub reasons: Map<String>,
    pub patterns: Map<Vec<String>>,
    pub checks: Map<Check>,
    pub catalog_revision: Option<String>,
    baseline: Option<String>,
}
impl Rules {
    pub fn empty(&self) -> bool {
        self == &Self::default()
    }
}
fn get_path(probe: &str) -> Result<String> {
    let path = probe
        .strip_prefix("GET ")
        .context("Use GET /path for an HTTP readiness check")?;
    ensure!(
        path.starts_with('/')
            && path.len() <= 256
            && path
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"/_-.".contains(&b)),
        "Invalid readiness path"
    );
    Ok(path.into())
}
fn read_catalog(contents: &str) -> Result<Catalog> {
    ensure!(contents.len() <= 65536, "Catalog exceeds 64 KiB");
    let c: Catalog = toml::from_str(contents)?;
    ensure!(
        c.version == 1
            && c.engine.context == "lighter"
            && (1..=16).contains(&c.budget.max_active)
            && c.budget.soft_mib >= 256
            && c.budget.headroom_mib > 0
            && (
                c.time.idle_seconds,
                c.time.last_consumer_seconds,
                c.time.lease_seconds,
                c.time.review_seconds
            ) == (900, 300, 600, 1800),
        "Review the catalog version, Lighter context, example budget and lifecycle defaults"
    );
    ensure!(
        (1..=64).contains(&c.providers.len()),
        "Choose 1 to 64 catalog providers"
    );
    for (id, p) in &c.providers {
        ensure!(
            valid(id) && pinned(&p.image) && p.port > 0 && (16..=4096).contains(&p.estimate_mib),
            "Review the ID, pinned image, port and memory for {id}"
        );
        match p.state.as_str() {
            "stateless" => {
                get_path(&p.ready)?;
            }
            "mongo_database" | "redis_acl" => {
                let (image, port) = if p.state == "mongo_database" {
                    ("mongo", 27017)
                } else {
                    ("redis", 6379)
                };
                ensure!(
                    p.ready == "adapter"
                        && p.port == port
                        && p.image.starts_with(&format!("{image}@sha256:")),
                    "Use the supported {image} adapter on {id}"
                );
            }
            _ => anyhow::bail!("Unknown state for {id}"),
        }
    }
    Ok(c)
}
pub fn validate(contents: &str) -> Result<()> {
    read_catalog(contents).map(|_| ())
}

pub fn discover(yaml: &str, policy: Option<&str>, project: &str, repo: &str) -> Result<Recipe> {
    let Some(input) = policy else {
        return Recipe::parse(yaml, None, project, repo);
    };
    let c: Policy = toml::from_str(input)?;
    if !c
        .services
        .values()
        .any(|row| row.scope.as_deref() == Some("machine") && row.state.is_none())
    {
        return Recipe::parse(yaml, policy, project, repo);
    }
    let state = crate::state()?;
    let contents = crate::project::read_file(&state, Path::new("machine.toml"))
        .context("Review and save the machine catalog in Projects first")?;
    Recipe::with_catalog(
        yaml,
        policy,
        project,
        repo,
        Some(std::str::from_utf8(&contents)?),
    )
}

impl Recipe {
    pub(super) fn apply_policy(
        &mut self,
        conf: Policy,
        repo: &str,
        source: Option<&str>,
    ) -> Result<()> {
        let catalog = source.map(read_catalog).transpose()?;
        self.rules.catalog_revision = source.map(hash);
        for (name, row) in &conf.services {
            let svc = self
                .services
                .get(name)
                .with_context(|| format!("Unknown service {name}"))?;
            let scope = row.scope.as_deref().unwrap_or("worktree");
            if let Some(live) = &row.live_reload {
                ensure!(
                    scope == "worktree"
                        && svc.build.is_some()
                        && svc.volumes.is_empty()
                        && row.provider.is_none()
                        && row.state.is_none(),
                    "{name} needs a private build without volumes or a provider for live reload"
                );
                live.validate()?;
                self.live_reload.insert(name.clone(), live.clone());
            }
            ensure!(
                matches!(scope, "machine" | "project" | "worktree"),
                "Unsupported scope for {name}"
            );
            ensure!(
                row.route
                    .as_ref()
                    .is_none_or(|r| r == &self.web && name == r)
                    && row.port != Some(0),
                "Review the app route and port for {name}"
            );
            if !row.env.is_empty() {
                ensure!(
                    scope == "worktree",
                    "{name} → bound credentials or endpoints require a private caller"
                );
                self.bindings.insert(name.clone(), row.env.clone());
            }
            if let Some(ready) = &row.ready {
                self.rules.probes.insert(
                    name.clone(),
                    (
                        row.port.context("Choose the readiness port")?,
                        get_path(ready)?,
                    ),
                );
            }
            let mut mb = row.estimate_mib.unwrap_or(256);
            if scope != "worktree" {
                let domain = if scope == "machine" {
                    let id = row
                        .provider
                        .as_deref()
                        .filter(|s| valid(s))
                        .context("Name the approved machine provider")?;
                    format!("machine-{id}")
                } else {
                    format!("repo-{repo}-{name}")
                };
                let upstream = svc.depends_on.join(" → ");
                ensure!(
                    name != &self.web && svc.volumes.is_empty() && svc.ports.is_empty(),
                    "{name} → {upstream} cannot be shared with private storage or published ports"
                );
                let fingerprint = if scope == "machine" && row.state.is_none() {
                    let id = row.provider.as_ref().unwrap();
                    let spec = catalog
                        .as_ref()
                        .and_then(|c| c.providers.get(id))
                        .with_context(|| format!("Approve catalog provider {id} for {name}"))?;
                    ensure!(
                        row.port.is_none_or(|v| v == spec.port)
                            && row.estimate_mib.is_none_or(|v| v == spec.estimate_mib)
                            && svc.command.is_empty()
                            && svc.healthcheck.is_none()
                            && svc.depends_on.is_empty()
                            && svc.expose.is_empty()
                            && row.ready.is_none()
                            && (svc.image == spec.image
                                || svc.build.is_some() && !row.private_on.is_empty()),
                        "{name} → {id} conflicts with the approved catalog definition"
                    );
                    mb = spec.estimate_mib;
                    match spec.state.as_str() {
                        "stateless" => {
                            self.rules
                                .probes
                                .insert(name.clone(), (spec.port, get_path(&spec.ready)?));
                            self.rules
                                .catalog_images
                                .insert(name.clone(), spec.image.clone());
                        }
                        kind => {
                            ensure!(
                                svc.build.is_none() && row.private_on.is_empty(),
                                "{name} → {id} cannot substitute a stateful provider"
                            );
                            self.adapters.insert(
                                name.clone(),
                                if kind == "mongo_database" {
                                    Adapter::MongoDatabase
                                } else {
                                    Adapter::RedisAcl
                                },
                            );
                        }
                    }
                    hash(serde_json::to_vec(&(&domain, spec))?)
                } else {
                    ensure!(
                        row.state.as_deref() == Some("stateless") && svc.build.is_none(),
                        "{name} → {upstream} needs a reviewed stateless image or a private placement"
                    );
                    hash(serde_json::to_vec(&(
                        &domain, svc, mb, &row.ready, row.port,
                    ))?)
                };
                self.provider.insert(
                    name.clone(),
                    (
                        scope.into(),
                        format!("cradle-shared-{}", &fingerprint[..24]),
                    ),
                );
            }
            if !row.private_on.is_empty() || row.private_ready.is_some() {
                ensure!(
                    self.rules.catalog_images.contains_key(name)
                        && svc.build.is_some()
                        && !row.private_on.is_empty(),
                    "{name} needs a reviewed private build for private_on"
                );
                for pat in &row.private_on {
                    let dir = pat.strip_suffix("/**").unwrap_or(pat);
                    ensure!(
                        dir.len() <= 512
                            && dir.split('/').all(|s| !matches!(s, "" | "." | "..")
                                && s.bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))),
                        "Use a relative path or directory/** for {name}"
                    );
                }
                self.rules
                    .patterns
                    .insert(name.clone(), row.private_on.clone());
                if let Some(probe) = &row.private_ready {
                    self.rules.private_probes.insert(
                        name.clone(),
                        (
                            row.port.context("Set a private probe port")?,
                            get_path(probe)?,
                        ),
                    );
                }
            }
            ensure!((16..=4096).contains(&mb), "Invalid estimate for {name}");
            self.cost.insert(name.clone(), mb);
        }
        for (key, check) in conf.checks {
            ensure!(
                valid(&key)
                    && self.services.contains_key(&check.service)
                    && !self.provider.contains_key(&check.service)
                    && (1..=180).contains(&check.timeout_seconds)
                    && (1..=64).contains(&check.argv.len())
                    && check
                        .argv
                        .iter()
                        .all(|s| !s.is_empty() && s.len() <= 1024 && !s.contains('\0'))
                    && check.argv[0].starts_with("./")
                    && !check.argv[0].contains(".."),
                "Check {key} must use fixed argv on a private service with a timeout of 1–180 seconds"
            );
            self.rules.checks.insert(key, check);
        }
        // A shared caller's key includes all downstream identities. Changing
        // any fixed endpoint prevents accidental reuse of its old generation.
        for name in &self.order {
            let deps = &self.services[name].depends_on;
            if deps.is_empty() || !self.provider.contains_key(name) {
                continue;
            }
            let graph: Vec<_> = deps.iter().map(|n| (n, self.provider.get(n))).collect();
            let key = hash(serde_json::to_vec(&(&self.provider[name], graph))?);
            self.provider.get_mut(name).unwrap().1 = format!("cradle-shared-{}", &key[..24]);
        }
        Ok(())
    }
    pub(super) fn detect_variants(&mut self, root: &Path) -> Result<()> {
        if self.rules.patterns.is_empty() {
            return Ok(());
        }
        let common = git(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )?;
        let primary = Path::new(std::str::from_utf8(&common)?.trim_end())
            .parent()
            .context("Missing primary checkout")?;
        let base = String::from_utf8(git(primary, &["rev-parse", "--verify", "HEAD^{commit}"])?)?;
        let base = base.trim();
        ensure!(
            [40, 64].contains(&base.len()) && base.bytes().all(|b| b.is_ascii_hexdigit()),
            "Missing main revision"
        );
        self.rules.baseline = Some(base.into());
        let tracked = git(
            root,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--name-only",
                "-z",
                base,
                "--",
            ],
        )?;
        let other = git(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
        for (name, patterns) in &self.rules.patterns {
            for (data, untracked) in [(&other, true), (&tracked, false)] {
                for raw in data.split(|b| *b == 0).filter(|raw| !raw.is_empty()) {
                    let path = std::str::from_utf8(raw)?;
                    if patterns.iter().any(|pat| {
                        pat == path
                            || pat
                                .strip_suffix("**")
                                .is_some_and(|prefix| path.starts_with(prefix))
                    }) {
                        ensure!(
                            !untracked,
                            "{name} → {path} is untracked. Review and track it before building a private variant"
                        );
                        self.rules.reasons.entry(name.clone()).or_insert_with(|| {
                            format!("{name} → {path} differs from the primary checkout")
                        });
                    }
                }
            }
        }
        Ok(())
    }
    pub fn source_paths(&self, name: &str) -> Vec<String> {
        let mut paths = vec!["compose.yaml".to_string()];
        if let Some(p) = self.rules.patterns.get(name) {
            paths.extend(p.iter().cloned());
        }
        paths
    }
    pub fn catalog_image(&self, row: &Placement) -> Option<&str> {
        if row.scope == "worktree" {
            return None;
        }
        self.rules
            .catalog_images
            .get(&row.service)
            .map(String::as_str)
    }
    pub fn probe(&self, row: &Placement) -> Option<&(u16, String)> {
        (row.scope == "worktree")
            .then(|| self.rules.private_probes.get(&row.service))
            .flatten()
            .or_else(|| self.rules.probes.get(&row.service))
    }
    pub fn reason(&self, name: &str) -> Option<String> {
        let mut caller = name;
        let mut chain = vec![];
        let private = self.expand(&[]);
        while self.provider.contains_key(caller) && private.contains(caller) {
            if let Some(reason) = self.rules.reasons.get(caller) {
                chain.push(reason.as_str());
                return Some(chain.join(" → "));
            }
            chain.push(caller);
            caller = self.services[caller]
                .depends_on
                .iter()
                .find(|s| private.contains(*s))?;
        }
        if chain.is_empty() {
            None
        } else {
            chain.push(caller);
            Some(format!("{} needs a private caller", chain.join(" → ")))
        }
    }
    pub fn can_override(&self, name: &str) -> bool {
        self.provider.contains_key(name) && !self.adapters.contains_key(name)
    }
    pub fn expand(&self, private: &[String]) -> BTreeSet<String> {
        let mut result: BTreeSet<_> = private.iter().cloned().collect();
        for name in &self.order {
            if !self.provider.contains_key(name)
                || self.rules.reasons.contains_key(name)
                || self.services[name]
                    .depends_on
                    .iter()
                    .any(|dep| result.contains(dep))
            {
                result.insert(name.clone());
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    const LEDGER: &str = include_str!("../../../examples/ledger/cradle.toml");
    const YAML: &str = include_str!("../../../examples/ledger/compose.yaml");
    fn ledger() -> Result<Recipe> {
        Recipe::with_catalog(YAML, Some(LEDGER), "ledger", "repo", Some(EXAMPLE))
    }
    #[test]
    fn approved_catalog_builds_all_three_placements() -> Result<()> {
        let l = ledger()?;
        let letters = Recipe::with_catalog(
            include_str!("../../../examples/letters/compose.yaml"),
            Some(include_str!("../../../examples/letters/cradle.toml")),
            "letters",
            "second",
            Some(EXAMPLE),
        )?;
        assert_eq!(l.provider["mongo"], letters.provider["mongo"]);
        assert_eq!(l.provider["pdf"], letters.provider["pdf"]);
        assert_eq!(l.adapters["cache"], Adapter::RedisAcl);
        assert_eq!(l.rules.checks["smoke"].service, "api");
        assert_eq!(l.cost.values().sum::<u64>(), 1408);
        assert_eq!(
            l.expand(&["pdf".into()]),
            BTreeSet::from(["api".into(), "web".into(), "pdf".into()])
        );
        assert_eq!(l.expand(&[]).len(), 2);
        assert!(Recipe::parse(YAML, Some(LEDGER), "ledger", "repo").is_err());
        for invalid in [
            LEDGER.replace("pdf-v8", "unapproved"),
            LEDGER.replace("scope = \"worktree\"", "scope = \"project\""),
            LEDGER.replace("timeout_seconds = 120", "timeout_seconds = 800"),
            LEDGER.replace("pdf/**", "../**"),
            LEDGER.replace("mongo.uri", "other.uri"),
        ] {
            assert!(
                Recipe::with_catalog(YAML, Some(&invalid), "ledger", "repo", Some(EXAMPLE))
                    .is_err()
            );
        }
        assert!(validate(&EXAMPLE.replace("@sha256:", ":")).is_err());
        assert!(validate(&format!("{EXAMPLE}\nbogus=1")).is_err());
        Ok(())
    }
    #[test]
    fn caller_placement_propagates_and_keys_include_edges() -> Result<()> {
        let yaml = format!(
            "services:\n  web:\n    ports: ['3000:3000']\n    image: app@sha256:{0}\n    depends_on: [api]\n  api:\n    image: api@sha256:{0}\n    depends_on: [worker]\n  worker:\n    image: worker@sha256:{0}\n    depends_on: [pdf]\n  pdf:\n    image: pdf@sha256:{0}",
            "a".repeat(64)
        );
        let mut conf =
            "version=1\nproject='app'\ncompose=['compose.yaml']\nentrypoints=['web']\n".to_string();
        for n in ["api", "worker", "pdf"] {
            conf += &format!("[services.{n}]\nscope='project'\nstate='stateless'\n")
        }
        let r = Recipe::parse(&yaml, Some(&conf), "app", "one")?;
        let changed = Recipe::parse(&yaml.replace("pdf@", "v2@"), Some(&conf), "app", "one")?;
        assert_ne!(r.provider["api"], changed.provider["api"]);
        assert_eq!(r.expand(&[]).len(), 1);
        assert_eq!(r.expand(&["pdf".into()]).len(), 4);
        let private = Recipe::parse(
            &yaml,
            Some(conf.split("[services.pdf]").next().unwrap()),
            "app",
            "one",
        )?;
        assert!(
            private
                .reason("api")
                .unwrap()
                .contains("api → worker → pdf")
        );
        Ok(())
    }
    #[test]
    fn changed_inputs_and_untracked_edits_are_never_inherited() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::create_dir(root.join("pdf"))?;
        fs::write(root.join("pdf/footer"), "main")?;
        git(&root, &["init", "-qb", "main"])?;
        git(&root, &["add", "."])?;
        git(
            &root,
            &[
                "-c",
                "user.name=Cradle",
                "-c",
                "user.email=test@localhost",
                "commit",
                "-qm",
                "test",
            ],
        )?;
        let other = dir.path().join("detached");
        git(
            &root,
            &["worktree", "add", "--detach", other.to_str().unwrap()],
        )?;
        let root = other.canonicalize()?;
        let mut clean = ledger()?;
        clean.detect_variants(&root)?;
        assert!(clean.rules.reasons.is_empty());
        fs::write(root.join("pdf/footer"), "new")?;
        let mut dirty = ledger()?;
        dirty.detect_variants(&root)?;
        assert!(dirty.rules.reasons["pdf"].contains("pdf/footer"));
        fs::remove_file(root.join("pdf/footer"))?;
        let mut deleted = ledger()?;
        deleted.detect_variants(&root)?;
        assert!(deleted.rules.reasons.contains_key("pdf"));
        fs::write(root.join("pdf/extra"), "new file")?;
        assert!(
            ledger()?
                .detect_variants(&root)
                .unwrap_err()
                .to_string()
                .contains("untracked")
        );
        Ok(())
    }
}
