//! CLI wiring tests for `hya relay doctor`.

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

#[cfg(unix)]
#[tokio::test]
async fn relay_doctor_hides_interactive_stdin_and_restores_echo() -> TestResult {
    relay_doctor_hidden_prompt(None).await
}

#[cfg(unix)]
#[tokio::test]
async fn relay_doctor_restores_echo_after_sigint() -> TestResult {
    relay_doctor_hidden_prompt(Some(libc::SIGINT)).await
}

#[cfg(unix)]
#[tokio::test]
async fn relay_doctor_restores_echo_after_sigquit() -> TestResult {
    relay_doctor_hidden_prompt(Some(libc::SIGQUIT)).await
}

#[cfg(unix)]
#[tokio::test]
async fn relay_doctor_restores_echo_after_sigterm_or_sighup() -> TestResult {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        relay_doctor_hidden_prompt(Some(signal)).await?;
    }
    Ok(())
}

#[cfg(unix)]
async fn relay_doctor_hidden_prompt(signal: Option<libc::c_int>) -> TestResult {
    use std::fs::File;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::process::ExitStatusExt as _;
    use tokio::io::AsyncReadExt as _;

    let (mut master, mut slave) = (-1, -1);
    // SAFETY: Both out pointers are valid. The remaining arguments are optional.
    if unsafe {
        libc::openpty(
            &raw mut master,
            &raw mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut::<libc::termios>() as _,
            std::ptr::null_mut::<libc::winsize>() as _,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: openpty returned two fresh, owned descriptors.
    let (mut master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    let attrs = || {
        // SAFETY: tcgetattr fills the valid termios buffer for the open slave.
        unsafe {
            let mut attrs = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave.as_raw_fd(), &raw mut attrs), 0);
            attrs
        }
    };
    assert_ne!(attrs().c_lflag & libc::ECHO, 0);
    let mut command = tokio::process::Command::new(hya_bin());
    if let Some(signal) = signal {
        // SAFETY: The child hook only resets a signal disposition and sets a
        // resource limit using a valid pointer to a local value.
        unsafe {
            command.pre_exec(move || {
                if signal == libc::SIGQUIT {
                    let limit = libc::rlimit {
                        rlim_cur: 0,
                        rlim_max: 0,
                    };
                    if libc::setrlimit(libc::RLIMIT_CORE, &limit) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                if libc::signal(signal, libc::SIG_DFL) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut doctor = command
        .args(["relay", "doctor", "-"])
        .stdin(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stderr = doctor.stderr.take().unwrap();
    let mut prompt = [0; b"Relay link or proxy URL (input hidden): ".len()];
    tokio::time::timeout(Duration::from_secs(5), stderr.read_exact(&mut prompt)).await??;
    assert_eq!(&prompt, b"Relay link or proxy URL (input hidden): ");
    assert_eq!(attrs().c_lflag & libc::ECHO, 0);

    if let Some(signal) = signal {
        let pid = i32::try_from(doctor.id().unwrap())?;
        // SAFETY: pid is the running child that just printed the hidden prompt.
        assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        let status = tokio::time::timeout(Duration::from_secs(5), doctor.wait()).await??;
        assert_eq!(status.signal(), Some(signal));
    } else {
        master.write_all(b"hya://relay.example/aaaaaaaaaaaaaaaaaaaaaaaaaa#pretend-secret\n")?;
        let mut error = String::new();
        tokio::time::timeout(Duration::from_secs(5), stderr.read_to_string(&mut error)).await??;
        assert!(!doctor.wait().await?.success());
        assert!(error.contains("invalid relay link"), "{error}");
        assert!(!error.contains("pretend-secret"), "{error}");
    }
    assert_ne!(attrs().c_lflag & libc::ECHO, 0, "PTY echo stayed disabled");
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
        assert_eq!(
            report["idle"]["scope"],
            "Doctor sends no application traffic between health probes and disables its own relay heartbeat and HTTP/2 keepalive probes. The daemon can still send relay heartbeats on its leg. The relay and intermediaries may still send transport keepalives."
        );
        assert!(out.stderr.is_empty(), "{out:?}");
        TestResult::Ok(())
    }
    .await;
    let stopped = s.hya().args(["server", "stop", "--db"]).arg(&db).output()?;
    relay.abort();
    result?;
    assert_success("server stop", &stopped);
    Ok(())
}
