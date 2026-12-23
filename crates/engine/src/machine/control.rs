//! Standalone dmx daemon protocol v1. Never contact launchd or an ambient
//! Docker context. A plain "stop" leaves the listener able to wake the VM.
use super::Machine;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    },
    path::Path,
    time::{Duration, Instant},
};

fn socket(path: &Path) -> Result<()> {
    let m = path.symlink_metadata()?;
    ensure!(
        m.file_type().is_socket() && m.uid() == unsafe { libc::geteuid() },
        "Expected a private dmx socket"
    );
    Ok(())
}

fn request(stream: &mut UnixStream, id: u32, method: &str) -> Result<Value> {
    let payload = serde_json::to_vec(&json!({"method":method,"id":id,"params":{}}))?;
    stream.write_all(&((payload.len() + 1) as u32).to_be_bytes())?;
    stream.write_all(&[0])?;
    stream.write_all(&payload)?;
    let mut header = [0u8; 5];
    stream.read_exact(&mut header)?;
    let n = u32::from_be_bytes(header[..4].try_into()?) as usize;
    ensure!(
        (2..=65536).contains(&n) && header[4] == 0,
        "Invalid dmx response"
    );
    let mut bytes = vec![0; n - 1];
    stream.read_exact(&mut bytes)?;
    let mut reply: Value = serde_json::from_slice(&bytes)?;
    ensure!(
        reply["id"] == id && reply["ok"] == true,
        "dmx {method} failed"
    );
    Ok(reply["result"].take())
}

fn connect(home: &Path) -> Result<(UnixStream, u32)> {
    let control = home.join("dmx.sock");
    socket(&control)?;
    let mut stream = UnixStream::connect(control)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    let hello = request(&mut stream, 1, "hello")?;
    let pid = u32::try_from(hello["pid"].as_u64().context("Missing dmx PID")?)?;
    ensure!(
        (2..=i32::MAX as u32).contains(&pid)
            && hello["protocol"] == 1
            && hello["version"] == "0.5.0",
        "Incompatible dmx daemon"
    );
    Ok((stream, pid))
}

impl Machine {
    pub fn pid(home: &Path) -> Result<u32> {
        Ok(connect(home)?.1)
    }

    pub(super) fn check_daemon(&mut self, started: bool) -> Result<()> {
        let home = self.storage();
        let (mut stream, pid) = connect(&home)?;
        let status = request(&mut stream, 2, "status")?;
        let docker = home.join("docker.sock");
        socket(&docker)?;
        ensure!(
            status["pid"] == pid
                && status["launchd"] == false
                && status["socket"] == home.join("dmx.sock").to_str().context("Invalid socket")?
                && status["docker_socket"] == docker.to_str().context("Invalid Docker socket")?
                && status["disk"]["path"]
                    == home.join("data.img").to_str().context("Invalid disk")?,
            "Unexpected dmx instance"
        );
        self.pid = Some(pid);
        self.started = started;
        ensure!(
            status["state"] == "running" && status["cpus"] == Self::configured_cpus(&home)?,
            "dmx did not start the configured VM"
        );
        Ok(())
    }

    pub(super) fn quit(&self) -> Result<()> {
        let home = self.storage();
        if !Self::active(&home)? {
            return Ok(());
        }
        let (mut stream, pid) = connect(&home)?;
        ensure!(Some(pid) == self.pid, "dmx daemon changed");
        request(&mut stream, 2, "quit")?;
        drop(stream);
        let deadline = Instant::now() + Duration::from_secs(30);
        while Self::active(&home)? {
            ensure!(
                Instant::now() < deadline,
                "Timed out waiting for dmx shutdown"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }
}
