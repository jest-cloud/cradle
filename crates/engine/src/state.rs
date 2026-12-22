//! Locate a desktop bridge's state without creating or changing it.
use anyhow::{Context, Result, ensure};
use std::path::{Path, PathBuf};

// An installed app can be replaced or run read-only, so its state lives with
// the user. Development builds keep everything inside their checkout.
pub fn installed_state(home: &Path) -> PathBuf {
    home.join("Library/Application Support/Cradle")
}
pub fn state_dir(exe: &Path, home: Option<&Path>) -> Result<PathBuf> {
    let dir = exe.parent().context("missing executable directory")?;
    if !dir.ends_with("Contents/Helpers") {
        return Ok(dir.join("state"));
    }
    // Clients and the manager store this path. macOS runs a quarantined app
    // from a random folder until the user moves it.
    ensure!(
        !exe.starts_with("/Volumes")
            && !exe
                .components()
                .any(|c| c.as_os_str() == "AppTranslocation"),
        "Drag Cradle to the Applications folder in Finder, then open it again. If it is already there, drag it out and back."
    );
    Ok(installed_state(home.context("missing home")?))
}
