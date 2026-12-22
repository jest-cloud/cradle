//! Serialize reservations independently of slow VM launches. Names in the
//! cost map identify placements, so pending shared services count only once.
#[cfg(test)]
mod cache_test;
mod peaks;
use crate::project::{Project, hash};
use crate::runtime::dependencies::Build;
use anyhow::Context;
use cradle_engine::machine::{DEFAULT_MANAGED_MIB, MAX_MANAGED_MIB, MIN_MANAGED_MIB, Machine};
use peaks::Peaks;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};
use tokio::sync::Mutex;
type Claims = BTreeMap<String, u64>;
const ENGINE_RESERVE_MIB: u64 = 2048;
const LIMIT: u64 = DEFAULT_MANAGED_MIB - ENGINE_RESERVE_MIB;
const MAX_WORKLOAD_MIB: u64 = MAX_MANAGED_MIB - ENGINE_RESERVE_MIB;
const MAX_ACTIVE: usize = 4;
#[derive(Clone, Copy, serde::Serialize, serde::Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    pub environments: usize,
    pub workload_mib: u64,
    #[serde(default = "default_engine_mib")]
    pub engine_mib: u64,
}
fn default_engine_mib() -> u64 {
    DEFAULT_MANAGED_MIB
}

/// Older clients update only count and workload. Preserve an existing VM
/// size even when an older desktop submits an edit to those two fields.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsUpdate {
    pub environments: usize,
    pub workload_mib: u64,
    pub engine_mib: Option<u64>,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            environments: MAX_ACTIVE,
            workload_mib: LIMIT,
            engine_mib: DEFAULT_MANAGED_MIB,
        }
    }
}
impl Limits {
    pub fn read(root: &Path) -> anyhow::Result<Self> {
        let path = root.join("limits.json");
        if !path.try_exists()? {
            return Ok(Self::default());
        }
        let value: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        value.validate()?;
        Ok(value)
    }
    fn effective(root: &Path) -> anyhow::Result<Self> {
        let limits = Self::read(root)?;
        let storage = root.join("engine");
        if Machine::active(&storage)? {
            anyhow::ensure!(
                Machine::configured_memory(&storage)? == limits.engine_mib,
                "The running engine's memory ceiling differs from the saved settings."
            );
        }
        Ok(limits)
    }
    fn validate(self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (MIN_MANAGED_MIB..=MAX_MANAGED_MIB).contains(&self.engine_mib),
            "Choose an engine memory limit of {MIN_MANAGED_MIB}–{MAX_MANAGED_MIB} MiB."
        );
        let maximum = self.engine_mib - ENGINE_RESERVE_MIB;
        anyhow::ensure!(
            (1..=16).contains(&self.environments) && (256..=maximum).contains(&self.workload_mib),
            "Choose 1–16 environments and 256–{maximum} MiB of workloads. The engine reserves {ENGINE_RESERVE_MIB} MiB."
        );
        Ok(())
    }
    pub fn save(self, root: &Path) -> anyhow::Result<()> {
        self.validate()?;
        crate::project::atomic(&root.join("limits.json"), &serde_json::to_vec(&self)?)
    }
}
// Runtime launches and Dockerfile builds are serialized. Reserve the largest
// temporary scratch allowance once, even across concurrent consumers.
const BUILD_MIB: u64 = 512;
type Rows = BTreeMap<String, Claim>;
#[derive(Clone)]
struct Claim {
    private: bool,
    baseline: u64,
    fingerprint: String,
    container: Option<String>,
}
#[derive(Default)]
struct Reservation {
    rows: Rows,
    build: Build,
}
#[derive(Default)]
struct Book {
    environments: BTreeMap<String, Reservation>,
    cooling: Rows,
    peaks: Peaks,
}

pub struct Admission {
    engine: PathBuf,
    book: Mutex<Book>,
    recovery_required: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub critical: std::sync::atomic::AtomicBool,
}
pub struct Quote {
    pub cost: u64,
    pub left: u64,
    pub placements: Vec<Value>,
    pub blocked: Option<String>,
    pub reclaimable: bool,
}
impl Quote {
    pub fn blockers(&self) -> Vec<Value> {
        self.blocked.iter().map(|s|json!({"code":"CAPACITY","message":s,"retryable":true,"next_action":"Wait for capacity and replan."})).collect()
    }
}
fn limit(
    count: usize,
    cost: u64,
    left: u64,
    over: u64,
    critical: bool,
    max: usize,
) -> Option<String> {
    let mut blockers = Vec::new();
    if critical {
        blockers.push("macOS reports critical memory pressure.".to_string());
    }
    if count >= max {
        blockers.push(format!(
            "The limit of {max} active environments was reached. Sleep an idle checkout first."
        ));
    }
    if cost.saturating_add(over) > left {
        blockers.push(format!(
            "Needs {cost} MiB with {left} MiB available. Short by {} MiB.",
            cost.saturating_add(over) - left
        ));
    }
    (!blockers.is_empty()).then(|| blockers.join(" "))
}
fn demand(p: &Project, private: &[String]) -> Vec<(String, String, String, u64)> {
    if let Some(c) = &p.compose {
        return c
            .plan(p, private)
            .into_iter()
            .map(|v| (v.key, format!("{}.{}", p.name, v.service), v.scope, v.cost))
            .collect();
    }
    vec![(p.env(), p.qualified(), "worktree".into(), 1400)]
}
fn quote_rows(p: &Project, private: &[String]) -> Vec<(String, String, String, Claim, bool)> {
    demand(p, private)
        .into_iter()
        .map(|(key, service, scope, mb)| {
            let fingerprint = if scope == "worktree" {
                match &p.compose {
                    Some(c) => c.build_identity(service.split_once('.').unwrap().1),
                    None => hash(format!("{}|{}|{}", p.manifest, service, mb)),
                }
            } else {
                hash(&key)
            };
            let build = match &p.compose {
                Some(c) => c.builds_locally(service.split_once('.').unwrap().1),
                None => true,
            };
            let is_private = scope == "worktree";
            (
                key,
                service,
                scope,
                Claim {
                    private: is_private,
                    baseline: mb,
                    fingerprint,
                    container: None,
                },
                build,
            )
        })
        .collect()
}
impl Book {
    fn used(&self) -> Rows {
        let mut rows = self.cooling.clone();
        for reservation in self.environments.values() {
            for (k, c) in &reservation.rows {
                // A pending borrower must not hide the ID of a running provider.
                if c.container.is_some() || !rows.contains_key(k) {
                    rows.insert(k.clone(), c.clone());
                }
            }
        }
        rows
    }

    fn building(&self) -> bool {
        self.environments
            .values()
            .any(|r| matches!(r.build, Build::Reserved))
    }

    // Reconcile by exact container ID. An unrelated workload and a pending
    // reservation both occupy capacity. Do not erase one by taking max(total).
    fn occupied(&mut self, engine: &Path, used: &Rows, mut measured: Claims) -> u64 {
        let mut observed = Claims::new();
        for c in used.values() {
            if let Some(sample) = c.container.as_ref().and_then(|id| measured.remove(id)) {
                let high = observed.entry(c.fingerprint.clone()).or_default();
                *high = (*high).max(sample);
            }
        }
        self.peaks.record(engine, observed);
        let workload = used
            .values()
            .map(|c| self.peaks.estimate(&c.fingerprint, c.baseline))
            .sum::<u64>();
        workload + measured.values().sum::<u64>() + if self.building() { BUILD_MIB } else { 0 }
    }
}
impl Admission {
    pub async fn update_limits(&self, change: LimitsUpdate) -> anyhow::Result<Limits> {
        // Hold the same lock as the start reservation. From reservation until
        // shutdown, either the book or the VM's own files protect its size.
        let book = self.book.lock().await;
        let root = self.engine.parent().unwrap();
        let previous = Limits::read(root).ok().map(|limits| limits.engine_mib);
        let limits = Limits {
            environments: change.environments,
            workload_mib: change.workload_mib,
            engine_mib: change
                .engine_mib
                .or(previous)
                .context("Review all three limits in Cradle Settings.")?,
        };
        limits.validate()?;
        if previous != Some(limits.engine_mib) {
            anyhow::ensure!(
                book.environments.is_empty()
                    && book.cooling.is_empty()
                    && !self.recovery_required()
                    && !Machine::active(&self.engine)?,
                "Sleep all environments and wait for the engine to stop before changing its memory limit."
            );
        }
        limits.save(root)?;
        Ok(limits)
    }
    pub fn pause_starts(&self) {
        self.recovery_required
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    pub fn recovery_required(&self) -> bool {
        self.recovery_required
            .load(std::sync::atomic::Ordering::SeqCst)
    }
    pub fn new(root: &Path) -> Self {
        let engine = root.join("engine");
        Self {
            recovery_required: Default::default(),
            #[cfg(test)]
            critical: Default::default(),
            book: Mutex::new(Book {
                peaks: Peaks::read(&engine),
                ..Default::default()
            }),
            engine,
        }
    }
    #[cfg(test)]
    pub async fn restore(&self, p: &Project, private: &[String]) {
        self.bind(p, private, &BTreeMap::new()).await;
    }
    pub async fn bind(&self, p: &Project, private: &[String], ids: &BTreeMap<String, String>) {
        let rows = quote_rows(p, private)
            .into_iter()
            .map(|(key, _, _, mut claim, _)| {
                claim.container = if p.compose.is_none() {
                    ids.values().next().cloned()
                } else {
                    ids.get(&key).cloned()
                };
                (key, claim)
            })
            .collect();
        self.book.lock().await.environments.insert(
            p.env(),
            Reservation {
                rows,
                build: Build::None,
            },
        );
    }
    pub async fn build(&self, p: &Project) -> Build {
        self.book
            .lock()
            .await
            .environments
            .get(&p.env())
            .map(|r| r.build.clone())
            .unwrap_or_default()
    }

    pub async fn created(&self, p: &Project, key: &str, id: &str) {
        if let Some(c) = self
            .book
            .lock()
            .await
            .environments
            .get_mut(&p.env())
            .and_then(|r| r.rows.get_mut(key))
        {
            c.container = Some(id.to_owned());
        }
    }
    pub async fn release(&self, p: &Project) -> Vec<String> {
        let mut book = self.book.lock().await;
        book.environments
            .remove(&p.env())
            .into_iter()
            .flat_map(|r| r.rows.into_keys())
            .filter(|k| book.cooling.contains_key(k))
            .collect()
    }
    pub async fn hold(&self, key: &str, id: &str, cost: u64) {
        self.book.lock().await.cooling.insert(
            key.to_owned(),
            Claim {
                private: false,
                baseline: cost,
                fingerprint: hash(key),
                container: Some(id.to_owned()),
            },
        );
    }
    pub async fn unhold(&self, key: &str) {
        self.book.lock().await.cooling.remove(key);
    }
    // Caller holds the runtime lock. Keep new reservations out until the
    // engine and durable grace record have both released this exact provider.
    pub async fn retire_provider(
        &self,
        key: &str,
        remove: impl AsyncFnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<bool> {
        let mut book = self.book.lock().await;
        if book.environments.values().any(|r| r.rows.contains_key(key)) {
            return Ok(false);
        }
        remove().await?;
        book.cooling.remove(key);
        Ok(true)
    }
    async fn measured(&self) -> Option<Claims> {
        if !self.engine.join("docker.sock").exists() {
            return Some(Claims::new());
        }
        let meter = cradle_engine::usage::Meter::new(&self.engine).ok()?;
        let ids = meter
            .inventory()
            .await
            .ok()?
            .into_iter()
            .map(|c| c.id)
            .collect::<Vec<_>>();
        let mut samples = meter.memory(&ids).await.ok()?;
        if samples.len() != ids.len() {
            return None;
        }
        for value in samples.values_mut() {
            *value = value.div_ceil(1048576);
        }
        Some(samples)
    }
    pub async fn remaining(&self) -> Option<u64> {
        let mut book = self.book.lock().await;
        let used = book.used();
        let occupied = book.occupied(&self.engine, &used, self.measured().await?);
        Some(
            Limits::effective(self.engine.parent()?)
                .ok()?
                .workload_mib
                .saturating_sub(occupied),
        )
    }
    pub async fn quote(
        &self,
        p: &Project,
        sleeping: bool,
        reserve: bool,
        private: &[String],
    ) -> Quote {
        self.evaluate(p, sleeping, reserve, private, &[], true)
            .await
    }
    // Keep the cost and placement fields for a missing checkout, but never
    // read dependency manifests from a replacement at the same path.
    pub async fn dashboard(
        &self,
        p: &Project,
        sleeping: bool,
        private: &[String],
        present: bool,
    ) -> Quote {
        self.evaluate(p, sleeping, false, private, &[], present)
            .await
    }
    pub async fn project(
        &self,
        p: &Project,
        sleeping: bool,
        private: &[String],
        idle: &[String],
    ) -> Quote {
        self.evaluate(p, sleeping, false, private, idle, true).await
    }
    async fn evaluate(
        &self,
        p: &Project,
        sleeping: bool,
        reserve: bool,
        private: &[String],
        idle: &[String],
        inspect_cache: bool,
    ) -> Quote {
        let mut book = self.book.lock().await;
        let mut used = book.used();
        let replacing = !reserve && idle.contains(&p.env());
        let measured = self
            .measured()
            .await
            .map(|m| book.occupied(&self.engine, &used, m));
        // Estimate the same transition that a real stop and start performs.
        // Retained providers stay charged during grace, including the one
        // being replaced. The old private instances and slot are released.
        let mut credit = 0;
        for env in idle {
            if let Some(reservation) = book.environments.get(env) {
                for (key, claim) in &reservation.rows {
                    if claim.private && used.remove(key).is_some() {
                        credit += book.peaks.estimate(&claim.fingerprint, claim.baseline);
                    }
                }
            }
        }
        let observed = measured.map(|v| v.saturating_sub(credit));
        let count = book
            .environments
            .keys()
            .filter(|id| !idle.contains(id))
            .count();
        let reuse = !replacing && book.environments.contains_key(&p.env());
        let mut cost = 0;
        let mut reservation = Reservation::default();
        let mut placements = Vec::new();
        for (key, service, scope, claim, build) in quote_rows(p, private) {
            let exists = used.contains_key(&key);
            let estimate = book.peaks.estimate(&claim.fingerprint, claim.baseline);
            let mut amount = if exists { 0 } else { estimate };
            let mut reason = if scope == "worktree" {
                "Private to this checkout"
            } else {
                "Approved compatible provider"
            }
            .to_owned();
            if !exists && estimate > claim.baseline {
                reason.push_str(". Includes recent peak plus 25% margin");
            }
            if build && !exists && matches!(reservation.build, Build::None) {
                reservation.build = if inspect_cache {
                    Build::required(p, &self.engine).await
                } else {
                    Build::Reserved
                };
                if matches!(reservation.build, Build::Cached { .. }) {
                    reason.push_str(
                        ". Verified cached npm dependencies. No temporary build allowance needed.",
                    );
                } else if !book.building() {
                    reason.push_str(". Includes 512 MiB temporary build allowance");
                    amount += BUILD_MIB;
                }
            }
            cost += amount;
            reservation.rows.insert(key, claim);
            placements.push(json!({
                "service":service,"scope":scope,"action":if exists{"reuse"}else if sleeping{"wake"}else{"start"},
                "reason":reason, "additional_mib":amount
            }));
        }
        #[cfg(test)]
        let critical = self.critical.load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        let critical = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.memorystatus_vm_pressure_level"])
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "4");
        let policy = Limits::effective(self.engine.parent().unwrap());
        let limits = policy.as_ref().copied().unwrap_or_default();
        let left = limits
            .workload_mib
            .saturating_sub(observed.unwrap_or(limits.workload_mib));
        let paused = self.recovery_required();
        let blocked = if reuse {
            None
        } else if paused {
            Some("Restart the manager to verify an interrupted startup before starting a new environment.".into())
        } else if policy.is_err() {
            Some("Review the resource limits in Cradle before starting another environment.".into())
        } else if observed.is_none() {
            Some("Could not verify current engine use. Refresh and retry.".into())
        } else {
            let over = observed.unwrap_or(0).saturating_sub(limits.workload_mib);
            limit(count, cost, left, over, critical, limits.environments)
        };
        if reserve && blocked.is_none() && !reuse {
            book.environments.insert(p.env(), reservation);
        }
        // Report the net impact relative to the current environment. Admission
        // above uses the full post-drain cost, including cold build scratch.
        Quote {
            cost: if replacing {
                cost.saturating_sub(credit)
            } else {
                cost
            },
            left: if replacing {
                limits
                    .workload_mib
                    .saturating_sub(measured.unwrap_or(limits.workload_mib))
            } else {
                left
            },
            placements,
            reclaimable: !paused && blocked.is_some() && policy.is_ok() && observed.is_some(),
            blocked,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn engine_limits_accept_old_files_and_enforce_the_reserve() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let legacy = br#"{"environments":2,"workload_mib":4000}"#;
        std::fs::write(root.path().join("limits.json"), legacy)?;
        assert_eq!(
            Limits::read(root.path())?,
            Limits {
                environments: 2,
                workload_mib: 4000,
                engine_mib: 7168,
            }
        );
        for engine_mib in [4096, 7168, 8193, 16384] {
            let limits = Limits {
                environments: 4,
                workload_mib: engine_mib - 2048,
                engine_mib,
            };
            limits.save(root.path())?;
            assert!(
                Limits {
                    workload_mib: limits.workload_mib + 1,
                    ..limits
                }
                .save(root.path())
                .is_err()
            );
            assert_eq!(Limits::read(root.path())?, limits);
        }
        for engine_mib in [0, 4095, 16385, u64::MAX] {
            assert!(
                Limits {
                    engine_mib,
                    workload_mib: 256,
                    ..Limits::default()
                }
                .validate()
                .is_err()
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn pending_starts_and_retained_providers_protect_engine_size() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let a = Admission::new(root.path());
        let change = |engine_mib| LimitsUpdate {
            environments: 4,
            workload_mib: 6144,
            engine_mib,
        };
        let p = crate::preview::testing::project("demo.localhost");
        let first = a.update_limits(change(Some(8192))).await?;
        assert_eq!(a.remaining().await, Some(6144));
        assert!(a.quote(&p, false, true, &[]).await.blocked.is_none());
        // A pending launch has no PID or socket yet. Never allow the desktop
        // to resize under its existing reservation.
        assert!(a.update_limits(change(Some(9216))).await.is_err());
        assert_eq!(a.update_limits(change(None)).await?, first);
        a.release(&p).await;
        a.hold("shared", "container", 128).await;
        assert!(a.update_limits(change(Some(9216))).await.is_err());
        a.unhold("shared").await;
        a.update_limits(change(Some(9216))).await?;
        a.pause_starts();
        assert!(a.update_limits(change(Some(8192))).await.is_err());
        assert_eq!(Limits::read(root.path())?.engine_mib, 9216);
        Ok(())
    }

    #[tokio::test]
    async fn live_vm_rejects_resize_and_fail_closes_on_stale_settings() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let storage = root.path().join("engine");
        std::fs::create_dir(&storage)?;
        let pid = storage.join("lighter.pid");
        std::fs::write(&pid, "1234")?;
        let config = json!({"shares":[],"lan":false,"direct":false,"publish":"localhost",
            "resources":"cooperative","memory_mib":7168});
        std::fs::write(storage.join("config.json"), config.to_string())?;
        let a = Admission::new(root.path());
        let change = |size| LimitsUpdate {
            environments: 2,
            workload_mib: 4096,
            engine_mib: Some(size),
        };
        a.update_limits(change(7168)).await?;
        assert_eq!(a.remaining().await, Some(4096));
        assert!(a.update_limits(change(8192)).await.is_err());
        assert_eq!(Limits::read(root.path())?.engine_mib, 7168);
        // A manual edit cannot create extra capacity in the running engine.
        Limits {
            engine_mib: 8192,
            workload_mib: 6144,
            environments: 4,
        }
        .save(root.path())?;
        assert_eq!(a.remaining().await, None);
        std::fs::remove_file(pid)?;
        assert_eq!(a.remaining().await, Some(6144));
        Ok(())
    }

    #[test]
    fn invalid_limits_do_not_replace_an_approved_policy() {
        let root = tempfile::tempdir().unwrap();
        let policy = Limits {
            environments: 2,
            workload_mib: 1024,
            ..Limits::default()
        };
        policy.save(root.path()).unwrap();
        assert!(
            Limits {
                environments: 17,
                ..policy
            }
            .save(root.path())
            .is_err()
        );
        assert!(
            Limits {
                workload_mib: 7168,
                ..policy
            }
            .save(root.path())
            .is_err()
        );
        assert_eq!(Limits::read(root.path()).unwrap(), policy);
    }
    #[test]
    fn capacity_does_not_evict_running_work() {
        let limit = |n, mb, left, critical| super::limit(n, mb, left, 0, critical, MAX_ACTIVE);
        assert!(limit(1, 896, 512, false).unwrap().contains("384 MiB"));
        assert!(limit(3, 512, 512, false).is_none());
        assert!(limit(4, 1, 1024, false).is_some());
        assert!(limit(0, 1, 1024, true).is_some());
        assert!(
            super::limit(0, 100, 0, 200, false, 4)
                .unwrap()
                .contains("Short by 300")
        );
    }
}

#[cfg(test)]
mod measurement_tests {
    use super::*;
    use crate::preview::testing::{follow_tokio_clock, project};

    #[test]
    fn larger_engines_keep_peaks_above_the_default_workload_limit() {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("engine");
        let mut peaks = Peaks::default();
        peaks.record(&storage, Claims::from([("large".into(), 4800)]));
        assert_eq!(peaks.estimate("large", 256), 6000);
    }

    #[tokio::test(start_paused = true)]
    async fn rolling_peaks_survive_restart_expire_and_ignore_unrelated_containers() {
        follow_tokio_clock();
        let root = tempfile::tempdir().unwrap();
        let a = Admission::new(root.path());
        let p = project("demo.localhost");
        a.bind(&p, &[], &BTreeMap::from([("web".into(), "active".into())]))
            .await;
        {
            let mut b = a.book.lock().await;
            let rows = b.used();
            let measured = Claims::from([("active".into(), 1360), ("unrelated".into(), 300)]);
            assert_eq!(b.occupied(&a.engine, &rows, measured), 2000);
        }
        let restarted = Admission::new(root.path());
        let learned = restarted.quote(&p, false, false, &[]).await;
        assert_eq!(learned.cost, 1700 + BUILD_MIB);
        assert!(
            learned.placements[0]["reason"]
                .as_str()
                .unwrap()
                .contains("recent peak")
        );
        let mut changed = p.clone();
        changed.manifest = "other".into();
        assert_eq!(
            restarted.quote(&changed, false, false, &[]).await.cost,
            1400 + BUILD_MIB
        );
        tokio::time::advance(std::time::Duration::from_secs(86400)).await;
        assert_eq!(
            restarted.quote(&p, false, false, &[]).await.cost,
            1400 + BUILD_MIB
        );
    }

    #[tokio::test]
    async fn interrupted_cleanup_prevents_new_starts_without_draining_peers() {
        let root = tempfile::tempdir().unwrap();
        let a = Admission::new(root.path());
        let live = project("live.localhost");
        a.restore(&live, &[]).await;
        a.pause_starts();
        let mut other = project("other.localhost");
        other.identity = "b".repeat(32);
        let quote = a.quote(&other, false, true, &[]).await;
        assert!(!quote.reclaimable);
        assert!(quote.blocked.unwrap().contains("interrupted startup"));
        assert!(a.quote(&live, false, true, &[]).await.blocked.is_none());
        assert_eq!(a.remaining().await, Some(LIMIT - 1400));
    }

    #[tokio::test]
    async fn pending_build_is_reserved_once_and_released_on_bind() {
        let root = tempfile::tempdir().unwrap();
        let a = Admission::new(root.path());
        let p = project("a.localhost");
        let mut other = project("b.localhost");
        other.identity = "b".repeat(32);
        assert_eq!(a.quote(&p, false, true, &[]).await.cost, 1400 + BUILD_MIB);
        assert_eq!(a.quote(&p, false, true, &[]).await.cost, 0);
        assert_eq!(a.quote(&other, false, true, &[]).await.cost, 1400);
        assert_eq!(a.remaining().await, Some(LIMIT - 2800 - BUILD_MIB));
        a.restore(&p, &[]).await;
        assert_eq!(a.remaining().await, Some(LIMIT - 2800 - BUILD_MIB));
        a.restore(&other, &[]).await;
        assert_eq!(a.remaining().await, Some(LIMIT - 2800));
    }

    #[tokio::test]
    async fn private_restart_charges_build_and_grace_and_rechecks_pressure() {
        let root = tempfile::tempdir().unwrap();
        let a = Admission::new(root.path());
        let mut p = project("demo.localhost");
        let yaml = format!(
            "services:\n  web:\n    build: ./web\n    ports: ['3000:3000']\n    depends_on: [pdf]\n  pdf:\n    image: pdf@sha256:{}\n",
            "a".repeat(64)
        );
        let policy = r#"version=1
project="demo"
compose=["compose.yaml"]
entrypoints=["web"]
[services.pdf]
scope="project"
state="stateless"
estimate_mib=128"#;
        p.compose =
            Some(crate::compose::Recipe::parse(&yaml, Some(policy), "demo", "repo").unwrap());
        let requested = vec!["pdf".to_owned()];
        a.restore(&p, &[]).await;
        let budget = |workload_mib| {
            Limits {
                environments: 1,
                workload_mib,
                ..Limits::default()
            }
            .save(root.path())
            .unwrap()
        };
        budget(1000);
        let impact = a.project(&p, true, &requested, &[p.env()]).await;
        // Old web 256 + retained renderer 128, private renderer 128,
        // replacement web 256 after drain and 512 of temporary overhead.
        assert_eq!((impact.cost, impact.left), (128 + BUILD_MIB, 616));
        assert!(impact.blocked.unwrap().contains("Short by 24 MiB"));
        budget(1024);
        assert!(
            a.project(&p, true, &requested, &[p.env()])
                .await
                .blocked
                .is_none()
        );
        a.critical.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            a.project(&p, true, &requested, &[p.env()])
                .await
                .blocked
                .unwrap()
                .contains("critical")
        );
        assert!(a.quote(&p, false, true, &[]).await.blocked.is_none());
        assert_eq!(a.remaining().await, Some(640));
    }

    #[tokio::test]
    async fn pending_shared_borrower_prevents_expiry_and_does_not_reserve_twice() {
        let root = tempfile::tempdir().unwrap();
        let a = Admission::new(root.path());
        let mut p = project("demo.localhost");
        let yaml = format!(
            "services:\n  web:\n    image: web@sha256:{0}\n    ports: [\"3000:3000\"]\n    depends_on: [pdf]\n  pdf:\n    image: pdf@sha256:{0}\n",
            "b".repeat(64)
        );
        let policy = r#"version=1
project="demo"
compose=["compose.yaml"]
entrypoints=["web"]
[services.pdf]
scope="project"
state="stateless""#;
        p.compose =
            Some(crate::compose::Recipe::parse(&yaml, Some(policy), "demo", "repo").unwrap());
        let key = p.compose.as_ref().unwrap().plan(&p, &[])[0].key.clone();
        a.hold(&key, "provider", 256).await;
        assert_eq!(a.quote(&p, false, true, &[]).await.cost, 256);
        assert_eq!(a.remaining().await, Some(LIMIT - 512));
        assert!(
            !a.retire_provider(&key, async || panic!("pending borrower"))
                .await
                .unwrap()
        );
        a.release(&p).await;
        assert!(a.retire_provider(&key, async || Ok(())).await.unwrap());
        assert_eq!(a.remaining().await, Some(LIMIT));
    }
}
