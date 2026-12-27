//! Undo what an installed copy of Cradle changed on this Mac. Every step can
//! run again after a failure, and the data goes last. Development builds keep
//! their state in the checkout and never use this.
use crate::{authority, setup};
use anyhow::{Context, Result, ensure};
use cradle_engine::machine::Machine;
use serde_json::{Value, json};
use std::{fs, path::Path, path::PathBuf, time::Duration};

pub async fn run(state: &Path, keep_data: bool) -> Result<Value> {
    let home = PathBuf::from(std::env::var_os("HOME").context("Missing home")?);
    ensure!(
        state == crate::installed_state(&home),
        "Only an installed copy of Cradle can uninstall itself."
    );
    if !keep_data {
        crate::storage::check(state)?;
    }
    let _stopped = crate::stop_manager(state)
        .await
        .context("Sleep active environments before uninstalling.")?;
    // The VM exits shortly after its manager. Never delete a disk in use.
    for attempt in 0..40 {
        if !Machine::active(&state.join("engine"))? {
            break;
        }
        ensure!(
            attempt < 39,
            "The private engine is still running. Nothing was removed."
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    for client in ["codex", "claude"] {
        setup::client(state, client, "--unpair")?;
        setup::skills(&home, state, client, false)?;
    }
    if state.join("authority").try_exists()? {
        authority::change(state, true)?;
    }
    if !keep_data {
        crate::storage::erase(state).context("Could not remove Cradle’s data.")?;
        fs::remove_dir_all(state).context("Could not remove Cradle’s data.")?;
    }
    Ok(json!({"uninstalled":true,"data_kept":keep_data}))
}
