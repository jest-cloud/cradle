//! One fixed hot-reload test path. Rebuild the upstream handshake from
//! allowlisted values and tunnel the upgraded stream to the selected web worker.
use crate::process::{Body, LOCAL, response};
use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http_body_util::Full;
use hyper::{Request, Response, body::Incoming, upgrade};
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{Message, handshake::derive_accept_key, protocol::Role},
};

pub fn valid(req: &Request<Incoming>) -> bool {
    let h = req.headers();
    h.get("upgrade")
        .is_some_and(|x| x.as_bytes().eq_ignore_ascii_case(b"websocket"))
        && h.get("connection")
            .is_some_and(|x| x.as_bytes().eq_ignore_ascii_case(b"upgrade"))
        && h.get("sec-websocket-version").is_some_and(|x| x == "13")
        && h.get("sec-websocket-key").is_some_and(|x| x.len() == 24)
}

pub fn worker(mut req: Request<Incoming>, name: String) -> Result<Response<Body>> {
    if !valid(&req) {
        return Ok(response(400, "Invalid upgrade"));
    }
    let accept = derive_accept_key(req.headers()["sec-websocket-key"].as_bytes());
    let socket = upgrade::on(&mut req);
    tokio::spawn(async move {
        let Ok(s) = socket.await else { return };
        let options = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(1024))
            .max_frame_size(Some(1024));
        let mut ws =
            WebSocketStream::from_raw_socket(TokioIo::new(s), Role::Server, Some(options)).await;
        while let Some(Ok(Message::Text(command))) = ws.next().await {
            if command != "ping" {
                break;
            }
            if ws
                .send(Message::text(format!(
                    "reload:{name}:{}",
                    std::process::id()
                )))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    Ok(Response::builder()
        .status(101)
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-accept", accept)
        .body(Full::new(Bytes::new()))?)
}

pub async fn forward(mut req: Request<Incoming>, port: u16) -> Result<Response<Body>> {
    let stream = TcpStream::connect((LOCAL, port)).await?;
    let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    let local = Request::get("/reload")
        .header("host", format!("{LOCAL}:{port}"))
        .header("upgrade", "websocket")
        .header("connection", "Upgrade")
        .header("sec-websocket-version", "13")
        .header("sec-websocket-key", &req.headers()["sec-websocket-key"])
        .body(Full::new(Bytes::new()))?;
    let mut res = tx.send_request(local).await?;
    ensure!(res.status() == 101, "upgrade refused");
    let accept = res
        .headers()
        .get("sec-websocket-accept")
        .context("upstream did not reply")?
        .clone();
    let front = upgrade::on(&mut req);
    let back = upgrade::on(&mut res);
    tokio::spawn(async move {
        if let (Ok(a), Ok(b)) = tokio::join!(front, back) {
            let _ = tokio::io::copy_bidirectional(&mut TokioIo::new(a), &mut TokioIo::new(b)).await;
        }
    });
    Ok(Response::builder()
        .status(101)
        .header("connection", "Upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-accept", accept)
        .body(Full::new(Bytes::new()))?)
}
