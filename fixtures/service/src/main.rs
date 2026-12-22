//! A static Linux arm64 service for an otherwise empty container image.
//! Its arguments and dependencies are always supplied by the lab.
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    time::Duration,
};
fn query(alias: &str) -> std::io::Result<String> {
    let mut s = TcpStream::connect((alias, 8080))?;
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    write!(s, "GET /probe HTTP/1.0\r\nHost: {alias}\r\n\r\n")?;
    let mut reply = String::new();
    s.take(65536).read_to_string(&mut reply)?;
    Ok(reply
        .split_once("\r\n\r\n")
        .ok_or(std::io::ErrorKind::InvalidData)?
        .1
        .into())
}
fn serve(mut s: TcpStream, name: &str, id: u32, deps: &[String]) -> std::io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut request = [0; 4096];
    let mut used = 0;
    while used < request.len() {
        let count = s.read(&mut request[used..])?;
        if count == 0 {
            return Ok(());
        }
        used += count;
        if request[..used].windows(4).any(|x| x == b"\r\n\r\n") {
            break;
        }
    }
    if !request.starts_with(b"GET /probe HTTP/1.") {
        return Ok(());
    }
    let children = deps
        .iter()
        .map(|d| query(d))
        .collect::<std::io::Result<Vec<_>>>()?;
    let data = format!(
        "{{\"key\":\"{name}\",\"pid\":{id},\"via\":[{}]}}",
        children.join(",")
    );
    write!(
        s,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
        data.len()
    )
}
fn main() {
    let mut args = std::env::args().skip(1);
    let name = args.next().unwrap();
    assert!(
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-/".contains(&b))
    );
    let mib: usize = args.next().unwrap().parse().unwrap();
    assert!(mib <= 1024);
    let deps = args.collect::<Vec<_>>();
    // PID 1 repeats across containers. The marker comes from a fresh kernel UUID.
    let id = u32::from_str_radix(
        &std::fs::read_to_string("/proc/sys/kernel/random/uuid").unwrap()[..8],
        16,
    )
    .unwrap();
    let mut pages = vec![0u8; mib * 1024 * 1024];
    for (i, chunk) in pages.chunks_mut(4096).enumerate() {
        chunk[..8].copy_from_slice(&(i + 1).to_ne_bytes());
    }
    let server = TcpListener::bind("0.0.0.0:8080").unwrap();
    if name == "tree/ledger/invoices/web" {
        let path = "/state/witness";
        if let Ok(prior) = std::fs::read_to_string(path) {
            println!("resumed {}", prior);
        } else {
            std::fs::write(path, id.to_string()).unwrap();
            println!("created {}", id);
        }
    }
    println!("ready {id}");
    for sock in server.incoming().flatten() {
        std::hint::black_box(&pages);
        if let Err(e) = serve(sock, &name, id, &deps) {
            eprintln!("{e}")
        }
    }
}
