//! Require a fresh native confirmation for either direction of a change.
//! A webview can select an opaque choice, never supply consumer names.
use super::*;

pub(super) fn selection(action: &str) -> Option<&str> {
    action
        .strip_prefix("dataset-")
        .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(super) async fn review(bridge: &Path, token: &str) -> Result<&'static str> {
    let list = call_at(bridge, &["--list"]).await?;
    let row = list["data"]["projects"]
        .as_array()
        .context("Refresh the checkout list.")?
        .iter()
        .filter_map(|p| p["datasets"].as_array())
        .flatten()
        .find(|v| v["token"] == token)
        .context("Data access changed. Review the consumers again.")?;
    let summary = row["summary"].as_str().context("Missing data consumers")?;
    let prompt = if row["active"] == true {
        "End shared access? Each checkout returns to its private data at its next start. Cradle keeps the shared dataset."
    } else {
        "Give both checkouts read and write access to a new common dataset? Both can change or delete the same records. Only approve trusted applications without destructive startup scripts or migrations. Cradle disables automated checks until sharing ends."
    };
    let message = format!("{prompt}\n\nConsumers\n{summary}");
    let response=Command::new("/usr/bin/osascript")
        .args(["-e","on run argv","-e",r#"display dialog (item 1 of argv) with title "Cradle · Shared data" buttons {"Cancel", "Continue"} default button "Cancel" cancel button "Cancel" with icon caution"#,"-e","end run","--",&message]).output().await?;
    if !response.status.success() {
        return Ok("Data access unchanged.");
    }
    call_at(bridge, &["--dataset", token, "--confirmed-in-desktop"]).await?;
    Ok("Updated data access for both checkouts.")
}

#[cfg(test)]
mod tests {
    #[test]
    fn select_only_exact_data_tokens() {
        let token = "a".repeat(64);
        let action = format!("dataset-{token}");
        assert_eq!(super::selection(&action), Some(token.as_str()));
        assert!(super::selection("dataset-").is_none());
        assert!(super::selection(&format!("{action}/")).is_none());
        assert!(super::selection(&format!("dataset-{}", ".".repeat(64))).is_none());
    }
}
