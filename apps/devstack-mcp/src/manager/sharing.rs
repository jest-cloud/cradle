//! Keep checkout approvals and exact data permissions separate. Both entries
//! must be quiescent for a transition, and old plans are no longer valid.
use super::*;
use crate::datasets;
use anyhow::Context;

impl Hub {
    pub(super) async fn dataset_action(&self, token: &str) -> Result<()> {
        let _change = self.changes.lock().await;
        let entries = self.entries.lock().await;
        let projects = registered(&self.root)?;
        let mut groups = datasets::read(&self.root)?;
        let choice = datasets::choices(&groups, &projects)?
            .into_iter()
            .find(|c| c.token == token)
            .context("This selection changed. Review both consumers again.")?;
        ensure!(choice.group.members.len() == 2);
        let mut locks = vec![];
        for env in choice.group.members.keys() {
            let p = projects
                .iter()
                .find(|p| p.env() == *env)
                .context("Missing checkout")?;
            if !choice.active {
                p.verify()?;
            }
            if let Some(e) = entries.get(env) {
                let mut s = e.state.lock().await;
                s.prune();
                ensure!(
                    !e.route.closed.load(SeqCst)
                        && !s.held()
                        && s.binding.is_none()
                        && s.pending.is_none()
                        && s.retiring.is_none()
                        && e.route.requests.load(SeqCst) == 0
                        && matches!(s.state.as_str(), "sleeping" | "stopped" | "failed"),
                    "Sleep both environments and release all holds first."
                );
                ensure!(
                    choice.active
                        || s.private
                            .iter()
                            .all(|name| !choice.group.services.contains_key(name)),
                    "Restore shared provider placement before approving data sharing."
                );
                locks.push(s);
            }
        }
        if choice.active {
            groups.retain(|g| g.id != choice.group.id);
        } else {
            groups.push(choice.group);
        }
        datasets::save(&self.root, &groups)?;
        for mut s in locks {
            s.plans.clear();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compose::Recipe, preview::testing::project};

    #[tokio::test]
    async fn only_a_fresh_desktop_confirmation_can_end_an_idle_pair() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let hub = Hub::new(root.to_owned()).await?;
        let mut a = project("one.localhost");
        a.root = root.join("one");
        a.compose = Some(Recipe::isolated_recipe());
        let mut b = a.clone();
        b.root = root.join("two");
        b.identity = "b".repeat(32);
        let group = datasets::Dataset {
            id: id("dataset"),
            members: BTreeMap::from([
                (a.env(), datasets::revision(&a)?),
                (b.env(), datasets::revision(&b)?),
            ]),
            services: BTreeMap::from([
                ("mongo".into(), "test-mongo".into()),
                ("cache".into(), "test-cache".into()),
            ]),
        };
        let projects = [a.clone(), b.clone()];
        for p in &projects {
            crate::project::atomic(&p.config(root), &serde_json::to_vec(p)?)?;
        }
        datasets::save(root, &[group])?;
        let choices = datasets::choices(&datasets::read(root)?, &projects)?;
        let view = choices[0].view();
        ensure!(view["active"] == true && view["members"].as_array().unwrap().len() == 2);
        for item in ["one", "two", "web → mongo", "web → cache"] {
            ensure!(view["summary"].as_str().unwrap().contains(item));
        }
        let args = json!({"token":view["token"],"confirmed":true});
        let e = Entry::new(a.clone(), &hub, State::new());
        e.state.lock().await.pinned = true;
        hub.entries.lock().await.insert(a.env(), e.clone());
        let method = "desktop_dataset";
        ensure!(hub.request("desktop", method, args.clone()).await["ok"] == false);
        e.state.lock().await.pinned = false;
        ensure!(hub.request("codex", method, args.clone()).await["ok"] == false);
        ensure!(
            hub.request("desktop", method, json!({"token":view["token"]}))
                .await["ok"]
                == false
        );
        ensure!(!datasets::isolated(root, &a));
        let before = e.call("codex", "stack_inspect", &json!({})).await;
        ensure!(
            before["data"]["warnings"][0]
                .as_str()
                .unwrap()
                .contains("may be shared")
        );
        ensure!(hub.request("desktop", method, args.clone()).await["ok"] == true);
        ensure!(datasets::isolated(root, &a) && datasets::isolated(root, &b));
        let after = e.call("codex", "stack_inspect", &json!({})).await;
        ensure!(
            after["data"]["warnings"][0]
                .as_str()
                .unwrap()
                .contains("private to this worktree")
        );
        ensure!(hub.request("desktop", method, args).await["ok"] == false);
        Ok(())
    }
}
