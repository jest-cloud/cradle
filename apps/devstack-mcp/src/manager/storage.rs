//! Move the engine's disk to another folder. The engine has to be stopped for
//! the whole copy, which can take minutes, so the app follows the progress.
use super::*;
use crate::storage::Move;
use std::path::Path;

#[derive(Default)]
struct Status {
    active: Option<Arc<Move>>,
    error: Option<String>,
}
#[derive(Default)]
pub(super) struct Moves {
    status: std::sync::Mutex<Status>,
    chosen: tokio::sync::Notify,
}
impl Moves {
    fn status(&self) -> std::sync::MutexGuard<'_, Status> {
        self.status.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(super) fn view(&self) -> Value {
        let status = self.status();
        json!({"active":status.active.as_ref().map(|m| m.status()),"error":status.error})
    }
    pub(super) fn cancel(&self) {
        if let Some(active) = &self.status().active {
            active.cancel.store(true, SeqCst);
        }
    }
}

impl Hub {
    /// Check the folder and reply at once. The move itself runs by itself.
    pub(super) async fn choose_storage(&self, a: &Value) -> Value {
        if a["cancel"] == true {
            self.moves.cancel();
            return ok(json!({"cancelled":true}));
        }
        let folder = match &a["folder"] {
            Value::Null => None,
            Value::String(path) if Path::new(path).is_absolute() => Some(PathBuf::from(path)),
            _ => return fail("INVALID_POLICY", "Choose a folder or a drive."),
        };
        if self.recovery_pause.is_some() || self.pool.admission.recovery_required() {
            return fail(
                "ENGINE_DOWN",
                "Check engine recovery in Projects before moving Cradle’s data.",
            );
        }
        if self.shutdown.try_read().is_err() || self.moves.status().active.is_some() {
            return fail("IN_USE", PAUSED);
        }
        let root = self.root.clone();
        let planned =
            tokio::task::spawn_blocking(move || Move::plan(&root, folder.as_deref())).await;
        let plan = match planned {
            Ok(Ok(plan)) => Arc::new(plan),
            Ok(Err(error)) => return fail("INVALID_POLICY", &error.to_string()),
            Err(_) => return fail("INVALID_POLICY", "Could not check that folder."),
        };
        let mut status = self.moves.status();
        if status.active.is_some() {
            return fail("IN_USE", PAUSED);
        }
        *status = Status {
            active: Some(plan.clone()),
            error: None,
        };
        drop(status);
        self.moves.chosen.notify_one();
        ok(plan.status())
    }

    pub(crate) async fn watch_moves(self: Arc<Self>) {
        loop {
            self.moves.chosen.notified().await;
            let Some(plan) = self.moves.status().active.clone() else {
                continue;
            };
            let error = self.move_storage(plan).await.err();
            if let Some(error) = &error {
                eprintln!("Could not move Cradle's data: {error}");
            }
            *self.moves.status() = Status {
                active: None,
                error,
            };
        }
    }

    async fn move_storage(&self, plan: Arc<Move>) -> Result<(), String> {
        let stopping = self.shutdown.write().await;
        if *stopping {
            return Err("Cradle is quitting.".into());
        }
        let _changes = self.changes.lock().await;
        let entries: Vec<_> = self.entries.lock().await.values().cloned().collect();
        let running = self.running().await;
        let moved = match self.stop_engine(&entries).await {
            Ok(()) => {
                let root = self.root.clone();
                tokio::task::spawn_blocking(move || plan.run(&root))
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|done| done.map_err(|e| format!("{e:#}")))
            }
            Err(reply) => Err(reply["error"]["message"]
                .as_str()
                .unwrap_or("Could not stop the engine.")
                .to_owned()),
        };
        // Whether or not it worked, one complete engine is in place.
        self.bring_back(running).await;
        moved
    }
}
