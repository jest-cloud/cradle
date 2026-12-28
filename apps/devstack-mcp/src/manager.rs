use crate::{
    journal::Journal,
    preview::{Route, now},
    project::{Project, id, registered, resolve, unsupported},
    rpc::failure,
    runtime::{Binding, Pending, Pool, StartJournal, Worker},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{Arc, atomic::Ordering::SeqCst},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::{
    sync::{Mutex, MutexGuard},
    time::Duration,
};
mod adding;
mod cancellation;
mod checks;
mod containers;
mod desktop;
mod enrollment;
mod families;
mod moving;
mod preferences;
use preferences::Preferences;
mod reclamation;
#[cfg(test)]
mod renewal;
pub(crate) mod retention;
mod retirement;
mod shutdown;
mod storage;
use shutdown::PAUSED;

type Map<T> = BTreeMap<String, T>;
// Reading a large repository runs Git and stats thousands of files. Leave
// the async workers available to forward HTTPS and serve manager requests.
async fn verify_checkout(project: &Project) -> bool {
    let project = project.clone();
    tokio::task::spawn_blocking(move || project.verify())
        .await
        .is_ok_and(|result| result.is_ok())
}

fn ok(d: Value) -> Value {
    json!({"ok":true,"data":d})
}
fn iso(t: i64) -> String {
    OffsetDateTime::from_unix_timestamp(t)
        .unwrap()
        .format(&Rfc3339)
        .unwrap()
}
fn https_unavailable() -> Value {
    failure(
        "HTTPS_UNAVAILABLE",
        "The current URL failed verification.",
        "Choose Repair project in the project menu on Worktrees, then try again.",
    )
}
fn fail(code: &str, text: &str) -> Value {
    failure(
        code,
        text,
        "Inspect the selected worktree and check Cradle → Projects.",
    )
}
#[derive(Clone, Serialize, Deserialize)]
struct Lease {
    owner: String,
    end: i64,
}
#[derive(Clone)]
struct Plan {
    revision: String,
    private: Vec<String>,
    owner: String,
    end: i64,
    key: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct Job {
    owner: String,
    end: i64,
    value: Value,
    // Private journal evidence, never included in MCP responses. Older
    // managers recorded no worker identity, so absence requires review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    check: Option<checks::Check>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Receipt {
    args: Value,
    reply: Value,
    end: i64,
}
#[derive(Clone, Serialize, Deserialize)]
struct State {
    state: String,
    pinned: bool,
    // Recovery can set the manual pin independently of a desktop timer.
    #[serde(default)]
    pin_until: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    first_failure: Option<String>,
    // Can hold secrets. Never saved, and only the app shows it.
    #[serde(skip)]
    output: Vec<String>,
    #[serde(skip)]
    inputs: desktop::Inputs,
    private: Vec<String>,
    activity: i64,
    binding: Option<Binding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<Pending>,
    review: i64,
    leases: Map<Lease>,
    #[serde(skip)]
    plans: Map<Plan>,
    jobs: Map<Job>,
    replays: Map<Receipt>,
    events: VecDeque<String>,
    current: Option<String>,
    snapshot: String,
    sync_error: bool,
    /// The checkout whose images still have to be built, while older ones run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    outdated: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retiring: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    retention: Option<retention::Retention>,
}
impl State {
    fn new() -> Self {
        Self {
            state: "stopped".into(),
            private: Vec::new(),
            pinned: false,
            pin_until: 0,
            first_failure: None,
            output: Vec::new(),
            inputs: Default::default(),
            activity: now(),
            binding: None,
            pending: None,
            review: 0,
            leases: Map::new(),
            plans: Map::new(),
            jobs: Map::new(),
            replays: Map::new(),
            events: VecDeque::new(),
            current: None,
            snapshot: String::new(),
            sync_error: false,
            outdated: None,
            retiring: None,
            retention: None,
        }
    }
    fn reconcile(&mut self) {
        self.prune();
        if let Some(key) = self.current.clone() {
            if self
                .jobs
                .get(&key)
                .is_some_and(|job| job.value["kind"] == "check")
            {
                self.interrupt_check(&key);
            } else {
                self.finish(
                    false,
                    "Manager interrupted the job. Inspect status before retrying.",
                );
                self.pinned |= self.binding.is_some();
            }
        }
        if self.binding.is_some() {
            if self.state != "ready" {
                self.pinned = true;
            }
            self.state = "ready".into();
        } else if self.current.is_none()
            && matches!(
                self.state.as_str(),
                "starting" | "waking" | "stopping" | "ready"
            )
        {
            self.leases.clear();
            self.state = "sleeping".into();
            self.event("Startup interrupted before a live binding was recorded.");
        }
    }
    fn event(&mut self, summary: &str) {
        if self.events.len() == 200 {
            self.events.pop_front();
        }
        self.events.push_back(format!("{} {summary}", iso(now())));
    }
    fn prune(&mut self) {
        self.leases.retain(|_, l| l.end > now());
        self.plans.retain(|_, l| l.end > now());
        self.jobs.retain(|key, j| {
            j.end > now() || j.value["state"] == "running" || self.current.as_ref() == Some(key)
        });
        self.replays.retain(|_, r| r.end > now());
    }
    fn pinned(&self) -> bool {
        self.pinned || self.pin_until > now()
    }
    fn set_pin(&mut self, minutes: Option<u64>) -> bool {
        match minutes {
            Some(n @ (30 | 60 | 240)) if self.state == "ready" && !self.pinned => {
                self.pin_until = now() + (n * 60) as i64;
            }
            None => {
                self.pinned = true;
                self.pin_until = 0;
            }
            _ => return false,
        }
        true
    }
    fn held(&self) -> bool {
        self.pinned() || self.review > now() || !self.leases.is_empty() || self.current.is_some()
    }
    fn start_review(&mut self) {
        self.review = now() + 1800;
    }
    fn idle(&self, quiet_seconds: i64, requests: usize) -> bool {
        self.state == "ready" && quiet_seconds >= 900 && !self.held() && requests == 0
    }
    fn job(&mut self, who: &str, kind: &str) -> String {
        let key = id("job");
        self.jobs.insert(
            key.clone(),
            Job {
                owner: who.to_string(),
                check: None,
                end: now() + 86400,
                value: json!({"job_id":key,"kind":kind,"state":"running","summary":"In progress"}),
            },
        );
        self.current = Some(key.clone());
        key
    }
    fn finish(&mut self, success: bool, summary: &str) {
        // Each checkout runs a single operation. Concurrent callers can join
        // one cold start and each sees only their own job and lease.
        self.current = None;
        for j in self
            .jobs
            .values_mut()
            .filter(|j| j.value["kind"] == "start" && j.value["state"] == "running")
        {
            j.value["state"] = json!(if success { "passed" } else { "failed" });
            j.value["summary"] = json!(summary);
        }
        self.event(summary)
    }
}
struct Entry {
    shutdown: shutdown::Gate,
    peers: std::sync::Weak<Mutex<Map<Arc<Entry>>>>,
    journal: Arc<Journal>,
    route: Arc<Route>,
    pool: Arc<Pool>,
    state: Mutex<State>,
    worker: Mutex<Option<Worker>>,
    root: PathBuf,
    listener: Mutex<bool>,
}
impl StartJournal for Entry {
    async fn cancelled(&self) -> bool {
        self.state.lock().await.state == "stopping"
    }

    fn say(&self, service: &str, text: &str) {
        self.route.boot.say(service, text);
    }

    async fn begin_rollback(&self, error: &anyhow::Error) -> Option<Pending> {
        // The rollback removes the containers and what they printed.
        self.route.boot.close().await;
        let mut s = self.state.lock().await;
        if s.state == "stopping" {
            return s.pending.clone();
        }
        // A failure already claimed rollback. Close the cancellation and
        // join windows before touching any resources.
        s.state = "stopping".into();
        // Cleanup can queue behind another build. Stop refreshing the browser
        // as soon as the launch fails, without exposing raw service output.
        let message = start_failure(&format!("{error:#}"));
        self.route.refuse(message);
        s.event(message);
        None
    }

    async fn pending(&self, pending: &Pending) -> Result<()> {
        let mut s = self.state.lock().await;
        // Keep recording replies from a create already in flight. The
        // resource must enter the journal and graph before unwinding it.
        ensure!(
            s.binding.is_none() && matches!(s.state.as_str(), "starting" | "waking" | "stopping")
        );
        s.pending = Some(pending.clone());
        self.save(&mut s)?;
        if let Some((key, id)) = pending.created() {
            self.pool.admission.created(&self.route.p, key, id).await;
        }
        Ok(())
    }

    async fn bind(&self, binding: Binding) -> Result<()> {
        let mut s = self.state.lock().await;
        // The desktop request and final commit are mutually exclusive.
        ensure!(
            matches!(s.state.as_str(), "starting" | "waking"),
            "Start cancelled"
        );
        if let Some(pending) = &s.pending {
            pending.verify_binding(&binding)?;
        }
        let pending = s.pending.take();
        s.binding = Some(binding);
        if let Err(err) = self.save(&mut s) {
            s.binding = None;
            s.pending = pending;
            return Err(err);
        }
        Ok(())
    }
}
impl Entry {
    fn new(project: Project, hub: &Hub, state: State) -> Arc<Self> {
        let route = Route::new(project);
        route.activity.store(state.activity, SeqCst);
        let _ = route.boot.engine.set(hub.root.join("engine"));
        route.missing.store(!route.p.present(), SeqCst);
        route.closed.store(state.retiring.is_some(), SeqCst);
        Arc::new(Self {
            shutdown: hub.shutdown.clone(),
            peers: Arc::downgrade(&hub.entries),
            journal: hub.journal.clone(),
            route,
            pool: hub.pool.clone(),
            state: Mutex::new(state),
            worker: Mutex::new(None),
            listener: Mutex::new(false),
            root: hub.root.clone(),
        })
    }
    fn save(&self, s: &mut State) -> Result<()> {
        s.activity = self.route.activity.load(SeqCst);
        self.journal.put(&self.route.p.env(), &(&self.route.p, &*s))
    }
    fn record(&self, s: &mut State) {
        if self.save(s).is_err() {
            s.pinned = true;
            s.sync_error = true;
            s.event("Cannot persist state. Check free space and review this stack.");
        }
    }
    async fn attach(&self, worker: Worker) {
        self.route.port.store(worker.port, SeqCst);
        *self.worker.lock().await = Some(worker);
    }
    async fn monitor(self: Arc<Self>) {
        let mut renewal = tokio::time::interval(Duration::from_secs(6 * 3600));
        renewal.tick().await;
        let mut ticker = tokio::time::interval(Duration::from_secs(5));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut edits = tokio::time::interval(Duration::from_secs(1));
        edits.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mounted = self.route.p.mounts_code();
        loop {
            tokio::select! {
                // Someone who used the app in the last two minutes is probably
                // editing it. Otherwise the slower check below is enough.
                _=edits.tick(), if mounted && now()-self.route.activity.load(SeqCst)<120=>{
                    let busy={let s=self.state.lock().await;s.state!="ready"||s.current.is_some()||s.sync_error};
                    if !busy && !self.route.closed.load(SeqCst) {
                        let _=self.sync().await;
                        // A slow scan must not queue another one immediately.
                        edits.reset();
                    }
                }
                _=renewal.tick()=>{
                    if self.route.closed.load(SeqCst) {return}
                    if *self.listener.lock().await && self.route.listen(&self.root).await.is_err() {
                        self.state.lock().await.event("HTTPS renewal failed. Use Repair project in Worktrees.");
                    }
                }
                _=ticker.tick()=>{
                    let mut s=self.state.lock().await;s.prune();
                    if self.route.closed.load(SeqCst){return}
                    // Dormant routes validate identity on every wake. Avoid a
                    // separate Git process per sleeping worktree every tick.
                    if s.state!="sleeping" || s.binding.is_some() {
                        self.route.missing.store(!self.route.p.present(),SeqCst);
                    }
                    if s.interrupted().is_some(){
                        drop(s);
                        self.reconcile_check().await;
                        continue
                    }
                    if s.activity!=self.route.activity.load(SeqCst){self.record(&mut s);}
                    if s.state!="ready"||s.current.is_some(){continue}
                    if self.claim_idle(&mut s){
                        drop(s);let _=self.sleep().await;
                    }else{
                        drop(s);
                        let result = self.sync().await;
                        edits.reset();
                        if result.is_err() {
                            let mut s = self.state.lock().await;
                            if self.route.closed.load(SeqCst) {
                                return;
                            }
                            if !s.sync_error {
                                s.event("Source sync paused. Review the app and its lockfile in Projects.");
                                s.sync_error = true;
                            }
                        }
                    }
                }
                _=self.route.wake.notified()=>{
                    let Ok(gate)=self.shutdown.try_read() else {self.route.refuse(PAUSED);continue};
                    if *gate {return}
                    let s=self.state.lock().await;
                    if self.route.closed.load(SeqCst) {return}
                    match s.state.as_str(){
                        "sleeping" if s.current.is_some()=>continue,
                        "sleeping"=>self.route.boot.clear(),
                        "stopping" if s.current.as_ref().and_then(|id| s.jobs.get(id)).is_some_and(|j| j.value["kind"] == "start") => {
                            self.route.refuse_again("The start was cancelled."); continue
                        }
                        // sleep() repeats this request once the stop is done.
                        "stopping"|"waking"|"starting"=>continue,
                        "ready"=>{self.route.waking.store(false, SeqCst);continue}
                        "stopped"=>{self.route.refuse("Choose Start for this worktree in Cradle.");continue}
                        _=>{self.route.refuse_again("It did not start or stop cleanly. Check it in Cradle.");continue}
                    }
                    self.wake(s,"browser").await;
                }
            }
        }
    }
    /// Start a sleeping environment again with the settings it had.
    async fn wake(self: &Arc<Self>, mut s: MutexGuard<'_, State>, who: &str) {
        let Ok(src) = self.route.p.sources() else {
            self.route
                .refuse("Its checkout changed or cannot be read. Check it in Cradle.");
            return;
        };
        let Ok(private) = Preferences::read(&self.root, &self.route.p)
            .and_then(|prefs| prefs.effective(&self.route.p, &s.private))
        else {
            self.route.refuse("Check project service settings.");
            return;
        };
        let quote = self.quote(true, true, &private).await;
        if let Some(reason) = quote.blocked {
            s.event(&reason);
            self.route.refuse(&reason);
            return;
        }
        if let Some(note) = quote.short {
            s.event(&note);
        }
        s.private = private;
        s.state = "waking".into();
        s.snapshot = src.key();
        s.job(who, "start");
        if self.save(&mut s).is_err() {
            self.pool.release(&self.route.p).await;
            s.finish(false, "Journal unavailable");
            s.state = "sleeping".into();
            self.route.refuse("Cradle could not save its state.");
            return;
        }
        drop(s);
        self.clone().begin(src.key());
    }
    async fn sync(&self) -> Result<()> {
        let p = &self.route.p;
        let mut worker = self.worker.lock().await;
        let Some(w) = worker.as_mut() else {
            return Ok(());
        };
        let project = p.clone();
        let snap = tokio::task::spawn_blocking(move || project.sources()).await??;
        let now_running = snap.clone().with_images_of(&w.files);
        let outdated = (now_running != snap).then(|| snap.key());
        let changed = w.files != now_running;
        if changed {
            // A start elsewhere can hold the engine for a long build. Never wait
            // for the engine while holding the state, which the app lists.
            let binding = self.state.lock().await.binding.clone();
            if let Some(binding) = binding {
                self.pool.confirm(p, &binding).await?;
            }
            if p.live_reload() || p.mounts_code() {
                // A copy can stop after replacing only part of a service, or
                // between two private services. On recovery re-send every
                // approved live file, even if an edit has since been reverted.
                let mut state = self.state.lock().await;
                ensure!(state.current.is_none() && state.retiring.is_none());
                let Some(binding) = state.binding.as_mut() else {
                    anyhow::bail!("Missing private binding");
                };
                binding.files.forget();
                state.snapshot.clear();
                if let Err(error) = self.save(&mut state) {
                    w.files.forget();
                    return Err(error);
                }
            }
            let inactive = self
                .state
                .lock()
                .await
                .binding
                .as_ref()
                .map(|b| b.inactive.clone())
                .unwrap_or_default();
            if let Err(error) = self.pool.sync(p, w, &snap, &inactive).await {
                if p.live_reload() || p.mounts_code() {
                    w.files.forget();
                }
                return Err(error);
            }
            w.files = now_running;
            self.route.activity.store(now(), SeqCst);
        }
        let mut s = self.state.lock().await;
        if s.retiring.is_some() {
            return Ok(());
        }
        s.sync_error = false;
        if outdated != s.outdated {
            if outdated.is_some() && s.outdated.is_none() {
                s.event("Files that an image was built from changed. The app still runs the older build. Sleep it and start it again to rebuild.");
            }
            s.outdated = outdated;
            self.record(&mut s);
        }
        if changed {
            s.event("Worktree edits applied to the private service.");
            s.snapshot = w.files.key();
            if let Some(binding) = s.binding.as_mut() {
                binding.files = w.files.clone();
            }
            self.record(&mut s);
        }
        Ok(())
    }
    async fn sleep(&self) -> Result<()> {
        self.route.port.store(0, SeqCst);
        let mut worker = self.worker.lock().await;
        let result = async {
            let binding = self.state.lock().await.binding.clone();
            if let Some(binding) = binding {
                self.pool.confirm_owned(&self.route.p, &binding).await?;
            }
            self.pool.stop(&self.route.p).await
        }
        .await;
        if result.is_ok() {
            *worker = None;
            self.pool.release(&self.route.p).await;
        }
        let mut s = self.state.lock().await;
        if result.is_ok() {
            s.binding = None;
            s.state = "sleeping".into();
            s.event("Private container stopped. No lease or review remains.");
        } else {
            s.state = "failed".into();
            s.event("Could not confirm service exit.");
        }
        let saved = self.save(&mut s);
        drop(s);
        // Someone opened it during the stop.
        if self.route.waking.load(SeqCst) {
            self.route.wake.notify_one();
        }
        saved?;
        result
    }
    fn begin(self: Arc<Self>, key: String) {
        self.route.starting();
        tokio::spawn(async move {
            let p = &self.route.p;
            let start = async {
                let private = {
                    let mut s = self.state.lock().await;
                    s.event("Starting the approved Compose services.");
                    s.private.clone()
                };
                self.route.boot.begin(p, &private);
                let mut listener = self.listener.lock().await;
                if !*listener {
                    self.route.listen(&self.root).await?;
                    *listener = true;
                }
                drop(listener);
                let older = self.state.lock().await.binding.clone();
                if let Some(binding) = older {
                    self.route.port.store(0, SeqCst);
                    self.pool.confirm_owned(p, &binding).await?;
                    self.pool.stop(p).await?;
                    *self.worker.lock().await = None;
                    let mut s = self.state.lock().await;
                    s.binding = None;
                    self.save(&mut s)?;
                }
                let worker = self.pool.start(p, &key, &private, self.as_ref()).await?;
                self.attach(worker).await;
                self.say("", "Waiting for the app to answer");
                // The first start of an ordinary project often installs its
                // packages. Wait for as long as it keeps running.
                let limit = Duration::from_secs(900);
                let began = tokio::time::Instant::now();
                let mut told = false;
                while self.route.verify().await.is_err() {
                    ensure!(!self.cancelled().await, "Start cancelled");
                    let ended = self.pool.app_ended(p).await;
                    let late = (began.elapsed() > limit).then_some("App never answered");
                    if let Some(why) = ended.or(late) {
                        let web = crate::runtime::diagnostics::ServiceFailure(p.service.clone());
                        let error = anyhow::anyhow!(why).context(web);
                        return Err(match self.pool.said(p, &private, &p.qualified()).await {
                            Some(said) => error.context(said),
                            None => error,
                        });
                    }
                    if !told && began.elapsed() > Duration::from_secs(20) {
                        told = true;
                        self.state.lock().await.event(
                            "Waiting for the app to answer. A first start can take a few minutes while it installs packages.",
                        );
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
                anyhow::Ok(())
            }
            .await;
            self.route.activity.store(now(), SeqCst);
            if let Err(err) = start {
                let failed_service = err
                    .downcast_ref::<crate::runtime::diagnostics::ServiceFailure>()
                    .map(|v| v.0.clone());
                let output = err
                    .downcast_ref::<crate::runtime::diagnostics::LastOutput>()
                    .map(|said| said.0.clone())
                    .unwrap_or_default();
                self.route.port.store(0, SeqCst);
                self.route.boot.close().await;
                let cancellation = err.downcast_ref::<crate::runtime::Cancelled>();
                let stopped = !matches!(cancellation, Some(crate::runtime::Cancelled::Unverified))
                    && self.pool.stop(p).await.is_ok();
                *self.worker.lock().await = None;
                if cancellation.is_some() {
                    self.finish_cancellation(stopped).await;
                    return;
                }
                let mut msg = start_failure(&format!("{err:#}")).to_owned();
                if let Some((_, rest)) = format!("{err:#}").split_once("LEFT OUT: ")
                    && let Some(files) = rest.lines().next()
                {
                    msg.push_str(&format!(" It left out {files}."));
                }
                if !output.is_empty() {
                    msg.push_str(" Cradle shows its last output.");
                }
                let msg = msg.as_str();
                eprintln!("Start failed: {msg}");
                self.say("", msg);
                if stopped {
                    self.pool.release(p).await;
                }
                let mut s = self.state.lock().await;
                s.state = "failed".into();
                s.output = output;
                s.first_failure =
                    failed_service.or_else(|| msg.starts_with("HTTPS").then(|| p.service.clone()));
                if stopped {
                    s.binding = None;
                    s.pending = None;
                } else {
                    s.pinned = true;
                }
                s.leases.clear();
                self.route.refuse(msg);
                s.finish(false, msg);
                self.record(&mut s);
            } else {
                let mut s = self.state.lock().await;
                s.state = "ready".into();
                s.first_failure = None;
                s.output.clear();
                self.route.waking.store(false, SeqCst);
                self.route.boot.clear();
                s.snapshot = key;
                s.sync_error = false;
                s.outdated = None;
                s.finish(true, "Compose environment passed HTTPS verification.");
                self.record(&mut s);
            }
        });
    }
    async fn call(self: &Arc<Self>, who: &str, tool: &str, a: &Value) -> Value {
        let p = &self.route.p;
        let env = p.env();
        let service = p.qualified();
        let warnings = [match p.compose.separation() {
            None => {
                "Approved images and local builds run in the private engine. Shared providers are counted once."
            }
            Some(_) if p.compose.uses_existing() => {
                "This checkout uses another project's existing server. Use only this checkout's CRADLE_NAME. Never reset or delete the server or other data."
            }
            Some(true) => {
                "This project's worktrees share a service, and the project gives each its own data in it. Use only this worktree's data. Never reset or delete the shared service."
            }
            Some(false) => {
                "This project's worktrees read and write the same data. Don't reset, migrate or delete it unless the user asked for that."
            }
        }];
        let valid = verify_checkout(p).await;
        if tool == "stack_inspect" {
            let suggestions = crate::offers::Directory::read(&self.root)
                .and_then(|d| Ok(d.suggestions(p, &registered(&self.root)?)))
                .unwrap_or_default();
            let settings = Preferences::read(&self.root, p).ok().map(|v| v.view(p));
            return ok(
                json!({"environment_id":env,"suggestions":suggestions,"settings":settings,"members":p.members(),"policy":if valid{"approved"}else{"changed"},"services":p.services(),"checks":p.checks(),"warnings":warnings}),
            );
        }
        if !valid && !matches!(tool, "stack_status" | "stack_logs" | "stack_release") {
            if matches!(tool, "stack_start" | "stack_plan") {
                self.state.lock().await.inputs.compare(p);
            }
            return adding::changed(&self.root, p);
        }
        let mut s = self.state.lock().await;
        s.prune();
        let replay = format!("{who}:{tool}:{}", a["request_id"].as_str().unwrap_or(""));
        if let Some(r) = s.replays.get(&replay) {
            if r.args != *a {
                return fail(
                    "IDEMPOTENCY_CONFLICT",
                    "Request ID was used for a different action.",
                );
            }
            // A receipt records an earlier result. A URL still requires
            // current trust, even when retrying after a lost response.
            if tool == "stack_handoff" && r.reply["ok"] == true {
                if s.state != "ready"
                    || s.sync_error
                    || s.review <= now()
                    || self.route.closed.load(SeqCst)
                    || !p.sources().is_ok_and(|f| f.key() == s.snapshot)
                {
                    return fail(
                        "NOT_READY",
                        "The original review is no longer available. Check the environment again.",
                    );
                }
                if self.route.verify().await.is_err() {
                    return https_unavailable();
                }
            }
            return r.reply.clone();
        }
        if self.route.closed.load(SeqCst) && tool != "stack_status" {
            return fail("IN_USE", "Retirement in progress.");
        }
        let response;
        if tool == "stack_status" {
            let mut warn = warnings.to_vec();
            if let Some(warning) = s.check_warning() {
                warn.push(warning);
            }
            if !valid || s.sync_error {
                warn.push("Source updates are paused. Review this checkout in Cradle.");
            }
            if s.outdated.is_some() && s.state == "ready" {
                warn.push(OUTDATED);
            }
            let mut urls = vec![];
            if s.state == "ready" && valid && !s.sync_error {
                if self.route.verify().await.is_ok() {
                    urls.push(p.url())
                } else {
                    warn.push("HTTPS verification failed. App URL withheld.");
                }
            }
            let mut result = json!({"environment_id":env,"state":s.state,"urls":urls,"unhealthy":if s.state=="failed" || (s.state=="ready" && urls.is_empty()){vec![service]}else{vec![]},"poll_after_ms":if s.current.is_some(){1500}else{0},"warnings":warn});
            if let Some(job) = a["job_id"].as_str() {
                let Some(j) = s.jobs.get(job).filter(|j| j.owner == who) else {
                    return fail("UNKNOWN_JOB", "Unknown job in this session.");
                };
                result["job"] = j.value.clone();
                if j.value["state"] != "running" {
                    result["poll_after_ms"] = json!(0);
                }
            }
            if s.review > now() {
                result["review_until"] = json!(iso(s.review))
            }
            return ok(result);
        }
        if tool == "stack_plan" {
            let Ok(preferences) = Preferences::read(&self.root, p) else {
                return fail("INVALID_POLICY", "Check project service settings.");
            };
            let requested = a["private_services"].as_array();
            let private = match p
                .compose
                .overrides(p, requested.map_or(&[], |s| s.as_slice()))
            {
                Ok(_) if requested.is_none() => match preferences.effective(p, &s.private) {
                    Ok(names) => names,
                    Err(_) => return fail("INVALID_POLICY", "Check service placement settings."),
                },
                Ok(names) => names,
                Err(e) => return fail("INVALID_POLICY", &e.to_string()),
            };
            if private != s.private && matches!(s.state.as_str(), "ready" | "waking" | "starting") {
                return fail(
                    "CONFLICT",
                    "Sleep this checkout before changing service placement.",
                );
            }
            let Ok(files) = p.sources() else {
                return fail(
                    "INVALID_POLICY",
                    "A source path is missing, excluded or unsafe.",
                );
            };
            s.inputs.record(p);
            let key = id("plan");
            let end = now() + 300;
            s.plans.insert(
                key.clone(),
                Plan {
                    revision: preferences.revision,
                    private: private.clone(),
                    owner: who.into(),
                    key: files.key(),
                    end,
                },
            );
            let quote = self.quote(s.state == "sleeping", false, &private).await;
            let mut warnings = warnings.to_vec();
            warnings.extend(quote.short.as_deref());
            return ok(
                json!({"environment_id":env,"plan_id":key,"expires_at":iso(end),"placements":quote.placements,"additional_mib":quote.cost,"blockers":quote.blockers(),"warnings":warnings}),
            );
        }
        if tool == "stack_logs" {
            let requested = a["service"].as_str().unwrap_or_default();
            let count = a["lines"].as_u64().unwrap_or(50).min(200) as usize;
            let binding = s.binding.clone();
            let events = s.events.clone();
            drop(s);
            if let Some(binding) = &binding
                && valid
                && let Ok(lines) = self.pool.private_logs(p, binding, requested).await
                && (!lines.is_empty() || requested != service)
            {
                let n = lines.len();
                return ok(
                    json!({"service":requested, "lines": &lines[n.saturating_sub(count)..],
                    "truncated":n>count || n==12}),
                );
            }
            if requested != service {
                return fail("ACCESS_DENIED", "Only verified private services have logs.");
            }
            return ok(
                json!({"service":service,"lines":events.iter().skip(events.len().saturating_sub(count)).collect::<Vec<_>>(),"truncated":events.len()>count}),
            );
        }
        let previous = s.clone();
        let mut start = None;
        let mut check_job = None;
        if tool == "stack_start" {
            if s.state == "failed" && (s.binding.is_some() || s.pending.is_some()) {
                return fail(
                    "CONFLICT",
                    "An earlier stop is uncertain. Check service identities before retrying.",
                );
            }
            let Some(plan) = s
                .plans
                .get(a["plan_id"].as_str().unwrap_or(""))
                .filter(|l| l.owner == who)
            else {
                return fail("STALE_PLAN", "Please plan this checkout again.");
            };
            if !Preferences::read(&self.root, p).is_ok_and(|v| v.revision == plan.revision) {
                return fail("STALE_PLAN", "Service settings changed. Plan again.");
            }
            let digest = plan.key.clone();
            let private = plan.private.clone();
            if private != s.private && matches!(s.state.as_str(), "ready" | "waking" | "starting") {
                return fail("STALE_PLAN", "Placement changed. Plan again.");
            }
            if p.sources().map(|snap| snap.key() != digest).unwrap_or(true) {
                s.inputs.compare(p);
                return fail("STALE_PLAN", "The checkout changed since planning.");
            }
            let joining = matches!(s.state.as_str(), "starting" | "waking") && s.snapshot == digest;
            if (s.current.is_some() && !joining) || s.state == "stopping" {
                return fail(
                    "CONFLICT",
                    "Another operation is running. Poll status and retry.",
                );
            }
            let rebuild = s.state == "ready" && s.outdated.as_ref() == Some(&digest);
            if rebuild && s.leases.values().any(|l| l.owner != who && l.end > now()) {
                return fail(
                    "IN_USE",
                    "Another session is using this environment, and a rebuild would restart it. Try again when that session is done.",
                );
            }
            if s.state == "ready" && s.snapshot != digest && !rebuild {
                return fail(
                    "CONFLICT",
                    "An edit is still syncing. Poll status and replan.",
                );
            }
            if !joining && (s.state != "ready" || rebuild) {
                let quote = self.quote(s.state == "sleeping", true, &private).await;
                if let Some(message) = quote.blocked {
                    return fail("CAPACITY", &message);
                }
                if let Some(note) = quote.short {
                    s.event(&note);
                }
            }
            s.private = private;
            let job = s.job(who, "start");
            let lease = id("lease");
            let end = now() + 600;
            s.leases.insert(
                lease.clone(),
                Lease {
                    owner: who.into(),
                    end,
                },
            );
            self.route.activity.store(now(), SeqCst);
            if s.state == "ready" && !rebuild {
                s.finish(true, "Reused the active private service.");
            } else if !joining {
                s.state = "starting".into();
                s.snapshot = digest.clone();
                start = Some(digest);
            }
            response =
                json!({"environment_id":env,"job_id":job,"lease_id":lease,"expires_at":iso(end)});
        } else {
            let lease = a["lease_id"].as_str().unwrap_or("");
            if s.leases.get(lease).is_none_or(|l| l.owner != who) {
                return fail("LEASE_EXPIRED", "This client has no active matching lease.");
            }
            match tool {
                "stack_release" => {
                    s.leases.remove(lease);
                    response = json!({"released":true,"state":s.state,"protected":s.held()});
                }
                "stack_renew" => {
                    let end = now() + 600;
                    s.leases.get_mut(lease).unwrap().end = end;
                    self.route.activity.store(now(), SeqCst);
                    response = json!({"lease_id":lease,"expires_at":iso(end)});
                }
                "stack_check" | "stack_handoff" => {
                    if s.state == "ready" && s.outdated.is_some() {
                        return fail("NOT_READY", OUTDATED);
                    }
                    if s.state != "ready" || s.current.is_some() || s.sync_error {
                        return fail(
                            "NOT_READY",
                            "Wait for the current job or resolve the sync issue.",
                        );
                    }
                    if tool == "stack_handoff" {
                        if p.sources().map(|f| f.key() != s.snapshot).unwrap_or(true) {
                            return fail("NOT_READY", "Checkout edits have not finished syncing.");
                        }
                        if self.route.verify().await.is_err() {
                            return https_unavailable();
                        }
                        s.start_review();
                        response = json!({"urls":[p.url()],"review_until":iso(s.review)});
                    } else {
                        let check = a["check"].as_str().unwrap_or("");
                        if !p.checks().iter().any(|x| x == check) {
                            return fail("CHECK_DENIED", "Choose a check listed by stack_inspect.");
                        }
                        self.route.activity.store(now(), SeqCst);
                        let job = s.check_job(who, check);
                        check_job = Some(job.clone());
                        response = json!({"job_id":job,"deadline":iso(now()+180)});
                    }
                }
                _ => return fail("ACCESS_DENIED", "Unsupported action."),
            }
        }
        let reply = ok(response);
        s.replays.insert(
            replay,
            Receipt {
                args: a.clone(),
                reply: reply.clone(),
                end: now() + 86400,
            },
        );
        if self.save(&mut s).is_err() {
            if start.is_some() {
                self.pool.release(p).await;
            }
            *s = previous;
            return fail(
                "ENGINE_DOWN",
                "Could not record the operation. Check free space.",
            );
        }
        if let Some(digest) = start {
            self.clone().begin(digest);
        }
        if let Some(key) = check_job {
            self.clone().run_check(key);
        }
        reply
    }
}

/// Leave the records of a removed project type in the journal, unread.
fn records(journal: &Journal) -> Result<Vec<(String, (Project, State))>> {
    journal
        .read::<(Value, State)>()?
        .into_iter()
        .filter(|(_, (p, _))| !unsupported(p))
        .map(|(key, (p, s))| Ok((key, (serde_json::from_value(p)?, s))))
        .collect()
}

#[derive(Clone, Copy)]
struct RecoveryPause {
    reason: &'static str,
    action: &'static str,
}

const ROLLED_BACK: &str =
    "Rolled back the interrupted start. Existing environments were preserved.";
const UNVERIFIED: RecoveryPause = RecoveryPause {
    reason: "Recovery paused. Cradle could not verify the private engine or its services.",
    action: "Keep the original VM intact. Verify its identity and services before restarting the manager.",
};
const VM_STOPPED: RecoveryPause = RecoveryPause {
    reason: "Recovery paused. The original private VM stopped while environments were recorded as running.",
    action: "Keep the VM disk and manager journal together. See the recovery guide in docs/Real-projects.md before restarting.",
};
const DISCONNECTED: RecoveryPause = RecoveryPause {
    reason: "The drive that holds Cradle’s data isn’t connected.",
    action: "Connect the drive. Cradle then restores the environments that were running.",
};
// Its services are still in the engine, and only the old version can stop them.
const UNSUPPORTED: RecoveryPause = RecoveryPause {
    reason: "Recovery paused. An environment recorded as running was approved in a way that this version no longer supports.",
    action: "Open the previous version of Cradle and sleep that environment, then update again.",
};

pub struct Hub {
    shutdown: shutdown::Gate,
    recovery_pause: Option<RecoveryPause>,
    journal: Arc<Journal>,
    pub quit: tokio::sync::Notify,
    root: PathBuf,
    pool: Arc<Pool>,
    entries: Arc<Mutex<Map<Arc<Entry>>>>,
    // Serializes approvals and the setting that lets agents manage projects.
    changes: Mutex<()>,
    members_changed: tokio::sync::Notify,
    pending_members: Mutex<Map<Vec<PathBuf>>>,
    moves: storage::Moves,
}
impl Hub {
    fn entry(&self, entries: &mut Map<Arc<Entry>>, p: &Project) -> Arc<Entry> {
        entries
            .entry(p.env())
            .or_insert_with(|| {
                let e = Entry::new(p.clone(), self, State::new());
                tokio::spawn(e.clone().monitor());
                e
            })
            .clone()
    }
    pub async fn new(root: PathBuf) -> Result<Self> {
        let journal = Arc::new(Journal::open(&root)?);
        // Finish a confirmed move before anything compares these records.
        crate::project::place::settle(&root, &journal)?;
        if let Err(error) = crate::project::place::refresh(&root) {
            eprintln!("Could not record where projects are: {error:#}");
        }
        preferences::recover_edit(&root, &journal)?;
        let orphaned = journal
            .read::<(Value, State)>()?
            .iter()
            .any(|(_, (p, s))| unsupported(p) && (s.binding.is_some() || s.pending.is_some()));
        let mut saved = records(&journal)?;
        for (key, (_, s)) in &saved {
            if key.starts_with("closed/")
                && !s.replays.values().any(|v| v.end > now())
                && s.retention.is_none()
            {
                journal.delete(key)?;
            }
        }
        saved.retain(|(key, _)| !key.starts_with("closed/"));
        let mut hub = Self {
            shutdown: Default::default(),
            recovery_pause: orphaned.then_some(UNSUPPORTED),
            journal,
            quit: tokio::sync::Notify::new(),
            pool: Arc::new(Pool::new(&root)),
            root,
            entries: Arc::new(Mutex::new(Map::new())),
            changes: Mutex::new(()),
            members_changed: tokio::sync::Notify::new(),
            pending_members: Mutex::new(Map::new()),
            moves: Default::default(),
        };
        let mut approvals = registered(&hub.root)?;
        if let Some(first) = approvals.first()
            && saved
                .iter()
                .all(|(_, (_, s))| s.binding.is_none() && s.pending.is_none())
        {
            let port =
                crate::preview::shared_port(first.port, crate::development(&hub.root)).await?;
            for p in &mut approvals {
                if p.port != port {
                    p.port = port;
                    crate::project::atomic(&p.config(&hub.root), &serde_json::to_vec_pretty(p)?)?;
                }
            }
        }
        let upgrade = hub.root.join("sleeping-upgrade.json");
        if upgrade.is_file() {
            let previous: Vec<String> = serde_json::from_slice(&std::fs::read(&upgrade)?)?;
            for p in &approvals {
                if previous.contains(&p.env()) && !saved.iter().any(|(id, _)| *id == p.env()) {
                    let mut state = State::new();
                    state.state = "sleeping".into();
                    state.event("Restored sleeping environment after upgrade.");
                    saved.push((p.env(), (p.clone(), state)));
                }
            }
        }
        // Only a previously requested sleep can be completed here. A failed
        // start, a crash during active work or another consumer must not
        // turn into permission to shut down a service.
        if hub.recovery_pause.is_none()
            && let [(id, (p, s))] = saved.as_mut_slice()
            && *id == p.env()
            && approvals.contains(p)
            && s.state == "failed"
            && s.pending.is_none()
            && s.retiring.is_none()
            && !s.held()
            && s.events
                .back()
                .is_some_and(|v| v.ends_with(" Could not confirm service exit."))
            && let Some(b) = s.binding.as_ref()
            && hub.pool.has_grace()
            && hub.pool.finish_interrupted_sleep(p, b).await.is_ok()
        {
            s.state = "sleeping".into();
            s.binding = None;
            s.event("Finished the interrupted sleep on the original engine.");
            hub.journal.put(id, &(&*p, &*s))?;
        }
        let mut bindings = Vec::new();
        let mut pending = Vec::new();
        for (id, (p, s)) in &saved {
            ensure!(*id == p.env());
            if let Some(attempt) = &s.pending {
                if !approvals.contains(p) || s.binding.is_some() {
                    hub.recovery_pause = Some(UNVERIFIED);
                }
                pending.push((p, attempt));
            }
            if let Some(b) = s.binding.as_ref() {
                if !approvals.contains(p) {
                    hub.recovery_pause = Some(UNVERIFIED);
                }
                bindings.push((p, b));
            }
        }
        if bindings.is_empty()
            && pending.is_empty()
            && !hub.pool.has_grace()
            && hub.root.join("engine/docker.sock").exists()
        {
            hub.recovery_pause = Some(UNVERIFIED);
        }
        if hub.recovery_pause.is_none()
            && !(bindings.is_empty() && pending.is_empty() && !hub.pool.has_grace())
            && crate::storage::check(&hub.root).is_err()
        {
            hub.recovery_pause = Some(DISCONNECTED);
        }
        let mut resumed = None;
        let mut workers = if hub.recovery_pause.is_some() {
            Map::new()
        } else {
            match hub.pool.recover(&bindings, &pending).await {
                Ok((workers, restart)) => {
                    resumed = restart;
                    workers
                }
                Err(err) => {
                    eprintln!("Recovery paused: {err:#}");
                    hub.recovery_pause = Some(
                        if pending.is_empty() && Binding::original_vm_stopped(&hub.root, &bindings)
                        {
                            VM_STOPPED
                        } else {
                            UNVERIFIED
                        },
                    );
                    Map::new()
                }
            }
        };
        if let Some(restart) = &resumed {
            let mut records = Vec::new();
            for (id, (p, state)) in &mut saved {
                if let Some(binding) = &mut state.binding {
                    binding.pid = restart.pid;
                    binding.inactive.clear();
                    if state.retiring.is_none() {
                        state.reconcile();
                        state.finish_cold_check();
                    }
                    records.push((id.clone(), serde_json::to_value((&*p, &*state))?));
                } else if state.pending.take().is_some() {
                    // Commit this with the new process ID. An old record must
                    // not look like it belongs to a different engine.
                    if state.retiring.is_none() {
                        state.reconcile();
                    }
                    state.event(ROLLED_BACK);
                    records.push((id.clone(), serde_json::to_value((&*p, &*state))?));
                }
            }
            records.extend(restart.retained.clone());
            hub.journal.put_group(&records)?;
        }
        let mut entries = hub.entries.lock().await;
        for (id, (mut p, mut s)) in saved {
            if let Some(current) = approvals.iter().find(|a| a.env() == id) {
                p.port = current.port;
            }
            if !approvals.contains(&p) && s.retiring.is_none() {
                continue;
            }
            if s.retiring.is_none() && (resumed.is_none() || s.binding.is_none()) {
                s.reconcile();
            }
            if let Some(pause) = hub.recovery_pause {
                s.state = "failed".into();
                s.pinned = true;
                s.event(pause.reason);
                entries.insert(id, Entry::new(p, &hub, s));
                continue;
            }
            if s.pending.take().is_some() {
                s.event(ROLLED_BACK);
            }
            let e = Entry::new(p, &hub, s);
            if let Some(worker) = workers.remove(&id) {
                e.attach(worker).await;
                e.state.lock().await.event(if resumed.is_some() {
                    "Restored verified services from the original VM disk."
                } else {
                    "Reconnected to the original service identities."
                });
                e.reconcile_check().await;
            }
            let mut state = e.state.lock().await;
            if state.retiring.is_none() && matches!(state.state.as_str(), "ready" | "sleeping") {
                if e.route.listen(&hub.root).await.is_ok() {
                    *e.listener.lock().await = true;
                    if state.state == "ready" && e.route.verify().await.is_err() {
                        state.event("Environment verification failed on restart. Check HTTPS.");
                    }
                } else {
                    state.pinned = true;
                    state.event(
                        "Could not restore the listener. Choose Repair project in Worktrees.",
                    );
                }
            }
            e.save(&mut state)?;
            drop(state);
            entries.insert(id, e);
        }
        if hub.recovery_pause.is_none() {
            for e in entries.values() {
                if e.route.closed.load(SeqCst) {
                    e.resume_retirement(hub.entries.clone());
                } else {
                    tokio::spawn(e.clone().monitor());
                }
            }
        }
        drop(entries);
        if hub.recovery_pause.is_none() && upgrade.exists() {
            std::fs::remove_file(upgrade)?;
        }
        Ok(hub)
    }
    pub(crate) async fn maintenance(self: Arc<Self>) {
        if self.recovery_pause.is_some() {
            return;
        }
        let mut tick = 0;
        // dmx synchronizes the guest clock on wake.
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            if let Err(err) = self.pool.reap(false).await {
                eprintln!("Retained provider cleanup paused: {err:#}");
            }
            tick = (tick + 1) % 3;
            if tick == 0 {
                self.pool.admission.remaining().await;
            }
        }
    }
    // The VM can stop independently while the manager remains alive. Use
    // the same startup path as a reboot, never a second in-memory inventory.
    pub(crate) fn lost_active_vm(&self) -> bool {
        if let Some(pause) = self.recovery_pause {
            // Nothing was touched while the drive was away, so start over.
            return pause.reason == DISCONNECTED.reason
                && crate::storage::check(&self.root).is_ok();
        }
        // An engine that was killed leaves its sockets behind. Without this
        // they would pass for a running engine, and block every start.
        self.pool.clear_dead_engine();
        self.pool.end_detached_engine();
        if self.root.join("engine/docker.sock").exists() {
            return false;
        }
        let Ok(entries) = self.entries.try_lock() else {
            return false;
        };
        let mut pid = None;
        for entry in entries.values() {
            let Ok(state) = entry.state.try_lock() else {
                return false;
            };
            // A start that failed because the engine ended keeps its record.
            // Recovery undoes it. One that is still running handles its own.
            if (state.pending.is_some() && state.state != "failed")
                || state.retiring.is_some()
                || matches!(state.state.as_str(), "starting" | "waking" | "stopping")
            {
                return false;
            }
            let binding = state.binding.as_ref().map(|b| b.pid);
            for next in binding
                .into_iter()
                .chain(state.pending.as_ref().map(Pending::process))
            {
                if pid.is_some_and(|old| old != next) {
                    return false;
                }
                pid = Some(next);
            }
        }
        self.pool.lost_vm(pid)
    }

    pub async fn request(&self, who: &str, tool: &str, mut a: Value) -> Value {
        if let Some(path) = a["worktree"].as_str()
            && let Some(real) = crate::project::place::follow(&self.root, path.as_ref())
        {
            a["worktree"] = json!(real);
        }
        if tool == "desktop_quit" && a["stop_environments"] == true {
            if who != "desktop" {
                return fail("ACCESS_DENIED", "Quit from the Cradle menu.");
            }
            return self.shutdown_all().await;
        }
        if who == "desktop" && tool == "desktop_limits" && a["restart"] == true {
            return self.resize(a).await;
        }
        if who == "desktop" && tool == "desktop_storage" {
            return self.choose_storage(&a).await;
        }
        let gate = self.shutdown.try_read();
        // Keep the lists current while the engine restarts.
        let reads = matches!(
            tool,
            "desktop_list" | "desktop_summary" | "desktop_boot_log"
        );
        if gate.is_err() && !(who == "desktop" && reads) {
            return fail("IN_USE", PAUSED);
        }
        if gate.is_ok_and(|quitting| *quitting) {
            return fail("IN_USE", "Cradle is quitting.");
        }
        if let Some(pause) = self.recovery_pause
            && !matches!(
                tool,
                "desktop_list" | "desktop_quit" | "stack_status" | "stack_inspect" | "stack_logs"
            )
        {
            return failure("ENGINE_DOWN", pause.reason, pause.action);
        }
        if who == "desktop" && tool == "desktop_shared" {
            return match self.desktop_shared(&a).await {
                Ok(data) => ok(data),
                Err(e) => fail("INVALID_POLICY", &e.to_string()),
            };
        }
        if tool == "stack_remove" {
            return match self.agent_remove(&a).await {
                Ok(info) => ok(info),
                Err(e) => fail("CONFLICT", &e.to_string()),
            };
        }
        if tool == "stack_configure" {
            return match self.configure_placement(who, &a).await {
                Ok(v) => ok(v),
                Err(e) => fail("INVALID_POLICY", &e.to_string()),
            };
        }
        if tool == "stack_add" {
            return self.add(who, &a).await;
        }
        if who == "desktop" && tool == "desktop_limits" {
            let Ok(change) = serde_json::from_value(a) else {
                return fail("INVALID_POLICY", "Review resource limits.");
            };
            return match self.pool.admission.update_limits(change).await {
                Ok(limits) => ok(json!(limits)),
                Err(error) => fail("INVALID_POLICY", &error.to_string()),
            };
        }
        if who == "desktop" && tool == "desktop_agents" && a["confirmed"] == true {
            let Some(allowed) = a["allowed"].as_bool() else {
                return fail("INVALID_POLICY", "Choose on or off.");
            };
            return match self.set_agents_can_add(allowed).await {
                Ok(()) => ok(json!({"agents_can_add":allowed})),
                Err(_) => fail("ENGINE_DOWN", "Could not save the setting."),
            };
        }
        if who == "desktop" && tool == "desktop_remove_project" {
            return match self.remove_family(&a).await {
                Ok(value) => ok(value),
                Err(e) => fail("CONFLICT", &e.to_string()),
            };
        }
        if who == "desktop" && tool == "desktop_repair_project" {
            let _changes = self.changes.lock().await;
            return match self.repair_project(&a).await {
                Ok(view) => ok(view),
                Err(e) => fail("INVALID_POLICY", &format!("Could not repair project. {e}")),
            };
        }
        if who == "desktop" && tool == "desktop_move_project" {
            return match self.move_project(&a).await {
                Ok(view) => ok(view),
                Err(e) => fail("CONFLICT", &format!("{e:#}")),
            };
        }
        if who == "desktop" && tool == "desktop_environment" {
            let _changes = self.changes.lock().await;
            return match self.environment(&a).await {
                Ok(view) => ok(view),
                Err(e) => fail("INVALID_POLICY", &e.to_string()),
            };
        }
        if who == "desktop" && matches!(tool, "desktop_enroll" | "desktop_project") {
            let Ok(p) = serde_json::from_value::<Project>(a) else {
                return fail("INVALID_POLICY", "Review the selected checkout again.");
            };
            let _changes = self.changes.lock().await;
            let saved = if tool == "desktop_project" {
                self.configure_family(p).await
            } else {
                self.enroll(p).await
            };
            return match saved {
                Ok(view) => ok(view),
                Err(err) => fail("APPROVAL_REQUIRED", &format!("Review checkout. {err}")),
            };
        }
        if who == "desktop" && tool == "desktop_listener" {
            return match crate::preview::shared_port(443, crate::development(&self.root)).await {
                Ok(port) => ok(json!({"port":port})),
                Err(_) => fail("HTTPS_UNAVAILABLE", "Unable to reserve local HTTPS."),
            };
        }
        if tool == "desktop_quit" && who == "desktop" {
            for e in self.entries.lock().await.values() {
                if !matches!(
                    e.state.lock().await.state.as_str(),
                    "sleeping" | "stopped" | "failed"
                ) {
                    return fail("CONFLICT", "Sleep running projects first.");
                }
            }
            if self.recovery_pause.is_none() && self.pool.reap(true).await.is_err() {
                return fail("CONFLICT", "Check retained providers before quitting.");
            }
            return ok(json!({"stopped":true}));
        }
        if tool == "desktop_summary" && who == "desktop" {
            let items = self
                .entries
                .lock()
                .await
                .values()
                .cloned()
                .collect::<Vec<_>>();
            let left = self.pool.admission.remaining().await;
            let mut rows = vec![];
            for item in items {
                let mut s = item.state.lock().await;
                s.prune();
                rows.push(json!({
                    "id": item.route.p.env(),
                    "missing":item.route.missing.load(SeqCst),
                    "state": s.state,
                    "held": s.held(),
                    "requests": item.route.requests.load(SeqCst),
                    "headroom_mib": left,
                    "attention": s.sync_error || s.check_warning().is_some()
                }));
            }
            return ok(json!({"projects":rows}));
        }
        if tool == "desktop_list" && who == "desktop" {
            if a["refresh_members"] == true && self.recovery_pause.is_none() {
                // The watcher is the only scanner. Notify stores a single
                // permit if a scan is already in progress.
                self.members_changed.notify_one();
                return ok(json!({"requested":true}));
            }
            let mut items = vec![];
            let Ok(projects) = registered(&self.root) else {
                return fail("INVALID_POLICY", "Could not read the registered projects.");
            };
            let sample = self.pool.admission.dashboard_sample().await;
            let directory = crate::offers::Directory::read(&self.root).ok();
            let mut suggestions = Map::new();
            let mut families = Map::new();
            let mut details = Map::new();
            for p in &projects {
                if let Ok(mut info) = self.family_info(p, &projects) {
                    info["pending"] = json!(
                        self.pending_members
                            .lock()
                            .await
                            .get(&p.env())
                            .cloned()
                            .unwrap_or_default()
                    );
                    if let Some(dir) = &directory {
                        suggestions.insert(p.env(), dir.suggestions(p, &projects));
                    }
                    for member in info["members"].as_array().unwrap() {
                        families.insert(member.as_str().unwrap().to_owned(), p.env());
                    }
                    details.insert(p.env(), info);
                }
            }
            for p in projects {
                let mut item = p.describe();
                if let Some(main) = families.get(&p.env()) {
                    item["project_main"] = json!(main);
                    item["suggestions"] = json!(suggestions.get(main));
                    if let Some(info) = details.remove(&p.env()) {
                        item["family"] = info;
                    }
                }
                let present = p.present();
                item["missing"] = json!(!present);
                if !present {
                    // A link at the old path already says where it went.
                    item["leads_to"] =
                        json!(p.root.canonicalize().ok().filter(|real| *real != p.root));
                }
                item["timed_pins"] = json!(true);
                item["diagnostics"] = json!(true);
                item["boot_log"] = json!(true);
                item["can_retire"] = json!(self.recovery_pause.is_none());
                let mut private = Vec::new();
                let entry = self.entries.lock().await.get(&p.env()).cloned();
                if let Some(e) = entry {
                    // Never hold the environment lock during the filesystem scan.
                    let ready = {
                        let s = e.state.lock().await;
                        s.state == "ready" && !s.sync_error
                    };
                    let verified = ready && present && verify_checkout(&p).await;
                    let mut s = e.state.lock().await;
                    s.prune();
                    private = s.private.clone();
                    if let Some(warning) = s.check_warning() {
                        item["blocker"] = json!(warning);
                    }
                    item["state"] = json!(s.state);
                    if present
                        && s.state == "sleeping"
                        && !e.route.closed.load(SeqCst)
                        && *e.listener.lock().await
                    {
                        item["wake_url"] = json!(p.url());
                    }
                    if let Some(b) = &s.binding {
                        item["inactive_count"] = json!(b.inactive.len());
                    }
                    item["last_activity"] = json!(iso(s.activity));
                    if s.state == "failed" {
                        item["first_failure"] = json!(s.first_failure);
                        item["last_output"] = json!(s.output);
                    }
                    item["leases"] = json!(s.leases.len());
                    if let Some(job) = e.cancel_target(&s) {
                        item["cancel_start"] = json!(job);
                    }
                    item["held"] = json!(s.held());
                    item["pinned"] = json!(s.pinned());
                    item["changed_inputs"] = json!(s.inputs.changes);
                    if !s.pinned && s.pin_until > now() {
                        item["pin_until"] = json!(iso(s.pin_until));
                    }
                    item["holders"] = json!(
                        s.leases
                            .values()
                            .map(|l| json!({"client":l.owner,"until":iso(l.end)}))
                            .collect::<Vec<_>>()
                    );
                    item["job"] = json!(
                        s.current
                            .as_ref()
                            .and_then(|id| s.jobs.get(id))
                            .map(|j| &j.value["kind"])
                    );
                    item["requests"] = json!(e.route.requests.load(SeqCst));
                    item["idle_at"] = json!(iso(e.route.activity.load(SeqCst) + 900));
                    item["events"] = json!(s.events.iter().rev().take(12).collect::<Vec<_>>());
                    item["latest_event"] = json!(s.events.back());
                    if s.review > now() {
                        item["review_until"] = json!(iso(s.review));
                    }
                    if s.state == "ready"
                        && !s.sync_error
                        && verified
                        && !e.route.closed.load(SeqCst)
                        && e.route.verify().await.is_ok()
                    {
                        item["url"] = json!(p.url());
                    } else if s.state == "ready" && present && !e.route.closed.load(SeqCst) {
                        // The app still answers at its address, for example
                        // after an edit to its settings. Don't hide the link.
                        item["wake_url"] = json!(p.url());
                    }
                } else {
                    item["state"] = json!("stopped");
                }
                if present
                    && item["project_main"].is_string()
                    && let Ok(prefs) = Preferences::read(&self.root, &p)
                {
                    item["service_settings"] = prefs.view(&p);
                    if let Ok(effective) = prefs.effective(&p, &private) {
                        if matches!(
                            item["state"].as_str(),
                            Some("stopped" | "sleeping" | "failed")
                        ) {
                            private = effective;
                        } else if effective != private {
                            item["restart_needed"] = json!(true);
                        }
                    }
                }
                let quote = self
                    .pool
                    .admission
                    .dashboard_quote(&p, item["state"] == "sleeping", &private, &sample)
                    .await;
                item["headroom_mib"] = json!(quote.left);
                item["additional_mib"] = json!(quote.cost);
                if item["blocker"].is_null() {
                    item["blocker"] = json!(quote.blocked);
                }
                item["memory_note"] = json!(quote.short);
                item["placements"] = json!(quote.placements);
                let c = &p.compose;
                item["private_options"] = json!(
                    c.plan(&p, &private)
                        .into_iter()
                        .filter(|row| row.scope != "worktree" && c.can_override(&row.service))
                        .map(|row| row.service)
                        .collect::<Vec<_>>()
                );
                item["instances"] = json!(
                    c.plan(&p, &private)
                        .into_iter()
                        .map(|row| json!({"name":row.service,"key":row.key,"scope":row.scope}))
                        .collect::<Vec<_>>()
                );
                if let Some(pause) = self.recovery_pause {
                    item["blocker"] = json!(format!("{} {}", pause.reason, pause.action));
                }
                items.push(item)
            }
            return ok(
                json!({"projects":items,"machine_services":directory.as_ref().map(|d|d.inventory()),"machine_revision":directory.as_ref().map(|d|d.revision()),"needs_compose":crate::project::older(&self.root),"manager_version":1,"desktop_revision":crate::DESKTOP_REVISION,"build":crate::BUILD,"by_id":true,"agents_can_add":adding::agents_can_add(&self.root),"storage_move":self.moves.view(),"retained":self.retained().ok()}),
            );
        }
        let path = a["worktree"].as_str().unwrap_or("");
        let selected = if who == "desktop"
            && a["environment_id"].is_string()
            && matches!(
                tool,
                "desktop_unpin"
                    | "desktop_cancel_start"
                    | "desktop_boot_log"
                    | "desktop_diagnose"
                    | "desktop_containers"
                    | "desktop_retry"
                    | "desktop_impact"
                    | "desktop_apply"
                    | "desktop_end_review"
                    | "desktop_sleep"
                    | "desktop_retire"
                    | "desktop_pin"
            ) {
            registered(&self.root)
                .ok()
                .and_then(|items| items.into_iter().find(|p| a["environment_id"] == p.env()))
        } else {
            resolve(&self.root, path).ok()
        };
        if (tool == "stack_retire" || (tool == "stack_status" && a["job_id"].is_string()))
            && let Some(reply) = self.retirement_receipt(who, tool, &a)
        {
            return reply;
        }
        let Some(p) = selected else {
            return adding::unregistered(
                &self.root,
                who,
                "Select this exact checkout in Cradle → Projects first.",
            );
        };
        // Recheck approval under the same lock used to remove retired entries.
        let mut entries = self.entries.lock().await;
        if !std::fs::read(p.config(&self.root))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Project>(&bytes).ok())
            .is_some_and(|current| current == p)
        {
            drop(entries);
            return self.retirement_receipt(who, tool, &a).unwrap_or_else(|| {
                adding::unregistered(&self.root, who, "This approval was removed.")
            });
        }
        let e = self.entry(&mut entries, &p);
        drop(entries);
        if tool == "stack_retire" || (who == "desktop" && tool == "desktop_retire") {
            return e.retire(who, tool, &a, self.entries.clone()).await;
        }
        if e.route.closed.load(SeqCst) && tool != "stack_status" {
            return fail("IN_USE", "Retirement in progress.");
        }
        if who == "desktop" && tool == "desktop_containers" {
            return match e.containers(&a).await {
                Ok(()) => ok(json!({})),
                Err(error) => fail("CONFLICT", &error.to_string()),
            };
        }
        if who == "desktop" && tool == "desktop_boot_log" {
            return ok(e.route.boot_log().await);
        }
        if tool == "desktop_cancel_start" {
            return e.cancel_start(who, &a).await;
        }
        if who == "desktop"
            && matches!(
                tool,
                "desktop_diagnose" | "desktop_retry" | "desktop_impact" | "desktop_apply"
            )
        {
            return e.controls(tool, &a).await;
        }
        if who == "desktop" && matches!(tool, "desktop_check" | "desktop_review") {
            let mut s = e.state.lock().await;
            if s.state != "ready"
                || s.current.is_some()
                || s.sync_error
                || !p.sources().is_ok_and(|f| f.key() == s.snapshot)
            {
                return fail("NOT_READY", "Check source changes and wait for readiness.");
            }
            let previous = s.clone();
            if tool == "desktop_review" {
                if e.route.verify().await.is_err() {
                    return fail("HTTPS_UNAVAILABLE", "Verify local HTTPS first.");
                }
                s.start_review();
                if e.save(&mut s).is_err() {
                    *s = previous;
                    return fail("ENGINE_DOWN", "Could not record review.");
                }
                return ok(json!({"review_until":iso(s.review)}));
            }
            let Some(check) = p.checks().into_iter().find(|v| a["check"] == *v) else {
                return fail("CHECK_DENIED", "Select a check from Projects.");
            };
            let job = s.check_job(who, &check);
            e.route.activity.store(now(), SeqCst);
            if e.save(&mut s).is_err() {
                *s = previous;
                return fail("ENGINE_DOWN", "Could not record the check.");
            }
            e.clone().run_check(job.clone());
            return ok(json!({"job_id":job}));
        }
        if who == "desktop" && tool == "desktop_repair" {
            let mut listener = e.listener.lock().await;
            if e.route.listen(&self.root).await.is_err() {
                return fail(
                    "HTTPS_TRUST_REQUIRED",
                    "Verify the local signing authority in Keychain Access.",
                );
            }
            *listener = true;
            if e.route.port.load(SeqCst) > 0 && e.route.verify().await.is_err() {
                return fail(
                    "HTTPS_UNAVAILABLE",
                    "HTTPS verification failed. Check app health and local trust.",
                );
            }
            return ok(json!({"verified":true}));
        }
        if who == "desktop"
            && matches!(tool, "desktop_pin" | "desktop_unpin" | "desktop_end_review")
        {
            let mut s = e.state.lock().await;
            if e.route.closed.load(SeqCst) {
                return fail("IN_USE", "Retirement in progress.");
            }
            let previous = s.clone();
            if tool == "desktop_end_review" {
                s.review = 0;
            } else if tool == "desktop_unpin" {
                s.pinned = false;
                s.pin_until = 0;
            } else if !s.set_pin(a.get("minutes").map(|n| n.as_u64().unwrap_or_default())) {
                return fail(
                    "CONFLICT",
                    "Choose 30 minutes, 1 hour or 4 hours for a running environment without a manual pin.",
                );
            }
            if e.save(&mut s).is_err() {
                *s = previous;
                return fail("ENGINE_DOWN", "Could not save protection.");
            }
            return ok(json!({"review_ended":s.review<=now(),"pinned":s.pinned()}));
        }
        if who == "desktop" && tool == "desktop_sleep" {
            let mut s = e.state.lock().await;
            s.prune();
            if e.route.closed.load(SeqCst) {
                return fail("IN_USE", "Refresh this environment.");
            }
            if s.pending.is_some() && s.state == "failed" {
                return fail(
                    "ENGINE_DOWN",
                    "Restart the manager to verify the interrupted start.",
                );
            }
            if s.state == "stopping" || s.held() || e.route.requests.load(SeqCst) > 0 {
                return fail(
                    "CONFLICT",
                    "This checkout has a lease, job, request or active review.",
                );
            }
            let initial = std::mem::replace(&mut s.state, "stopping".into());
            if e.save(&mut s).is_err() {
                s.state = initial;
                return fail("ENGINE_DOWN", "Could not record sleep.");
            }
            drop(s);
            return match e.sleep().await {
                Ok(()) => ok(json!({"state":"sleeping"})),
                Err(_) => fail("ENGINE_DOWN", "Sleep failed."),
            };
        }
        e.call(who, tool, &a).await
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use tokio::time::{advance, sleep};

    // Let tasks register their timers, then jump to the next observation.
    // Skip missed ticks just as the monitor does after the Mac sleeps. Each
    // tick verifies the checkout identity through four real Git processes.
    async fn elapse(seconds: u64) {
        sleep(Duration::from_millis(1)).await;
        advance(Duration::from_secs(seconds)).await;
        sleep(Duration::from_millis(1)).await;
    }

    #[test]
    fn restart_restores_protection_and_receipts_but_expires_plans() {
        let root = tempfile::tempdir().unwrap();
        let mut s = State::new();
        let lease = id("lease");
        s.leases.insert(
            lease.clone(),
            Lease {
                owner: "codex".into(),
                end: now() + 300,
            },
        );
        s.leases.insert(
            "abandoned".into(),
            Lease {
                owner: "claude".into(),
                end: now() - 1,
            },
        );
        s.review = now() + 1800;
        s.pinned = true;
        s.plans.insert(
            "old".into(),
            Plan {
                revision: String::new(),
                private: vec![],
                owner: "codex".into(),
                end: now() + 300,
                key: "src".into(),
            },
        );
        s.replays.insert(
            "retry".into(),
            Receipt {
                args: json!({}),
                reply: json!({"lease_id":lease}),
                end: now() + 300,
            },
        );
        Journal::open(root.path()).unwrap().put("env", &s).unwrap();
        let db = std::fs::read(root.path().join("manager.sqlite")).unwrap();
        assert!(!db.windows(lease.len()).any(|v| v == lease.as_bytes()));
        let mut reopened = Journal::open(root.path())
            .unwrap()
            .read::<State>()
            .unwrap()
            .pop()
            .unwrap()
            .1;
        reopened.reconcile();
        assert!(reopened.plans.is_empty() && reopened.pinned && reopened.held());
        assert_eq!(reopened.review, s.review);
        assert_eq!(reopened.leases.len(), 1);
        assert_eq!(reopened.replays["retry"].reply["lease_id"], lease);
    }
    #[tokio::test]
    async fn stopped_vm_preserves_bindings_and_blocks_mutations_across_restarts() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let engine = root.join("engine");
        std::fs::create_dir(&engine)?;
        std::fs::write(engine.join("data.img"), "persistent volume")?;
        let mut process = std::process::Command::new("/usr/bin/true").spawn()?;
        let pid = process.id();
        assert!(process.wait()?.success());
        let journal = Journal::open(root)?;
        for name in ["a", "b", "c"] {
            let mut project = crate::preview::testing::project(&format!("{name}.localhost"));
            project.identity = name.repeat(64);
            project.root = root.join(name);
            std::fs::write(project.config(root), serde_json::to_vec(&project)?)?;
            let mut state = State::new();
            state.state = "sleeping".into();
            if name != "c" {
                state.state = "ready".into();
                state.binding = Some(serde_json::from_value(json!({
                    "private":[], "network":name, "pid":pid, "engine":"vm",
                    "containers":{"home":name.repeat(64)}, "primary":"home",
                    "ports":[3000,0,0,0], "files":{}
                }))?);
            }
            journal.put(&project.env(), &(project, state))?;
        }
        let saved = journal.read::<Value>()?;
        for expected in [VM_STOPPED, UNVERIFIED] {
            let hub = Hub::new(root.into()).await?;
            let list = hub.request("desktop", "desktop_list", json!({})).await;
            let rows = list["data"]["projects"].as_array().unwrap();
            assert_eq!(rows.len(), 3);
            for row in rows {
                assert_eq!(row["pinned"], true);
                // A failed reconnect must never announce that it succeeded.
                assert_eq!(row["events"].as_array().unwrap().len(), 1);
                assert_eq!(row["can_retire"], false);
                assert!(row["blocker"].as_str().unwrap().contains(expected.reason));
                assert!(
                    row["latest_event"]
                        .as_str()
                        .unwrap()
                        .ends_with(expected.reason)
                );
            }
            for tool in [
                "stack_start",
                "stack_retire",
                "desktop_unpin",
                "desktop_retire",
            ] {
                let result = hub.request("desktop", tool, json!({})).await;
                assert_eq!(result["error"]["code"], "ENGINE_DOWN");
                assert_eq!(result["error"]["next_action"], expected.action);
            }
            assert_eq!(journal.read::<Value>()?, saved);
            assert_eq!(
                std::fs::read_to_string(engine.join("data.img"))?,
                "persistent volume"
            );
            assert!(!engine.join("docker.sock").exists());
            // The VM may be starting or the control socket may be stale.
            std::fs::write(engine.join("dmx.sock"), pid.to_string())?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_removed_project_type_is_skipped_unless_it_was_running() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        let journal = Journal::open(root)?;
        let p = crate::preview::testing::project("old.localhost");
        let mut old = serde_json::to_value(&p)?;
        old["full"] = json!(true);
        std::fs::write(p.config(root), old.to_string())?;
        let mut state = State::new();
        state.state = "sleeping".into();
        for running in [false, true] {
            if running {
                state.state = "ready".into();
                state.binding = Some(serde_json::from_value(json!({
                    "private":[], "network":"old", "pid":1, "engine":"vm",
                    "containers":{"home":"a".repeat(64)}, "primary":"home",
                    "ports":[3000,3001,3002,3003], "files":{}
                }))?);
            }
            journal.put(&p.env(), &(&old, &state))?;
            let saved = journal.read::<Value>()?;
            let hub = Hub::new(root.into()).await?;
            let list = hub.request("desktop", "desktop_list", json!({})).await;
            assert_eq!(list["data"]["projects"], json!([]));
            assert_eq!(
                hub.recovery_pause.map(|pause| pause.reason),
                running.then_some(UNSUPPORTED.reason)
            );
            assert_eq!(journal.read::<Value>()?, saved);
            assert!(p.config(root).is_file());
        }
        Ok(())
    }

    #[test]
    fn interruption_before_binding_cancels_only_pending_work() {
        let mut s = State::new();
        s.state = "starting".into();
        let job = s.job("codex", "start");
        let second = s.job("claude", "start");
        s.reconcile();
        assert!(s.current.is_none() && !s.held());
        assert_eq!(s.state, "sleeping");
        for j in [job, second] {
            assert_eq!(s.jobs[&j].value["state"], "failed");
        }
    }

    fn ready(root: &std::path::Path) -> Arc<Entry> {
        use crate::preview::testing;
        testing::follow_tokio_clock();
        let mut state = State::new();
        state.state = "ready".into();
        let route = Route::new(testing::project("demo.localhost"));
        route.activity.store(now(), SeqCst);
        route.port.store(9, SeqCst);
        Arc::new(Entry {
            shutdown: Default::default(),
            peers: Default::default(),
            journal: Arc::new(Journal::open(root).unwrap()),
            route,
            pool: Arc::new(Pool::new(root)),
            state: Mutex::new(state),
            worker: Mutex::new(None),
            root: root.into(),
            listener: Mutex::new(false),
        })
    }

    #[tokio::test(start_paused = true)]
    async fn active_browser_request_blocks_cleanup_and_preserves_the_route() -> Result<()> {
        let root = tempfile::tempdir()?;
        let entry = ready(root.path());
        entry.route.requests.store(1, SeqCst);
        let reply=entry.retire("desktop","desktop_retire",
            &json!({"confirmed":true,"environment_id":entry.route.p.env(),"request_id":id("req")}),
            Default::default()).await;
        assert_eq!(reply["error"]["code"], "IN_USE");
        assert!(!entry.route.closed.load(SeqCst));
        assert_eq!(entry.route.port.load(SeqCst), 9);
        assert_eq!(entry.state.lock().await.state, "ready");
        Ok(())
    }

    // Reuse a ready checkout through the manager's plan/start flow. With no
    // upstream port, status withholds the URL without contacting a live server.
    async fn leased(root: &std::path::Path) -> (Arc<Entry>, String) {
        let mut e = ready(root);
        let mut p = crate::project::tests::shop(root).unwrap();
        p.port = 443;
        e.state.lock().await.snapshot = p.sources().unwrap().key();
        e.pool.admission.restore(&p, &[]).await;
        Arc::get_mut(&mut e).unwrap().route = Route::new(p);
        let plan = e.call("codex", "stack_plan", &json!({})).await;
        let args = json!({"plan_id":plan["data"]["plan_id"], "request_id":id("req")});
        let start = e.call("codex", "stack_start", &args).await;
        assert_eq!(start["ok"], true, "{start}");
        (e, start["data"]["lease_id"].as_str().unwrap().to_owned())
    }

    async fn release(e: &Arc<Entry>, lease: &str) {
        let args = json!({"lease_id":lease, "request_id":id("req")});
        let reply = e.call("codex", "stack_release", &args).await;
        assert_eq!(reply["data"]["released"], true, "{reply}");
        assert_eq!(reply["data"]["protected"], true, "{reply}");
    }

    #[tokio::test(start_paused = true)]
    async fn timed_pin_persists_then_expires_without_releasing_others() {
        crate::preview::testing::follow_tokio_clock();
        let mut s = State::new();
        assert!(!s.set_pin(Some(60)));
        s.state = "ready".into();
        assert!(!s.set_pin(Some(0)) && !s.set_pin(Some(u64::MAX)));
        assert!(s.set_pin(Some(60)));
        let mut restored: State = serde_json::from_value(json!(s)).unwrap();
        advance(Duration::from_secs(3599)).await;
        assert!(restored.pinned() && !restored.idle(3600, 0));
        restored.start_review();
        s.pinned = true;
        assert!(!s.set_pin(Some(30)));
        advance(Duration::from_secs(1)).await;
        assert!(!restored.pinned() && restored.held());
        assert!(s.pinned());
        advance(Duration::from_secs(1800)).await;
        assert!(restored.idle(5400, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn long_check_alone_holds_the_preview_then_polling_allows_sleep() {
        let dir = tempfile::tempdir().unwrap();
        let (e, lease) = leased(dir.path()).await;
        let key = e.state.lock().await.check_job("codex", "shop.smoke");
        release(&e, &lease).await;
        let monitor = tokio::spawn(e.clone().monitor());
        let args = json!({"job_id":key});
        let poll = || e.call("codex", "stack_status", &args);
        // Only this simulated worker exceeds the 15-minute idle interval.
        // Normal checks retain their 180-second manager deadline.
        let worker = {
            let e = e.clone();
            tokio::spawn(async move {
                e.supervise_check(&key, Duration::from_secs(1500), async {
                    sleep(Duration::from_secs(1200)).await;
                    Ok("Fixture completed".into())
                })
                .await;
            })
        };
        let started = now();
        elapse(1198).await;
        let status = poll().await;
        assert_eq!(status["data"]["state"], "ready");
        assert_eq!(status["data"]["job"]["state"], "running");
        assert_eq!(e.route.activity.load(SeqCst), started);
        worker.await.unwrap();
        let finished = now();
        assert_eq!(finished - started, 1200);
        assert_eq!(e.route.activity.load(SeqCst), finished);
        for delay in [300, 300, 298] {
            elapse(delay).await;
            let status = poll().await;
            assert_eq!(status["data"]["state"], "ready");
            assert_eq!(status["data"]["job"]["state"], "passed");
            assert_eq!(e.route.activity.load(SeqCst), finished);
        }
        sleep(Duration::from_secs(8)).await;
        assert_eq!(poll().await["data"]["state"], "sleeping");
        monitor.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_quiet_review_expires_without_another_idle_interval() {
        use crate::preview::testing::{TYPED, ask};
        let dir = tempfile::tempdir().unwrap();
        let (e, lease) = leased(dir.path()).await;
        e.state.lock().await.start_review();
        release(&e, &lease).await;
        let monitor = tokio::spawn(e.clone().monitor());
        elapse(1798).await;
        let status = e.call("codex", "stack_status", &json!({})).await;
        assert_eq!(status["data"]["state"], "ready");
        assert!(status["data"]["review_until"].is_string());
        sleep(Duration::from_secs(8)).await;
        let status = e.call("codex", "stack_status", &json!({})).await;
        assert_eq!(status["data"]["state"], "sleeping");
        assert!(status["data"]["review_until"].is_null());
        // Stop before dispatching to dmx. Two opens leave one pending
        // wake. The separate Compose test verifies live service responses.
        monitor.abort();
        let _ = monitor.await;
        for _ in 0..2 {
            assert!(
                ask(&e.route, "GET /", TYPED)
                    .await
                    .contains("retry-after: 3")
            );
        }
        let pending = || tokio::time::timeout(Duration::from_millis(1), e.route.wake.notified());
        assert!(pending().await.is_ok());
        assert!(pending().await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_reaps_an_abandoned_lease_without_more_client_calls() {
        let dir = tempfile::tempdir().unwrap();
        let (e, lease) = leased(dir.path()).await;
        let monitor = tokio::spawn(e.clone().monitor());
        elapse(598).await;
        assert!(e.state.lock().await.leases.contains_key(&lease));
        sleep(Duration::from_secs(8)).await;
        {
            let s = e.state.lock().await;
            assert!(s.leases.is_empty() && !s.held());
            assert_eq!(s.state, "ready");
        }
        elapse(300).await;
        assert_eq!(e.state.lock().await.state, "sleeping");
        let args = json!({"lease_id":lease, "request_id":id("req")});
        let expired = e.call("codex", "stack_renew", &args).await;
        assert_eq!(expired["error"]["code"], "LEASE_EXPIRED");
        monitor.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn fifteen_quiet_minutes_stop_a_ready_preview() {
        let dir = tempfile::tempdir().unwrap();
        let e = ready(dir.path());
        let monitor = tokio::spawn(e.clone().monitor());
        let sleep = |s| tokio::time::sleep(Duration::from_secs(s));
        sleep(600).await;
        e.route.activity.store(now(), SeqCst);
        // Activity at ten minutes moves the deadline to 25. A request in
        // flight holds past it. The monitor looks every five seconds.
        sleep(897).await;
        assert_eq!(e.state.lock().await.state, "ready");
        e.route.requests.store(1, SeqCst);
        sleep(60).await;
        assert_eq!(e.state.lock().await.state, "ready");
        e.route.requests.store(0, SeqCst);
        sleep(6).await;
        assert_eq!(e.state.lock().await.state, "sleeping");
        assert_eq!(e.route.port.load(SeqCst), 0);
        monitor.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn an_open_tab_stays_asleep_and_a_refused_open_says_why_once() {
        use crate::preview::testing::{SELF_RELOAD, TYPED, VITE_PING, ask, project};
        let dir = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let mut e = ready(dir.path());
        let mut p = crate::project::tests::shop(repo.path()).unwrap();
        p.port = 443;
        Arc::get_mut(&mut e).unwrap().route = Route::new(p);
        e.route.port.store(9, SeqCst);
        for id in ["b", "c", "d", "e"] {
            let mut other = project("other.localhost");
            other.identity = id.repeat(32);
            e.pool.admission.restore(&other, &[]).await;
        }
        let monitor = tokio::spawn(e.clone().monitor());
        elapse(906).await;
        let events = async || e.state.lock().await.events.len();
        let quiet = events().await;

        // Keep every one-second reconnect. Batch only the manager's Git
        // checks by letting its ticker catch up once a minute.
        for _ in 0..20 {
            let state = e.state.lock().await;
            assert_eq!(state.state, "sleeping");
            for _ in 0..60 {
                let reply = ask(&e.route, "GET /", VITE_PING).await;
                assert!(reply.starts_with("HTTP/1.1 503"));
                assert!(!e.route.waking.load(SeqCst));
                advance(Duration::from_secs(1)).await;
            }
            drop(state);
            sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(e.state.lock().await.state, "sleeping");
        assert_eq!(events().await, quiet);
        assert!(now() - e.route.activity.load(SeqCst) >= 2100);

        // Four other environments use every slot, so this wake is refused.
        let get = "GET /orders?page=2";
        assert!(ask(&e.route, get, TYPED).await.contains("retry-after: 3"));
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let page = ask(&e.route, get, SELF_RELOAD).await;
            assert!(page.starts_with("HTTP/1.1 503") && !page.contains("retry-after:"));
            let s = e.state.lock().await;
            let reason = s.events.back().unwrap().split_once(' ').unwrap().1;
            assert!(page.contains(reason), "{page}");
        }
        assert_eq!(events().await, quiet + 1);
        // Opening it again asks again.
        ask(&e.route, get, TYPED).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(events().await, quiet + 2);
        monitor.abort();
    }
}

const OUTDATED: &str = "Files that an image was built from changed, and the app still runs the older build. Call stack_plan and stack_start to rebuild it.";
/// The key is the same, but its definition isn't. Project settings adopt it for
/// the main worktree. A linked worktree keeps its own approval.
const PROVIDER_CHANGED: &str = "A shared provider changed after this worktree was approved. Choose ••• → Configure project to review and save the change. For a linked worktree, choose Configure environment.";

fn start_failure(reason: &str) -> &'static str {
    if reason.contains("Cradle storage is full") {
        "Cradle ran out of disk space and removed the build files it no longer needs. Try again. If it happens again, free space on your Mac or remove worktrees you no longer use."
    } else if reason.contains("holds Cradle’s data") {
        "Connect the drive that holds Cradle’s data, then try again."
    } else if reason.contains("Cradle’s data is missing") {
        "The folder that holds Cradle’s data is missing. Put it back, then try again."
    } else if reason.contains("Pending recovery") {
        "Restart the manager to verify an interrupted startup."
    } else if reason.contains("Review the existing provider again") {
        PROVIDER_CHANGED
    } else if reason.contains("Existing provider approval changed") {
        // Another key. Only project settings can connect to a new provider.
        "The shared provider approved for this project was replaced or isn't available. Check that the project that owns it is still in Cradle. Then choose ••• → Configure project to review the connection."
    } else if reason.contains("Existing provider has never been started") {
        "The shared provider has never been started. Start the project that owns it, then try again."
    } else if reason.contains("Existing provider image or settings changed") {
        "The shared provider's image or settings changed since it last ran. Start the project that owns it, then try again."
    } else if reason.contains("Existing provider") {
        "Cradle could not verify the shared provider. Start the project that owns it, then try again."
    } else if reason.contains("Choose dmx") {
        "Open Cradle Settings and set up the private dmx runtime."
    } else if reason.contains("engine disk") || reason.contains("Shared service disk changed") {
        "Cradle could not verify the original engine disk. Restore the original disk and its settings together before starting. Do not reset or remove this project."
    } else if reason.contains("disk space")
        || reason.to_lowercase().contains("no space left on device")
    {
        "Insufficient disk space for the private engine. Free space and retry with at least 10 GiB available."
    } else if reason.contains("Service ran out of memory during startup") {
        "A service ran out of memory during startup. Check its mem_limit in Compose or estimate_mib in cradle.toml before retrying."
    } else if reason.contains("Compose healthcheck failed") {
        "A Compose service failed its readiness check. Check its CMD test and dependency."
    } else if reason.contains("HTTP readiness failed") {
        "A service failed its HTTP readiness check. Check its port, path and memory limit. The image needs curl, wget or Node."
    } else if reason.contains("It ended by itself") {
        "A service stopped by itself. If it should finish before another one starts, use condition: service_completed_successfully in that one's depends_on. Otherwise check its command."
    } else if reason.contains("A service that runs once") {
        "A service that runs once, such as a migration, ended with an error. Check its command and the services it needs."
    } else if reason.contains("Docker's build tool") {
        "Cradle couldn't download Docker's build tool, which it needs for the first build. Check your internet connection and try again."
    } else if reason.contains("App ran out of memory") {
        "The app was stopped, most likely because it ran out of memory. Set a higher mem_limit for it in compose.yaml."
    } else if reason.contains("App exited") {
        "The app stopped before it answered. Check its command in compose.yaml."
    } else if reason.contains("App never answered") {
        "The app is running but didn't answer. Check that it listens on 0.0.0.0, not 127.0.0.1, and on the port in compose.yaml."
    } else if reason.contains("The setup command") {
        "A setup command under x-cradle failed. Run it inside the shared service to see why, and check that it uses CRADLE_NAME."
    } else if reason.contains("Build context") || reason.contains("Compose build") {
        "A local image build failed. Cradle copies only files that are in Git, without ones that usually hold secrets."
    } else if reason.contains("volume") {
        "Review volume declarations and ownership before starting this service."
    } else if reason.contains("App settings") {
        "A setting that this project reads is missing. Compare .env and its env_file files with the Compose file."
    } else if reason.contains("HTTPS") || reason.contains("certificate") {
        "HTTPS verification failed. Review local trust and port availability."
    } else if reason.contains("Source changed") {
        "Source changed during startup. Replan."
    } else if reason.contains("Image pull failed") {
        "Could not pull an image. Check its name and tag, and your internet connection."
    } else if reason.contains("Engine was not empty")
        || reason.contains("Unexpected container for a sleeping environment")
        || reason.contains("Could not remove a container that never started")
    {
        "Cradle's private engine holds a container that Cradle can't match to an environment, so this start stopped. Try again. If it keeps happening, report it as a Cradle bug."
    } else if reason.contains("private engine timed out") || reason.contains("startup timed out") {
        "Cradle's private engine took too long to answer. Your Mac may be busy or low on disk space. Try again."
    } else if reason.contains("Cannot connect to the Docker daemon") {
        "Cradle's private engine stopped during this start. Try again."
    } else {
        "Unable to start the private container. Check the Docker CLI, local ports and project files."
    }
}

#[cfg(test)]
mod diagnostics {
    #[test]
    fn http_readiness_failure_points_to_the_service_without_including_probe_output() {
        let message = super::start_failure("HTTP readiness failed for assets. Private detail");
        assert!(message.contains("HTTP readiness") && message.contains("memory limit"));
        assert!(!message.contains("Private detail"));
    }

    #[test]
    fn provider_trouble_names_the_action_that_fixes_it() {
        for (reason, expected, review) in [
            (
                "Existing provider approval changed: Review the existing provider again in Cradle.",
                "changed after this worktree was approved",
                true,
            ),
            (
                "Existing provider approval changed: Configure library.store with share: project in another repository on this manager first.",
                "replaced or isn't available",
                true,
            ),
            (
                "Existing provider could not be resumed: Existing provider has never been started",
                "never been started",
                false,
            ),
            (
                "Existing provider could not be resumed: Existing provider image or settings changed",
                "since it last ran",
                false,
            ),
            (
                "Existing provider checkout changed",
                "could not verify the shared provider",
                false,
            ),
        ] {
            let message = super::start_failure(reason);
            assert!(message.contains(expected), "{message}");
            assert_eq!(message.contains("Configure project"), review, "{message}");
            assert_eq!(message.contains("Start the project"), !review, "{message}");
        }
    }

    #[test]
    fn missing_or_changed_disk_explains_recovery_without_exposing_paths() {
        for reason in [
            "Restore the original Cradle engine disk before starting. /private/path",
            "Invalid engine disk record",
            "The engine disk changed. Restore the original disk before starting.",
            "Shared service disk changed",
        ] {
            let message = super::start_failure(reason);
            assert!(message.contains("Restore the original disk"));
            assert!(!message.contains("/private"));
        }
    }

    #[test]
    fn disk_failure_has_priority_over_incidental_volume_advice() {
        let message = super::start_failure(
            "dmx failed. FAIL disk space 9 GiB free. Images and volumes live in the VM",
        );
        assert!(message.contains("disk space") && message.contains("10 GiB"));
        // Go and others write it in lower case.
        let full = "Compose build failed.: write _pkg_.a: no space left on device";
        assert_eq!(super::start_failure(full), message);
        assert!(super::start_failure("Unverified volume").contains("volume declarations"));
    }

    #[test]
    fn engine_trouble_is_not_blamed_on_the_project() {
        for (reason, expected) in [
            ("Engine was not empty", "can't match to an environment"),
            (
                "api: Unexpected container for a sleeping environment",
                "can't match to an environment",
            ),
            (
                "Could not remove a container that never started: Docker CLI failed: /private/path",
                "can't match to an environment",
            ),
            ("api: private engine timed out", "too long to answer"),
            ("dmx startup timed out", "too long to answer"),
            (
                "Docker CLI failed. Cannot connect to the Docker daemon at unix:///private/x",
                "engine stopped",
            ),
        ] {
            let message = super::start_failure(reason);
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains("/private") && !message.contains("project files"));
        }
        // A slow download still points to the image.
        let pull = "Image pull failed: private engine timed out";
        assert!(super::start_failure(pull).contains("internet connection"));
    }
}
