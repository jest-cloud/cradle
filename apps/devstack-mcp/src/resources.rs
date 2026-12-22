//! Desktop-only accounting for ready checkouts. Container IDs stay local.
//! A name alone is never enough to attribute memory to a checkout.
use anyhow::{Context, Result, ensure};
use cradle_engine::usage::{Meter, lighter_footprint, match_services};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

async fn read(engine: &Path, projects: &[Value]) -> Result<Value> {
    let meter = Meter::new(engine)?;
    let before = meter.inventory().await?;
    let slots = match_services(projects, &before)?;
    ensure!(!slots.is_empty());
    let ids = slots.keys().cloned().collect::<Vec<_>>();
    let (samples, host) = tokio::join!(meter.memory(&ids), lighter_footprint(engine));
    let samples = samples?;
    let after = meter.inventory().await?;
    ensure!(
        slots == match_services(projects, &after)?,
        "Checkout changed during measurement"
    );
    let mut total = 0u64;
    let mut services = Vec::new();
    for (id, (owner, name)) in slots {
        let bytes = *samples.get(&id).context("Missing measurement")?;
        total = total.checked_add(bytes).context("Invalid total")?;
        services.push(json!({"owner":owner,"name":name,"bytes":bytes}));
    }
    Ok(
        json!({"at":crate::preview::now(),"services":services,"container_bytes":total,
        "host_bytes":host,"excluded":after.len()-ids.len()}),
    )
}

pub async fn snapshot(state: &Path, projects: &[Value]) -> Option<Value> {
    if !projects.iter().any(|p| p["state"] == "ready") {
        return None;
    }
    tokio::time::timeout(
        Duration::from_secs(3),
        read(&state.join("engine"), projects),
    )
    .await
    .ok()?
    .ok()
}
