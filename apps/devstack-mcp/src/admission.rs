//! Serialize reservations independently of slow VM launches. Names in the
//! cost map identify placements, so pending shared services count only once.
mod peaks;
use crate::project::{Project, hash};
use anyhow::Context;
use cradle_engine::machine::{
    DEFAULT_MANAGED_CPUS, DEFAULT_MANAGED_MIB, MAX_MANAGED_MIB, MIN_MANAGED_MIB, Machine,
    default_managed_cpus, max_managed_cpus,
};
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
    #[serde(
        default = "default_managed_cpus",
        skip_serializing_if = "uses_default_cpus"
    )]
    pub engine_cpus: u64,
}
// Older readers infer five CPUs when this field is omitted. Keep smaller counts explicit.
fn uses_default_cpus(cpus: &u64) -> bool {
    *cpus == DEFAULT_MANAGED_CPUS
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_cpus: Option<u64>,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            environments: MAX_ACTIVE,
            workload_mib: LIMIT,
            engine_mib: DEFAULT_MANAGED_MIB,
            engine_cpus: default_managed_cpus(),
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
            anyhow::ensure!(
                Machine::configured_cpus(&storage)? == limits.engine_cpus,
                "The running engine's CPU count differs from the saved settings."
            );
        }
        Ok(limits)
    }
    fn validate(self) -> anyhow::Result<()> {
        anyhow::ensure!(
            (MIN_MANAGED_MIB..=MAX_MANAGED_MIB).contains(&self.engine_mib),
            "Choose an engine memory limit of {MIN_MANAGED_MIB}–{MAX_MANAGED_MIB} MiB."
        );
        let maximum_cpus = max_managed_cpus();
        anyhow::ensure!(
            (1..=maximum_cpus).contains(&self.engine_cpus),
            "Choose 1–{maximum_cpus} CPUs for the engine."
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
    building: bool,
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
fn quote_rows(p: &Project, private: &[String]) -> Vec<(String, String, String, Claim, bool)> {
    p.compose
        .plan(p, private)
        .into_iter()
        .map(|row| {
            let (key, scope, mb) = (row.key, row.scope, row.cost);
            let service = format!("{}.{}", p.name, row.service);
            let fingerprint = if scope == "worktree" {
                p.compose.build_identity(&row.service)
            } else {
                hash(&key)
            };
            let build = p.compose.builds_locally(&row.service);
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
        self.environments.values().any(|r| r.building)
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
        let burst = used
            .values()
            .map(|c| self.peaks.burst(&c.fingerprint, c.baseline))
            .max()
            .unwrap_or_default();
        workload
            + burst
            + measured.values().sum::<u64>()
            + if self.building() { BUILD_MIB } else { 0 }
    }
}
impl Admission {
    pub async fn update_limits(&self, change: LimitsUpdate) -> anyhow::Result<Limits> {
        // Hold the same lock as the start reservation. From reservation until
        // shutdown, either the book or the VM's own files protect its size.
        let book = self.book.lock().await;
        let root = self.engine.parent().unwrap();
        let previous = Limits::read(root).ok();
        let limits = Limits {
            environments: change.environments,
            workload_mib: change.workload_mib,
            engine_mib: change
                .engine_mib
                .or(previous.map(|p| p.engine_mib))
                .context("Review all limits in Cradle Settings.")?,
            engine_cpus: change
                .engine_cpus
                .or(previous.map(|p| p.engine_cpus))
                .unwrap_or_else(default_managed_cpus),
        };
        limits.validate()?;
        if previous.is_none_or(|p| {
            p.engine_mib != limits.engine_mib || p.engine_cpus != limits.engine_cpus
        }) {
            anyhow::ensure!(
                book.environments.is_empty()
                    && book.cooling.is_empty()
                    && !self.recovery_required()
                    && !Machine::active(&self.engine)?,
                "Sleep all environments and wait for the engine to stop before changing its memory limit or CPU count."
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
                claim.container = ids.get(&key).cloned();
                (key, claim)
            })
            .collect();
        self.book.lock().await.environments.insert(
            p.env(),
            Reservation {
                rows,
                building: false,
            },
        );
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
        // Another project that goes to sleep can remove a container, or stop
        // the engine, between two readings.
        for _ in 0..8 {
            if let Some(samples) = self.measure().await {
                return Some(samples);
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        self.measure().await
    }
    async fn measure(&self) -> Option<Claims> {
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
    // A dashboard refresh may omit slow measurements. It must never queue
    // retries for each row behind a lock also needed by actual launches.
    pub async fn dashboard_sample(&self) -> Option<Claims> {
        tokio::time::timeout(std::time::Duration::from_secs(3), self.measure())
            .await
            .ok()
            .flatten()
    }
    pub async fn remaining(&self) -> Option<u64> {
        let sample = self.dashboard_sample().await?;
        let mut book = self.book.try_lock().ok()?;
        let used = book.used();
        let occupied = book.occupied(&self.engine, &used, sample);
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
        self.evaluate(p, sleeping, reserve, private, &[], None)
            .await
    }
    pub async fn project(
        &self,
        p: &Project,
        sleeping: bool,
        private: &[String],
        idle: &[String],
    ) -> Quote {
        self.evaluate(p, sleeping, false, private, idle, None).await
    }
    pub async fn dashboard_quote(
        &self,
        p: &Project,
        sleeping: bool,
        private: &[String],
        sample: &Option<Claims>,
    ) -> Quote {
        self.evaluate(p, sleeping, false, private, &[], Some(sample))
            .await
    }
    async fn evaluate(
        &self,
        p: &Project,
        sleeping: bool,
        reserve: bool,
        private: &[String],
        idle: &[String],
        dashboard: Option<&Option<Claims>>,
    ) -> Quote {
        let mut book = self.book.lock().await;
        let mut used = book.used();
        let replacing = !reserve && idle.contains(&p.env());
        let measured = match dashboard {
            Some(sample) if !reserve => sample.clone(),
            _ => self.measured().await,
        }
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
        let mut burst = (0, 0);
        for (key, service, scope, claim, build) in quote_rows(p, private) {
            let exists = used.contains_key(&key);
            let borrowed = service
                .split_once('.')
                .is_some_and(|(_, name)| p.compose.existing(name));
            let estimate = book.peaks.estimate(&claim.fingerprint, claim.baseline);
            let mut amount = if exists { 0 } else { estimate };
            let mut reason = if borrowed {
                "Requires the existing provider. Cradle cannot create a replacement"
            } else if scope == "worktree" {
                "Private to this checkout"
            } else {
                "Approved compatible provider"
            }
            .to_owned();
            if !exists && estimate > claim.baseline {
                reason.push_str(". Based on recent use plus 25% margin");
            }
            if !exists {
                let extra = book.peaks.burst(&claim.fingerprint, claim.baseline);
                burst = burst.max((extra, placements.len()));
            }
            if build && !exists && !reservation.building {
                reservation.building = true;
                if !book.building() {
                    reason.push_str(". Includes 512 MiB temporary build allowance");
                    amount += BUILD_MIB;
                }
            }
            cost += amount;
            reservation.rows.insert(key, claim);
            placements.push(json!({
                "service":service,"scope":scope,"action":if exists{"reuse"}else if sleeping || borrowed{"wake"}else{"start"},
                "reason":reason, "additional_mib":amount
            }));
        }
        if let (extra @ 1.., index) = burst {
            cost += extra;
            let row = &mut placements[index];
            row["additional_mib"] = json!(row["additional_mib"].as_u64().unwrap_or(0) + extra);
            let reason = row["reason"].as_str().unwrap_or_default();
            row["reason"] = json!(format!("{reason}. Includes room for its recent peak"));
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
        let fresh = Limits::read(root.path())?;
        fresh.validate()?;
        assert_eq!(fresh.engine_cpus, max_managed_cpus().min(5));
        let legacy = br#"{"environments":2,"workload_mib":4000}"#;
        std::fs::write(root.path().join("limits.json"), legacy)?;
        assert_eq!(
            Limits::read(root.path())?,
            Limits {
                environments: 2,
                workload_mib: 4000,
                engine_mib: 7168,
                engine_cpus: default_managed_cpus(),
            }
        );
        for engine_mib in [4096, 7168, 8193, 16384] {
            let limits = Limits {
                environments: 4,
                workload_mib: engine_mib - 2048,
                engine_mib,
                engine_cpus: default_managed_cpus(),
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
            engine_cpus: None,
        };
        for cpus in [0, max_managed_cpus() + 1] {
            assert!(
                a.update_limits(LimitsUpdate {
                    engine_cpus: Some(cpus),
                    ..change(Some(8192))
                })
                .await
                .is_err()
            );
        }
        a.update_limits(LimitsUpdate {
            engine_cpus: Some(2),
            ..change(Some(8192))
        })
        .await?;
        let p = crate::preview::testing::project("demo.localhost");
        let first = a.update_limits(change(Some(8192))).await?;
        assert_eq!(a.remaining().await, Some(6144));
        assert!(a.quote(&p, false, true, &[]).await.blocked.is_none());
        // A pending launch has no PID or socket yet. Never allow the desktop
        // to resize under its existing reservation.
        assert!(a.update_limits(change(Some(9216))).await.is_err());
        assert_eq!(first.engine_cpus, 2);
        assert!(
            a.update_limits(LimitsUpdate {
                engine_cpus: Some(1),
                ..change(None)
            })
            .await
            .is_err()
        );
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
        let pid = storage.join("dmx.sock");
        std::fs::write(&pid, "1234")?;
        let config = json!({"shares":[],"idle_timeout":1200,"disk_size":"64G","memory":"7168M","cpus":default_managed_cpus()});
        std::fs::write(storage.join("config.json"), config.to_string())?;
        let a = Admission::new(root.path());
        let change = |size| LimitsUpdate {
            environments: 2,
            workload_mib: 4096,
            engine_mib: Some(size),
            engine_cpus: None,
        };
        a.update_limits(change(7168)).await?;
        assert!(
            a.update_limits(LimitsUpdate {
                engine_cpus: Some(1),
                ..change(7168)
            })
            .await
            .is_err()
        );
        assert_eq!(a.remaining().await, Some(4096));
        assert!(a.update_limits(change(8192)).await.is_err());
        assert_eq!(Limits::read(root.path())?.engine_mib, 7168);
        // A manual edit cannot create extra capacity in the running engine.
        Limits {
            engine_mib: 8192,
            engine_cpus: default_managed_cpus(),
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

    #[test]
    fn a_brief_peak_is_a_burst_and_not_the_settled_use() {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("engine");
        let mut peaks = Peaks::default();
        for mib in [80, 2400, 160] {
            peaks.record(&storage, Claims::from([("compiles".into(), mib)]));
        }
        let peaks = Peaks::read(&storage);
        assert_eq!(peaks.estimate("compiles", 100), 200);
        assert_eq!(peaks.burst("compiles", 100), 2800);
        assert_eq!(peaks.burst("unknown", 100), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn rolling_peaks_survive_restart_expire_and_ignore_unrelated_containers() {
        follow_tokio_clock();
        let root = tempfile::tempdir().unwrap();
        let a = Admission::new(root.path());
        let p = project("demo.localhost");
        a.bind(
            &p,
            &[],
            &BTreeMap::from([(format!("{}-web", p.env()), "active".into())]),
        )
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
                .contains("recent use")
        );
        let mut changed = p.clone();
        changed.compose = crate::compose::Recipe::sample("other");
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
        p.compose = crate::compose::Recipe::parse(&yaml, Some(policy), "demo", "repo").unwrap();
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
        p.compose = crate::compose::Recipe::parse(&yaml, Some(policy), "demo", "repo").unwrap();
        let key = p.compose.plan(&p, &[])[0].key.clone();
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
