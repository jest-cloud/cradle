//! Validate credential edges before any service can be started or shared.
use super::{Recipe, pinned};
use crate::tenants::Adapter;
use anyhow::{Context, Result, ensure};

impl Recipe {
    pub fn validate_bindings(&mut self) -> Result<()> {
        for (name, env) in &self.bindings {
            let service = self
                .services
                .get(name)
                .context("Unknown environment target")?;
            for (key, template) in env {
                ensure!(
                    key.len() <= 64
                        && key.starts_with(|c: char| c.is_ascii_uppercase())
                        && key
                            .bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_'),
                    "Use an uppercase environment variable name on {name}"
                );
                if let Some((host, port)) = template
                    .strip_prefix("http://")
                    .and_then(|s| s.split_once(':'))
                {
                    ensure!(
                        service.depends_on.iter().any(|dep| dep == host)
                            && !self.adapters.contains_key(host)
                            && port.parse::<u16>().is_ok_and(|p| p > 0),
                        "Bind {name}.{key} to an approved HTTP dependency"
                    );
                    continue;
                }
                ensure!(
                    service.depends_on.iter().any(|dep| {
                        let Some(adapter) = self.adapters.get(dep) else {
                            return false;
                        };
                        template == &format!("{{{dep}.uri}}")
                            || (*adapter != Adapter::MongoDatabase
                                && template == &format!("{{{dep}.prefix}}"))
                    }),
                    "Choose a declared data dependency for {name}.{key}"
                );
            }
        }
        for (name, adapter) in &mut self.adapters {
            let s = self.services.get(name).context("Missing adapter")?;
            let official = match adapter {
                Adapter::MongoDatabase => "mongo",
                Adapter::RedisAcl | Adapter::RedisPrivate => "redis",
            };
            let repo = s.image.split('@').next().unwrap_or("");
            ensure!(
                name != &self.web
                    && pinned(&s.image)
                    && (repo == official || repo == format!("docker.io/library/{official}"))
                    && s.build.is_none()
                    && s.depends_on.is_empty()
                    && s.volumes.is_empty()
                    && s.ports.is_empty()
                    && s.command.is_empty()
                    && s.healthcheck.is_none()
                    && !self.bindings.contains_key(name),
                "Use the pinned official {official} image for {name} without commands, mounts, exposed host ports or extra services"
            );
            let mut callers = 0;
            for (consumer, svc) in &self.services {
                if !svc.depends_on.contains(name) {
                    continue;
                }
                callers += 1;
                let env = self
                    .bindings
                    .get(consumer)
                    .with_context(|| format!("Bind {name}.uri on {consumer}"))?;
                ensure!(
                    env.values().any(|v| *v == format!("{{{name}.uri}}")),
                    "Bind {name}.uri on {consumer}"
                );
                ensure!(
                    !self.provider.contains_key(consumer),
                    "{consumer} → {name} needs private credentials. Make {consumer} private."
                );
                if *adapter == Adapter::RedisAcl
                    && !env.values().any(|v| *v == format!("{{{name}.prefix}}"))
                {
                    *adapter = Adapter::RedisPrivate;
                }
            }
            ensure!(callers > 0, "Remove the unused adapter {name}");
            if *adapter == Adapter::RedisPrivate {
                self.provider.remove(name);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
impl Recipe {
    // Start at the normalized recipe boundary so this test does not require a
    // personal catalog, desktop grant or a trusted browser certificate.
    pub(crate) fn isolated_recipe() -> Self {
        let yaml = format!(
            "services:
  web:
    image: {}
    ports: ['3000:3000']
    command: ['node', '-e', 'require(\"http\").createServer((q,r)=>r.end(\"ready\")).listen(3000)']
    depends_on: [mongo, cache]
  mongo:
    image: mongo@sha256:2e7d41a1f44c2298ee549ab9be485f1e09fc80864b39d55b2a738d7bd8651208
  cache:
    image: redis@sha256:7f7d30b7fdd09467bac58198a1f166dd69789d348d4fe859cccb20e0cf287fbe
",
            "node@sha256:deb5d6677935319519001805859a80efb24b45a7e9e291f574809f3b938eba6f"
        );
        let mut r = Recipe::parse(&yaml, None, "ledger", "repo").unwrap();
        r.bindings.insert(
            "web".into(),
            std::collections::BTreeMap::from([
                ("MONGO_URL".into(), "{mongo.uri}".into()),
                ("REDIS_URL".into(), "{cache.uri}".into()),
                ("REDIS_PREFIX".into(), "{cache.prefix}".into()),
            ]),
        );
        for (name, adapter, cost) in [
            ("mongo", Adapter::MongoDatabase, 384),
            ("cache", Adapter::RedisAcl, 96),
        ] {
            r.adapters.insert(name.into(), adapter);
            r.provider
                .insert(name.into(), ("machine".into(), format!("test-{name}")));
            r.cost.insert(name.into(), cost);
        }
        r.validate_bindings().unwrap();
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    pub(super) fn sample() -> Recipe {
        let yaml = format!(
            "services:
  web:
    image: service@sha256:{0}
    ports: ['3000:80']
    depends_on: [mongo, cache, pdf]
  mongo:
    image: mongo@sha256:{0}
  cache:
    image: redis@sha256:{0}
  pdf:
    image: renderer@sha256:{0}
",
            "1".repeat(64)
        );
        let mut r = Recipe::parse(&yaml, None, "ledger", "repo").unwrap();
        r.bindings.insert(
            "web".into(),
            BTreeMap::from([
                ("PDF_URL".into(), "http://pdf:3000".into()),
                ("MONGO_URL".into(), "{mongo.uri}".into()),
                ("REDIS_URL".into(), "{cache.uri}".into()),
                ("REDIS_PREFIX".into(), "{cache.prefix}".into()),
            ]),
        );
        r.adapters.insert("mongo".into(), Adapter::MongoDatabase);
        r.adapters.insert("cache".into(), Adapter::RedisAcl);
        for name in ["cache", "mongo"] {
            r.provider
                .insert(name.into(), ("machine".into(), format!("shared-{name}")));
        }
        r
    }
    #[test]
    fn password_only_client_gets_private_redis() {
        let mut r = sample();
        r.validate_bindings().unwrap();
        assert!(r.provider.contains_key("cache"));
        r.bindings.get_mut("web").unwrap().remove("REDIS_PREFIX");
        r.validate_bindings().unwrap();
        assert!(!r.provider.contains_key("cache"));
        assert_eq!(r.adapters["cache"], Adapter::RedisPrivate);
        assert!(r.persistent());
    }

    #[test]
    fn deny_unreviewed_credential_edges_and_provider_overrides() {
        for bad in [
            "{mongo.prefix}",
            "{peer.uri}",
            "http://guest:80",
            "http://mongo:27017",
            "x\nBAD=y",
            "{cache.admin}",
        ] {
            let mut r = sample();
            r.bindings
                .get_mut("web")
                .unwrap()
                .insert("BAD".into(), bad.into());
            assert!(r.validate_bindings().is_err(), "{bad}");
        }
        let mut r = sample();
        r.services.get_mut("mongo").unwrap().image =
            format!("other/mongo@sha256:{}", "f".repeat(64));
        assert!(r.validate_bindings().is_err());
        let mut r = sample();
        r.services
            .get_mut("cache")
            .unwrap()
            .command
            .push("custom".into());
        assert!(r.validate_bindings().is_err());
        let mut r = sample();
        r.provider
            .insert("web".into(), ("project".into(), "shared-web".into()));
        assert!(r.validate_bindings().is_err());
        let mut r = sample();
        r.services
            .get_mut("web")
            .unwrap()
            .depends_on
            .retain(|d| d != "cache");
        assert!(r.validate_bindings().is_err());
    }
}
