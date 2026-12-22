//! Native selection owns every file path. The webview receives status only.
use super::{Command, Result, call, ensure};

pub(super) async fn setup(action: &str) -> Result<&'static str> {
    let mode = action.strip_prefix("runtime-").unwrap();
    let mut args = vec!["--setup-runtime", mode, "--confirmed-in-desktop"];
    let selected;
    if mode == "local" {
        let out = Command::new("/usr/bin/osascript")
            .args([
                "-e",
                r#"POSIX path of (choose file with prompt "Choose lighter-0.13.11-arm64.tar.gz")"#,
            ])
            .output()
            .await?;
        if String::from_utf8_lossy(&out.stderr).contains("(-128)") {
            return Ok("Setup cancelled.");
        }
        ensure!(out.status.success(), "Could not open the file chooser.");
        selected = String::from_utf8(out.stdout)?;
        args.push(selected.trim_end_matches('\n'));
    }
    let result = call(&args).await?;
    ensure!(result["ok"] == true, "Could not verify Lighter.");
    Ok("Runtime check passed. The test VM has stopped. Check local HTTPS before adding a checkout.")
}

use super::{Context, Path, PathBuf, Value, call_at, json};

pub(super) struct Review {
    manager: PathBuf,
    id: String,
    service: String,
    token: String,
}
impl Review {
    pub(super) async fn apply(self, manager: &Path, id: &str) -> Result<()> {
        ensure!(
            self.manager == manager && self.id == id,
            "The reviewed manager or checkout changed."
        );
        call_at(
            manager,
            &[
                "--apply-private",
                id,
                &self.service,
                &self.token,
                "--confirmed-in-desktop",
            ],
        )
        .await?;
        Ok(())
    }
}
fn index(verb: &str, action: &str) -> Option<usize> {
    verb.strip_prefix(action)?
        .parse::<usize>()
        .ok()
        .filter(|i| *i < 128)
}
pub(super) fn valid(verb: &str) -> bool {
    matches!(verb, "diagnose" | "applyprivate")
        || index(verb, "private").is_some()
        || index(verb, "retry").is_some()
}
pub(super) async fn inspect(
    verb: &str,
    p: &Value,
    id: &str,
    manager: &Path,
    scope: Option<&str>,
    review: &mut Option<Review>,
) -> Result<Value> {
    ensure!(
        p["diagnostics"] == true,
        "Update this manager to review services."
    );
    if let Some(i) = index(verb, "private") {
        let service = p["private_options"][i]
            .as_str()
            .context("Choose a shared service.")?;
        let mut reply = call_at(manager, &["--impact", id, service]).await?;
        let mut data = reply["data"].take();
        let token = data["token"]
            .take()
            .as_str()
            .context("Missing plan")?
            .to_owned();
        *review = Some(Review {
            manager: manager.into(),
            id: id.into(),
            service: service.into(),
            token,
        });
        return Ok(json!({"kind":"placement","scope":scope,"id":id,"details":data}));
    }
    let mut args = vec!["--diagnose", id];
    if let Some(i) = index(verb, "retry") {
        let service = p["compose"][i]["service"]
            .as_str()
            .context("Choose an active service.")?;
        args = vec!["--retry-service", id, service, "--confirmed-in-desktop"];
    }
    let reply = call_at(manager, &args).await?;
    Ok(json!({"kind":"diagnosis","scope":scope,"id":id,"details":reply["data"]}))
}
