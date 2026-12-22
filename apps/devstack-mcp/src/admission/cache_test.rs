//! Exercise actual admission and both private-engine GETs on a disposable
//! socket. No project sources, running Docker daemon or test VM required.
use super::*;
use crate::{preview::testing::project, project::private_dir};
use anyhow::Result;
use std::{
    fs,
    sync::{Arc, RwLock},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

type Images = Arc<RwLock<BTreeMap<String, Value>>>;

fn serve(engine: &Path) -> Result<Images> {
    private_dir(engine)?;
    // A live engine must report the same ceiling as the saved limits.
    let config = json!({"shares":[],"lan":false,"direct":false,"publish":"localhost",
        "resources":"cooperative","memory_mib":DEFAULT_MANAGED_MIB});
    fs::write(engine.join("config.json"), config.to_string())?;
    let listener = UnixListener::bind(engine.join("docker.sock"))?;
    let images = Images::default();
    let available = images.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let mut socket = BufReader::new(stream);
            let mut first = String::new();
            socket.read_line(&mut first).await.unwrap();
            let mut line = String::new();
            while socket.read_line(&mut line).await.unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            let (status, body) = if first == "GET /v1.41/containers/json HTTP/1.1\r\n" {
                ("200 OK", json!([]))
            } else {
                let tag = first
                    .strip_prefix("GET /v1.41/images/")
                    .unwrap()
                    .strip_suffix("/json HTTP/1.1\r\n")
                    .unwrap();
                match available.read().unwrap().get(tag).cloned() {
                    Some(image) => ("200 OK", image),
                    None => ("404 Not Found", json!({})),
                }
            };
            let body = body.to_string();
            let response = format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
    });
    Ok(images)
}

fn fixture(root: &Path, package: &str) -> Result<String> {
    fs::create_dir_all(root)?;
    fs::write(root.join("package.json"), package)?;
    fs::write(root.join("package-lock.json"), "{}")?;
    let digest = hash([package, "{}"].concat());
    Ok(format!("cradle-deps:lock-{}", &digest[..32]))
}

fn record(tag: &str) -> Value {
    json!({"Id": format!("sha256:{}", hash(tag)), "RepoTags": [tag]})
}

#[tokio::test]
async fn a_cached_image_clears_the_54_mib_shortfall() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let a = Admission::new(&root);
    let images = serve(&a.engine)?;
    a.restore(&project("live.localhost"), &[]).await;
    let limits = Limits {
        workload_mib: 3258,
        ..Limits::default()
    };
    limits.save(&root)?;
    let mut second = project("second.localhost");
    second.identity = "b".repeat(32);
    second.root = root.join("second");
    let tag = fixture(&second.root, r#"{"name":"second"}"#)?;
    let cold = a.quote(&second, false, false, &[]).await;
    assert_eq!((cold.cost, cold.left), (1912, 1858));
    assert!(cold.blocked.unwrap().contains("Short by 54 MiB"));
    images.write().unwrap().insert(tag.clone(), record(&tag));
    let warm = a.quote(&second, false, false, &[]).await;
    assert!(warm.blocked.is_none());
    assert_eq!((warm.cost, warm.left), (1400, 1858));
    let reason = warm.placements[0]["reason"].as_str().unwrap();
    assert!(reason.contains("Verified cached"));
    // Losing a warm image before start must restore the allowance.
    images.write().unwrap().remove(&tag);
    let stale = a.quote(&second, false, true, &[]).await;
    assert!(stale.blocked.unwrap().contains("54 MiB"));
    assert!(matches!(a.build(&second).await, Build::None));
    images.write().unwrap().insert(tag.clone(), record(&tag));
    a.critical.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(
        a.quote(&second, true, true, &[])
            .await
            .blocked
            .unwrap()
            .contains("critical")
    );
    a.critical.store(false, std::sync::atomic::Ordering::SeqCst);
    let wake = a.quote(&second, true, true, &[]).await;
    assert!(wake.blocked.is_none());
    assert_eq!(wake.cost, 1400);
    assert!(matches!(a.build(&second).await, Build::Cached { tag: cached, .. } if cached == tag));
    assert_eq!(a.remaining().await, Some(458));
    Ok(())
}

#[tokio::test]
async fn missing_invalid_or_changed_inputs_cannot_waive_scratch() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let a = Admission::new(&root);
    let mut p = project("demo.localhost");
    p.root = root.join("app");
    let tag = fixture(&p.root, "{}")?;
    assert_eq!(a.quote(&p, false, false, &[]).await.cost, 1400 + BUILD_MIB);
    assert!(!a.engine.exists());
    let images = serve(&a.engine)?;
    for bad in [json!({"Id":"bad", "RepoTags":[tag]}), record("other")] {
        images.write().unwrap().insert(tag.clone(), bad);
        assert_eq!(a.quote(&p, false, false, &[]).await.cost, 1400 + BUILD_MIB);
    }
    images.write().unwrap().insert(tag.clone(), record(&tag));
    assert_eq!(a.quote(&p, false, false, &[]).await.cost, 1400);
    assert_eq!(a.dashboard(&p, false, &[], true).await.cost, 1400);
    // Even an exact matching image cannot authorize a cache read from a
    // replacement at a formerly enrolled path.
    let missing = a.dashboard(&p, false, &[], false).await;
    assert_eq!(missing.cost, 1400 + BUILD_MIB);
    assert_eq!(missing.placements.len(), 1);
    fs::write(p.root.join("package-lock.json"), r#"{"version":"2"}"#)?;
    assert_eq!(a.quote(&p, false, true, &[]).await.cost, 1400 + BUILD_MIB);
    assert!(matches!(a.build(&p).await, Build::Reserved));
    Ok(())
}
