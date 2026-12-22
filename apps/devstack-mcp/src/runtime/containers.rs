//! Desktop service lifecycle, scoped to the enrolled worktree and VM. No
//! Docker contexts, mutable target names or shell arguments cross the bridge.
use super::*;
use crate::compose::Placement;
use cradle_engine::{
    docker::Operation,
    usage::{Container, Meter, selection_key},
};
use std::time::Duration;
use tokio::time::timeout;

fn targets(
    env: &str,
    web: &str,
    rows: &[Placement],
    bindings: &BTreeMap<String, String>,
    all: &[Container],
    op: Operation,
    keys: &BTreeSet<&str>,
) -> Result<BTreeSet<String>> {
    let mut selected = BTreeSet::new();
    let mut found = BTreeSet::new();
    for row in rows {
        if row.scope != "worktree"
            || row.service == web
            || row.key != format!("{env}-{}", row.service)
        {
            continue;
        }
        let Some(id) = bindings.get(&row.key) else {
            continue;
        };
        let Some(c) = all.iter().find(|c| c.id == *id && op.accepts(&c.state)) else {
            continue;
        };
        let Some(key) = selection_key(env, &row.service, c) else {
            continue;
        };
        if keys.contains(key.as_str()) {
            ensure!(
                found.insert(key) && selected.insert(id.clone()),
                "Ambiguous container. Refresh to retry."
            );
        }
    }
    ensure!(
        !keys.is_empty() && found.len() == keys.len(),
        "The selection changed. Refresh and review the containers again."
    );
    Ok(selected)
}

impl Pool {
    pub(crate) async fn operate(
        &self,
        p: &Project,
        b: &Binding,
        op: Operation,
        keys: &BTreeSet<&str>,
        mut persist: impl FnMut(&BTreeSet<String>) -> Result<()>,
    ) -> Result<()> {
        let guard = self
            .inner
            .try_lock()
            .context("Engine busy. Retry when other operations finish.")?;
        let rt = guard.as_ref().context("Engine unavailable.")?;
        let env = p.env();
        ensure!(
            rt.active.get(&env) == Some(&b.primary)
                && b.pid == lighter_pid(self.root())?
                && b.engine == engine_id(&rt.vm).await?,
            "Manager identity changed. Refresh to retry."
        );
        let engine = self.root().join("engine");
        let meter = Meter::new(&engine)?;
        let scan = || timeout(Duration::from_secs(4), meter.all_containers());
        let ids = targets(
            &env,
            &p.compose.web,
            &p.compose.plan(p, &b.private),
            &b.containers,
            &scan().await??,
            op,
            keys,
        )?;
        for id in &ids {
            ensure!(
                rt.compose
                    .nodes
                    .values()
                    .any(|(node, users)| node == id && users.len() == 1 && users.contains(&env)),
                "A service is shared or no longer available."
            );
        }
        // A crash between requests must not make an intentional exit look
        // like a missing or replaced service on manager recovery.
        let mut inactive = b.inactive.clone();
        if matches!(op, Operation::Stop | Operation::Pause) {
            inactive.extend(ids.iter().cloned());
            persist(&inactive)?;
        }
        let mut tasks = tokio::task::JoinSet::new();
        let mut failed = false;
        for id in &ids {
            let path = engine.clone();
            let id = id.clone();
            tasks.spawn(async move { op.run(&path, &id).await });
        }
        while let Some(result) = tasks.join_next().await {
            failed |= !matches!(result, Ok(Ok(())));
        }
        let after = scan().await??;
        let mut confirmed = 0;
        for id in &ids {
            let state = after.iter().find(|c| c.id == *id).map(|c| c.state.as_str());
            if state == Some(op.expected()) {
                confirmed += 1;
            }
            if state == Some("running") {
                inactive.remove(id);
            }
        }
        persist(&inactive)?;
        ensure!(
            !failed && confirmed == ids.len(),
            "Confirmed {confirmed} of {} container states. Refresh and check Logs & health.",
            ids.len()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn authorize_the_whole_selection_by_binding_and_state() {
        let env = "env_0123456789abcdef";
        let mut bindings = BTreeMap::new();
        let mut cs: Vec<Container> = vec![];
        let mut rows = vec![];
        let mut keys = vec![];
        for (i, service) in ["worker", "cache", "web", "db"].iter().enumerate() {
            let id = format!("{i:064x}");
            let key = format!("{env}-{service}");
            let c = serde_json::from_value(
                json!({"Id":id,"Names":[format!("/{key}")],"State":"running",
                "Labels":{"cradle.placement":key},"NetworkSettings":{"Networks":{(env):{}}}}),
            )
            .unwrap();
            keys.push(selection_key(env, service, &c).unwrap());
            bindings.insert(key.clone(), id);
            rows.push(Placement {
                key,
                service: service.to_string(),
                scope: if i == 3 { "project" } else { "worktree" }.to_string(),
                cost: 1,
            });
            cs.push(c);
        }
        let check = |cs: &[_], i: usize| {
            targets(
                env,
                "web",
                &rows,
                &bindings,
                cs,
                Operation::Stop,
                &BTreeSet::from([keys[0].as_str(), keys[i].as_str()]),
            )
        };
        assert_eq!(check(&cs, 1).unwrap().len(), 2);
        assert!(check(&cs, 2).is_err() && check(&cs, 3).is_err());
        cs[1].state = "paused".into();
        assert!(check(&cs, 1).is_err());
        cs[1].state = "running".into();
        cs[1].id = "a".repeat(64);
        assert!(check(&cs, 1).is_err());
    }
}
