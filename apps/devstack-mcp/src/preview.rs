//! One local TLS listener for all worktrees. The system client verifies the
//! exact origin. No public listener and no global trust changes.
use crate::project::{Project, id, private_dir};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, combinators::UnsyncBoxBody};
use hyper::{Request, Response, body::Incoming, service::service_fn, upgrade};
use hyper_util::rt::TokioIo;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    pin::Pin,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU16, AtomicUsize, Ordering::SeqCst},
    },
    task::{Context as Task, Poll},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::Notify,
    time::{Duration, timeout},
};
use tokio_rustls::{
    LazyConfigAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    },
};

pub fn now() -> i64 {
    #[cfg(test)]
    if let Some(time) = testing::time() {
        return time;
    }
    time::OffsetDateTime::now_utc().unix_timestamp()
}
pub(crate) fn verify(leaf: &Path, host: &str) -> Result<()> {
    ensure!(
        crate::authority::verifier()
            .args(["-p", "ssl", "-s", host, "-c"])
            .arg(leaf)
            .output()?
            .status
            .success(),
        "macOS did not trust the local certificate"
    );
    Ok(())
}
fn certificate(state: &Path, p: &Project) -> Result<Arc<ServerConfig>> {
    let dir = state.join("tls").join(&p.host);
    private_dir(&dir)?;
    let leaf = dir.join("cert.pem");
    let key = dir.join("key.pem");
    if !leaf.exists()
        || !key.exists()
        || verify(&leaf, &p.host).is_err()
        || !Command::new("/usr/bin/openssl")
            .args(["x509", "-checkend", "604800", "-noout", "-in"])
            .arg(&leaf)
            .output()?
            .status
            .success()
    {
        let mkcert = crate::authority::mkcert(state)?;
        let ca = crate::authority::location(state)?;
        ensure!(
            matches!(crate::authority::status(state), "existing" | "owned"),
            "Set up HTTPS in Cradle → Projects first"
        );
        let stage = tempfile::tempdir_in(&dir)?;
        let new_cert = stage.path().join("cert.pem");
        let new_key = stage.path().join("key.pem");
        ensure!(
            Command::new(mkcert)
                .env("CAROOT", ca)
                .args(["-cert-file"])
                .arg(&new_cert)
                .arg("-key-file")
                .arg(&new_key)
                .arg(&p.host)
                .output()?
                .status
                .success(),
            "Could not issue the environment identity"
        );
        verify(&new_cert, &p.host)?;
        fs::set_permissions(&new_key, fs::Permissions::from_mode(0o600))?;
        fs::rename(new_key, &key)?;
        fs::rename(new_cert, &leaf)?;
    }
    load_identity(&leaf, &key)
}
pub(crate) fn load_identity(leaf: &Path, key: &Path) -> Result<Arc<ServerConfig>> {
    let chain = CertificateDer::pem_file_iter(leaf)?.collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(Arc::new(
        ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(chain, PrivateKeyDer::from_pem_file(key)?)?,
    ))
}
pub fn approve_tls(state: &Path, p: &Project) -> Result<()> {
    ensure!(
        !crate::project::registered(state)?
            .iter()
            .any(|q| q.host == p.host && q.env() != p.env()),
        "App hostname already registered"
    );
    certificate(state, p)?;
    Ok(())
}

// Reserve the actual listener before publishing a URL. Keep a previously
// published alternate port when possible, including across manager restarts.
pub async fn shared_port(preferred: u16, development: bool) -> Result<u16> {
    let mut listeners = LISTENERS.lock().await;
    if let Some(port) = listeners.keys().next() {
        return Ok(*port);
    }
    let tcp = choose_listener(preferred, development).await?;
    let port = tcp.local_addr()?.port();
    let routes = Arc::new(tokio::sync::RwLock::new(std::collections::BTreeMap::new()));
    listeners.insert(port, routes.clone());
    tokio::spawn(accept(tcp, routes));
    Ok(port)
}
async fn choose_listener(preferred: u16, development: bool) -> Result<TcpListener> {
    if preferred > 1023
        && let Ok(tcp) = TcpListener::bind(("127.0.0.1", preferred)).await
    {
        return Ok(tcp);
    }
    if development {
        return Ok(TcpListener::bind(("127.0.0.1", 0)).await?);
    }
    if let Ok(tcp) = local_https() {
        return Ok(tcp);
    }
    if let Ok(tcp) = TcpListener::bind(("127.0.0.1", 18443)).await {
        return Ok(tcp);
    }
    Ok(TcpListener::bind(("127.0.0.1", 0)).await?)
}

pub struct Route {
    pub p: Project,
    pub port: AtomicU16,
    pub activity: AtomicI64,
    pub requests: AtomicUsize,
    pub wake: Notify,
    pub closed: AtomicBool,
    pub missing: AtomicBool,
    /// A wake was asked for and has been neither finished nor refused.
    pub waking: AtomicBool,
    /// What the latest start has said, for the start page and the app.
    pub boot: crate::boot::Boot,
    refused: Mutex<Option<String>>,
    probe: String,
}
/// The start page asks here for progress. Only its own requests carry the
/// header, so an app can still use the path.
const BOOT_PATH: &str = "/.cradle/boot";
const BOOT_HEADER: &str = "x-cradle-boot";
impl Route {
    pub fn new(p: Project) -> Arc<Self> {
        Arc::new(Self {
            p,
            port: AtomicU16::new(0),
            activity: AtomicI64::new(now()),
            requests: AtomicUsize::new(0),
            wake: Notify::new(),
            closed: AtomicBool::new(false),
            missing: AtomicBool::new(false),
            waking: AtomicBool::new(false),
            boot: Default::default(),
            refused: Mutex::new(None),
            probe: id("probe"),
        })
    }
    pub fn starting(&self) {
        *self.refused.lock().unwrap() = None;
        self.waking.store(true, SeqCst);
    }
    /// End a wake that will not happen. A waiting page shows the reason.
    pub fn refuse(&self, reason: &str) {
        *self.refused.lock().unwrap() = Some(reason.to_owned());
        self.waking.store(false, SeqCst);
    }
    /// Keep the reason a start already gave.
    pub fn refuse_again(&self, reason: &str) {
        let earlier = self.refused.lock().unwrap().clone();
        self.refuse(earlier.as_deref().unwrap_or(reason));
    }
    /// Where the latest start stands and what it has said.
    pub async fn boot_log(&self) -> serde_json::Value {
        let reason = self.refused.lock().unwrap().clone();
        let state = if self.waking.load(SeqCst) {
            "starting"
        } else if self.port.load(SeqCst) > 0 {
            "ready"
        } else if reason.is_some() {
            "failed"
        } else {
            "asleep"
        };
        serde_json::json!({"state":state,"reason":reason,"lines":self.boot.lines().await})
    }
    /// The page someone sees while an environment starts, or after it failed.
    /// Its script follows the start, so the log stays open and in place.
    fn start_page(&self, failed: Option<&str>) -> Result<Response<Body>> {
        let nonce = id("nonce");
        let html = include_str!("preview-start.html").replace("NONCE", &nonce);
        let html = match failed {
            None => html,
            Some(reason) => html
                .replace("<body>", "<body class=\"failed\">")
                .replace(
                    "<title>Cradle is starting your environment",
                    "<title>Couldn’t start environment",
                )
                .replace("Starting your environment", "Couldn’t start environment")
                .replace("This page opens your app when it’s ready.", &escape(reason)),
        };
        let mut page = Response::builder()
            .status(503)
            .header("content-type", "text/html; charset=utf-8")
            .header(
                "content-security-policy",
                format!(
                    "default-src 'none'; style-src 'unsafe-inline'; script-src 'nonce-{nonce}'; \
                     connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
                ),
            )
            .header("cache-control", "no-store");
        if failed.is_none() {
            page = page.header("retry-after", "3");
        }
        Ok(page.body(text(html))?)
    }
    fn asleep_page(&self) -> Result<Response<Body>> {
        // Without following anything, so a forgotten tab stops asking. The link
        // sends no Referer, so it never looks like the page reloading itself.
        let reason = self.refused.lock().unwrap().clone().unwrap_or_default();
        if !reason.is_empty() {
            return self.start_page(Some(&reason));
        }
        let html = "<!doctype html><meta charset=utf-8><title>Environment asleep</title>\
            <p>This environment is asleep.</p>\
            <p><a href=\"\" rel=\"noreferrer\">Wake it</a></p>";
        Ok(Response::builder()
            .status(503)
            .header("content-type", "text/html; charset=utf-8")
            .header("content-security-policy", "default-src 'none'")
            .header("cache-control", "no-store")
            .body(text(html))?)
    }
    pub async fn verify(&self) -> Result<()> {
        ensure!(self.port.load(SeqCst) > 0, "Upstream is offline");
        let mut client = tokio::process::Command::new("/usr/bin/curl");
        let res = client
            .env_clear()
            .args([
                "-q",
                "-sS",
                "--noproxy",
                "*",
                "--max-time",
                "50",
                "--connect-timeout",
                "3",
                "--header",
                &format!("X-Cradle-Probe: {}", self.probe),
                "--output",
                "/dev/null",
                "--write-out",
                "%{http_code}",
                &format!("{}/", self.p.url()),
            ])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await?;
        // Any answer from the app will do. Its home page may redirect to
        // a login or not exist. Cradle itself answers 502 or 503 without one.
        let code: u16 = String::from_utf8_lossy(&res.stdout).parse().unwrap_or(0);
        ensure!(
            res.status.success() && (200..500).contains(&code),
            "The exact HTTPS URL did not answer with platform trust"
        );
        Ok(())
    }
    pub async fn detach(self: &Arc<Self>) {
        if let Some(routes) = LISTENERS.lock().await.get(&self.p.port) {
            routes
                .write()
                .await
                .retain(|_, (route, _)| !Arc::ptr_eq(route, self));
        }
    }
    pub async fn listen(self: &Arc<Self>, state: &Path) -> Result<()> {
        ensure!(!self.closed.load(SeqCst), "Environment is retired");
        let cert = certificate(state, &self.p)?;
        let mut listeners = LISTENERS.lock().await;
        let routes = if let Some(r) = listeners.get(&self.p.port) {
            r.clone()
        } else {
            let tcp = if self.p.port == 443 {
                local_https()?
            } else {
                TcpListener::bind(("127.0.0.1", self.p.port)).await?
            };
            let routes = Arc::new(tokio::sync::RwLock::new(std::collections::BTreeMap::new()));
            listeners.insert(self.p.port, routes.clone());
            tokio::spawn(accept(tcp, routes.clone()));
            routes
        };
        let mut items = routes.write().await;
        let host = &self.p.host;
        ensure!(
            items
                .get(host)
                .is_none_or(|(route, _)| Arc::ptr_eq(route, self)),
            "Duplicate app hostname"
        );
        items.insert(host.clone(), (self.clone(), cert));
        Ok(())
    }
}
type Routes =
    Arc<tokio::sync::RwLock<std::collections::BTreeMap<String, (Arc<Route>, Arc<ServerConfig>)>>>;
static LISTENERS: tokio::sync::Mutex<std::collections::BTreeMap<u16, Routes>> =
    tokio::sync::Mutex::const_new(std::collections::BTreeMap::new());

fn local_https() -> Result<TcpListener> {
    use socket2::{Domain, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::STREAM, None)?;
    // Restrict delivery to the loopback interface before binding. macOS allows
    // an unprivileged wildcard bind on 443. Also verify both endpoints on accept.
    let index = std::num::NonZeroU32::new(unsafe { libc::if_nametoindex(c"lo0".as_ptr()) })
        .context("No loopback interface")?;
    s.bind_device_by_index_v4(Some(index))?;
    s.set_reuse_address(true)?;
    s.bind(&std::net::SocketAddr::from(([0, 0, 0, 0], 443)).into())
        .context("HTTPS port 443 is busy")?;
    s.listen(128)?;
    s.set_nonblocking(true)?;
    Ok(TcpListener::from_std(s.into())?)
}
async fn accept(listener: TcpListener, routes: Routes) {
    let limit = Arc::new(tokio::sync::Semaphore::new(160));
    while let Ok((tcp, peer)) = listener.accept().await {
        if !peer.ip().is_loopback() || !tcp.local_addr().is_ok_and(|a| a.ip().is_loopback()) {
            continue;
        }
        let Ok(permit) = limit.clone().try_acquire_owned() else {
            continue;
        };
        let registry = routes.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let handshake = async {
                let hello = LazyConfigAcceptor::new(Default::default(), tcp).await?;
                let host = hello
                    .client_hello()
                    .server_name()
                    .context("No SNI")?
                    .to_owned();
                let (route, cert) = registry
                    .read()
                    .await
                    .get(&host)
                    .cloned()
                    .context("Unknown SNI")?;
                let stream = hello.into_stream(cert).await?;
                anyhow::Ok((host, route, stream))
            };
            let Ok(Ok((host, route, s))) = timeout(Duration::from_secs(5), handshake).await else {
                return;
            };
            let service = service_fn(move |req| {
                let route = route.clone();
                let host = host.clone();
                async move {
                    Ok::<_, std::convert::Infallible>(
                        proxy(req, route, &host)
                            .await
                            .unwrap_or_else(|_| fail(502, "The private service could not answer.")),
                    )
                }
            });
            let _ = timeout(
                Duration::from_secs(300),
                hyper::server::conn::http1::Builder::new()
                    .max_buf_size(65536)
                    .serve_connection(TokioIo::new(s), service)
                    .with_upgrades(),
            )
            .await;
        });
    }
}
pub(crate) type Body = UnsyncBoxBody<Bytes, hyper::Error>;
fn text(body: impl Into<Bytes>) -> Body {
    Full::new(body.into())
        .map_err(|never| match never {})
        .boxed_unsync()
}
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
pub(crate) fn fail(status: u16, reason: &'static str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("cache-control", "no-store")
        .body(text(reason))
        .unwrap()
}
/// Who is asking a sleeping environment for a page.
#[derive(PartialEq)]
enum Intent {
    /// Someone opened it. Only this wakes it.
    Open,
    /// A page reloaded itself, by script or a Refresh header.
    Reload,
    /// A socket, fetch, asset, frame, prefetch or mutation.
    Background,
}
fn intent<B>(request: &Request<B>, origin: &str, ws: bool) -> Intent {
    let header = |name| request.headers().get(name).and_then(|v| v.to_str().ok());
    if ws
        || !matches!(request.method().as_str(), "GET" | "HEAD")
        || ["sec-purpose", "purpose"]
            .iter()
            .any(|name| header(*name).is_some_and(|v| v.contains("prefetch")))
    {
        return Intent::Background;
    }
    // Browsers describe each request in Sec-Fetch headers. Clients such as
    // curl send none, and asking by hand is deliberate.
    let Some(mode) = header("sec-fetch-mode") else {
        return Intent::Open;
    };
    if mode != "navigate" || header("sec-fetch-dest").is_some_and(|v| v != "document") {
        return Intent::Background;
    }
    // Some dev servers reload the page after failed reconnects. Chromium and WebKit
    // send the page's own address as the Referer then, and for Refresh. A
    // reload by hand has Sec-Fetch-User in Chromium, or Sec-Fetch-Site: none.
    let itself = header("sec-fetch-site") == Some("same-origin")
        && header("sec-fetch-user").is_none()
        && header("referer").and_then(|v| v.strip_prefix(origin))
            == request.uri().path_and_query().map(|v| v.as_str());
    if itself { Intent::Reload } else { Intent::Open }
}

/// Copies what a page sends over a WebSocket and notices when someone uses it.
/// Dev servers and chat libraries send the same few small messages forever, so
/// a repeated size is a heartbeat. A new size is a click, a keystroke or data.
struct Watched<S> {
    inner: S,
    route: Arc<Route>,
    heartbeats: std::collections::VecDeque<usize>,
}
impl<S> Watched<S> {
    fn new(inner: S, route: Arc<Route>) -> Self {
        Self {
            inner,
            route,
            heartbeats: Default::default(),
        }
    }
    fn saw(&mut self, size: usize) {
        if size == 0 || self.heartbeats.contains(&size) {
            return;
        }
        self.heartbeats.push_back(size);
        if self.heartbeats.len() > 4 {
            self.heartbeats.pop_front();
        }
        self.route.activity.store(now(), SeqCst);
    }
}
impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Task<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(result, Poll::Ready(Ok(()))) {
            self.saw(buf.filled().len() - before);
        }
        result
    }
}
impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Task<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Task<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Task<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

struct InFlight(Arc<Route>);
impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.requests.fetch_sub(1, SeqCst);
    }
}
pub(crate) async fn proxy(
    mut request: Request<Incoming>,
    route: Arc<Route>,
    host: &str,
) -> Result<Response<Body>> {
    let p = &route.p;
    let authority = if p.port == 443 {
        host.to_owned()
    } else {
        format!("{}:{}", host, p.port)
    };
    let origin = format!("https://{authority}");
    let h = request.headers();
    if h.get_all("host").iter().count() != 1
        || (h["host"] != authority.as_str()
            && !(p.port == 443 && h["host"] == format!("{host}:443")))
        || request.uri().authority().is_some()
        || request.uri().scheme().is_some()
        || request.method() == "CONNECT"
    {
        return Ok(fail(421, "Wrong environment origin"));
    }
    let ws = h
        .get("upgrade")
        .is_some_and(|v| v.as_bytes().eq_ignore_ascii_case(b"websocket"));
    if h.get_all("origin").iter().count() > 1
        || h.get("origin").is_some_and(|v| v != origin.as_str())
        || (ws && !h.contains_key("origin"))
    {
        return Ok(fail(403, "Cross-origin request blocked"));
    }
    // Before the request counts as use, because this page only watches. The log
    // can hold secrets. A browser sends these headers for a page of this origin
    // alone, and a client such as curl doesn't get it by accident.
    if request.method() == "GET"
        && request.uri().path() == BOOT_PATH
        && h.contains_key(BOOT_HEADER)
        && h.get("sec-fetch-site").is_some_and(|v| v == "same-origin")
        && !route.closed.load(SeqCst)
    {
        return Ok(Response::builder()
            .header("content-type", "application/json")
            .header("cache-control", "no-store")
            .body(text(route.boot_log().await.to_string()))?);
    }
    let probe = request
        .headers_mut()
        .remove("x-cradle-probe")
        .is_some_and(|x| x == route.probe.as_str());
    route.requests.fetch_add(1, SeqCst);
    let active = Some(InFlight(route.clone()));
    if route.closed.load(SeqCst) {
        return Ok(fail(410, "This environment was retired."));
    }
    if route.missing.load(SeqCst) || !route.p.root.is_dir() {
        return Ok(fail(
            410,
            "Checkout missing or replaced. Review Leftovers in Cradle.",
        ));
    }
    let port = route.port.load(SeqCst);
    let intent = intent(&request, &origin, ws);
    // A socket that reconnects shows an open tab, not someone using it.
    if !probe && (intent == Intent::Open || (port > 0 && !ws)) {
        route.activity.store(now(), SeqCst);
    }
    if port == 0 {
        if probe || intent == Intent::Background {
            return Ok(fail(503, "Environment is asleep"));
        }
        if intent == Intent::Open {
            route.waking.store(true, SeqCst);
            route.wake.notify_one();
        } else if !route.waking.load(SeqCst) {
            return route.asleep_page();
        }
        return route.start_page(None);
    }
    // The containers run, but the app inside may still install its packages.
    let waiting = !probe && intent != Intent::Background && route.waking.load(SeqCst);
    let page = route.clone();
    match forward(request, route, port, ws, &authority, active).await {
        Err(_) if waiting => page.start_page(None),
        reply => reply,
    }
}
async fn forward(
    mut request: Request<Incoming>,
    route: Arc<Route>,
    port: u16,
    ws: bool,
    authority: &str,
    mut active: Option<InFlight>,
) -> Result<Response<Body>> {
    let p = &route.p;
    let headers = request.headers_mut();
    let spoofed = headers
        .keys()
        .filter(|n| n.as_str().starts_with("x-forwarded-"))
        .cloned()
        .collect::<Vec<_>>();
    for x in spoofed {
        headers.remove(x);
    }
    for name in [
        "forwarded",
        "proxy-authorization",
        "proxy-connection",
        "proxy-authenticate",
        "keep-alive",
        "te",
        "trailer",
    ] {
        headers.remove(name);
    }
    if !ws {
        headers.remove("upgrade");
        headers.remove("connection");
    }
    headers.insert("x-forwarded-proto", "https".parse()?);
    headers.insert("x-forwarded-host", authority.parse()?);
    headers.insert("x-forwarded-port", p.port.to_string().parse()?);
    let stream = TcpStream::connect(("127.0.0.1", port)).await?;
    let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    let browser = ws.then(|| upgrade::on(&mut request));
    let mut response = tx.send_request(request).await?;
    if let Some(up) = browser
        && response.status() == 101
    {
        let backend = upgrade::on(&mut response);
        let connection = active.take();
        let route = route.clone();
        tokio::spawn(async move {
            if let (Ok(a), Ok(b)) = tokio::join!(up, backend) {
                // Protect both handshakes. Once connected, an open tab can
                // outlive the last use of the page by days, so only what it
                // sends counts as activity.
                drop(connection);
                let mut page = Watched::new(TokioIo::new(a), route);
                let _ = tokio::io::copy_bidirectional(&mut page, &mut TokioIo::new(b)).await;
            }
        });
    }
    let cookies = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter(|x| {
            x.to_str().is_ok_and(|raw| {
                !raw.split(';')
                    .skip(1)
                    .any(|c| c.trim().to_ascii_lowercase().starts_with("domain="))
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    response.headers_mut().remove("set-cookie");
    for value in cookies {
        response.headers_mut().append("set-cookie", value);
    }
    // Keep streaming responses protected until the browser drops the body.
    Ok(response.map(|b| {
        b.map_frame(move |frame| {
            let _guard = &active;
            frame
        })
        .boxed_unsync()
    }))
}

#[cfg(test)]
#[tokio::test]
async fn development_listeners_stay_private_and_never_take_the_host_port() {
    let first = choose_listener(443, true).await.unwrap();
    let addr = first.local_addr().unwrap();
    assert!(addr.ip().is_loopback() && addr.port() > 1023);
    let other = choose_listener(addr.port(), true).await.unwrap();
    let fallback = other.local_addr().unwrap();
    assert!(fallback.ip().is_loopback() && fallback.port() > 1023);
    assert_ne!(addr, fallback);

    // A released socket can still be held by a concurrently forked process.
    // Check preferred ports directly, without a gap between probe and bind.
    for port in 32_000..32_016 {
        let listener = choose_listener(port, true).await.unwrap();
        let bound = listener.local_addr().unwrap();
        if bound.port() == port {
            assert!(bound.ip().is_loopback());
            return;
        }
    }
    panic!("no available preferred port was selected");
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::{cell::Cell, path::PathBuf};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        time::Instant,
    };

    thread_local!(static CLOCK: Cell<Option<(i64, Instant)>> = const { Cell::new(None) });
    pub fn time() -> Option<i64> {
        CLOCK
            .get()
            .map(|(base, start)| base + start.elapsed().as_secs() as i64)
    }
    /// Make `now()` follow Tokio's paused clock on this test's thread.
    pub fn follow_tokio_clock() {
        CLOCK.set(Some((1_800_000_000, Instant::now())));
    }

    pub fn project(host: &str) -> Project {
        Project {
            root: PathBuf::from("."),
            identity: "a".repeat(32),
            name: "demo".into(),
            service: "web".into(),
            manifest: "dev".into(),
            host: host.into(),
            port: 443,
            branch: "main".into(),
            compose: crate::compose::Recipe::sample("web"),
        }
    }

    /// Start with an already-served identity inside the renewal window.
    /// A normal cold start would renew it before the very first connection.
    pub async fn serve_existing(
        state: &Path,
        route: &Arc<Route>,
        tcp: TcpListener,
    ) -> Result<tokio::task::JoinHandle<()>> {
        let tls = state.join("tls").join(&route.p.host);
        verify(&tls.join("cert.pem"), &route.p.host)?;
        let cert = load_identity(&tls.join("cert.pem"), &tls.join("key.pem"))?;
        let routes = Routes::default();
        routes
            .write()
            .await
            .insert(route.p.host.clone(), (route.clone(), cert));
        assert!(
            LISTENERS
                .lock()
                .await
                .insert(route.p.port, routes.clone())
                .is_none()
        );
        Ok(tokio::spawn(accept(tcp, routes)))
    }

    pub async fn forget_listener(port: u16) {
        LISTENERS.lock().await.remove(&port).unwrap();
    }

    /// Send one request through the real HTTP/1 server and `proxy`, without TLS.
    async fn send(route: &Arc<Route>, line: &str, headers: &[&str]) -> tokio::io::DuplexStream {
        let (mut client, server) = tokio::io::duplex(65536);
        let route = route.clone();
        let host = route.p.host.clone();
        let mut text = format!("{line} HTTP/1.1\r\nHost: {host}\r\n");
        for header in headers {
            text += &format!("{}\r\n", header.replace("demo.localhost", &host));
        }
        tokio::spawn(async move {
            let service = service_fn(move |req| {
                let route = route.clone();
                async move {
                    Ok::<_, std::convert::Infallible>(
                        proxy(req, route.clone(), &route.p.host)
                            .await
                            .unwrap_or_else(|_| fail(502, "Unavailable")),
                    )
                }
            });
            let _ = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(server), service)
                .with_upgrades()
                .await;
        });
        client
            .write_all(format!("{text}\r\n").as_bytes())
            .await
            .unwrap();
        client
    }

    pub async fn head(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> String {
        let mut reply = String::new();
        while !reply.ends_with("\r\n\r\n") {
            reply.push(stream.read_u8().await.unwrap() as char);
        }
        reply
    }

    pub async fn ask(route: &Arc<Route>, line: &str, headers: &[&str]) -> String {
        let mut client = send(route, line, headers).await;
        let mut reply = head(&mut client).await;
        let length = reply
            .lines()
            .find_map(|x| x.strip_prefix("content-length: ")?.parse::<usize>().ok());
        if let Some(length) = length
            && !line.starts_with("HEAD")
        {
            let mut body = vec![0; length];
            client.read_exact(&mut body).await.unwrap();
            reply += std::str::from_utf8(&body).unwrap();
        }
        reply
    }

    /// Keep both ends open, with the proxy waiting for the response headers.
    pub async fn pending(
        route: &Arc<Route>,
        line: &str,
        headers: &[&str],
    ) -> (tokio::io::DuplexStream, TcpStream) {
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = backend.local_addr().unwrap().port();
        route.port.store(port, SeqCst);
        let client = send(route, line, headers).await;
        let (mut stream, _) = timeout(Duration::from_secs(3), backend.accept())
            .await
            .expect("request did not reach the backend")
            .unwrap();
        assert!(head(&mut stream).await.starts_with(line));
        (client, stream)
    }

    // Header sets recorded on 2026-12-18 from Chromium and WebKit tabs.
    pub const VITE_PING: &[&str] = &[
        "Origin: https://demo.localhost",
        "Connection: Upgrade",
        "Upgrade: websocket",
        "Sec-WebSocket-Version: 13",
        "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==",
        "Sec-WebSocket-Protocol: vite-ping",
    ];
    pub const TYPED: &[&str] = &[
        "Sec-Fetch-Site: none",
        "Sec-Fetch-Mode: navigate",
        "Sec-Fetch-Dest: document",
    ];
    /// `location.reload()` and a Refresh header look the same in both engines.
    pub const SELF_RELOAD: &[&str] = &[
        "Sec-Fetch-Site: same-origin",
        "Sec-Fetch-Mode: navigate",
        "Sec-Fetch-Dest: document",
        "Referer: https://demo.localhost/orders?page=2",
    ];
}

#[cfg(test)]
mod wake_tests {
    use super::{testing::*, *};

    async fn woke(route: &Route) -> bool {
        timeout(Duration::from_millis(1), route.wake.notified())
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn a_deliberate_open_cannot_revive_a_missing_or_retired_checkout() {
        let route = Route::new(project("demo.localhost"));
        for flag in [&route.missing, &route.closed] {
            flag.store(true, SeqCst);
            assert!(
                ask(&route, "GET /", TYPED)
                    .await
                    .starts_with("HTTP/1.1 410")
            );
            assert!(!woke(&route).await);
            assert_eq!(route.requests.load(SeqCst), 0);
            flag.store(false, SeqCst);
        }
    }

    #[tokio::test]
    async fn an_open_tab_does_not_wake_a_sleeping_preview() {
        let route = Route::new(project("demo.localhost"));
        route.activity.store(1000, SeqCst);
        let webkit_ping = [VITE_PING, &["Sec-Fetch-Mode: websocket"]].concat();
        let get = "GET /orders?page=2";
        let cases: &[(&str, &str, &[&str])] = &[
            ("Vite ping", "GET /", VITE_PING),
            ("WebKit ping", "GET /", &webkit_ping),
            ("Next.js socket", "GET /_next/webpack-hmr", &VITE_PING[..5]),
            ("Self reload", get, SELF_RELOAD),
            (
                "Fetch",
                "GET /api/orders",
                &["Sec-Fetch-Mode: cors", "Sec-Fetch-Dest: empty"],
            ),
            (
                "Image",
                "GET /logo.png",
                &["Sec-Fetch-Mode: no-cors", "Sec-Fetch-Dest: image"],
            ),
            (
                "Frame",
                get,
                &["Sec-Fetch-Mode: navigate", "Sec-Fetch-Dest: iframe"],
            ),
            (
                "Prerender",
                get,
                &[TYPED, &["Sec-Purpose: prefetch;prerender"]].concat(),
            ),
            ("Form", "POST /orders", &["Content-Length: 0"]),
        ];
        let mut wrong = Vec::new();
        for (name, line, headers) in cases {
            let reply = ask(&route, line, headers).await;
            assert!(reply.starts_with("HTTP/1.1 503"), "{name}: {reply}");
            if woke(&route).await {
                wrong.push(format!("{name} woke it"));
            }
            if route.activity.swap(1000, SeqCst) != 1000 {
                wrong.push(format!("{name} reset the idle clock"));
            }
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[tokio::test]
    async fn a_deliberate_open_wakes_a_sleeping_preview() {
        let route = Route::new(project("demo.localhost"));
        let clicked = |referer| {
            [
                "Sec-Fetch-Site: same-origin",
                "Sec-Fetch-Mode: navigate",
                "Sec-Fetch-Dest: document",
                referer,
            ]
        };
        let same_page = "Referer: https://demo.localhost/orders";
        let cases: &[(&str, &str, &[&str])] = &[
            ("Typed", "GET /orders", TYPED),
            (
                "WebKit link",
                "GET /orders",
                &clicked("Referer: https://demo.localhost/"),
            ),
            (
                "Chromium link to the same page",
                "GET /orders",
                &[&clicked(same_page)[..], &["Sec-Fetch-User: ?1"]].concat(),
            ),
            ("curl", "GET /", &[]),
            ("curl -I", "HEAD /", &[]),
        ];
        for (name, line, headers) in cases {
            route.activity.store(1000, SeqCst);
            let reply = ask(&route, line, headers).await;
            assert!(reply.starts_with("HTTP/1.1 503"), "{name}: {reply}");
            assert!(reply.contains("retry-after: 3"), "{name}: {reply}");
            assert!(woke(&route).await, "{name}");
            assert!(route.activity.load(SeqCst) > 1000, "{name}");
        }
    }

    #[tokio::test]
    async fn the_start_page_reloads_without_asking_to_wake_again() {
        let route = Route::new(project("demo.localhost"));
        let get = "GET /orders?page=2";
        let first = ask(&route, get, TYPED).await;
        assert!(woke(&route).await);
        let reload = ask(&route, get, SELF_RELOAD).await;
        assert!(!woke(&route).await);
        for reply in [first, reload] {
            let (headers, body) = reply.split_once("\r\n\r\n").unwrap();
            assert!(headers.starts_with("HTTP/1.1 503"));
            assert!(headers.contains("content-type: text/html; charset=utf-8"));
            assert!(headers.contains("cache-control: no-store"));
            assert!(headers.contains("retry-after: 3"));
            // Only this page's own script runs, and it can only ask this origin.
            let nonce = headers.split_once("'nonce-").unwrap().1;
            let nonce = nonce.split_once('\'').unwrap().0;
            assert!(headers.contains("connect-src 'self'") && !headers.contains("refresh:"));
            assert_eq!(body.matches("<script").count(), 1);
            assert!(body.contains(&format!("<script nonce=\"{nonce}\">")));
            assert!(body.contains("Cradle is starting your environment"));
            assert!(body.contains("<h1>Starting your environment</h1>"));
        }
    }

    #[tokio::test]
    async fn a_failed_start_stops_refreshing_the_tab() {
        let route = Route::new(project("demo.localhost"));
        route.starting();
        route.refuse("Could not start <app>.");
        let reply = ask(&route, "GET /orders?page=2", SELF_RELOAD).await;
        assert!(!reply.contains("retry-after:") && !woke(&route).await);
        assert!(reply.contains("Could not start &lt;app&gt;."));
        assert!(reply.contains("<body class=\"failed\">") && !reply.contains("Wake it"));
        assert!(reply.contains("<h1>Couldn’t start environment</h1>"));
    }

    const FOLLOW: &[&str] = &[
        "Sec-Fetch-Site: same-origin",
        "Sec-Fetch-Mode: cors",
        "Sec-Fetch-Dest: empty",
        "X-Cradle-Boot: 1",
    ];

    #[tokio::test]
    async fn the_start_page_follows_the_log_without_using_the_environment() {
        let route = Route::new(project("demo.localhost"));
        route.activity.store(1000, SeqCst);
        route.starting();
        route.boot.say("web", "npm error <missing>");
        let get = format!("GET {BOOT_PATH}");
        let read = async || {
            let reply = ask(&route, &get, FOLLOW).await;
            assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
            assert!(reply.contains("cache-control: no-store"));
            let body = reply.split_once("\r\n\r\n").unwrap().1;
            serde_json::from_str::<serde_json::Value>(body).unwrap()
        };
        let now = read().await;
        assert_eq!(now["state"], "starting");
        assert_eq!(
            now["lines"],
            serde_json::json!([["web", "npm error <missing>"]])
        );
        route.refuse("App exited.");
        let now = read().await;
        assert_eq!(
            (&now["state"], &now["reason"]),
            (&"failed".into(), &"App exited.".into())
        );
        assert_eq!(now["lines"].as_array().unwrap().len(), 1);
        assert!(!woke(&route).await);
        assert_eq!(route.activity.load(SeqCst), 1000);
        assert_eq!(route.requests.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn only_the_start_page_can_read_the_log() {
        let route = Route::new(project("demo.localhost"));
        route.starting();
        route.boot.say("web", "password=hunter2");
        let get = format!("GET {BOOT_PATH}");
        let other_site = [&["Sec-Fetch-Site: same-site"], &FOLLOW[1..]].concat();
        let other_origin = [FOLLOW, &["Origin: https://evil.localhost"]].concat();
        let cases: &[&[&str]] = &[&[], &FOLLOW[3..], &FOLLOW[..3], &other_site, &other_origin];
        for headers in cases {
            let reply = ask(&route, &get, headers).await;
            assert!(!reply.contains("hunter2"), "{headers:?}: {reply}");
        }
        assert!(!ask(&route, "GET /", TYPED).await.contains("hunter2"));
    }

    #[tokio::test]
    async fn an_app_that_does_not_answer_yet_keeps_the_start_page() {
        let route = Route::new(project("demo.localhost"));
        let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
        route.starting();
        route
            .port
            .store(closed.local_addr().unwrap().port(), SeqCst);
        drop(closed);
        let reply = ask(&route, "GET /orders?page=2", SELF_RELOAD).await;
        assert!(reply.contains("<h1>Starting your environment</h1>"));
        let probe = format!("X-Cradle-Probe: {}", route.probe);
        assert!(
            ask(&route, "GET /", &[&probe])
                .await
                .starts_with("HTTP/1.1 502")
        );
        // Once it was ready, an outage is the app's own.
        route.waking.store(false, SeqCst);
        assert!(
            ask(&route, "GET /", TYPED)
                .await
                .starts_with("HTTP/1.1 502")
        );
        assert_eq!(route.requests.load(SeqCst), 0);
    }

    #[tokio::test]
    async fn origin_checks_come_before_the_wake_rule() {
        let route = Route::new(project("demo.localhost"));
        route.activity.store(1000, SeqCst);
        let evil = ["Origin: https://evil.localhost"];
        assert!(
            ask(&route, "GET /", &[TYPED, &evil].concat())
                .await
                .starts_with("HTTP/1.1 403")
        );
        assert!(
            ask(&route, "GET /", &VITE_PING[1..])
                .await
                .starts_with("HTTP/1.1 403")
        );
        assert!(
            ask(&route, "GET https://demo.localhost/", TYPED)
                .await
                .starts_with("HTTP/1.1 421")
        );
        assert!(!woke(&route).await);
        assert_eq!(route.activity.load(SeqCst), 1000);
    }

    #[tokio::test]
    async fn a_reconnecting_socket_and_status_probe_are_not_activity_while_awake() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = Route::new(project("demo.localhost"));
        route
            .port
            .store(backend.local_addr().unwrap().port(), SeqCst);
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = backend.accept().await {
                let _ = tcp.read(&mut [0; 4096]).await;
                let _ = tcp
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
        });
        route.activity.store(1000, SeqCst);
        ask(&route, "GET /", VITE_PING).await;
        assert_eq!(route.activity.load(SeqCst), 1000);
        let probe = format!("X-Cradle-Probe: {}", route.probe);
        assert!(ask(&route, "GET /", &[&probe]).await.ends_with("ok"));
        assert_eq!(route.activity.load(SeqCst), 1000);
        assert_eq!(route.requests.load(SeqCst), 0);
        let data = ["Sec-Fetch-Mode: cors", "Sec-Fetch-Dest: empty"];
        assert!(ask(&route, "GET /data", &data).await.ends_with("ok"));
        assert!(route.activity.load(SeqCst) > 1000);
    }
}
