//! E14 and E15. Exercise the manager's renewal interval, mkcert and real loopback TLS.
//! Only the Tokio timer advances. Certificate validation always uses wall time.
use super::*;
use crate::{authority, preview::testing};
use anyhow::Context;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, client::conn::http1};
use hyper_util::rt::TokioIo;
use std::{fs, path::Path, process::Command};
use tokio::{
    net::{TcpListener, TcpStream},
    time::{advance, pause, resume, timeout},
};
use tokio_rustls::{
    TlsConnector,
    rustls::{
        ClientConfig, RootCertStore,
        pki_types::{CertificateDer, pem::PemObject},
    },
};

fn expiring_leaf(ca: &Path, state: &Path, host: &str) -> Result<PathBuf> {
    let dir = state.join("tls").join(host);
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("extensions"),
        format!(
            "subjectAltName=DNS:{host}\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n"
        ),
    )?;
    let csr = Command::new("/usr/bin/openssl")
        .current_dir(&dir)
        .args([
            "req",
            "-new",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-keyout",
            "key.pem",
            "-out",
            "leaf.req",
            "-subj",
            &format!("/CN={host}"),
        ])
        .output()?;
    ensure!(
        csr.status.success(),
        "Could not generate a test certificate request"
    );
    let cert = Command::new("/usr/bin/openssl")
        .current_dir(&dir)
        .args(["x509", "-req", "-in", "leaf.req", "-CA"])
        .arg(ca.join("rootCA.pem"))
        .arg("-CAkey")
        .arg(ca.join("rootCA-key.pem"))
        .args([
            "-set_serial",
            "1",
            "-sha256",
            "-days",
            "1",
            "-extfile",
            "extensions",
            "-out",
            "cert.pem",
        ])
        .output()?;
    ensure!(
        cert.status.success(),
        "Could not issue a one-day test identity"
    );
    Ok(dir.join("cert.pem"))
}

// A SendRequest is tied to one TLS connection, with no pool or retry path.
type Connection = http1::SendRequest<Full<Bytes>>;
async fn connect(url: &str, ca: &Path, expected: &CertificateDer<'_>) -> Result<Connection> {
    let uri: hyper::Uri = url.parse()?;
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from_pem_file(ca.join("rootCA.pem"))?)?;
    let config = ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tcp = TcpStream::connect(("127.0.0.1", uri.port_u16().unwrap())).await?;
    let stream = TlsConnector::from(Arc::new(config))
        .connect(uri.host().unwrap().to_owned().try_into()?, tcp)
        .await?;
    assert_eq!(
        &stream.get_ref().1.peer_certificates().unwrap()[0],
        expected
    );
    let (client, connection) = http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(connection);
    Ok(client)
}

async fn request(client: &mut Connection, url: &str, mode: &str) -> Result<Bytes> {
    let req = Request::get("/")
        .header("host", url.strip_prefix("https://").unwrap())
        .header("sec-fetch-mode", mode)
        .header(
            "sec-fetch-dest",
            if mode == "navigate" {
                "document"
            } else {
                "empty"
            },
        )
        .body(Full::new(Bytes::new()))?;
    let reply = client.send_request(req).await?;
    assert_eq!(reply.status(), 503);
    Ok(reply.into_body().collect().await?.to_bytes())
}

async fn jump(seconds: u64) {
    // Resume before doing network I/O so Tokio cannot skip past socket timeouts.
    pause();
    advance(Duration::from_secs(seconds)).await;
    resume();
}

#[tokio::test]
#[ignore = "requires installed mkcert, macOS security and openssl"]
async fn timed_renewal_keeps_the_connection_and_sleeping_url() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let state = dir.path();
    let ca = authority::test_root(state)?;
    assert_eq!(authority::status(state), "existing");
    let repo = tempfile::tempdir()?;
    let mut p = crate::project::tests::landing(repo.path())?;
    let tcp = TcpListener::bind(("127.0.0.1", 0)).await?;
    p.port = tcp.local_addr()?.port();
    let url = p.url();
    let leaf = expiring_leaf(&ca, state, &p.host)?;
    let old = CertificateDer::from_pem_file(&leaf)?;
    // Even an unintended wake must never launch a VM from this fixture.
    p.manifest.push_str("-changed");
    let hub = Hub::new(state.into()).await?;
    let mut saved = State::new();
    saved.state = "sleeping".into();
    saved.activity = now() - 3600;
    let last_activity = saved.activity;
    let entry = Entry::new(p.clone(), &hub, saved);
    let route = &entry.route;
    let gateway = testing::serve_existing(state, route, tcp).await?;
    // A failed attempt must leave the valid identity on disk and in service.
    let key = ca.join("rootCA-key.pem");
    let offline = ca.join("offline.pem");
    fs::rename(&key, &offline)?;
    assert!(route.listen(state).await.is_err());
    assert_eq!(CertificateDer::from_pem_file(&leaf)?, old);
    fs::rename(offline, key)?;
    *entry.listener.lock().await = true;
    let monitor = tokio::spawn(entry.clone().monitor());
    tokio::task::yield_now().await;

    // Establish the original connection just before the six-hour tick.
    jump(6 * 3600 - 30).await;
    let mut original = connect(&url, &ca, &old).await?;
    assert_eq!(
        request(&mut original, &url, "cors").await?,
        "Environment is asleep"
    );
    jump(31).await;
    let renewed = timeout(Duration::from_secs(5), async {
        loop {
            let cert = CertificateDer::from_pem_file(&leaf).unwrap();
            if cert != old {
                return cert;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("manager did not renew the one-day certificate")?;
    let mut fresh = connect(&url, &ca, &renewed).await?;
    for client in [&mut original, &mut fresh] {
        assert_eq!(
            request(client, &url, "cors").await?,
            "Environment is asleep"
        );
    }
    assert_eq!(route.activity.load(SeqCst), last_activity);
    assert_eq!(entry.state.lock().await.state, "sleeping");
    assert!(!route.waking.load(SeqCst));
    monitor.abort();
    gateway.abort();
    assert!(gateway.await.unwrap_err().is_cancelled());
    testing::forget_listener(p.port).await;
    drop((original, fresh));

    // Rebind the original address and check the new leaf is reused. Observe
    // the wake notification directly, without a worker or a live application.
    let restored = Route::new(p);
    restored.listen(state).await?;
    let mut reopened = connect(&url, &ca, &renewed).await?;
    assert_eq!(
        request(&mut reopened, &url, "cors").await?,
        "Environment is asleep"
    );
    assert!(!restored.waking.load(SeqCst));
    assert_eq!(
        request(&mut reopened, &url, "navigate").await?,
        include_str!("../preview-start.html")
    );
    timeout(Duration::from_secs(1), restored.wake.notified()).await?;
    assert!(restored.waking.load(SeqCst));
    testing::forget_listener(restored.p.port).await;
    Ok(())
}

async fn ready_preview(
    root: &Path,
    repo: &Path,
) -> Result<(Hub, Arc<Entry>, String, tokio::task::JoinHandle<()>)> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    ensure!(
        authority::status(root) == "existing",
        "Use an already trusted local authority"
    );
    let mut p = crate::project::tests::landing(repo)?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    p.port = listener.local_addr()?.port();
    drop(listener);
    let hub = Hub::new(root.into()).await?;
    let mut saved = State::new();
    saved.state = "ready".into();
    saved.snapshot = p.sources()?.key();
    let lease = crate::project::id("lease");
    saved.leases.insert(
        lease.clone(),
        Lease {
            owner: "codex".into(),
            end: now() + 600,
        },
    );
    let entry = Entry::new(p.clone(), &hub, saved);
    let server = TcpListener::bind(("127.0.0.1", 0)).await?;
    entry.route.port.store(server.local_addr()?.port(), SeqCst);
    let upstream = tokio::spawn(async move {
        while let Ok((mut stream, _)) = server.accept().await {
            tokio::spawn(async move {
                let mut request = vec![0u8; 8192];
                let mut n = 0;
                while n < request.len() && !request[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(size) = stream.read(&mut request[n..]).await else {
                        return;
                    };
                    if size == 0 {
                        return;
                    }
                    n += size;
                }
                let _=stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 7\r\nConnection: close\r\n\r\nrenewal").await;
            });
        }
    });
    entry.route.listen(root).await?;
    *entry.listener.lock().await = true;
    Ok((hub, entry, lease, upstream))
}

#[tokio::test]
#[ignore = "requires existing local mkcert trust and the macOS verifier"]
async fn untrusted_preview_blocks_handoff_until_repaired() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = tempfile::tempdir()?;
    let (_hub, entry, lease, upstream) = ready_preview(dir.path(), repo.path()).await?;
    let route = &entry.route;
    let url = route.p.url();
    route.verify().await?;

    let handoff = || {
        json!({
            "worktree":route.p.root, "lease_id":lease, "request_id":crate::project::id("req")
        })
    };
    let original = handoff();
    let receipt = entry.call("codex", "stack_handoff", &original).await;
    assert_eq!(receipt["data"]["urls"][0], url);
    let until = entry.state.lock().await.review;

    // Only the issuing thread recognizes this disposable authority. The
    // manager and its curl probe continue to use the unchanged platform trust.
    let temporary = tempfile::tempdir()?;
    let runtime = tokio::runtime::Handle::current();
    std::thread::scope(|scope| {
        scope
            .spawn(|| -> Result<()> {
                authority::test_root(temporary.path())?;
                runtime.block_on(route.listen(temporary.path()))
            })
            .join()
            .unwrap()
    })?;
    let leaf = temporary
        .path()
        .join("tls")
        .join(&route.p.host)
        .join("cert.pem");
    assert!(crate::preview::verify(&leaf, &route.p.host).is_err());
    let probe = tokio::process::Command::new("/usr/bin/curl")
        .env_clear()
        .args(["-q", "-fsS", "--noproxy", "*", "--max-time", "10", &url])
        .output()
        .await?;
    assert_eq!(
        probe.status.code(),
        Some(60),
        "Expected a certificate failure"
    );

    let denied = entry.call("codex", "stack_handoff", &handoff()).await;
    assert_eq!(denied["error"]["code"], "HTTPS_UNAVAILABLE", "{denied}");
    assert!(denied.get("data").is_none());
    assert!(
        denied["error"]["next_action"]
            .as_str()
            .unwrap()
            .contains("Repair HTTPS")
    );
    let replay = entry.call("codex", "stack_handoff", &original).await;
    assert_eq!(replay["error"]["code"], "HTTPS_UNAVAILABLE");
    assert!(replay.get("data").is_none());
    assert_eq!(entry.state.lock().await.review, until);

    route.listen(dir.path()).await?;
    assert_eq!(
        entry.call("codex", "stack_handoff", &original).await,
        receipt
    );
    assert_eq!(entry.state.lock().await.review, until);
    let repaired = entry.call("codex", "stack_handoff", &handoff()).await;
    assert_eq!(repaired["data"]["urls"][0], url, "{repaired}");
    assert!(entry.state.lock().await.review > now());
    upstream.abort();
    route.detach().await;
    testing::forget_listener(route.p.port).await;
    Ok(())
}

// Complement the one-day private-CA test above. Use platform trust with an
// existing mkcert installation and a disposable leaf. Removing just this
// fixture's leaf makes the *scheduled* refresh issue its replacement.
#[tokio::test]
#[ignore = "requires existing local mkcert trust, Chrome and target/browser/playwright-core"]
async fn chrome_tab_and_handoff_survive_scheduled_replacement() -> Result<()> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let repo = tempfile::tempdir()?;
    let (_hub, entry, lease, upstream) = ready_preview(root, repo.path()).await?;
    let p = &entry.route.p;
    let url = p.url();
    let path = root.join("tls").join(&p.host).join("cert.pem");
    let old = fs::read(&path)?;
    let monitor = tokio::spawn(entry.clone().monitor());
    tokio::task::yield_now().await;
    let mut browser = tokio::process::Command::new("node")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tools/rotation-tab.cjs"
        ))
        .arg(&url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut out = BufReader::new(browser.stdout.take().unwrap()).lines();
    assert_eq!(
        timeout(Duration::from_secs(90), out.next_line())
            .await??
            .as_deref(),
        Some("connected")
    );
    fs::remove_file(&path)?;
    jump(6 * 3600 + 1).await;
    timeout(Duration::from_secs(30), async {
        while !fs::read(&path).is_ok_and(|bytes| bytes != old) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await?;
    let reply = entry
        .call(
            "codex",
            "stack_handoff",
            &json!({"worktree":p.root,"lease_id":lease,"request_id":crate::project::id("req")}),
        )
        .await;
    assert_eq!(reply["data"]["urls"][0], url, "{reply}");
    browser
        .stdin
        .take()
        .unwrap()
        .write_all(b"compare\n")
        .await?;
    let observed = timeout(Duration::from_secs(90), out.next_line())
        .await??
        .context("Chrome lost the original tab")?;
    assert_eq!(observed.trim_end_matches('/'), url);
    ensure!(
        timeout(Duration::from_secs(10), browser.wait())
            .await??
            .success()
    );
    monitor.abort();
    upstream.abort();
    entry.route.detach().await;
    testing::forget_listener(p.port).await;
    Ok(())
}
