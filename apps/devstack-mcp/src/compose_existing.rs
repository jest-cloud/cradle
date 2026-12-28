//! A consumer asks for an already approved project provider. Its Compose file
//! cannot grant access, supply code to run inside the server or create a copy.
use super::{Map, Project, Recipe, syntax};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeSet;

impl Recipe {
    /// A provider description used only for placement, health and setup.
    /// Do not copy private services, parameters, environment, mounts or paths.
    pub fn standalone(
        source: &str,
        image: &str,
        key: &str,
        original: Option<&Project>,
    ) -> Result<Project> {
        let (project, name) = source
            .split_once('.')
            .context("Use a qualified service name.")?;
        ensure!(super::compose_name(name) && !name.contains('.') && super::image_name(image));
        let mut svc: super::Service = serde_json::from_value(serde_json::json!({"image":image}))?;
        let mut rule = super::Sharing::default();
        let mut cost = 256;
        let mut repo = crate::project::hash(key);
        let mut named = false;
        if let Some(owner) = original {
            let r = &owner.compose;
            ensure!(
                owner.name == project
                    && r.can_offer(name)
                    && r.provider[name].1 == key
                    && r.image(name) == image,
                "Only standalone project providers can be made shared."
            );
            rule = r.sharing[name].clone();
            svc.healthcheck = r.health(name).cloned();
            cost = r.cost.get(name).copied().unwrap_or(256);
            repo = r.repo.clone();
            named = r.separate(name) == Some("name");
        }
        let mut recipe = Recipe {
            health_timeout_seconds: original.and_then(|p| p.compose.health_timeout_seconds),
            file: String::new(),
            profile: None,
            live_reload: Map::new(),
            link: None,
            rules: Default::default(),
            web: String::new(),
            port: 0,
            order: vec![name.into()],
            services: Map::from([(name.into(), svc)]),
            provider: Map::from([(name.into(), ("project".into(), key.into()))]),
            cost: Map::from([(name.into(), cost)]),
            sharing: Map::from([(name.into(), rule)]),
            repo,
            notes: vec![],
        };
        // Preserve the consumer isolation requirement without copying a caller.
        if named {
            recipe.services.insert(
                String::new(),
                serde_json::from_value(serde_json::json!({
                    "depends_on":[name],"environment":{"TENANT":syntax::NAME}
                }))?,
            );
        }
        Ok(Project {
            root: Default::default(),
            identity: crate::project::hash(source),
            name: project.into(),
            service: source.into(),
            manifest: String::new(),
            host: String::new(),
            port: 0,
            branch: String::new(),
            compose: recipe,
        })
    }

    pub fn can_offer(&self, name: &str) -> bool {
        self.sharing.get(name).is_some_and(|r| r.from.is_none())
            && self.services.get(name).is_some_and(|s| {
                !s.image.is_empty()
                    && s.depends_on.is_empty()
                    && s.healthcheck
                        .as_ref()
                        .is_none_or(|h| h.test.iter().all(|t| !t.contains(syntax::OPEN)))
            })
            && !self.rules.probes.contains_key(name)
    }
    pub fn existing(&self, name: &str) -> bool {
        self.sharing.get(name).is_some_and(|r| r.from.is_some())
    }

    pub fn uses_existing(&self) -> bool {
        self.sharing.values().any(|r| r.from.is_some())
    }

    fn requests(&self) -> impl Iterator<Item = (&str, &str)> {
        self.sharing
            .iter()
            .filter_map(|(name, rule)| Some((name.as_str(), rule.from.as_deref()?)))
    }

    // Sleeping consumers retain their approval. Keep at least one owner
    // approval for each pinned definition, even when other branches change.
    pub fn provider_in_use(
        owner: &Project,
        registered: &[Project],
        replacement: Option<&Project>,
    ) -> bool {
        owner.compose.provider.iter().any(|(name, (scope, key))| {
            let supplies = |r: &Recipe| {
                r.provider
                    .get(name)
                    .is_some_and(|(s, k)| s == "project" && k == key)
            };
            scope == "project"
                && owner.compose.sharing.contains_key(name)
                && !replacement.is_some_and(|p| supplies(&p.compose))
                && !registered
                    .iter()
                    .any(|p| p.identity != owner.identity && supplies(&p.compose))
                && registered.iter().any(|p| {
                    p.compose.requests().any(|(alias, _)| {
                        p.compose.provider.get(alias).is_some_and(|(_, k)| k == key)
                    })
                })
        })
    }

    pub(super) fn check_existing_callers(&self) -> Result<()> {
        let mut sources = BTreeSet::new();
        for (name, source) in self.requests() {
            ensure!(
                sources.insert(source),
                "Use one alias for {source} in this checkout."
            );
            let mut used = false;
            for (caller, svc) in &self.services {
                if !svc.depends_on.iter().any(|d| d == name) {
                    continue;
                }
                used = true;
                ensure!(
                    !self.sharing.contains_key(caller)
                        && !self.provider.contains_key(caller)
                        && svc.environment.values().any(|v| v.contains(syntax::NAME)),
                    "{caller} uses {name}. Keep {caller} private and pass CRADLE_NAME in its environment to separate this checkout's data."
                );
            }
            ensure!(
                used,
                "List {name} in depends_on on each service that uses it."
            );
        }
        Ok(())
    }

    // Copy only the fields the existing container's consumer needs. In
    // particular it never supplies the owner's files, volumes or environment.
    fn inherit(&mut self, alias: &str, recipe: &Recipe, service: &str) -> Result<()> {
        let (_, key) = recipe
            .provider
            .get(service)
            .context("Review the existing provider")?;
        let health = recipe.health(service).cloned();
        ensure!(
            health.is_some()
                || !self
                    .services
                    .values()
                    .any(|s| s.healthy.iter().any(|d| d == alias)),
            "{alias} needs a healthcheck on the original provider."
        );
        self.services.get_mut(alias).unwrap().healthcheck = health;
        let rules = self.sharing.get_mut(alias).unwrap();
        rules.setup.clone_from(&recipe.sharing[service].setup);
        rules.remove.clone_from(&recipe.sharing[service].remove);
        self.provider
            .insert(alias.into(), ("machine".into(), key.clone()));
        self.cost.insert(
            alias.into(),
            recipe.cost.get(service).copied().unwrap_or(256),
        );
        Ok(())
    }

    /// Apply the reviewed placement when comparing the local checkout with its
    /// approval. Never look up a new provider by name during source refresh.
    pub fn replay_existing(&mut self, saved: &Recipe) -> Result<()> {
        for (alias, source) in saved.requests() {
            ensure!(
                self.sharing.get(alias).and_then(|r| r.from.as_deref()) == Some(source),
                "Review the changed provider in Cradle."
            );
            self.inherit(alias, saved, alias)?;
        }
        Ok(())
    }

    // An edit can remove an alias, but must never redirect one that survives
    // it, even if another repository has the same name. A recipe that is
    // already bound keeps the provider's current definition. Otherwise saving
    // could never adopt a healthcheck that changed under the same key.
    pub fn preserve_bindings(&mut self, saved: &Recipe) -> Result<()> {
        for (alias, source) in saved.requests() {
            if !self.services.contains_key(alias) {
                continue;
            }
            ensure!(
                self.sharing.get(alias).and_then(|r| r.from.as_deref()) == Some(source)
                    && self
                        .provider
                        .get(alias)
                        .is_none_or(|key| Some(key) == saved.provider.get(alias)),
                "The existing service changed. Check its connection before editing dependencies."
            );
            if !self.provider.contains_key(alias) {
                self.inherit(alias, saved, alias)?;
            }
        }
        Ok(())
    }

    /// Whether each surviving provider still has the definition that was
    /// approved. Edits that don't show it for review must not adopt a new one.
    pub fn same_definitions(&self, saved: &Recipe) -> bool {
        saved
            .requests()
            .filter(|(alias, _)| self.services.contains_key(*alias))
            .all(|(alias, _)| {
                let old = &saved.sharing[alias];
                self.health(alias) == saved.health(alias)
                    && self.cost.get(alias) == saved.cost.get(alias)
                    && self
                        .sharing
                        .get(alias)
                        .is_some_and(|new| new.setup == old.setup && new.remove == old.remove)
            })
    }

    /// Resolve a name only during explicit configuration. Enrollment and launch also
    /// require the exact provider key, including its repository and definition.
    pub fn bind_existing<'a>(&mut self, registered: &'a [Project]) -> Result<Map<&'a Project>> {
        let mut owners = Map::new();
        for (alias, source) in self.requests() {
            let (project, service) = source
                .split_once('.')
                .context("Use from: project.service")?;
            let pinned = self.provider.get(alias).map(|(_, key)| key);
            let mut found = registered.iter().filter(|p| {
                p.name == project
                    && self.repo != p.compose.repo
                    && p.compose
                        .sharing
                        .get(service)
                        .is_some_and(|r| r.from.is_none())
                    && p.compose.provider.get(service).is_some_and(|(scope, key)| {
                        scope == "project" && pinned.is_none_or(|pin| pin == key)
                    })
            });
            let owner = found.next().with_context(|| format!(
                "Configure {source} with share: project in another repository on this manager first."
            ))?;
            let r = &owner.compose;
            let svc = &r.services[service];
            ensure!(
                found.all(
                    |other| other.compose.provider[service] == r.provider[service]
                        && other.compose.cost.get(service) == r.cost.get(service)
                ),
                "Several configured definitions of {source} exist. Resolve the ambiguity before sharing."
            );
            ensure!(
                !svc.image.is_empty() && svc.image == self.image(alias),
                "The image for {alias} must match the configured image for {source}."
            );
            ensure!(
                svc.depends_on.is_empty()
                    && !r.rules.probes.contains_key(service)
                    && svc
                        .healthcheck
                        .as_ref()
                        .is_none_or(|h| h.test.iter().all(|s| !s.contains(syntax::OPEN))),
                "Choose a standalone project provider with no readiness probe or .env substitutions in its healthcheck."
            );
            if self.sharing[alias].isolation.as_deref() == Some("external") {
                ensure!(
                    r.sharing[service].setup.is_empty(),
                    "External isolation cannot run an owner setup command."
                );
            } else {
                ensure!(
                    r.separate(service) != Some("none"),
                    "{source} has no worktree separation. Configure separate access outside Cradle before selecting isolation: external."
                );
            }
            owners.insert(alias.to_owned(), owner);
        }
        for (alias, owner) in &owners {
            let source = self.sharing[alias].from.as_ref().unwrap();
            let service = source.split_once('.').unwrap().1.to_owned();
            self.inherit(alias, &owner.compose, &service)?;
        }
        Ok(owners)
    }

    pub fn approved_owners<'a>(&self, registered: &'a [Project]) -> Result<Map<&'a Project>> {
        if !self.uses_existing() {
            return Ok(Map::new());
        }
        let mut checked = self.clone();
        let owners = checked.bind_existing(registered)?;
        ensure!(
            &checked == self,
            "Review the existing provider again in Cradle."
        );
        Ok(owners)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compose::settings::Settings;
    use crate::project::{git, hash};
    use std::{fs, path::Path};

    const OWNER: &str = r#"
services:
  web: {image: app, ports: ['80'], depends_on: [store]}
  store:
    image: mongo:8
    command: [mongod, --auth]
    environment: {MONGO_INITDB_ROOT_PASSWORD: "${ADMIN_VALUE}"}
    volumes: ["records:/data/db"]
    healthcheck: {test: [CMD, check], retries: 15}
    x-cradle: {share: project}
volumes: {records: {}}
"#;
    const CONSUMER: &str = r#"
services:
  web:
    image: app
    ports: ['80']
    depends_on: {db: {condition: service_healthy}}
    environment: {DATABASE: "${CRADLE_NAME}"}
  db:
    image: mongo:8
    x-cradle: {share: existing, from: library.store, isolation: external}
  unrelated: {image: app}
"#;
    fn project(base: &Path, name: &str, yaml: &str) -> Result<Project> {
        let dir = base.join(name);
        fs::create_dir_all(&dir)?;
        git(&dir, &["init", "-q", "-b", "main"])?;
        fs::write(dir.join("compose.yaml"), yaml)?;
        if name == "library" {
            fs::write(dir.join(".env"), "ADMIN_VALUE=fixture")?;
        }
        Project::discover(&dir)
    }

    #[tokio::test]
    async fn borrows_the_unchanged_key_and_charges_one_server() -> Result<()> {
        let root = tempfile::tempdir()?;
        let owner = project(root.path(), "library", OWNER)?;
        let key = &owner.compose.provider["store"].1;
        let svc = &owner.compose.services["store"];
        let old_hash = hash(serde_json::to_vec(&(
            &owner.compose.repo,
            "store",
            svc,
            serde_json::json!({}),
            Vec::<String>::new(),
        ))?);
        assert_eq!(key, &format!("cradle-shared-{}", &old_hash[..24]));
        let before = serde_json::to_vec(&owner)?;
        let mut p = project(root.path(), "shop", CONSUMER)?;
        assert!(p.verify().is_err());
        let registry = std::slice::from_ref(&owner);
        p.compose.bind_existing(registry)?;
        assert_eq!(before, serde_json::to_vec(&owner)?);
        assert_eq!(p.compose.provider["db"].1, *key);
        let projects = [owner.clone(), p.clone()];
        assert!(Recipe::provider_in_use(&owner, &projects, None));
        assert!(!Recipe::provider_in_use(&owner, &projects, Some(&owner)));
        assert!(!Recipe::provider_in_use(&p, &projects, None));
        assert_eq!(p.compose.health("db"), owner.compose.health("store"));
        assert!(!p.compose.can_override("db"));
        assert!(p.compose.overrides(&p, &["shop.db".into()]).is_err());
        assert!(p.compose.settings().names.is_empty());
        assert!(p.compose.mounts("db").next().is_none());
        assert_eq!(p.compose.separation(), Some(true));
        assert!(!p.describe().to_string().contains("ADMIN_VALUE"));
        assert_ne!(p.scoped_name(), owner.scoped_name());
        let restored: Project = serde_json::from_slice(&serde_json::to_vec(&p)?)?;
        restored.verify()?;
        assert_eq!(restored.sources()?, p.sources()?);
        let settings = Settings::of(&p)?;
        let env = p.compose.launch("web", &settings)?.env;
        assert_eq!(env, vec![("DATABASE".into(), p.scoped_name())]);
        assert!(p.compose.launch("unrelated", &settings)?.env.is_empty());

        let admission = crate::admission::Admission::new(root.path());
        admission.restore(&owner, &[]).await;
        let quote = admission.quote(&p, false, false, &[]).await;
        let db = quote
            .placements
            .iter()
            .find(|r| r["service"] == "shop.db")
            .unwrap();
        assert_eq!(db["action"], "reuse");
        assert_eq!(db["additional_mib"], 0);
        fs::write(
            p.root.join("compose.yaml"),
            CONSUMER.replace("library.store", "other.store"),
        )?;
        assert!(p.verify().is_err());
        Ok(())
    }

    #[test]
    fn consumer_supplies_its_own_connection() -> Result<()> {
        let root = tempfile::tempdir()?;
        let owner = project(root.path(), "library", OWNER)?;
        let dir = root.path().join("shop");
        fs::create_dir(&dir)?;
        fs::write(dir.join(".env"), "APP_URI=runtime-only-fixture")?;
        let yaml = CONSUMER.replace("{DATABASE:", "{DATABASE_URL: '${APP_URI}', DATABASE:");
        let mut p = project(root.path(), "shop", &yaml)?;
        p.compose.bind_existing(&[owner])?;
        let env = p.compose.launch("web", &Settings::of(&p)?)?.env;
        assert!(env.contains(&("DATABASE_URL".into(), "runtime-only-fixture".into())));
        assert!(!p.describe().to_string().contains("runtime-only-fixture"));
        assert!(!serde_json::to_string(&p)?.contains("runtime-only-fixture"));
        Ok(())
    }

    #[test]
    fn approval_never_follows_a_moved_name_or_ambiguous_definition() -> Result<()> {
        let root = tempfile::tempdir()?;
        let owner = project(root.path(), "library", OWNER)?;
        let mut p = project(root.path(), "shop", CONSUMER)?;
        let change = project(
            root.path(),
            "library",
            &OWNER.replace("retries: 15", "retries: 18"),
        )?;
        assert!(p.compose.bind_existing(&[]).is_err());
        assert!(
            p.compose
                .bind_existing(&[owner.clone(), change.clone()])
                .is_err()
        );
        p.compose.bind_existing(std::slice::from_ref(&owner))?;
        let mut edited = project(root.path(), "sibling", CONSUMER)?;
        edited.compose.preserve_bindings(&p.compose)?;
        assert!(
            edited
                .compose
                .bind_existing(std::slice::from_ref(&change))
                .is_err()
        );
        assert!(p.compose.approved_owners(&[change]).is_err());
        assert!(p.compose.approved_owners(&[]).is_err());
        p.compose.sharing.get_mut("db").unwrap().setup = vec!["changed".into()];
        assert!(p.compose.approved_owners(&[owner]).is_err());
        Ok(())
    }

    // The key covers storage, so a provider can retire a check and keep it.
    #[test]
    fn a_review_adopts_a_healthcheck_removed_under_the_same_key() -> Result<()> {
        let root = tempfile::tempdir()?;
        let owner = project(root.path(), "library", OWNER)?;
        let yaml = CONSUMER.replace("{db: {condition: service_healthy}}", "[db]");
        let mut saved = project(root.path(), "shop", &yaml)?;
        saved.compose.bind_existing(std::slice::from_ref(&owner))?;
        assert!(saved.compose.health("db").is_some());

        let retired = Map::from([(
            "store".to_owned(),
            owner.compose.health("store").unwrap().clone(),
        )]);
        let mut change = project(
            root.path(),
            "library",
            &OWNER.replace("    healthcheck: {test: [CMD, check], retries: 15}\n", ""),
        )?;
        change
            .compose
            .identify_with_retired_checks(Some(&retired))?;
        assert_eq!(change.compose.provider, owner.compose.provider);
        let now = std::slice::from_ref(&change);

        // The old approval still refuses to start, and a refresh keeps it.
        assert!(saved.compose.approved_owners(now).is_err());
        saved.verify()?;
        assert!(saved.compose.health("db").is_some());

        // A review binds the current provider. Saving accepts exactly that.
        let mut reviewed = project(root.path(), "shop", &yaml)?;
        reviewed.compose.bind_existing(now)?;
        reviewed.compose.preserve_bindings(&saved.compose)?;
        assert!(reviewed.compose.health("db").is_none());
        assert_eq!(reviewed.compose.provider, saved.compose.provider);
        assert!(!reviewed.compose.same_definitions(&saved.compose));
        reviewed.compose.approved_owners(now)?;
        reviewed.verify()?;

        // A caller that waits for the check has to change its own file first.
        let mut waiting = project(root.path(), "shop", CONSUMER)?;
        assert!(waiting.compose.bind_existing(now).is_err());
        Ok(())
    }

    #[test]
    fn a_review_adopts_current_commands_and_cost_but_other_edits_see_the_change() -> Result<()> {
        let root = tempfile::tempdir()?;
        let owner = project(
            root.path(),
            "library",
            &OWNER.replace(
                "share: project",
                "share: project, setup: make, remove: undo",
            ),
        )?;
        let yaml = CONSUMER.replace(", isolation: external", "");
        let bound = |owner: &Project| -> Result<Recipe> {
            let mut p = project(root.path(), "shop", &yaml)?;
            p.compose.bind_existing(std::slice::from_ref(owner))?;
            Ok(p.compose)
        };
        let saved = bound(&owner)?;
        assert!(bound(&owner)?.same_definitions(&saved));
        let edits: [fn(&mut Recipe); 4] = [
            |r| {
                r.services
                    .get_mut("store")
                    .unwrap()
                    .healthcheck
                    .as_mut()
                    .unwrap()
                    .retries = Some(18)
            },
            |r| r.sharing.get_mut("store").unwrap().setup = vec!["other".into()],
            |r| r.sharing.get_mut("store").unwrap().remove = vec!["other".into()],
            |r| r.cost.extend([("store".to_owned(), 300)]),
        ];
        for edit in edits {
            let mut change = owner.clone();
            edit(&mut change.compose);
            let now = std::slice::from_ref(&change);
            assert!(saved.approved_owners(now).is_err());
            let mut reviewed = bound(&change)?;
            reviewed.preserve_bindings(&saved)?;
            reviewed.approved_owners(now)?;
            assert!(!reviewed.same_definitions(&saved));

            // A dependency edit starts unbound. It keeps the approved key and
            // can tell that the provider changed.
            let mut edited = project(root.path(), "shop", &yaml)?.compose;
            edited.preserve_bindings(&saved)?;
            assert!(edited.same_definitions(&saved));
            edited.bind_existing(now)?;
            assert!(!edited.same_definitions(&saved));
        }
        Ok(())
    }

    #[test]
    fn a_surviving_alias_is_never_redirected() -> Result<()> {
        let root = tempfile::tempdir()?;
        let owner = project(root.path(), "library", OWNER)?;
        let mut saved = project(root.path(), "shop", CONSUMER)?;
        saved.compose.bind_existing(std::slice::from_ref(&owner))?;

        // Another repository with the same name and the same file.
        let twin = project(&root.path().join("elsewhere"), "library", OWNER)?;
        assert_eq!(twin.name, owner.name);
        assert_ne!(twin.compose.provider, owner.compose.provider);
        let mut moved = project(root.path(), "shop", CONSUMER)?;
        moved.compose.bind_existing(std::slice::from_ref(&twin))?;
        assert!(moved.compose.preserve_bindings(&saved.compose).is_err());

        // The same alias under another source, bound or not.
        let other = project(
            root.path(),
            "archive",
            &OWNER.replace(
                "    environment: {MONGO_INITDB_ROOT_PASSWORD: \"${ADMIN_VALUE}\"}\n",
                "",
            ),
        )?;
        let mut moved = project(
            root.path(),
            "shop",
            &CONSUMER.replace("library.store", "archive.store"),
        )?;
        assert!(moved.compose.preserve_bindings(&saved.compose).is_err());
        moved.compose.bind_existing(&[other])?;
        assert!(moved.compose.preserve_bindings(&saved.compose).is_err());

        // Unbound, the approved key is pinned before any name is looked up.
        let mut pinned = project(root.path(), "shop", CONSUMER)?;
        pinned.compose.preserve_bindings(&saved.compose)?;
        assert_eq!(pinned.compose.provider, saved.compose.provider);
        assert!(pinned.compose.bind_existing(&[twin]).is_err());

        // An alias that the edit removes is free to go.
        let mut gone = Recipe::parse(
            "services:\n  web: {image: app, ports: ['80']}\n",
            None,
            "shop",
            "other",
        )?;
        gone.preserve_bindings(&saved.compose)?;
        assert!(gone.provider.is_empty() && gone.same_definitions(&saved.compose));
        Ok(())
    }

    #[test]
    fn rejects_conflicts_and_requires_isolation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let owner = project(root.path(), "library", OWNER)?;
        for bad in [
            CONSUMER.replace("from: library.store, ", ""),
            CONSUMER.replace("existing", "project"),
            CONSUMER.replace("mongo:8", "mongo:7"),
            CONSUMER.replace("mongo:8", "mongo:8\n    restart: always"),
            CONSUMER.replace("mongo:8", "mongo:8\n    command: [override]"),
            CONSUMER.replace("mongo:8", "mongo:8\n    volumes: ['db:/data/db']"),
            CONSUMER.replace("mongo:8", "mongo:8\n    healthcheck: {test: [CMD, check]}"),
            CONSUMER.replace("existing,", "existing, setup: dangerous,"),
            CONSUMER.replace("isolation: external", "mongo_uri: DATABASE_URL"),
            CONSUMER.replace("external", "auto"),
            CONSUMER.replace(", isolation: external", ""),
            CONSUMER.replace("    depends_on: {db: {condition: service_healthy}}", ""),
        ] {
            assert!(
                Recipe::parse(&bad, None, "shop", "other")
                    .and_then(|mut r| {
                        r.bind_existing(std::slice::from_ref(&owner))?;
                        Ok(())
                    })
                    .is_err(),
                "{bad}"
            );
        }
        let mut r = Recipe::parse(CONSUMER, None, "shop", "other")?;
        for bad in [
            OWNER.replace("share: project", "share: worktree"),
            OWNER.replace("share: project", "share: project, setup: init"),
            OWNER.replace("[CMD, check]", "[CMD, '${ADMIN_VALUE}']"),
            OWNER.replace("    healthcheck: {test: [CMD, check], retries: 15}", ""),
        ] {
            assert!(
                r.bind_existing(&[project(root.path(), "library", &bad)?])
                    .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn generic_provider_uses_only_owner_commands_and_private_named_callers() -> Result<()> {
        let root = tempfile::tempdir()?;
        let owner = project(
            root.path(),
            "library",
            &OWNER.replace("mongo:8", "service:1").replace(
                "share: project",
                "share: project, setup: 'make $CRADLE_NAME', remove: 'undo $CRADLE_NAME'",
            ),
        )?;
        let yaml = CONSUMER
            .replace(", isolation: external", "")
            .replace("mongo:8", "service:1");
        let mut p = project(root.path(), "shop", &yaml)?;
        p.compose.bind_existing(std::slice::from_ref(&owner))?;
        p.verify()?;
        assert_eq!(
            p.compose.sharing["db"].setup,
            owner.compose.sharing["store"].setup
        );
        assert_eq!(
            p.compose.sharing["db"].remove,
            owner.compose.sharing["store"].remove
        );
        assert!(
            Recipe::parse(
                &yaml.replace("${CRADLE_NAME}", "fixed"),
                None,
                "shop",
                "other"
            )
            .is_err()
        );
        assert!(
            Recipe::parse(
                &yaml.replace(
                    "unrelated: {image: app}",
                    "unrelated: {image: app, depends_on: [db]}"
                ),
                None,
                "shop",
                "other"
            )
            .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn one_checkout_can_borrow_three_servers_together() -> Result<()> {
        let root = tempfile::tempdir()?;
        let owner_yaml = OWNER
            .replace(
                "depends_on: [store]",
                "depends_on: [store, cache, jobs], environment: {TENANT: '${CRADLE_NAME}'}",
            )
            .replace(
                "  store:",
                r#"  cache:
    image: redis:7-alpine
    x-cradle: {share: project}
  jobs:
    image: temporalio/temporal
    x-cradle: {share: project, setup: 'register "$CRADLE_NAME"'}
  store:"#,
            );
        let caller_yaml = CONSUMER
            .replace("{db: {condition: service_healthy}}", "[db, cache, jobs]")
            .replace(
                "  unrelated:",
                r#"  cache:
    image: redis:7-alpine
    x-cradle: {share: existing, from: library.cache}
  jobs:
    image: temporalio/temporal
    x-cradle: {share: existing, from: library.jobs}
  unrelated:"#,
            );
        let owner = project(root.path(), "library", &owner_yaml)?;
        let mut caller = project(root.path(), "shop", &caller_yaml)?;
        caller.compose.bind_existing(std::slice::from_ref(&owner))?;
        caller.verify()?;
        let admission = crate::admission::Admission::new(root.path());
        admission.restore(&owner, &[]).await;
        let quote = admission.quote(&caller, false, false, &[]).await;
        for (alias, service) in [("db", "store"), ("cache", "cache"), ("jobs", "jobs")] {
            let placement = quote
                .placements
                .iter()
                .find(|r| r["service"] == format!("shop.{alias}"))
                .unwrap();
            assert_eq!(placement["action"], "reuse");
            assert_eq!(placement["additional_mib"], 0);
            assert_eq!(
                caller.compose.provider[alias].1,
                owner.compose.provider[service].1
            );
        }
        assert_eq!(
            caller.compose.sharing["jobs"].setup,
            owner.compose.sharing["jobs"].setup
        );
        let private = project(
            root.path(),
            "library",
            &owner_yaml.replace("x-cradle: {share: project}", "x-cradle: {share: worktree}"),
        )?;
        assert!(caller.compose.approved_owners(&[private]).is_err());
        Ok(())
    }
}
