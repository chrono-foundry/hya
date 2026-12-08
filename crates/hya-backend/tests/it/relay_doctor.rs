//! Smoke CLI wiring test for `hya relay doctor` exit codes and JSON output.
//! Target parsing, redaction, stdin/argv warnings, and report formatting live
//! in `src/relay_doctor.rs` unit tests.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Write as _;
use std::process::{Command, Stdio};
use std::time::Duration;

use hya_backend::relay_net::proxy::ProxyLimits;
use hya_backend::relay_net::server::{RelayServer, RelayServerConfig};
use serde_json::Value;
use tokio::net::TcpListener;

use crate::common::{Scratch, TestResult, assert_success, create_db, hya_bin, wait_until};

fn doctor(target: &str) -> Result<std::process::Output, Box<dyn std::error::Error>> {
    Ok(Command::new(hya_bin())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("NO_COLOR", "1")
        .args(["relay", "doctor", target, "--timeout", "3", "--json"])
        .output()?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_doctor_cli_exits_0_when_reachable_and_1_when_unreachable() -> TestResult {
    let config = RelayServerConfig::new("127.0.0.1:0".parse().expect("valid addr"));
    let (addr, serve) = RelayServer::bind(config, std::future::pending()).await?;
    let relay = tokio::spawn(serve);

    let ok = doctor(&format!("http://{addr}"))?;
    relay.abort();
    assert!(ok.status.success(), "{ok:?}");
    let report: Value = serde_json::from_slice(&ok.stdout)?;
    assert_eq!(report["reachable"], true);
    assert_eq!(report["recommended_transport"], "auto");

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let closed = listener.local_addr()?;
    drop(listener);
    let down = doctor(&format!("http://{closed}"))?;
    assert_eq!(down.status.code(), Some(1), "{down:?}");
    let report: Value = serde_json::from_slice(&down.stdout)?;
    assert_eq!(report["reachable"], false);
    assert!(report["recommended_transport"].is_null());
    Ok(())
}

/// `--measure-idle` reports the idle gap the path cuts: a proxy with a 6 s idle
/// timeout lets a silent tunnel survive 5 s and cuts it within 10 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn relay_doctor_measure_idle_reports_the_proxy_idle_cut() -> TestResult {
    let limits = ProxyLimits {
        idle_timeout: Duration::from_secs(6),
        ..ProxyLimits::default()
    };
    let config = RelayServerConfig::new("127.0.0.1:0".parse()?).limits(limits);
    let (addr, serve) = RelayServer::bind(config, std::future::pending()).await?;
    let relay = tokio::spawn(serve);
    let s = Scratch::new("hya-relay-doctor-idle")?;
    let db = s.0.join("s.db");
    create_db(&db)?;
    let relay_url = format!("http://{addr}");
    // Host heartbeats below the proxy idle timeout keep the room registered.
    let started = s
        .hya()
        .args(["server", "start", "--json", "--relay", &relay_url])
        .args(["--relay-heartbeat", "2", "--db"])
        .arg(&db)
        .output()?;
    assert_success("server start", &started);
    let result = async {
        let link = String::from_utf8_lossy(&started.stderr)
            .lines()
            .find_map(|l| l.strip_prefix("hya relay link: "))
            .ok_or("no relay link")?
            .to_owned();
        wait_until("relay connected", Duration::from_secs(15), || {
            s.hya()
                .args(["relay", "status", "--json", "--db"])
                .arg(&db)
                .output()
                .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("RELAY_STATE_CONNECTED"))
        })?;
        let mut doctor = s
            .hya()
            .args(["relay", "doctor", "-", "--measure-idle", "--json"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        doctor
            .stdin
            .take()
            .ok_or("stdin")?
            .write_all(format!("{link}\n").as_bytes())?;
        let out = tokio::task::spawn_blocking(move || doctor.wait_with_output()).await??;
        assert!(out.status.success(), "{out:?}");
        let report: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(report["idle"]["survived_secs"], 5, "{report}");
        assert_eq!(report["idle"]["cut_secs"], 10, "{report}");
        TestResult::Ok(())
    }
    .await;
    let stopped = s.hya().args(["server", "stop", "--db"]).arg(&db).output()?;
    relay.abort();
    result?;
    assert_success("server stop", &stopped);
    Ok(())
}
