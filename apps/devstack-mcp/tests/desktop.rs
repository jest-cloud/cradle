//! Simulate a linked manager stopping after the host discovered it.
use std::{fs, process::Command};

#[test]
fn desktop_refresh_cannot_restart_a_stopped_manager() {
    let root = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let bridge = root.path().join("devstack-mcp");
    fs::copy(env!("CARGO_BIN_EXE_devstack-mcp"), &bridge).unwrap();
    for action in ["--list", "--summary"] {
        let result = Command::new(&bridge)
            .env("CRADLE_RUNNING_ONLY", "1")
            .arg(action)
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("no longer running"));
        assert!(!root.path().join("state/cradle.sock").exists());
    }
}
