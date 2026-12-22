//! Strictly embedded demo inputs. The approval and identity layers come before real repos.
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
pub struct Project {
    project: String,
    services: BTreeMap<String, Service>,
}
#[derive(Deserialize)]
struct Service {
    // The Compose file shares the ones without a scope.
    #[serde(default = "project")]
    scope: String,
    provider: Option<String>,
    #[serde(default)]
    private_on: Vec<String>,
}
fn project() -> String {
    "project".into()
}
pub type Plan = BTreeMap<String, String>;

pub fn read(name: &str) -> (Project, Value) {
    let (config, model) = match name {
        "ledger" => (
            include_str!("../../../examples/ledger/cradle.toml"),
            include_str!("../../../examples/ledger/model.json"),
        ),
        "letters" => (
            include_str!("../../../examples/letters/cradle.toml"),
            include_str!("../../../examples/letters/model.json"),
        ),
        _ => unreachable!(),
    };
    (
        toml::from_str(config).unwrap(),
        serde_json::from_str(model).unwrap(),
    )
}

// Assume preapproved matching provider identities and complete dependency edges.
// Only the directory/** rule in the fixture is modeled.
pub fn plan(p: &Project, model: &Value, tree: &str, paths: &[&str]) -> Result<Plan, String> {
    let mut private = BTreeSet::new();
    for (name, s) in &p.services {
        let changed = s.private_on.iter().any(|rule| {
            let prefix = rule.strip_suffix("**").unwrap();
            paths.iter().any(|path| path.starts_with(prefix))
        });
        if s.scope == "worktree" || changed {
            private.insert(name.clone());
        }
    }
    loop {
        let before = private.len();
        for name in p.services.keys() {
            if private.contains(name) {
                continue;
            }
            if let Some(deps) = model["services"][name]["depends_on"].as_object()
                && let Some(dep) = deps.keys().find(|d| private.contains(*d))
            {
                if model["services"][name].get("build").is_none() {
                    return Err(format!("{name} -> {dep} requires a private build"));
                }
                private.insert(name.clone());
            }
        }
        if private.len() == before {
            break;
        }
    }
    let mut result = Plan::new();
    for (name, s) in &p.services {
        let key = if private.contains(name) {
            if model["services"][name].get("build").is_none() {
                return Err(format!("{name} requires a private build"));
            }
            format!("tree/{}/{tree}/{name}", p.project)
        } else if s.scope == "project" {
            format!("project/{}/{name}", p.project)
        } else {
            format!("provider/{}", s.provider.as_ref().unwrap())
        };
        result.insert(name.clone(), key);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn three_checkouts_reuse_providers_and_keep_the_private_renderer_separate() {
        let (ledger, a) = read("ledger");
        let (letters, b) = read("letters");
        let main = plan(&ledger, &a, "main", &[]).unwrap();
        let letter = plan(&letters, &b, "main", &[]).unwrap();
        let feature = plan(&ledger, &a, "footer", &["pdf/footer.rs"]).unwrap();
        assert_eq!(main["pdf"], letter["pdf"]);
        assert_ne!(main["pdf"], feature["pdf"]);
        assert_eq!(main["db"], feature["db"]);
        assert_eq!(main["cache"], feature["cache"]);
        assert_eq!(main["assets"], feature["assets"]);
        let mut bindings = BTreeMap::new();
        for (key, p) in [
            ("main", &main),
            ("letters", &letter),
            ("footer", &feature),
            ("footer", &feature),
        ] {
            bindings.insert(key, p);
        }
        for (finished, expected) in [("footer", 10), ("main", 7), ("letters", 2), ("none", 0)] {
            let alive: BTreeSet<_> = bindings.values().flat_map(|p| p.values()).collect();
            assert_eq!(alive.len(), expected);
            bindings.remove(finished);
        }
    }

    // Synthetic stateless chain. The real Ledger API has its own data
    // and is already private, so it cannot exercise a promotion.
    fn shared_chain() -> (Project, Value) {
        let (mut p, mut m) = read("ledger");
        for name in ["api", "web"] {
            p.services.get_mut(name).unwrap().scope = "project".into();
        }
        m["services"]["api"]["depends_on"] = serde_json::json!({"pdf":{}});
        (p, m)
    }

    #[test]
    fn private_dependency_promotes_transitive_callers_only() {
        let (p, m) = shared_chain();
        let a = plan(&p, &m, "a", &[]).unwrap();
        let b = plan(&p, &m, "b", &[]).unwrap();
        assert_eq!(a, b);
        let changed = plan(&p, &m, "b", &["pdf/renderer.rs"]).unwrap();
        for name in ["web", "api", "pdf"] {
            assert_ne!(a[name], changed[name]);
        }
        assert_eq!(a["assets"], changed["assets"]);
        assert_eq!(a, plan(&p, &m, "a", &[]).unwrap());
    }

    #[test]
    fn missing_private_variant_blocks_the_shared_caller() {
        let (p, mut m) = shared_chain();
        m["services"]["api"]
            .as_object_mut()
            .unwrap()
            .remove("build");
        let error = plan(&p, &m, "b", &["pdf/renderer.rs"]).unwrap_err();
        assert_eq!(error, "api -> pdf requires a private build");
    }
}
