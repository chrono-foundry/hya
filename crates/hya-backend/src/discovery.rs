//! Inspect the database lock and probe the recorded server without starting one.

use std::fs::OpenOptions;
#[cfg(not(windows))]
use std::io::Read as _;
use std::sync::OnceLock;
use std::time::Duration;

use hya_daemon::discovery::{Discovery, read_discovery};
use serde_json::Value;

use crate::store::DatabasePaths;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Busy {
    pub(crate) db: String,
    pub(crate) paths: DatabasePaths,
    pub(crate) holder_pid: Option<u32>,
    pub(crate) discovery: Option<Discovery>,
}

pub(crate) fn holder(db: &str) -> std::io::Result<Option<Busy>> {
    use std::fs::TryLockError;
    let Some(paths) = crate::store::database_paths(db)? else {
        return Ok(None);
    };
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match opts.open(&paths.lock) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let locked = |f: &std::fs::File| match f.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e),
    };
    if !locked(&file)? {
        return Ok(None);
    }
    // Windows byte-range locks are mandatory: another process cannot read
    // the locked file, so the pid comes from the discovery file there.
    // Unix `flock` is advisory and the pid lives in the lock file itself.
    #[cfg(not(windows))]
    let holder_pid = {
        let mut text = String::new();
        (&file).read_to_string(&mut text)?;
        text.trim().parse().ok().filter(|p| *p > 0)
    };
    #[cfg(windows)]
    let holder_pid = None;
    let discovery = read_discovery(&paths.discovery)
        .filter(|d| holder_pid.is_none() || Some(d.pid) == holder_pid);
    let holder_pid = holder_pid.or_else(|| discovery.as_ref().map(|d| d.pid));
    if !locked(&file)? {
        return Ok(None);
    }
    Ok(Some(Busy {
        db: db.into(),
        paths,
        holder_pid,
        discovery,
    }))
}

/// The process-wide client for one-off requests to a daemon's plain-HTTP URL.
///
/// It uses no proxy and follows no redirects, so it never opens TLS and skips loading the
/// system's trusted roots, which takes over 100 ms on macOS. It keeps no idle connections:
/// each request must reach the process that listens on the URL now, not one that a restart
/// or handoff is retiring. Callers set the timeout of each request.
pub(crate) fn daemon_http() -> reqwest::Result<&'static reqwest::Client> {
    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(c) = HTTP.get() {
        return Ok(c);
    }
    let c = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .tls_built_in_root_certs(false)
        .pool_max_idle_per_host(0)
        .connect_timeout(Duration::from_secs(5))
        .build()?;
    Ok(HTTP.get_or_init(|| c))
}

/// Whether a daemon answers at `url`, as recorded in its discovery file.
pub(crate) async fn probe(url: &str, timeout: Duration) -> bool {
    match daemon_http() {
        Ok(c) => healthy(c, url, timeout).await,
        Err(_) => false,
    }
}

/// Like [`probe`], for a URL the user typed: it may redirect, also to HTTPS.
pub(crate) async fn probe_backend(url: &str, timeout: Duration) -> bool {
    match reqwest::Client::builder().no_proxy().build() {
        Ok(c) => healthy(&c, url, timeout).await,
        Err(_) => false,
    }
}

async fn healthy(c: &reqwest::Client, url: &str, timeout: Duration) -> bool {
    if !url.starts_with("http://") {
        return false;
    }
    let Ok(r) = c
        .get(format!("{}/v2/health", url.trim_end_matches('/')))
        .timeout(timeout)
        .send()
        .await
    else {
        return false;
    };
    r.status() == 200 && r.json::<Value>().await.is_ok_and(|v| v["ok"] == true)
}

pub(crate) async fn running(db: &str) -> Option<Discovery> {
    let f = holder(db).ok()??.discovery?;
    probe(&f.url, Duration::from_secs(2)).await.then_some(f)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::net::{TcpListener, TcpStream};

    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    /// Answers every request on one connection without closing it.
    fn serve(conn: TcpStream, reply: &str) {
        let mut out = conn.try_clone().unwrap();
        let mut lines = BufReader::new(conn).lines();
        while let Some(Ok(line)) = lines.next() {
            if line.is_empty() && out.write_all(reply.as_bytes()).is_err() {
                return;
            }
        }
    }

    fn bind() -> (TcpListener, String) {
        let lis = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", lis.local_addr().unwrap());
        (lis, url)
    }

    const HEALTHY: &str = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\n\r\n{\"ok\":true}";

    #[tokio::test]
    async fn probe_reports_a_daemon_that_only_serves_open_connections_as_gone() {
        let (lis, url) = bind();
        let retiring = std::thread::spawn(move || {
            let (conn, _) = lis.accept().unwrap();
            drop(lis);
            serve(conn, HEALTHY);
        });
        assert!(probe(&url, WAIT).await);
        assert!(!probe(&url, WAIT).await);
        // The first probe left no connection behind for the daemon to keep serving.
        tokio::task::spawn_blocking(move || retiring.join())
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn only_a_backend_url_from_the_user_may_redirect() {
        let (target, to) = bind();
        std::thread::spawn(move || {
            for conn in target.incoming().map_while(Result::ok) {
                std::thread::spawn(move || serve(conn, HEALTHY));
            }
        });
        let (lis, url) = bind();
        let reply =
            format!("HTTP/1.1 302 Found\r\nlocation: {to}/v2/health\r\ncontent-length: 0\r\n\r\n");
        std::thread::spawn(move || {
            for conn in lis.incoming().map_while(Result::ok) {
                let reply = reply.clone();
                std::thread::spawn(move || serve(conn, &reply));
            }
        });
        assert!(probe(&to, WAIT).await);
        assert!(!probe(&url, WAIT).await);
        assert!(probe_backend(&url, WAIT).await);
    }

    #[tokio::test]
    async fn each_probe_has_its_own_timeout() {
        // The backlog accepts the connection, but nothing answers.
        let (_lis, url) = bind();
        for ms in [300, 50] {
            let began = std::time::Instant::now();
            assert!(!probe(&url, Duration::from_millis(ms)).await);
            let took = began.elapsed();
            assert!(took >= Duration::from_millis(ms) && took < WAIT, "{took:?}");
        }
    }
}
