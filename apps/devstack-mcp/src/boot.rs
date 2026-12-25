//! What a start has said so far, for the person waiting for it. It can hold
//! secrets, so it stays in memory until the next start, is never logged and
//! never reaches an agent's tools. Cradle's app and its start page show it.
use crate::{
    project::Project,
    runtime::diagnostics::{plain, readable},
};
use cradle_engine::docker::{Output, output};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::Duration,
};
use tokio::time::{Instant, timeout};

/// Lines kept from image builds, downloads and Cradle's own steps.
const KEPT: usize = 1000;
/// Lines shown at once, across every service.
const SHOWN: usize = 500;

fn nanos() -> i128 {
    time::OffsetDateTime::now_utc().unix_timestamp_nanos()
}

#[derive(Default)]
struct Log {
    since: i128,
    lines: VecDeque<Output>,
    /// Services whose output this project may show, by placement.
    sources: BTreeMap<String, String>,
    /// Counts starts, so a slow reading cannot land in a later one.
    turn: u64,
}

#[derive(Default)]
pub struct Boot {
    pub engine: OnceLock<PathBuf>,
    log: Mutex<Log>,
    /// Several open tabs share one reading of the containers.
    reading: tokio::sync::Mutex<Option<(Instant, u64, Vec<Output>)>>,
}

impl Boot {
    pub fn clear(&self) {
        let mut log = self.log.lock().unwrap();
        *log = Log {
            turn: log.turn + 1,
            ..Log::default()
        };
    }
    pub fn begin(&self, p: &Project, private: &[String]) {
        self.clear();
        let mut log = self.log.lock().unwrap();
        log.since = nanos();
        log.sources = p
            .compose
            .steps(p, private)
            .into_iter()
            .filter(|row| readable(p, row))
            .map(|row| (row.key, row.service))
            .collect();
    }
    pub fn say(&self, service: &str, text: &str) {
        let text = plain(text);
        if text.is_empty() {
            return;
        }
        let mut log = self.log.lock().unwrap();
        if log.lines.len() == KEPT {
            log.lines.pop_front();
        }
        log.lines.push_back(Output {
            at: nanos(),
            service: service.to_owned(),
            text,
        });
    }
    /// Keep what the containers said before a failed start removes them.
    pub async fn close(&self) {
        let turn = self.log.lock().unwrap().turn;
        let said = self.containers(Duration::ZERO).await;
        let mut log = self.log.lock().unwrap();
        if log.turn == turn && !log.sources.is_empty() {
            log.sources.clear();
            log.lines.extend(said);
            log.lines.make_contiguous().sort_by_key(|line| line.at);
        }
    }
    async fn containers(&self, fresh: Duration) -> Vec<Output> {
        let (turn, since, sources) = {
            let log = self.log.lock().unwrap();
            (log.turn, log.since, log.sources.clone())
        };
        let Some(engine) = self.engine.get().filter(|_| !sources.is_empty()) else {
            return Vec::new();
        };
        let mut reading = self.reading.lock().await;
        if let Some((at, of, lines)) = reading.as_ref()
            && *of == turn
            && at.elapsed() < fresh
        {
            return lines.clone();
        }
        // The engine may not be running yet, or may be busy with a build.
        let mut lines = timeout(Duration::from_secs(3), output(engine, &sources, since))
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        for line in &mut lines {
            line.text = plain(&line.text);
        }
        lines.retain(|line| !line.text.is_empty());
        *reading = Some((Instant::now(), turn, lines.clone()));
        lines
    }
    /// Pairs of a service and a line, oldest first. Cradle's steps have no service.
    pub async fn lines(&self) -> Vec<Value> {
        let said = self.containers(Duration::from_millis(700)).await;
        let mut lines: Vec<_> = {
            let log = self.log.lock().unwrap();
            // A failure can take the containers' output over during the reading.
            let live = !log.sources.is_empty();
            let kept = log.lines.iter().cloned();
            kept.chain(said.into_iter().filter(|_| live)).collect()
        };
        lines.sort_by_key(|line| line.at);
        lines.drain(..lines.len().saturating_sub(SHOWN));
        lines
            .into_iter()
            .map(|line| json!([line.service, line.text]))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_new_start_forgets_the_last_one_and_the_log_stays_bounded() {
        let boot = Boot::default();
        boot.say("web", "\u{1b}[31mfirst\u{1b}[0m");
        boot.say("web", "\n");
        assert_eq!(boot.lines().await, [json!(["web", "first"])]);
        boot.clear();
        assert!(boot.lines().await.is_empty());
        for n in 0..KEPT + 10 {
            boot.say("", &n.to_string());
        }
        let lines = boot.lines().await;
        assert_eq!(lines.len(), SHOWN);
        assert_eq!(lines[SHOWN - 1], json!(["", (KEPT + 9).to_string()]));
        assert_eq!(boot.log.lock().unwrap().lines.len(), KEPT);
    }
}
