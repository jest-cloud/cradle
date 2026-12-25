//! Only hashes of compatible placements and hourly maximum working sets
//! survive restart. Purge old hours even if the Mac slept through them.
use super::{Claims, MAX_WORKLOAD_MIB};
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
    pub(super) fn record(&mut self, engine: &Path, samples: Claims) {
        let hour = now().div_euclid(3600);
        let mut changed = false;
        self.0.retain(|_, buckets| {
            let len = buckets.len();
            buckets.retain(|h, _| (hour - HOURS < *h) && *h <= hour);
            changed |= buckets.len() != len;
            !buckets.is_empty()
        });
        for (hash, mib) in samples {
            let Hour(peak, last) = self.0.entry(hash).or_default().entry(hour).or_default();
            // Small steps don't matter to an estimate. Don't write each one.
            if *peak < mib || last.abs_diff(mib) > 32 {
                (*peak, *last) = ((*peak).max(mib), mib);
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
    /// What a service settles at. Compiling its code or loading its files can
    /// take far more for a moment, which `burst` covers.
    pub(super) fn estimate(&self, hash: &str, cold: u64) -> u64 {
        let last = self.recent(hash).last().map_or(0, |h| h.1);
        padded(last).max(cold)
    }
    /// How much further its recent peak went. Services rarely peak together,
    /// so allow for the largest burst among them instead of adding them up.
    pub(super) fn burst(&self, hash: &str, cold: u64) -> u64 {
        let peak = self.recent(hash).map(|h| h.0).max().unwrap_or_default();
        padded(peak).saturating_sub(self.estimate(hash, cold))
    }
    fn recent(&self, hash: &str) -> impl Iterator<Item = &Hour> {
        let hour = now().div_euclid(3600);
        self.0
            .get(hash)
            .into_iter()
            .flat_map(move |b| b.range(hour - HOURS + 1..=hour).map(|(_, v)| v))
    }
}

/// Leave room for changes that periodic samples can miss.
fn padded(mib: u64) -> u64 {
    mib.saturating_add(mib.div_ceil(4))
        .min(MAX_WORKLOAD_MIB + 1)
}
