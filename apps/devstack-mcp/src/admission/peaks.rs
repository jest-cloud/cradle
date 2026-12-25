//! Only hashes of compatible placements and hourly maximum working sets
//! survive restart. Purge old hours even if the Mac slept through them.
use super::Claims;
use crate::{preview::now, project::atomic};
use std::{collections::BTreeMap, path::Path};

const HOURS: i64 = 24;
const MAX_KEYS: usize = 2048;
#[derive(Default, serde::Deserialize, serde::Serialize)]
pub(super) struct Peaks(BTreeMap<String, BTreeMap<i64, Hour>>);

/// The most a service used within an hour, and what it used last.
#[derive(Clone, Copy, Default, serde::Deserialize, serde::Serialize)]
struct Hour(u64, u64);

impl Peaks {
    pub(super) fn read(engine: &Path) -> Self {
        std::fs::read(engine.parent().unwrap().join("working-sets.json"))
            .ok()
            .and_then(|v| serde_json::from_slice(&v).ok())
            .unwrap_or_default()
    }
    /// A service that is still starting can raise its peak. What it uses then
    /// says nothing about where it settles.
    pub(super) fn record(&mut self, engine: &Path, settled: Claims, starting: Claims) {
        let hour = now().div_euclid(3600);
        let mut changed = false;
        self.0.retain(|_, buckets| {
            let len = buckets.len();
            buckets.retain(|h, _| (hour - HOURS < *h) && *h <= hour);
            changed |= buckets.len() != len;
            !buckets.is_empty()
        });
        let samples = settled.into_iter().map(|s| (s, true));
        for ((hash, mib), settled) in samples.chain(starting.into_iter().map(|s| (s, false))) {
            let Hour(peak, last) = self.0.entry(hash).or_default().entry(hour).or_default();
            // Small steps don't matter to an estimate. Don't write each one.
            if *peak < mib || settled && (*last == 0 || last.abs_diff(mib) > 32) {
                *peak = (*peak).max(mib);
                if settled {
                    *last = mib;
                }
                changed = true;
            }
        }
        while self.0.len() > MAX_KEYS {
            let oldest = self
                .0
                .iter()
                .min_by_key(|(_, b)| b.keys().next_back())
                .unwrap()
                .0
                .clone();
            self.0.remove(&oldest);
        }
        if changed
            && atomic(
                &engine.parent().unwrap().join("working-sets.json"),
                &serde_json::to_vec(self).unwrap(),
            )
            .is_err()
        {
            eprintln!("Unable to save recent memory peaks. Keeping measurements in this manager.");
        }
    }
    /// What a service settles at, or its configured estimate until Cradle has
    /// measured it. Compiling its code or loading its files can take far more
    /// for a moment, which `burst` covers.
    pub(super) fn estimate(&self, hash: &str, cold: u64) -> u64 {
        self.last(hash).unwrap_or(cold)
    }
    pub(super) fn measured(&self, hash: &str) -> bool {
        self.last(hash).is_some()
    }
    /// How much further its recent peak went.
    pub(super) fn burst(&self, hash: &str, cold: u64) -> u64 {
        let peak = self.recent(hash).map(|h| h.0).max().unwrap_or_default();
        peak.saturating_sub(self.estimate(hash, cold))
    }
    fn last(&self, hash: &str) -> Option<u64> {
        self.recent(hash).map(|h| h.1).filter(|v| *v > 0).last()
    }
    fn recent(&self, hash: &str) -> impl Iterator<Item = &Hour> {
        let hour = now().div_euclid(3600);
        self.0
            .get(hash)
            .into_iter()
            .flat_map(move |b| b.range(hour - HOURS + 1..=hour).map(|(_, v)| v))
    }
}
