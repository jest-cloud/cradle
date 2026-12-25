//! A reviewed subset of the Compose model. Never invoke Compose on a checkout
//! to discover it: includes and the shell's own variables must not count.
#[path = "catalog.rs"]
pub mod catalog;
#[path = "compose_dependencies.rs"]
pub mod dependencies;
#[path = "compose_existing.rs"]
mod existing;
#[path = "compose_inputs.rs"]
pub mod inputs;
#[path = "compose_links.rs"]
mod links;
#[path = "compose_live.rs"]
mod live;
#[path = "compose_mounts.rs"]
mod mounts;
#[path = "compose_settings.rs"]
pub mod settings;
#[path = "compose_syntax.rs"]
mod syntax;
use crate::project::{Project, hash};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use settings::Settings;
use std::collections::{BTreeMap, BTreeSet};
pub use {
    mounts::{Upload, place},
    syntax::Sharing,
};
type Map<T> = BTreeMap<String, T>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged, deny_unknown_fields)]
enum Build {
    Short(String),
    Long {
        context: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dockerfile: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default, skip_serializing_if = "Map::is_empty")]
        args: Map<String>,
    },
}
impl Build {
    fn context(&self) -> &str {
        match self {
            Self::Short(c) | Self::Long { context: c, .. } => c,
        }
    }
    fn dockerfile(&self) -> &str {
        match self {
            Self::Long {
                dockerfile: Some(name),
                ..
            } => name.trim_start_matches("./"),
            _ => "Dockerfile",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Dependency {
    condition: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Health {
    // Runtime policy is separate from the provider and storage identity.
    #[serde(skip)]
    pub budget_seconds: Option<u64>,
    pub test: Vec<String>,
    pub retries: Option<u32>,
    pub interval: Option<String>,
    pub timeout: Option<String>,
}
impl Health {
    pub fn seconds(value: &Option<String>, default: u64) -> Result<u64> {
        let Some(s) = value else { return Ok(default) };
        let n = s
            .strip_suffix('s')
            .and_then(|v| v.parse().ok())
            .filter(|v| (1..=15).contains(v))
            .context("Choose healthcheck times from 1s to 15s")?;
        Ok(n)
    }
}
fn pinned(input: &str) -> bool {
    input.split_once("@sha256:").is_some_and(|(image, digest)| {
        digest.len() == 64
            && digest.bytes().all(|c| c.is_ascii_hexdigit())
            && image.starts_with(|c: char| c.is_ascii_alphanumeric())
            && image
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_./:".contains(&c))
    })
}
/// A tag can move, so only a digest counts as pinned. Services may use either.
fn image_name(input: &str) -> bool {
    pinned(input)
        || (!input.is_empty()
            && input.len() <= 255
            && input.starts_with(|c: char| c.is_ascii_alphanumeric())
            && input
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_./:".contains(&c)))
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Service {
    #[serde(default)]
    image: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build: Option<Build>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inputs: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    volumes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_mib: Option<u64>,
    /// Paths in the checkout and in the container.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    mounts: Vec<(String, String)>,
    /// What a shared service's mounted files contain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mounted: Option<String>,
    /// Files from `secrets` and `configs`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    supplies: Vec<syntax::Supply>,
    /// Docker options that only affect this container.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    flags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    healthcheck: Option<Health>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    healthy: Vec<String>,
    /// These run to the end before this service starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    finished: Vec<String>,
    #[serde(default)]
    command: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    entrypoint: Vec<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    environment: Map<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    env_files: Vec<settings::EnvFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    working_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    ports: Vec<String>,
    #[serde(default)]
    expose: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    version: u16,
    project: String,
    compose: Vec<String>,
    entrypoints: Vec<String>,
    #[serde(default)]
    services: Map<PolicyRow>,
    #[serde(default)]
    checks: Map<catalog::Check>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyRow {
    live_reload: Option<live::LiveReload>,
    scope: Option<String>,
    estimate_mib: Option<u64>,
    port: Option<u16>,
    state: Option<String>,
    provider: Option<String>,
    ready: Option<String>,
    route: Option<String>,
    private_ready: Option<String>,
    #[serde(default)]
    private_on: Vec<String>,
}
/// The names that Docker Compose looks for, in its order.
const FILES: [&str; 4] = [
    "compose.yaml",
    "compose.yml",
    "docker-compose.yml",
    "docker-compose.yaml",
];
pub fn file(root: &std::path::Path) -> Result<&'static str> {
    FILES
        .into_iter()
        .find(|name| root.join(name).is_file())
        .context("Add a compose.yaml to the Git root. Cradle runs the services it describes.")
}
fn usual_file() -> String {
    FILES[0].into()
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Recipe {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    health_timeout_seconds: Option<u64>,
    #[serde(default = "usual_file")]
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub live_reload: Map<live::LiveReload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<links::Link>,
    #[serde(default, skip_serializing_if = "catalog::Rules::empty")]
    pub rules: catalog::Rules,
    pub web: String,
    pub port: u16,
    order: Vec<String>,
    services: Map<Service>,
    provider: Map<(String, String)>,
    cost: Map<u64>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub sharing: Map<syntax::Sharing>,
    /// Which repository a shared service belongs to.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    repo: String,
    /// What works differently here than in Docker Compose.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}
#[derive(Clone, Debug, PartialEq)]
pub struct Placement {
    pub service: String,
    pub scope: String,
    pub key: String,
    pub cost: u64,
}
pub struct Launch {
    /// Files to put in the container before it starts.
    pub files: Vec<(String, Vec<u8>)>,
    pub options: Vec<String>,
    pub arguments: Vec<String>,
    pub env: Vec<(String, String)>,
}
/// What a project reads from files that can hold secrets.
#[derive(Default, Serialize)]
pub struct Reads {
    pub names: BTreeSet<String>,
    pub files: BTreeSet<String>,
}
impl Reads {
    pub fn within(&self, approved: &Self) -> bool {
        self.names.is_subset(&approved.names) && self.files.is_subset(&approved.files)
    }
}
/// Docker accepts these in the names of containers, volumes and hosts.
fn compose_name(s: &str) -> bool {
    s.len() <= 63
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}
fn valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|v| v.is_ascii_lowercase() || v.is_ascii_digit() || v == b'-')
}
/// With several published ports, people usually open the service in front: the
/// one that no other service needs, and that needs others itself.
fn front(services: &Map<Service>, exposed: &[(String, u16)]) -> Option<(String, u16)> {
    let first: Vec<_> = exposed
        .iter()
        .filter(|(name, _)| !services.values().any(|s| s.depends_on.contains(name)))
        .collect();
    let leading: Vec<_> = first
        .iter()
        .filter(|(name, _)| !services[name].depends_on.is_empty())
        .collect();
    match (&first[..], &leading[..]) {
        ([only], _) => Some((*only).clone()),
        (_, [only]) => Some((**only).clone()),
        _ => None,
    }
}
impl Recipe {
    #[cfg(test)]
    pub fn parse(yaml: &str, policy: Option<&str>, project: &str, repo: &str) -> Result<Self> {
        Self::with_catalog(yaml, policy, project, repo, None, &Map::new())
    }
    pub fn with_catalog(
        yaml: &str,
        policy: Option<&str>,
        project: &str,
        repo: &str,
        catalog: Option<&str>,
        env: &Map<String>,
    ) -> Result<Self> {
        let doc = syntax::normalize(yaml, env)?;
        ensure!(
            !doc.services.is_empty(),
            "No service would start. Each one belongs to a profile, and Cradle doesn't turn profiles on. Remove profiles from the services you need, or write a smaller compose.yaml with only those."
        );
        ensure!(
            doc.services.len() <= 32,
            "Cradle runs up to 32 services for a project, and this file has {}. Write a smaller compose.yaml with the ones you need.",
            doc.services.len()
        );
        let mut services = Map::new();
        let exposed = doc.published;
        for name in &doc.volumes {
            ensure!(
                compose_name(name),
                "Rename the volume {name}. Use up to 63 letters, numbers, dots, hyphens and underscores."
            );
        }
        for (name, mut value) in doc.services {
            ensure!(
                compose_name(&name),
                "Rename the service {name}. Use up to 63 letters, numbers, dots, hyphens and underscores."
            );
            let (mut healthy, mut finished) = (Vec::new(), Vec::new());
            if value.get("depends_on").is_some_and(|v| v.is_mapping()) {
                let deps: Map<Dependency> =
                    serde_yaml_ng::from_value(std::mem::take(&mut value["depends_on"]))?;
                for (dep, row) in &deps {
                    ensure!(
                        matches!(
                            row.condition.as_str(),
                            "service_started"
                                | "service_healthy"
                                | "service_completed_successfully"
                        ),
                        "Unsupported dependency condition for {name}"
                    );
                    match row.condition.as_str() {
                        "service_healthy" => healthy.push(dep.clone()),
                        "service_completed_successfully" => finished.push(dep.clone()),
                        _ => {}
                    }
                }
                value["depends_on"] =
                    serde_yaml_ng::to_value(deps.into_keys().collect::<Vec<_>>())?;
            }
            let mut svc: Service=serde_yaml_ng::from_value(value).with_context(||format!("Unsupported Compose fields for {name}. Review the service and its dependencies."))?;
            svc.healthy = healthy;
            svc.finished = finished;
            ensure!(
                (svc.build.is_none() && image_name(&svc.image))
                    || (svc.build.is_some() && svc.image.is_empty()),
                "Add an image or a build to {name}"
            );
            let mut targets = BTreeSet::new();
            for item in &svc.volumes {
                let (source, dest) = item.split_once(':').context("Use volume:/absolute/path")?;
                let dest = dest.strip_suffix(":ro").unwrap_or(dest);
                ensure!(
                    doc.volumes.iter().any(|v| v == source)
                        && dest.starts_with('/')
                        && dest.len() > 1
                        && dest[1..].split('/').all(|p| !p.is_empty()
                            && p != "."
                            && p != ".."
                            && p.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
                        && targets.insert(dest),
                    "Unsafe or undeclared named volume for {name}"
                );
            }
            if let Some(h) = &svc.healthcheck {
                ensure!(
                    h.test.len() >= 2
                        && h.test[0] == "CMD"
                        && !h.test[1].is_empty()
                        && h.test.iter().all(|v| !v.contains('\0'))
                        && (1..=900).contains(&h.retries.unwrap_or(10)),
                    "Use a CMD healthcheck with 1 to 900 attempts for {name}"
                );
                Health::seconds(&h.interval, 1)?;
                Health::seconds(&h.timeout, 3)?;
            }
            ensure!(
                svc.command
                    .iter()
                    .chain(&svc.entrypoint)
                    .chain(&svc.user)
                    .chain(&svc.working_dir)
                    .all(|s| !s.contains('\0'))
                    && svc.working_dir.as_ref().is_none_or(|d| d.starts_with('/')),
                "Review the command, user and working_dir for {name}"
            );
            services.insert(name, svc);
        }
        let config = policy.map(toml::from_str::<Policy>).transpose()?;
        let (web, port) = if let Some(conf) = &config {
            ensure!(
                conf.version == 1
                    && conf.project == project
                    && valid(project)
                    && conf.compose.len() == 1
                    && FILES.contains(&conf.compose[0].as_str())
                    && conf.entrypoints.len() == 1,
                "Review project, entrypoint and compose.yaml in cradle.toml"
            );
            let web = conf.entrypoints[0].clone();
            let port = conf
                .services
                .get(&web)
                .and_then(|v| v.port)
                .or_else(|| exposed.iter().find(|(n, _)| n == &web).map(|v| v.1))
                .context("Missing HTTP port")?;
            (web, port)
        } else {
            let names: Vec<_> = exposed.iter().map(|(name, _)| name.as_str()).collect();
            match (&doc.open, &exposed[..]) {
                (Some(open), _) => exposed
                    .iter()
                    .find(|(name, _)| name == open)
                    .cloned()
                    .with_context(|| format!("Add the port that people open to {open}"))?,
                (None, [only]) => only.clone(),
                (None, []) => anyhow::bail!("Add ports to the service that people open"),
                _ if let Some(front) = front(&services, &exposed) => front,
                _ => anyhow::bail!(
                    "Several services publish a port: {}. Add x-cradle: {{open: true}} to the one that people open.",
                    names.join(", ")
                ),
            }
        };
        ensure!(
            port > 0 && services.contains_key(&web),
            "Review the service that people open"
        );
        let tasks: BTreeSet<_> = services.values().flat_map(|s| &s.finished).collect();
        for name in tasks {
            ensure!(
                *name != web && !doc.sharing.contains_key(name),
                "Another service waits for {name} to finish, so people can't open it and worktrees can't share it."
            );
            ensure!(
                !services.values().any(|s| s.healthy.contains(name)),
                "Services wait for {name} both to finish and to be healthy. Choose one."
            );
        }
        let mut notes = doc.notes;
        let closed: Vec<_> = exposed
            .iter()
            .filter(|(name, _)| *name != web)
            .map(|(name, port)| format!("{name}:{port}"))
            .collect();
        if !closed.is_empty() {
            notes.push(format!(
                "Cradle opens {web}. Other services reach {} by name, and your Mac doesn't.",
                closed.join(", ")
            ));
        }
        for (name, s) in &services {
            for dep in &s.healthy {
                ensure!(
                    services.get(dep).is_some_and(|v| v.healthcheck.is_some())
                        || doc.sharing.get(dep).is_some_and(|s| s.from.is_some()),
                    "Service {name} requires a CMD healthcheck on {dep}"
                );
            }
        }
        let mut order: Vec<String> = Vec::new();
        while order.len() < services.len() {
            // The app goes last when the file doesn't say, so that a database
            // nobody mentioned has a head start.
            let (name, _) = services
                .iter()
                .filter(|(n, s)| {
                    !order.contains(n) && s.depends_on.iter().all(|d| order.contains(d))
                })
                .min_by_key(|(n, _)| **n == web)
                .context("Missing Compose dependency or dependency cycle")?;
            order.push(name.clone());
        }
        let mut recipe = Self {
            health_timeout_seconds: doc.health_timeout_seconds,
            file: usual_file(),
            profile: None,
            live_reload: Map::new(),
            link: None,
            web,
            port,
            services,
            order,
            provider: Map::new(),
            cost: Map::new(),
            rules: Default::default(),
            sharing: doc.sharing,
            repo: String::new(),
            notes,
        };
        if let Some(conf) = config {
            recipe.apply_policy(conf, repo, catalog)?;
        }
        recipe.share(repo)?;
        Ok(recipe)
    }
    /// Give each shared service one identity for the whole project. It covers
    /// the exact definition, so a branch that changes the service gets its own.
    fn share(&mut self, repo: &str) -> Result<()> {
        for name in self.order.clone() {
            if !self.sharing.contains_key(&name) {
                continue;
            }
            let svc = &self.services[&name];
            ensure!(
                name != self.web && !self.provider.contains_key(&name),
                "Describe how to share {name} in one place, compose.yaml or cradle.toml"
            );
            ensure!(
                !self.live_reload.contains_key(&name),
                "{name} is shared, so it can't use live reload."
            );
            ensure!(
                !serde_json::to_string(svc)?.contains(&serde_json::to_string(syntax::NAME)?[1..7]),
                "{name} is shared, so it can't use CRADLE_NAME itself. Use it in setup, or in the services that connect."
            );
            for dep in &svc.depends_on {
                ensure!(
                    self.sharing.contains_key(dep) || self.provider.contains_key(dep),
                    "{name} depends on {dep}. Share {dep} too, or keep {name} private."
                );
            }
        }
        self.check_existing_callers()?;
        self.repo = repo.to_owned();
        self.identify_shared()
    }
    /// Files that a shared service is built from or mounts are part of it too.
    fn identify_shared(&mut self) -> Result<()> {
        self.identify_with_retired_checks(None)
    }

    // Original storage identities include the probe. A local profile may
    // retire it without changing volumes. Only the hash input sees the old
    // definition. No supplied provider ID or arbitrary mapping is accepted.
    fn identify_with_retired_checks(&mut self, retired: Option<&Map<Health>>) -> Result<()> {
        if let Some(checks) = retired {
            for name in checks.keys() {
                ensure!(
                    self.sharing
                        .get(name)
                        .is_some_and(|rule| rule.from.is_none())
                        && self
                            .services
                            .get(name)
                            .is_some_and(|s| s.healthcheck.is_none()),
                    "Retire checks only on project services with no active healthcheck. Review {name}."
                );
            }
        }
        for name in self.order.clone() {
            let Some(rules) = self.sharing.get(&name) else {
                continue;
            };
            if rules.from.is_some() {
                // Resolve this placement during project configuration.
                continue;
            }
            let svc = &self.services[&name];
            let original;
            let svc = if let Some(check) = retired.and_then(|checks| checks.get(&name)) {
                original = Service {
                    healthcheck: Some(check.clone()),
                    ..svc.clone()
                };
                &original
            } else {
                svc
            };
            let upstream: Vec<_> = svc
                .depends_on
                .iter()
                .filter_map(|dep| self.provider.get(dep))
                .collect();
            let key = hash(serde_json::to_vec(&(
                &self.repo, &name, svc, rules, upstream,
            ))?);
            self.provider.insert(
                name,
                ("project".into(), format!("cradle-shared-{}", &key[..24])),
            );
        }
        Ok(())
    }
    /// Worktree-only enrollment requires a matching approval for shared data.
    pub fn shares_data(&self) -> bool {
        !self.sharing.is_empty()
    }
    /// A service that others wait for to finish. It runs once at each start.
    pub fn runs_once(&self, name: &str) -> bool {
        self.services
            .values()
            .any(|s| s.finished.iter().any(|dep| dep == name))
    }
    /// The services that keep running.
    pub fn plan(&self, p: &Project, private: &[String]) -> Vec<Placement> {
        let mut rows = self.steps(p, private);
        rows.retain(|row| !self.runs_once(&row.service));
        rows
    }
    /// Everything to start, in order.
    pub fn steps(&self, p: &Project, private: &[String]) -> Vec<Placement> {
        let private = self.expand(private);
        self.order
            .iter()
            .map(|name| {
                let (scope, key) = self
                    .provider
                    .get(name)
                    .filter(|_| !private.contains(name))
                    .cloned()
                    .unwrap_or_else(|| ("worktree".to_owned(), format!("{}-{name}", p.env())));
                Placement {
                    service: name.clone(),
                    scope,
                    key,
                    cost: self.cost.get(name).copied().unwrap_or(256),
                }
            })
            .collect()
    }
    pub fn describe(&self, p: &Project) -> Vec<serde_json::Value> {
        self.plan(p,&[]).into_iter().map(|row|{
            let s=&self.services[&row.service];
            serde_json::json!({"service":format!("{}.{}",p.name,row.service),"scope":row.scope,
                "depends_on":s.depends_on.iter().map(|dep|format!("{}.{dep}",p.name)).collect::<Vec<_>>(),
                "private_available":!self.existing(&row.service),"source_paths":self.source_paths(&row.service)})
        }).collect()
    }
    pub fn review(&self, p: &Project) -> Vec<serde_json::Value> {
        self.steps(p, &[])
            .into_iter()
            .map(|row| {
                let svc=&self.services[&row.service];
                serde_json::json!({"service":row.service,"scope":row.scope,
            "reason":self.reason(&row.service),"image":svc.image,"estimate_mib":row.cost,"build":svc.build.as_ref().map(Build::context),
            "dockerfile":svc.build.as_ref().map(Build::dockerfile),"digest":svc.inputs,"linked":self.link.as_ref().filter(|l|l.slot==row.service),
            "live_reload":self.live_reload.get(&row.service),
            "sharing":self.sharing.get(&row.service),
            "existing_key":self.existing(&row.service).then_some(&row.key),
            "namespace":self.existing(&row.service).then(||p.scoped_name()),"separate":self.separate(&row.service),"mounts":svc.mounts,
            "supplies":svc.supplies.iter().map(|s|(s.file.as_deref(),&s.target)).collect::<Vec<_>>(),"flags":svc.flags,"once":self.runs_once(&row.service),
            "link_target":!self.sharing.contains_key(&row.service) && !self.live_reload.contains_key(&row.service) && row.service!=self.web && svc.depends_on.is_empty() && svc.volumes.is_empty() && self.services.values().any(|s|s.depends_on.contains(&row.service)),
            "link_source":!self.sharing.contains_key(&row.service) && !self.live_reload.contains_key(&row.service) && svc.depends_on.is_empty() && svc.volumes.is_empty() && self.link.is_none(),"volumes":svc.volumes,"healthy":svc.healthy,
            "dependencies":self.services[&row.service].depends_on})
            })
            .collect()
    }
    /// How the project keeps the worktrees' data apart in a shared service.
    fn separate(&self, name: &str) -> Option<&'static str> {
        let rules = self.sharing.get(name)?;
        let named =
            |s: &Service| serde_json::to_string(s).is_ok_and(|text| text.contains("\\u0001"));
        Some(if !rules.setup.is_empty() {
            "setup"
        } else if self
            .services
            .values()
            .any(|s| s.depends_on.iter().any(|dep| dep == name) && named(s))
        {
            "name"
        } else {
            "none"
        })
    }
    /// Whether each worktree has its own data in every shared service. None
    /// when the project shares none.
    pub fn separation(&self) -> Option<bool> {
        self.shares_data().then(|| {
            self.sharing
                .keys()
                .all(|s| self.separate(s) != Some("none"))
        })
    }
    pub fn overrides(&self, p: &Project, requested: &[serde_json::Value]) -> Result<Vec<String>> {
        let mut names = BTreeSet::new();
        for request in requested {
            let name = request
                .as_str()
                .and_then(|s| s.strip_prefix(&format!("{}.", p.name)))
                .context("Unknown service")?;
            ensure!(self.services.contains_key(name));
            ensure!(
                !self.existing(name),
                "{name} requires its existing provider. Remove the private override."
            );
            if self.can_override(name) {
                names.insert(name.to_owned());
            }
        }
        Ok(self
            .expand(&names.into_iter().collect::<Vec<_>>())
            .into_iter()
            .filter(|n| self.provider.contains_key(n))
            .collect())
    }
    pub fn same_repository(&self, other: &Self) -> bool {
        !self.repo.is_empty() && self.repo == other.repo
    }
    pub fn shares_machine(&self) -> bool {
        self.provider.values().any(|(scope, _)| scope == "machine")
    }
    pub fn persistent(&self) -> bool {
        self.shares_data() || self.services.values().any(|s| !s.volumes.is_empty())
    }
    /// Each volume, where it goes, and whether the service may only read it.
    pub fn mounts(&self, name: &str) -> impl Iterator<Item = (&str, &str, bool)> {
        self.services[name].volumes.iter().map(|s| {
            let (source, target) = s.split_once(':').unwrap();
            match target.strip_suffix(":ro") {
                Some(target) => (source, target, true),
                None => (source, target, false),
            }
        })
    }
    pub fn build_identity(&self, name: &str) -> String {
        hash(serde_json::to_vec(&self.services[name]).unwrap())
    }
    pub fn builds_locally(&self, name: &str) -> bool {
        self.services[name].build.is_some()
    }
    pub fn dependencies(&self, name: &str) -> &[String] {
        &self.services[name].depends_on
    }
    /// The names of the settings that this project reads, never the values.
    pub fn settings(&self) -> Reads {
        let mut found = Reads::default();
        for service in self.services.values() {
            let text = serde_json::to_string(service).unwrap_or_default();
            for part in text.split("\\u0002").skip(1) {
                let name = part.split("\\u0003").next().unwrap_or_default();
                found.names.insert(name.to_owned());
            }
            found
                .files
                .extend(service.env_files.iter().map(|f| f.path.clone()));
            found
                .files
                .extend(service.supplies.iter().filter_map(|s| s.file.clone()));
        }
        found
    }
    /// Read every settings file now, so a missing one is reported before an
    /// approval instead of at the first start.
    pub fn check_settings(&self, settings: &Settings) -> Result<()> {
        for (name, service) in &self.services {
            for file in &service.env_files {
                let found = settings.file(&file.path)?;
                ensure!(
                    found.is_some() || !file.required,
                    "{name} reads {0}, which isn't in this checkout or the main one. Create {0}, or set required: false.",
                    file.path
                );
            }
            for file in service.supplies.iter().filter_map(|s| s.file.as_ref()) {
                ensure!(
                    settings.raw(file)?.is_some(),
                    "{name} reads {file}, which isn't in this checkout or the main one. Create it first."
                );
            }
        }
        Ok(())
    }
    pub fn filled_health(&self, name: &str, settings: &Settings) -> Result<Option<Health>> {
        let Some(mut health) = self.health(name).cloned() else {
            return Ok(None);
        };
        health.budget_seconds = self.health_timeout_seconds;
        for word in &mut health.test {
            *word = settings.fill(word)?;
        }
        Ok(Some(health))
    }
    pub fn health(&self, name: &str) -> Option<&Health> {
        self.services[name].healthcheck.as_ref()
    }
    pub fn health_dependencies(&self, name: &str) -> &[String] {
        &self.services[name].healthy
    }
    /// Options for the image build, relative to the staged folder.
    pub fn build_options(
        &self,
        service: &str,
        folder: &str,
        settings: &Settings,
    ) -> Result<Vec<String>> {
        let Some(build) = &self.services[service].build else {
            return Ok(Vec::new());
        };
        let mut out = vec!["--file".into(), format!("{folder}/{}", build.dockerfile())];
        if let Build::Long { target, args, .. } = build {
            if let Some(target) = target {
                out.push(format!("--target={target}"));
            }
            for (key, value) in args {
                out.push(format!("--build-arg={key}={}", settings.fill(value)?));
            }
        }
        Ok(out)
    }
    /// The most a service may use. The estimate only decides what fits, and a
    /// first start that installs packages can need several times as much.
    pub fn memory_limit(&self, service: &str) -> u64 {
        self.services[service]
            .memory_mib
            .or_else(|| self.cost.get(service).copied())
            .unwrap_or(2048)
    }
    pub fn checkout_mounts(&self, service: &str) -> &[(String, String)] {
        &self.services[service].mounts
    }
    pub fn image(&self, service: &str) -> &str {
        &self.services[service].image
    }
    /// The container's options, arguments and settings for this worktree.
    pub fn launch(&self, service: &str, settings: &Settings) -> Result<Launch> {
        let s = &self.services[service];
        let mut options = s.flags.clone();
        for (flag, value) in [("--workdir", &s.working_dir), ("--user", &s.user)] {
            if let Some(value) = value {
                options.extend([flag.to_owned(), settings.fill(value)?]);
            }
        }
        let fill = |list: &[String]| -> Result<Vec<String>> {
            list.iter().map(|text| settings.fill(text)).collect()
        };
        let mut arguments = fill(&s.entrypoint)?;
        if !arguments.is_empty() {
            options.extend(["--entrypoint".to_owned(), arguments.remove(0)]);
        }
        arguments.extend(fill(&s.command)?);
        // Later files win over earlier ones, and environment wins over both.
        let mut env = Map::new();
        for file in &s.env_files {
            match settings.file(&file.path)? {
                Some(values) => env.extend(values),
                None => ensure!(
                    !file.required,
                    "App settings: {service} needs {}",
                    file.path
                ),
            }
        }
        for (key, value) in &s.environment {
            env.insert(key.clone(), settings.fill(value)?);
        }
        let mut files = Vec::new();
        for item in &s.supplies {
            let data = match (&item.file, &item.text) {
                (Some(file), _) => settings
                    .raw(file)?
                    .with_context(|| format!("App settings: {service} needs {file}"))?,
                (None, text) => settings
                    .fill(text.as_deref().unwrap_or_default())?
                    .into_bytes(),
            };
            files.push((item.target.clone(), data));
        }
        Ok(Launch {
            files,
            options,
            arguments,
            env: env.into_iter().collect(),
        })
    }
}

#[cfg(test)]
impl Recipe {
    /// One service that Cradle builds from `folder`, with a fixed estimate.
    pub(crate) fn sample(folder: &str) -> Self {
        let yaml = format!("services:\n  web:\n    build: ./{folder}\n    ports: ['3000:3000']\n");
        let policy = "version=1\nproject='demo'\ncompose=['compose.yaml']\nentrypoints=['web']\n[services.web]\nestimate_mib=1400\n";
        Recipe::parse(&yaml, Some(policy), "demo", "repo").unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn manifest() -> String {
        format!(
            "services:\n  web:\n    image: example@sha256:{0}\n    ports: ['3000:80']\n    depends_on: [pdf]\n  pdf:\n    image: renderer@sha256:{0}\n",
            "a".repeat(64)
        )
    }
    #[test]
    fn several_ports_open_the_service_in_front() {
        let read = |yaml: &str| Recipe::parse(yaml, None, "app", "repo");
        let two = "services:\n  db: {image: any, ports: ['5432:5432']}\n  web_app: {image: any, ports: ['80:80']";
        let r = read(&format!("{two}, depends_on: [db]}}")).unwrap();
        assert_eq!((r.web.as_str(), r.port), ("web_app", 80));
        assert!(r.notes[0].contains("db:5432"), "{:?}", r.notes);
        let unclear = read(&format!("{two}}}")).unwrap_err().to_string();
        assert!(unclear.contains("db, web_app"), "{unclear}");
    }

    #[test]
    fn a_service_that_others_wait_for_runs_once() {
        let yaml = "services:\n  web: {image: any, ports: ['80'], depends_on: {setup: {condition: service_completed_successfully}}}\n  setup: {image: any}\n";
        let r = Recipe::parse(yaml, None, "app", "repo").unwrap();
        assert!(r.runs_once("setup") && !r.runs_once("web"));
        assert_eq!(r.order, ["setup", "web"]);
        for bad in [
            yaml.replace(
                "setup: {image: any",
                "setup: {image: any, x-cradle: {share: project}",
            ),
            yaml.replace(
                "setup: {image: any",
                "setup: {image: any, ports: ['1'], x-cradle: {open: true}",
            ),
        ] {
            assert!(Recipe::parse(&bad, None, "app", "repo").is_err(), "{bad}");
        }
    }

    #[test]
    fn untrusted_input_cannot_read_host_files() {
        let p = |s: &str| Recipe::parse(s, None, "app", "repo");
        let data = manifest();
        let r = p(&data).unwrap();
        assert_eq!(r.port, 80);
        assert!(r.provider.is_empty());
        for bad in [
            "volumes: ['/Users:/host']",
            "env_file: ../.env",
            "privileged: true",
            "command: ['$HOME']",
            "volumes: ['/var/run/docker.sock:/s']",
            "depends_on: [web]",
        ] {
            assert!(p(&format!("{data}    {bad}\n")).is_err(), "{bad}");
        }
    }
    #[test]
    fn providers_are_content_addressed() {
        let input = "version=1\nproject='app'\ncompose=['compose.yaml']\nentrypoints=['web']\n[services.pdf]\nscope='machine'\nstate='stateless'\nprovider='pdf-v1'";
        let parse = |doc: &str, repo: &str| {
            Recipe::parse(doc, Some(input), "app", repo)
                .unwrap()
                .provider
        };
        let shares = |policy: Option<&str>| {
            Recipe::parse(&manifest(), policy, "app", "a")
                .unwrap()
                .shares_machine()
        };
        assert!(shares(Some(input)) && !shares(None));
        assert!(!shares(Some(&input.replace("'machine'", "'project'"))));
        assert_eq!(parse(&manifest(), "a"), parse(&manifest(), "b"));
        assert_ne!(
            parse(&manifest(), "a"),
            parse(&manifest().replace("renderer@", "renderer-v2@"), "a")
        );
        assert!(
            Recipe::parse(
                &manifest(),
                Some(&input.replace("stateless", "database")),
                "app",
                "a"
            )
            .is_err()
        );
    }
}

#[cfg(test)]
mod review_tests {
    #[test]
    fn retiring_a_probe_keeps_storage_but_never_installs_the_command() -> anyhow::Result<()> {
        let yaml = "services:
  web:
    image: web
    ports: ['8000']
    depends_on: [db]
  db:
    image: db
    x-cradle: {share: project}
";
        let parse = |text: &str| Recipe::parse(text, None, "app", "repo");
        let before = parse(&format!(
            "{yaml}    healthcheck: {{test: [CMD, old-probe]}}\n"
        ))?;
        let retired = Map::from([("db".to_owned(), before.health("db").unwrap().clone())]);
        let mut after = parse(yaml)?;
        assert_ne!(after.provider, before.provider);
        after.identify_with_retired_checks(Some(&retired))?;
        assert_eq!(after.provider, before.provider);
        assert!(after.health("db").is_none());
        assert!(!serde_json::to_string(&after)?.contains("old-probe"));
        for modified in [
            parse(&yaml.replace("image: db", "image: other"))?,
            Recipe::parse(yaml, None, "app", "other-repo")?,
        ] {
            let mut changed = modified;
            changed.identify_with_retired_checks(Some(&retired))?;
            assert_ne!(changed.provider, before.provider);
        }
        assert!(
            before
                .clone()
                .identify_with_retired_checks(Some(&retired))
                .is_err()
        );
        assert!(
            parse(&yaml.replace("    x-cradle: {share: project}", ""))?
                .identify_with_retired_checks(Some(&retired))
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn a_shorter_wait_preserves_the_existing_database() {
        let yaml = "services:
  web:
    image: web
    ports: ['8000']
    depends_on: [db]
  db:
    image: db
    x-cradle: {share: project}
    healthcheck: {test: [CMD, check], interval: 3s, retries: 200}
";
        let parse = |text: &str| super::Recipe::parse(text, None, "app", "repo");
        let before = parse(yaml).unwrap();
        let after = parse(&format!("x-cradle-health-timeout-seconds: 30\n{yaml}")).unwrap();
        assert!(!before.provider.is_empty());
        assert_eq!(before.provider, after.provider);
        assert_eq!(after.health_timeout_seconds, Some(30));
        assert!(parse(&format!("x-cradle-health-timeout-seconds: 0\n{yaml}")).is_err());
    }

    use super::*;
    #[test]
    fn reject_unapproved_capabilities() {
        let img = format!("fixture@sha256:{}", "0".repeat(64));
        let yaml = format!(
            "services:\n  web:\n    image: {img}\n    ports: ['80']\n    depends_on:\n      db: {{condition: service_healthy}}\n  db:\n    image: {img}\n    healthcheck: {{test: ['CMD','check'], timeout: 2s}}\n    volumes: ['cache:/data']\nvolumes:\n  cache: {{}}\n"
        );
        let read = |s: &str| Recipe::parse(s, None, "app", "repo");
        let recipe = read(&yaml).unwrap();
        assert!(recipe.persistent());
        assert_eq!(recipe.order, ["db", "web"]);
        let unsaid = "services:\n  api: {image: any, ports: ['80']}\n  db: {image: any}\n";
        assert_eq!(read(unsaid).unwrap().order, ["db", "api"]);
        assert_eq!(recipe.health_dependencies("web"), ["db"]);
        let started = read(&yaml.replace("service_healthy", "service_started")).unwrap();
        assert!(started.health_dependencies("web").is_empty());
        assert!(started.health("db").is_some());
        for (old, new) in [
            ("cache:/data", "/etc:/data"),
            ("cache:/data", "cache:/a/../b"),
            ("cache: {}", "cache: {external: true}"),
            ("'check'", "''"),
            ("volumes: ['cache:/data']", "privileged: true"),
            ("    ports:", "    inputs: injected\n    ports:"),
        ] {
            assert!(read(&yaml.replace(old, new)).is_err(), "{new}");
        }
        let policy = "version=1\nproject='app'\nentrypoints=['web']\ncompose=['compose.yaml']\n[services.db]\nscope='project'\nstate='stateless'";
        assert!(Recipe::parse(&yaml, Some(policy), "app", "repo").is_err());
    }
}
