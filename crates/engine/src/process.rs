//! Native stand-ins for services. Every response includes the actual process ID
//! and recursively queries the exact dependency endpoints it was given at start.
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, Response, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::{net::Ipv4Addr, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    time::timeout,
};

pub const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;
pub type Body = Full<Bytes>;
pub fn response(code: u16, data: impl Into<Bytes>) -> Response<Body> {
    Response::builder()
        .status(code)
        .header("cache-control", "no-store")
        .body(Full::new(data.into()))
        .unwrap()
}

#[derive(Deserialize, Serialize, Debug)]
pub struct Marker {
    pub key: String,
    pub pid: u32,
    pub via: Vec<Marker>,
}

impl Marker {
    pub fn flatten(&self, ids: &mut std::collections::BTreeMap<String, u32>) -> Result<()> {
        if let Some(last) = ids.insert(self.key.clone(), self.pid) {
            ensure!(self.pid == last, "Divergent instance for {}", self.key);
        }
        for m in &self.via {
            m.flatten(ids)?;
        }
        Ok(())
    }
}

pub async fn fetch(port: u16) -> Result<Marker> {
    let stream = TcpStream::connect((LOCAL, port)).await?;
    let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::get("/probe")
        .header("Host", format!("{LOCAL}:{port}"))
        .body(Full::new(Bytes::new()))?;
    let res = tx.send_request(req).await?;
    ensure!(res.status().is_success(), "upstream fixture failed");
    let body = Limited::new(res.into_body(), 65536)
        .collect()
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .to_bytes();
    Ok(serde_json::from_slice(&body)?)
}

async fn serve(
    req: Request<Incoming>,
    key: String,
    port: u16,
    deps: Vec<u16>,
) -> Result<Response<Body>> {
    if req.method() != "GET"
        || req.headers().get("host").and_then(|h| h.to_str().ok())
            != Some(format!("{LOCAL}:{port}").as_str())
    {
        return Ok(response(404, "Unknown fixture"));
    }
    if req.uri().path() == "/reload" {
        return crate::reload::worker(req, key);
    }
    if req.uri().path() != "/probe" {
        return Ok(response(404, "Missing"));
    }
    let mut marker = Marker {
        key,
        pid: std::process::id(),
        via: vec![],
    };
    for d in deps {
        marker.via.push(fetch(d).await?);
    }
    Ok(response(200, serde_json::to_vec(&marker)?))
}

// The supervisor holds the only write end of the control pipe.
// EOF (including parent death) terminates this process.
pub async fn worker(key: String, deps: Vec<u16>, mib: usize) -> Result<()> {
    ensure!(mib <= 64 && deps.len() <= 8, "Invalid fixture arguments");
    std::thread::spawn(|| {
        let mut input = String::new();
        let _ = std::io::stdin().read_line(&mut input);
        std::process::exit(0)
    });
    let mut memory = vec![0u8; mib * 1024 * 1024];
    for (i, b) in memory.iter_mut().step_by(4096).enumerate() {
        *b = (i % 251) as u8 + 1;
    }
    let listener = TcpListener::bind((LOCAL, 0)).await?;
    let port = listener.local_addr()?.port();
    println!("{port}");
    loop {
        std::hint::black_box(&memory);
        let (socket, _) = listener.accept().await?;
        let id = key.clone();
        let downstream = deps.clone();
        tokio::spawn(async move {
            let service = service_fn(move |req| serve(req, id.clone(), port, downstream.clone()));
            let _ = timeout(
                Duration::from_secs(4),
                hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .max_buf_size(16384)
                    .serve_connection(TokioIo::new(socket), service)
                    .with_upgrades(),
            )
            .await;
        });
    }
}
enum Runner {
    Local(Child),
    Guest(crate::machine::Container),
}
pub struct Instance {
    pub port: u16,
    runner: Runner,
    pub dependencies: Vec<String>,
    pub orphaned: Option<u64>,
}

impl Instance {
    pub fn pid(&self) -> u32 {
        match &self.runner {
            Runner::Local(child) => child.id().expect("active instance"),
            Runner::Guest(c) => c.marker,
        }
    }
    pub async fn start(
        name: &str,
        dependencies: Vec<String>,
        ports: Vec<u16>,
        mib: usize,
    ) -> Result<Self> {
        let mut child = Command::new(std::env::current_exe()?)
            .arg("--worker")
            .arg(name)
            .arg(mib.to_string())
            .args(ports.iter().map(u16::to_string))
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut input = BufReader::new(child.stdout.take().context("worker pipe")?);
        let mut line = String::new();
        timeout(Duration::from_secs(6), input.read_line(&mut line)).await??;
        let port = line
            .trim()
            .parse()
            .context("worker did not report a port")?;
        let result = timeout(Duration::from_secs(3), fetch(port)).await??;
        ensure!(
            result.key == name && Some(result.pid) == child.id(),
            "wrong service at startup"
        );
        Ok(Self {
            port,
            runner: Runner::Local(child),
            dependencies,
            orphaned: None,
        })
    }
    pub fn guest(c: crate::machine::Container, dependencies: Vec<String>) -> Self {
        Self {
            port: c.port,
            runner: Runner::Guest(c),
            dependencies,
            orphaned: None,
        }
    }
    pub async fn stop(&mut self) -> Result<()> {
        let child = match &mut self.runner {
            Runner::Guest(c) => return c.stop().await,
            Runner::Local(child) => child,
        };
        drop(child.stdin.take());
        let status = timeout(Duration::from_secs(3), child.wait()).await??;
        ensure!(status.success(), "worker did not exit cleanly");
        Ok(())
    }
}

pub use crate::memory::footprint;
