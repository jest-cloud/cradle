//! A webview can only submit proposed TOML for a destination chosen by native
//! code. Keep the exact reviewed bytes and the bridge's approval nonce here.
use super::*;

impl Projects {
    pub(super) async fn configuration(&mut self, action: &str) -> Result<Value> {
        if matches!(action, "config-machine" | "config-project") {
            self.candidate = None;
            let machine = action == "config-machine";
            let path = if machine {
                String::new()
            } else if let Some(path) = select("Select a project folder").await? {
                path
            } else {
                return Ok(json!({"kind":"project-note","note":"No project selected."}));
            };
            let manager = bridge()?;
            let kind = if machine { "machine" } else { "project" };
            let project = call_at(&manager, &["--configuration", kind, &path]).await?;
            self.candidate = Some(Candidate {
                scope: None,
                path,
                manager,
                link: vec![],
                project: project.clone(),
            });
            return Ok(project);
        }
        let c = self
            .candidate
            .as_mut()
            .context("Choose a destination first")?;
        ensure!(
            c.project["kind"] == "configuration" && c.manager == bridge()? && c.scope.is_none(),
            "Reopen this configuration"
        );
        let kind = if c.project["machine"] == true {
            "machine"
        } else {
            "project"
        };
        let revision = c.project["revision"]
            .as_str()
            .context("Reopen this configuration")?;
        let mut args = vec!["--configuration", kind, &c.path, revision];
        if let Some(text) = action.strip_prefix("config-preview-") {
            ensure!(
                text.len() <= 65536 && !text.contains('\0'),
                "Choose up to 64 KiB of TOML"
            );
            args.push(text);
            match call_at(&c.manager, &args).await {
                Ok(value) => c.project = value,
                Err(error) => {
                    c.project["approval"] = Value::Null;
                    c.project["draft"] = json!(text);
                    c.project["error"] = json!(error.to_string());
                }
            }
            return Ok(c.project.clone());
        }
        if action == "config-edit" {
            c.project["approval"] = Value::Null;
            return Ok(c.project.clone());
        }
        ensure!(action == "config-save", "Review this change again");
        args.push(c.project["draft"].as_str().context("Missing draft")?);
        args.push(
            c.project["approval"]
                .as_str()
                .context("Review the changes before saving")?,
        );
        let result = call_at(&c.manager, &args).await?;
        ensure!(result["saved"] == true, "Could not confirm this save");
        self.candidate = None;
        Ok(
            json!({"kind":"project-note","note":"Settings saved. Choose Add project to apply changes to an existing project. Running services are unchanged."}),
        )
    }
}
