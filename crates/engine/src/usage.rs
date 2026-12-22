//! One-shot, read-only measurements from the private Lighter socket.
//! No Docker context lookup, runtime startup or requests to project routes.
use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use std::{collections::BTreeMap, path::Path, time::Duration};
use tokio::{
    process::Command,
    time::{Instant, timeout, timeout_at},
};

mod placement;
pub use placement::{
    configured_services, match_services, parse_selection, selection_key, visible_services,
};

// A container without labels or a network is still visible. Missing
// metadata must never count as a placement match.
fn empty_if_null<'de, T, D>(input: D) -> Result<T, D::Error>
where
    T: Deserialize<'de> + Default,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(input)?.unwrap_or_default())
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct Container {
    pub id: String,
    #[serde(default, rename = "ImageID")]
    pub image_id: Option<String>,
    #[serde(default, deserialize_with = "empty_if_null")]
    pub names: Vec<String>,
    pub state: String,
    #[serde(default, deserialize_with = "empty_if_null")]
    pub labels: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "empty_if_null")]
    network_settings: Networks,
}

#[derive(Default, Deserialize)]
struct Networks {
    #[serde(rename = "Networks", default, deserialize_with = "empty_if_null")]
    names: BTreeMap<String, serde::de::IgnoredAny>,
}

impl Container {
    pub fn exclusive_to(&self, network: &str) -> bool {
        self.network_settings.names.len() == 1 && self.attached(network)
    }
    pub fn attached(&self, network: &str) -> bool {
        self.network_settings.names.contains_key(network)
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit())
}

pub struct Meter {
    socket: crate::docker::Socket,
}

impl Meter {
    pub fn new(engine: &Path) -> Result<Self> {
        Ok(Self {
            socket: crate::docker::Socket::new(engine)?,
        })
    }

    pub async fn inventory(&self) -> Result<Vec<Container>> {
        self.socket.get("/v1.41/containers/json").await
    }

    /// The desktop also lists inactive containers. Admission and memory
    /// accounting continue to use the running inventory.
    pub async fn all_containers(&self) -> Result<Vec<Container>> {
        self.socket.get("/v1.41/containers/json?all=true").await
    }

    /// Look up image sizes in one local read. Images can share layers, so
    /// these figures must never be included in a total for disk usage.
    pub async fn image_sizes(&self) -> Result<BTreeMap<String, u64>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Image {
            id: String,
            size: Option<i64>,
        }
        let rows: Vec<Image> = self.socket.get("/v1.41/images/json").await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| Some((row.id, u64::try_from(row.size?).ok()?)))
            .collect())
    }

    /// Only the writable layers. Image layers and volumes may be shared.
    /// Request sizes separately so a slow filesystem cannot hide the inventory.
    pub async fn writable_bytes(&self) -> Result<BTreeMap<String, u64>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Size {
            id: String,
            size_rw: Option<i64>,
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let rows: Vec<Size> = timeout_at(
            deadline,
            self.socket.get("/v1.41/containers/json?all=true&size=true"),
        )
        .await??;
        let mut sizes = BTreeMap::new();
        let mut missing = vec![];
        for row in rows {
            if let Some(bytes) = row.size_rw {
                if let Ok(bytes) = u64::try_from(bytes) {
                    sizes.insert(row.id, bytes);
                }
            } else if valid_id(&row.id) {
                missing.push(row.id);
            }
        }

        // Lighter can omit zero sizes from the list. Confirm them individually
        // and deserialize only Id and SizeRw, never the rest of inspect.
        // A slow or failed request must not discard other good measurements.
        let mut reads = stream::iter(missing)
            .map(|id| async move {
                let path = format!("/v1.41/containers/{id}/json?size=true");
                let actual: Size = self.socket.get(&path).await.ok()?;
                if actual.id != id {
                    return None;
                }
                Some((id, u64::try_from(actual.size_rw?).ok()?))
            })
            .buffer_unordered(4);
        while let Ok(Some(result)) = timeout_at(deadline, reads.next()).await {
            if let Some((id, bytes)) = result {
                sizes.insert(id, bytes);
            }
        }
        Ok(sizes)
    }

    /// The dashboard can retain individual readings if a peer disappears.
    /// Admission and accounting still require a complete set via memory().
    pub fn memory_samples(
        &self,
        ids: &[String],
    ) -> impl futures_util::Stream<Item = Result<(String, u64)>> {
        stream::iter(ids.to_vec())
            .map(move |id| async move {
                ensure!(valid_id(&id));
                let stats: Stats = self
                    .socket
                    .get(&format!(
                        "/v1.41/containers/{id}/stats?stream=false&one-shot=true"
                    ))
                    .await?;
                anyhow::Ok((id, stats.working_set()?))
            })
            .buffer_unordered(6)
    }

    pub async fn memory(&self, ids: &[String]) -> Result<BTreeMap<String, u64>> {
        let mut samples = BTreeMap::new();
        let mut reads = self.memory_samples(ids);
        while let Some(result) = reads.next().await {
            let (id, bytes) = result?;
            ensure!(samples.insert(id, bytes).is_none());
        }
        Ok(samples)
    }
}

#[derive(Deserialize)]
struct Stats {
    memory_stats: Memory,
}

#[derive(Deserialize)]
struct Memory {
    usage: u64,
    stats: BTreeMap<String, u64>,
}

impl Stats {
    fn working_set(&self) -> Result<u64> {
        let m = &self.memory_stats;
        let inactive = m
            .stats
            .get("total_inactive_file")
            .or_else(|| m.stats.get("inactive_file"))
            .context("Missing inactive file metric")?;
        m.usage
            .checked_sub(*inactive)
            .context("Inconsistent memory counters")
    }
}

// Use the same physical footprint measure as the qualification study. Ignore
// stale PID files and withhold the result if either process disappears.
pub async fn lighter_footprint(engine: &Path) -> Option<u64> {
    async fn measure(engine: &Path) -> Result<u64> {
        let pid = std::fs::read_to_string(engine.join("lighter.pid"))?
            .trim()
            .parse::<u32>()?;
        ensure!(pid > 1 && pid <= i32::MAX as u32);
        let pid_arg = pid.to_string();
        let process = Command::new("/bin/ps")
            .env_clear()
            .kill_on_drop(true)
            .args(["-p", &pid_arg, "-o", "comm="])
            .output()
            .await?;
        ensure!(
            process.status.success()
                && String::from_utf8(process.stdout)?
                    .trim()
                    .ends_with("/lighter.app/Contents/MacOS/lighter")
        );
        let children = Command::new("/usr/bin/pgrep")
            .env_clear()
            .kill_on_drop(true)
            .args(["-P", &pid_arg, "-x", "lighter"])
            .output()
            .await?;
        ensure!(children.status.success());
        let mut sum = crate::memory::footprint(pid)?;
        for child in std::str::from_utf8(&children.stdout)?.lines() {
            sum = sum
                .checked_add(crate::memory::footprint(child.parse()?)?)
                .context("Invalid footprint")?;
        }
        Ok(sum)
    }
    timeout(Duration::from_secs(1), measure(engine))
        .await
        .ok()?
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cache_adjustment_requires_complete_counters() {
        let measure = |stats| {
            Stats {
                memory_stats: Memory { usage: 100, stats },
            }
            .working_set()
        };
        for key in ["inactive_file", "total_inactive_file"] {
            assert_eq!(measure(BTreeMap::from([(key.into(), 28)])).unwrap(), 72);
        }
        assert!(measure(BTreeMap::new()).is_err());
        assert!(measure(BTreeMap::from([("inactive_file".into(), 120)])).is_err());
    }
    #[test]
    fn never_start_an_engine_or_follow_a_socket_symlink() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Meter::new(dir.path()).is_err());
        assert!(!dir.path().join("docker.sock").exists());
        std::os::unix::fs::symlink("/var/run/docker.sock", dir.path().join("docker.sock")).unwrap();
        assert!(Meter::new(dir.path()).is_err());
    }
}
