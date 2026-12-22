//! Black-box acceptance tests for the same executable used by the app.
use serde_json::Value;
use std::{
    net::{Ipv4Addr, TcpStream},
    process::Command,
};

fn exercise(mode: &str) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_cradle-build"))
        .arg(mode)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let steps = report["steps"].as_array().unwrap();
    let counts = steps
        .iter()
        .map(|s| s["count"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(counts, [6, 7, 10, 7, 10, 7, 3, 0]);
    assert_eq!(report["launches"], 13);
    assert_eq!(report["stopped"], 13);
    assert_ne!(report["shared"], report["private"]);
    assert_eq!(report["origins"].as_array().unwrap().len(), 3);
    for url in report["origins"].as_array().unwrap() {
        let s = url.as_str().unwrap();
        assert!(
            s.starts_with("https://web-") && s.ends_with(&format!(".localhost:{}", report["port"]))
        );
    }
    for s in &steps[..7] {
        assert_eq!(s["instances"]["provider/pdf-v8"], report["shared"]);
    }
    assert_ne!(
        steps[2]["instances"]["tree/ledger/invoices/pdf"],
        steps[4]["instances"]["tree/ledger/invoices/pdf"]
    );
    assert!(
        TcpStream::connect((Ipv4Addr::LOCALHOST, report["port"].as_u64().unwrap() as u16)).is_err()
    );
    report
}

#[test]
fn native_https_sleep_wake_and_cleanup() {
    let report = exercise("--test");
    assert_eq!(report["wss"], true);
    let steps = report["steps"].as_array().unwrap();
    let loaded = steps[2]["footprint"].as_u64().unwrap();
    let sleeping = steps[3]["footprint"].as_u64().unwrap();
    assert!(loaded > sleeping + 48 * 1024 * 1024);
    assert_eq!(steps.last().unwrap()["footprint"], 0);
}

#[test]
#[ignore = "downloads a signed release and runs an isolated Lighter VM"]
fn container_https_sleep_wake_and_cleanup() {
    let report = exercise("--containers");
    assert_eq!(report["backend"], "Lighter containers");
    assert_eq!(report["wss"], false);
}
