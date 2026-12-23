//! Retirement never deletes private volumes. List what it kept until the
//! same checkout is approved again and uses that data.
use super::*;

/// Marks the receipt of a retired environment whose data was kept.
#[derive(Serialize, Deserialize, Clone)]
pub(super) struct Retention {}
impl Retention {
    pub(super) fn for_project(p: &Project) -> Option<Self> {
        p.compose.persistent().then_some(Self {})
    }
}

fn archived(journal: &Journal) -> Result<Vec<(String, (Project, State))>> {
    let mut saved = records(journal)?;
    saved.retain(|(key, (_, s))| key.starts_with("closed/") && s.retention.is_some());
    Ok(saved)
}

impl Hub {
    // The caller holds the enrollment lock.
    pub(super) fn reuse_retained(&self, p: &Project) -> Result<()> {
        for (key, (old, mut s)) in archived(&self.journal)? {
            if old.env() == p.env() {
                s.retention = None;
                self.journal.put(&key, &(old, s))?;
            }
        }
        Ok(())
    }

    pub(super) fn retained(&self) -> Result<Vec<Value>> {
        Ok(archived(&self.journal)?
            .into_iter()
            .map(|(key, (p, s))| {
                json!({"ticket":key.trim_start_matches("closed/"),"root":p.root,"branch":p.branch,
                "storage":p.compose.plan(&p,&s.private).into_iter().filter_map(|row|{
                    let volumes=p.compose.mounts(&row.service).map(|(name,_,_)|name.to_owned()).collect::<Vec<_>>();
                    (!volumes.is_empty() || p.compose.sharing.contains_key(&row.service)).then(||json!({"service":row.service,"scope":row.scope,"volumes":volumes}))
                }).collect::<Vec<_>>(),
                "last_activity":iso(s.activity)})
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn kept_compose_data_is_listed_until_the_same_checkout_returns() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let hub = Hub::new(temp.path().to_path_buf()).await?;
        let mut p = crate::preview::testing::project("retired.localhost");
        assert!(Retention::for_project(&p).is_none());
        p.compose = crate::compose::Recipe::parse(
            "services: {web: {image: app, ports: ['80']}, db: {image: any, volumes: ['data:/d']}}\nvolumes: {data: {}}",
            None,
            "demo",
            "repo",
        )?;
        // Older receipts also recorded a removal schedule.
        let mut saved = serde_json::to_value(State::new())?;
        saved["state"] = json!("retired");
        saved["retention"] = json!({"policy":null,"after":null,"removing":false});
        hub.journal.put("closed/fixture", &(&p, saved))?;
        let kept = hub.retained()?;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0]["ticket"], "fixture");
        assert_eq!(
            kept[0]["storage"],
            json!([{"service":"db","scope":"worktree","volumes":["data"]}])
        );
        let mut different = p.clone();
        different.identity = "b".repeat(64);
        hub.reuse_retained(&different)?;
        assert_eq!(hub.retained()?.len(), 1);
        hub.reuse_retained(&p)?;
        assert!(hub.retained()?.is_empty());
        Ok(())
    }
}
