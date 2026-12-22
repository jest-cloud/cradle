use crate::{
    process::{Body, LOCAL, response},
    reload,
    supervisor::{HOSTS, Supervisor},
};
use anyhow::{Context, Result};
use hyper::{Request, Response, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use std::sync::{Arc, RwLock};
use tokio::{
    net::TcpListener,
    sync::{Mutex, Semaphore},
    time::{Duration, timeout},
};
use tokio_rustls::TlsAcceptor;

pub type Owner = Arc<Mutex<Supervisor>>;

pub struct Gateway {
    pub port: u16,
    current: Arc<RwLock<TlsAcceptor>>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Gateway {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn authority_ok(req: &Request<Incoming>, host: &str, port: u16) -> bool {
    let expected = format!("{host}:{port}");
    let mut hosts = req.headers().get_all("host").iter();
    hosts.next().is_some_and(|s| s == expected.as_str())
        && hosts.next().is_none()
        && req.uri().authority().is_none()
        && req.uri().scheme().is_none()
}
async fn route(
    req: Request<Incoming>,
    host: &str,
    port: u16,
    owner: Owner,
) -> Result<Response<Body>> {
    if !authority_ok(&req, host, port) {
        return Ok(response(421, "Wrong environment"));
    }
    let env = HOSTS
        .iter()
        .position(|&h| h == host)
        .context("Unknown SNI")?;
    if req.method() != "GET" {
        return Ok(response(405, "Only fixture GETs are supported"));
    }
    match req.uri().path_and_query().map(|p| p.as_str()) {
        Some("/reload") => {
            let expected = format!("https://{host}:{port}");
            if req.headers().get_all("origin").iter().count() != 1
                || req.headers()["origin"] != expected.as_str()
                || !reload::valid(&req)
            {
                return Ok(response(403, "Invalid origin or upgrade"));
            }
            let selected = owner.lock().await.reload_port(env).await?;
            reload::forward(req, selected).await
        }
        Some("/") => {
            let marker = owner.lock().await.preview(env).await?;
            let mut out = response(200, serde_json::to_vec(&marker)?);
            out.headers_mut()
                .insert("Content-Type", "application/json".parse()?);
            Ok(out)
        }
        _ => Ok(response(404, "Unknown route")),
    }
}

impl Gateway {
    pub async fn start(owner: Owner, config: TlsAcceptor, preferred: u16) -> Result<Self> {
        use std::io::ErrorKind;
        let listener = match TcpListener::bind((LOCAL, preferred)).await {
            Ok(listener) => listener,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::AddrInUse | ErrorKind::PermissionDenied
                ) =>
            {
                TcpListener::bind((LOCAL, 0)).await?
            }
            Err(e) => return Err(e.into()),
        };
        let port = listener.local_addr()?.port();
        let current = Arc::new(RwLock::new(config));
        let tls = current.clone();
        let limit = Arc::new(Semaphore::new(32));
        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let Ok(permit) = limit.clone().try_acquire_owned() else {
                    continue;
                };
                let acceptor = tls.read().unwrap().clone();
                let shared = owner.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = timeout(Duration::from_secs(12), async move {
                        let Ok(stream) = acceptor.accept(tcp).await else {
                            return;
                        };
                        let Some(sni) = stream.get_ref().1.server_name().map(str::to_owned) else {
                            return;
                        };
                        let service = service_fn(move |req| {
                            let name = sni.clone();
                            let supervisor = shared.clone();
                            async move {
                                let res =
                                    route(req, &name, port, supervisor)
                                        .await
                                        .unwrap_or_else(|e| {
                                            eprintln!("Environment request failed: {e:#}");
                                            response(503, "Test service unavailable")
                                        });
                                Ok::<_, std::convert::Infallible>(res)
                            }
                        });
                        let _ = hyper::server::conn::http1::Builder::new()
                            .keep_alive(false)
                            .max_buf_size(16384)
                            .serve_connection(TokioIo::new(stream), service)
                            .with_upgrades()
                            .await;
                    })
                    .await;
                });
            }
        });
        Ok(Self {
            port,
            current,
            task,
        })
    }
    pub fn rotate(&self, new: TlsAcceptor) {
        *self.current.write().unwrap() = new;
    }
}
