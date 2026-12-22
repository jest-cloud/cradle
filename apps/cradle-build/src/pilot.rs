//! The client connects to the loopback endpoint directly, then verifies the
//! DNS identity in TLS. No system resolver or trust-store changes are needed.
use crate::{
    gateway::{Gateway, Owner},
    process::{LOCAL, Marker},
    supervisor::{HOSTS, INVOICES, LETTERS, MAIN, Supervisor},
    tls::{self, Authority},
};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::Request;
use hyper_util::rt::TokioIo;
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};
use time::OffsetDateTime;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::Mutex,
    time::timeout,
};
use tokio_rustls::{
    TlsConnector,
    client::TlsStream,
    rustls::{RootCertStore, pki_types::ServerName},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, client::IntoClientRequest},
};

#[derive(Serialize)]
pub struct Stage {
    pub name: &'static str,
    pub count: usize,
    pub footprint: Option<u64>,
    pub instances: BTreeMap<String, u32>,
}
#[derive(Serialize)]
pub struct Report {
    pub backend: &'static str,
    pub port: u16,
    pub elapsed_ms: u128,
    pub shared: u32,
    pub private: u32,
    pub launches: usize,
    pub stopped: usize,
    pub wss: bool,
    pub steps: Vec<Stage>,
    pub origins: Vec<String>,
}

type Stream = TlsStream<TcpStream>;
type Socket = WebSocketStream<Stream>;
async fn connect(tls: &TlsConnector, port: u16, host: &'static str) -> Result<Stream> {
    let socket = TcpStream::connect((LOCAL, port)).await?;
    Ok(tls.connect(ServerName::try_from(host)?, socket).await?)
}
async fn get(
    tls: &TlsConnector,
    port: u16,
    env: usize,
    authority: &str,
    method: &str,
) -> Result<(u16, Bytes)> {
    let stream = connect(tls, port, HOSTS[env]).await?;
    let (mut send, connection) =
        hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let req = Request::builder()
        .method(method)
        .uri("/")
        .header("host", authority)
        .body(Full::new(Bytes::new()))?;
    let res = send.send_request(req).await?;
    Ok((
        res.status().as_u16(),
        res.into_body().collect().await?.to_bytes(),
    ))
}
pub async fn visit(tls: &TlsConnector, port: u16, env: usize) -> Result<Marker> {
    let (code, body) = get(tls, port, env, &format!("{}:{port}", HOSTS[env]), "GET").await?;
    ensure!(code == 200, "{} returned {code}", HOSTS[env]);
    Ok(serde_json::from_slice(&body)?)
}
async fn socket(tls: &TlsConnector, port: u16, env: usize, origin: usize) -> Result<Socket> {
    let stream = connect(tls, port, HOSTS[env]).await?;
    let mut req = format!("wss://{}:{port}/reload", HOSTS[env]).into_client_request()?;
    req.headers_mut().insert(
        "origin",
        format!("https://{}:{port}", HOSTS[origin]).parse()?,
    );
    Ok(tokio_tungstenite::client_async(req, stream).await?.0)
}
async fn ping(websocket: &mut Socket, web: &Marker) -> Result<()> {
    websocket.send(Message::text("ping")).await?;
    let next = timeout(Duration::from_secs(2), websocket.next())
        .await?
        .context("missing WS response")??;
    ensure!(
        next.to_text()? == format!("reload:{}:{}", web.key, web.pid),
        "Wrong hot-reload connection"
    );
    Ok(())
}
async fn cert(tls: &TlsConnector, port: u16) -> Result<Vec<u8>> {
    let s = connect(tls, port, HOSTS[MAIN]).await?;
    Ok(s.get_ref().1.peer_certificates().context("no leaf")?[0].to_vec())
}

pub struct Session {
    pub owner: Owner,
    pub ca: Authority,
    pub gateway: Gateway,
}
impl Session {
    pub async fn start(supervisor: Supervisor) -> Result<Self> {
        let owner = Arc::new(Mutex::new(supervisor));
        let ca = Authority::new()?;
        let reserved = TcpListener::bind((LOCAL, 0)).await?;
        let busy = reserved.local_addr()?.port();
        let gateway =
            Gateway::start(owner.clone(), ca.issue(OffsetDateTime::now_utc())?, busy).await?;
        ensure!(gateway.port != busy, "occupied port was not avoided");
        Ok(Self { owner, ca, gateway })
    }
    pub async fn check(&self, env: usize) -> Result<Marker> {
        visit(&self.ca.trusted, self.gateway.port, env).await
    }
    async fn record(&self, steps: &mut Vec<Stage>, name: &'static str, count: usize) -> Result<()> {
        let s = self.owner.lock().await;
        ensure!(
            s.count() == count,
            "{name} expected {count} services, got {}",
            s.count()
        );
        steps.push(Stage {
            name,
            count,
            footprint: s.bytes().ok(),
            instances: s.snapshot(),
        });
        Ok(())
    }
    async fn race(&self) -> Result<()> {
        let mut handles = vec![];
        for n in 0..10 {
            let owner = self.owner.clone();
            handles.push(tokio::spawn(async move {
                owner
                    .lock()
                    .await
                    .acquire(MAIN, "codex", &format!("start-{n}"))
                    .await
            }));
        }
        let mut ids = Vec::new();
        for h in handles {
            ids.push(h.await??);
        }
        let mut s = self.owner.lock().await;
        ensure!(
            ids.iter().collect::<BTreeSet<_>>().len() == 10
                && s.leases() == 10
                && s.starts(MAIN) == 1
        );
        ensure!(s.acquire(MAIN, "codex", "start-0").await? == ids[0] && s.leases() == 10);
        ensure!(s.acquire(LETTERS, "codex", "start-0").await.is_err());
        ensure!(s.release("claude", ids[0]).is_err());
        for (n, id) in ids.into_iter().enumerate() {
            s.release("codex", id)?;
            ensure!(
                s.leases() == 9 - n && s.count() == 6,
                "releasing a lease interrupted another consumer"
            );
        }
        Ok(())
    }
    pub async fn run(&self) -> Result<Report> {
        let t0 = Instant::now();
        let mut steps = Vec::new();
        let port = self.gateway.port;
        let tc = &self.ca.trusted;
        let owner = &self.owner;
        let unknown = tls::connector(RootCertStore::empty());
        ensure!(
            connect(&unknown, port, HOSTS[MAIN]).await.is_err(),
            "untrusted CA accepted"
        );
        ensure!(
            connect(tc, port, "missing.localhost").await.is_err(),
            "unknown SNI accepted"
        );
        let current = OffsetDateTime::now_utc();
        self.gateway
            .rotate(self.ca.issue(current - time::Duration::days(32))?);
        ensure!(
            connect(tc, port, HOSTS[MAIN]).await.is_err(),
            "expired certificate accepted"
        );
        self.gateway.rotate(self.ca.issue(current)?);
        let other = format!("{}:{port}", HOSTS[LETTERS]);
        ensure!(get(tc, port, MAIN, &other, "GET").await?.0 == 421);
        ensure!(
            get(tc, port, MAIN, "web-ledger-main.localhost:1", "GET")
                .await?
                .0
                == 421
        );
        ensure!(get(tc, port, LETTERS, &other, "POST").await?.0 == 405);
        ensure!(socket(tc, port, MAIN, INVOICES).await.is_err());
        ensure!(
            owner.lock().await.count() == 0,
            "rejected requests woke a stack"
        );
        self.race().await.context("parallel starts")?;
        let main = self.check(MAIN).await?;
        self.record(&mut steps, "Ledger main", 6).await?;
        let letters = self.check(LETTERS).await?;
        self.record(&mut steps, "Letters joins", 7).await?;
        {
            let mut s = owner.lock().await;
            let id = s.acquire(INVOICES, "claude", "start-invoices").await?;
            s.review("claude", id)?;
            s.release("claude", id)?;
        }
        let inv = self.check(INVOICES).await?;
        self.record(&mut steps, "Private PDF", 10).await?;
        let mut all = BTreeMap::new();
        for tree in [&main, &letters, &inv] {
            tree.flatten(&mut all)?;
        }
        ensure!(
            all == steps[2].instances,
            "provider markers do not match live graph"
        );
        let a = ids(&main)?;
        let b = ids(&letters)?;
        let c = ids(&inv)?;
        let shared = a["provider/pdf-v8"];
        let private = c["tree/ledger/invoices/pdf"];
        ensure!(
            b["provider/pdf-v8"] == shared
                && private != shared
                && !c.contains_key("provider/pdf-v8")
        );
        ensure!(
            a["project/ledger/db"] == c["project/ledger/db"]
                && a["project/ledger/cache"] == c["project/ledger/cache"]
        );
        let mut stream = if owner.lock().await.native() {
            let mut ws = socket(tc, port, MAIN, MAIN).await?;
            ping(&mut ws, &main).await?;
            Some(ws)
        } else {
            None
        };
        // Two foreground visits keep only Main and Letters active. The review
        // hold must protect the unused private branch at the 15 minute boundary.
        for _ in 0..2 {
            owner.lock().await.advance(899).await?;
            ensure!(ids(&self.check(MAIN).await?)? == a);
            ensure!(ids(&self.check(LETTERS).await?)? == b);
        }
        ensure!(owner.lock().await.count() == 10);
        owner.lock().await.advance(2).await?;
        self.record(&mut steps, "Invoices sleeps", 7).await?;
        let old = cert(tc, port).await?;
        self.gateway
            .rotate(self.ca.issue(OffsetDateTime::now_utc())?);
        ensure!(cert(tc, port).await? != old);
        if let Some(ws) = &mut stream {
            ping(ws, &main).await?;
            ws.close(None).await?;
        }
        ensure!(
            owner.lock().await.count() == 7,
            "renewal woke private services"
        );
        let (one, two) = tokio::join!(self.check(INVOICES), self.check(INVOICES));
        let first = one?;
        let next = two?;
        ensure!(
            ids(&first)? == ids(&next)?
                && first.pid != inv.pid
                && owner.lock().await.starts(INVOICES) == 2
        );
        ensure!(ids(&self.check(MAIN).await?)? == a && ids(&self.check(LETTERS).await?)? == b);
        self.record(&mut steps, "Two requests, one wake", 10)
            .await?;
        owner.lock().await.advance(899).await?;
        self.check(MAIN).await?;
        self.check(LETTERS).await?;
        owner.lock().await.advance(1).await?;
        self.record(&mut steps, "Private services stop", 7).await?;
        owner.lock().await.advance(898).await?;
        self.check(LETTERS).await?;
        owner.lock().await.advance(1).await?;
        ensure!(
            owner.lock().await.count() == 5,
            "grace period not respected"
        );
        owner.lock().await.advance(300).await?;
        self.record(&mut steps, "Letters only", 2).await?;
        ensure!(
            ids(&self.check(LETTERS).await?)? == b,
            "surviving service changed"
        );
        owner.lock().await.advance(900).await?;
        ensure!(owner.lock().await.count() == 1);
        owner.lock().await.advance(300).await?;
        self.record(&mut steps, "All asleep", 0).await?;
        let s = owner.lock().await;
        ensure!(s.spawned == 13 && s.stopped == s.spawned);
        Ok(Report {
            backend: if s.native() {
                "macOS processes"
            } else {
                "Lighter containers"
            },
            port,
            elapsed_ms: t0.elapsed().as_millis(),
            shared,
            private,
            launches: s.spawned,
            stopped: s.stopped,
            wss: stream.is_some(),
            steps,
            origins: HOSTS
                .iter()
                .map(|host| format!("https://{host}:{port}"))
                .collect(),
        })
    }
}

pub fn ids(marker: &Marker) -> Result<BTreeMap<String, u32>> {
    let mut out = BTreeMap::new();
    marker.flatten(&mut out)?;
    Ok(out)
}
