//! HTTP on the manager's private engine socket, independent of Docker contexts.
use anyhow::{Result, ensure};
use bytes::Bytes;
use futures_util::{StreamExt, stream};
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{net::UnixStream, time::timeout};

pub(crate) struct Socket {
    socket: PathBuf,
}

impl Socket {
    pub fn new(engine: &Path) -> Result<Self> {
        let socket = engine.join("docker.sock");
        // The engine's folder can be a link to another drive.
        let dir = engine.metadata()?;
        let file = socket.symlink_metadata()?;
        let uid = unsafe { libc::geteuid() };
        ensure!(dir.is_dir() && dir.uid() == uid && dir.mode() & 0o077 == 0);
        ensure!(file.file_type().is_socket() && file.uid() == uid);
        Ok(Self { socket })
    }

    pub async fn get<T: DeserializeOwned>(&self, uri: &str) -> Result<T> {
        let data = self
            .request(Request::get(uri).body(Full::default())?)
            .await?;
        Ok(serde_json::from_slice(&data)?)
    }

    async fn post(&self, uri: &str, body: Value) -> Result<Bytes> {
        let request = Request::post(uri)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(serde_json::to_vec(&body)?)))?;
        self.request(request).await
    }

    async fn request(&self, mut request: Request<Full<Bytes>>) -> Result<Bytes> {
        let stream = UnixStream::connect(&self.socket).await?;
        ensure!(stream.peer_cred()?.uid() == unsafe { libc::geteuid() });
        let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
        request.headers_mut().insert("host", "localhost".parse()?);
        request.headers_mut().insert("connection", "close".parse()?);
        // Poll the driver with the request so cancellation drops both halves.
        let read = async {
            let reply = sender.send_request(request).await?;
            ensure!(reply.status().is_success());
            let data = Limited::new(reply.into_body(), 4 * 1024 * 1024)
                .collect()
                .await
                .map_err(|_| anyhow::anyhow!("Incomplete engine response"))?
                .to_bytes();
            Ok(data)
        };
        let (body, _) = tokio::try_join!(read, async {
            connection.await.map_err(anyhow::Error::from)
        })?;
        Ok(body)
    }
}

/// Read an existing local tag from the private engine. Never pull an
/// image or consult another Docker context while estimating a start.
pub async fn local_image(engine: &Path, tag: &str) -> Result<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Image {
        id: String,
        repo_tags: Vec<String>,
    }
    ensure!(
        !tag.is_empty()
            && tag
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b":._-".contains(&c))
    );
    let socket = Socket::new(engine)?;
    let record: Image = timeout(
        Duration::from_secs(1),
        socket.get(&format!("/v1.41/images/{tag}/json")),
    )
    .await??;
    ensure!(
        record.id.strip_prefix("sha256:").is_some_and(full_id)
            && record.repo_tags.iter().any(|value| value == tag)
    );
    Ok(record.id)
}

/// One line that a service printed, in nanoseconds of this Mac's clock.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub at: i128,
    pub service: String,
    pub text: String,
}

/// What these containers printed since a moment, by placement. The VM's clock
/// can lag behind the Mac's after sleep, so ask in its time and answer in ours.
pub async fn output(
    engine: &Path,
    services: &BTreeMap<String, String>,
    since: i128,
) -> Result<Vec<Output>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Info {
        system_time: String,
    }
    let socket = &Socket::new(engine)?;
    let info: Info = socket.get("/v1.41/info").await?;
    let now = time::OffsetDateTime::now_utc().unix_timestamp_nanos();
    let ahead = nanos(&info.system_time).map_or(0, |vm| vm - now);
    // Reading the clock takes a moment. An extra second loses no first line.
    let from = (since + ahead) / 1_000_000_000 - 1;
    let all = crate::usage::Meter::new(engine)?.all_containers().await?;
    let mut reads = stream::iter(all.into_iter().filter_map(|c| {
        let service = services.get(c.labels.get("cradle.placement")?)?.clone();
        (full_id(&c.id) && c.state != "created").then_some((c.id, service))
    }))
    .map(|(id, service)| async move {
        let uri = format!(
            "/v1.41/containers/{id}/logs?stdout=true&stderr=true&timestamps=true&tail=200&since={from}"
        );
        let data = socket
            .request(Request::get(uri).body(Full::default())?)
            .await?;
        anyhow::Ok((service, data))
    })
    .buffer_unordered(4);
    let mut lines = Vec::new();
    while let Some(read) = reads.next().await {
        // A container can end and disappear while its neighbors carry on.
        let Ok((service, data)) = read else { continue };
        for line in String::from_utf8_lossy(&unframe(&data)).lines() {
            if let Some((stamp, text)) = line.split_once(' ')
                && let Some(at) = nanos(stamp)
            {
                lines.push(Output {
                    at: at - ahead,
                    service: service.clone(),
                    text: text.trim_end_matches('\r').to_owned(),
                });
            }
        }
    }
    Ok(lines)
}

fn nanos(stamp: &str) -> Option<i128> {
    use time::{OffsetDateTime, format_description::well_known::Rfc3339};
    let time = OffsetDateTime::parse(stamp, &Rfc3339).ok()?;
    Some(time.unix_timestamp_nanos())
}

/// Without a terminal, Docker puts eight bytes before each piece of output:
/// the stream, three zeros and the length. With one, it sends plain text.
fn unframe(data: &[u8]) -> Vec<u8> {
    let mut text = Vec::with_capacity(data.len());
    let mut rest = data;
    while let [0..=2, 0, 0, 0, a, b, c, d, tail @ ..] = rest {
        let size = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
        let (piece, next) = tail.split_at(size.min(tail.len()));
        text.extend_from_slice(piece);
        rest = next;
    }
    text.extend_from_slice(rest);
    text
}

/// A Docker exec is allocated separately from starting it. Persist this handle
/// before start. Recovery must only inspect it, never retry the start request.
#[derive(Clone, Serialize, Deserialize)]
pub struct Exec {
    id: String,
    container: String,
}

fn full_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit())
}

const API_TIMEOUT: Duration = Duration::from_secs(5);

impl Exec {
    pub async fn create(engine: &Path, container: &str, command: &[&str]) -> Result<Self> {
        ensure!(full_id(container));
        let socket = Socket::new(engine)?;
        let data = timeout(
            API_TIMEOUT,
            socket.post(
                &format!("/v1.41/containers/{container}/exec"),
                json!({"Cmd":command}),
            ),
        )
        .await??;
        #[derive(Deserialize)]
        struct Created {
            #[serde(rename = "Id")]
            id: String,
        }
        let Created { id } = serde_json::from_slice(&data)?;
        ensure!(full_id(&id));
        Ok(Self {
            id,
            container: container.to_owned(),
        })
    }

    pub async fn start(&self, engine: &Path) -> Result<()> {
        ensure!(full_id(&self.id));
        let socket = Socket::new(engine)?;
        timeout(
            API_TIMEOUT,
            socket.post(
                &format!("/v1.41/exec/{}/start", self.id),
                json!({"Detach":true}),
            ),
        )
        .await??;
        Ok(())
    }

    /// None means positively identified and running. Missing, unstarted and
    /// contradictory records are errors, never proof that the worker exited.
    pub async fn exit(&self, engine: &Path, container: &str) -> Result<Option<i32>> {
        ensure!(full_id(&self.id) && full_id(container) && self.container == container);
        let socket = Socket::new(engine)?;
        let record = timeout(
            API_TIMEOUT,
            socket.get(&format!("/v1.41/exec/{}/json", self.id)),
        )
        .await??;
        self.verify(&record)
    }

    fn verify(&self, record: &Value) -> Result<Option<i32>> {
        ensure!(record["ID"] == self.id && record["ContainerID"] == self.container);
        match (record["Running"].as_bool(), record.get("ExitCode")) {
            (Some(true), Some(Value::Null)) => Ok(None),
            (Some(false), Some(code)) if record["Pid"].as_u64().is_some_and(|p| p > 0) => {
                Ok(Some(serde_json::from_value(code.clone())?))
            }
            _ => anyhow::bail!("Unconfirmed exec state"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_is_read_with_and_without_a_terminal() {
        let mut framed = vec![1, 0, 0, 0, 0, 0, 0, 4];
        framed.extend(b"one\n");
        framed.extend([2, 0, 0, 0, 0, 0, 0, 200]);
        framed.extend(b"cut off");
        assert_eq!(unframe(&framed), b"one\ncut off");
        assert_eq!(unframe(b"2026-12-24T"), b"2026-12-24T");
        assert_eq!(nanos("1970-01-01T00:00:01.000000002Z"), Some(1_000_000_002));
        assert_eq!(nanos("1970-01-01T01:00:01+01:00"), Some(1_000_000_000));
        assert_eq!(nanos("soon"), None);
    }

    #[test]
    fn only_a_matching_started_exec_with_an_exit_code_confirms_exit() {
        let exec = Exec {
            id: "a".repeat(64),
            container: "b".repeat(64),
        };
        let mut record = json!({"ID":exec.id, "ContainerID":exec.container,
                                "Running":false, "ExitCode":null, "Pid":0});
        assert!(exec.verify(&record).is_err());
        record["ExitCode"] = json!(0);
        assert!(exec.verify(&record).is_err());
        record["Pid"] = json!(412);
        record["Running"] = json!(true);
        assert!(exec.verify(&record).is_err());
        record["ExitCode"] = Value::Null;
        assert_eq!(exec.verify(&record).unwrap(), None);
        record["Running"] = json!(false);
        assert!(exec.verify(&record).is_err());
        for code in [0, 1, 124, 137] {
            record["ExitCode"] = json!(code);
            assert_eq!(exec.verify(&record).unwrap(), Some(code));
        }
        for key in ["ID", "ContainerID", "Running", "Pid", "ExitCode"] {
            let mut incomplete = record.clone();
            incomplete.as_object_mut().unwrap().remove(key);
            assert!(exec.verify(&incomplete).is_err());
        }
        for key in ["ID", "ContainerID"] {
            let mut changed = record.clone();
            changed[key] = json!("c".repeat(64));
            assert!(exec.verify(&changed).is_err());
        }
    }
}

/// Desktop operations never remove or recreate the container. The caller
/// resolves the current private placement before handing us its immutable ID.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Operation {
    Start,
    Stop,
    Restart,
    Pause,
    Resume,
}
impl Operation {
    pub fn accepts(self, state: &str) -> bool {
        match self {
            Self::Start => state == "exited",
            Self::Resume => state == "paused",
            _ => state == "running",
        }
    }
    pub fn expected(self) -> &'static str {
        match self {
            Self::Stop => "exited",
            Self::Pause => "paused",
            _ => "running",
        }
    }
    pub async fn run(self, engine: &Path, id: &str) -> Result<()> {
        ensure!(full_id(id), "Invalid container identity");
        let route = match self {
            Self::Start => "start",
            Self::Stop => "stop?t=8",
            Self::Restart => "restart?t=8",
            Self::Pause => "pause",
            Self::Resume => "unpause",
        };
        let socket = Socket::new(engine)?;
        let request =
            Request::post(format!("/v1.41/containers/{id}/{route}")).body(Full::default())?;
        timeout(Duration::from_secs(16), socket.request(request)).await??;
        Ok(())
    }
}
