//! `hya relay proxy`: a thin CLI around [`crate::relay_net::server::RelayServer`].
//! Dispatched before any runtime composition because it needs no config,
//! providers, or database.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use crate::relay_net::proxy::{
    DEFAULT_IDLE_TIMEOUT, DEFAULT_MAX_ROOMS, DEFAULT_MAX_STREAMS_PER_ROOM,
    DEFAULT_STREAM_RATE_BYTES_PER_SEC, ProxyLimits,
};
use crate::relay_net::server::{
    DEFAULT_DRAIN_TIMEOUT, ForwardedHeader, RelayServer, RelayServerConfig, TlsFiles,
};
use anyhow::Context as _;

/// Default `hya relay proxy` bind address.
pub(crate) const DEFAULT_PROXY_BIND: &str = "0.0.0.0:8766";

/// `hya relay proxy` flags.
#[derive(clap::Args, Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProxyArgs {
    /// Bind address (`HOST:PORT`). Default binds every interface on port 8766.
    #[arg(long, default_value = DEFAULT_PROXY_BIND, value_name = "ADDR")]
    pub(crate) bind: String,
    /// TLS certificate chain (PEM, leaf first). Requires `--tls-key`.
    #[arg(long, requires = "tls_key", value_name = "PEM")]
    pub(crate) tls_cert: Option<PathBuf>,
    /// TLS private key (PEM: PKCS#8, PKCS#1, or SEC1). Requires `--tls-cert`.
    #[arg(long, requires = "tls_cert", value_name = "PEM")]
    pub(crate) tls_key: Option<PathBuf>,
    /// Serve both bindings under a path prefix (for hops that route by path
    /// and cannot rewrite gRPC paths).
    #[arg(long, value_name = "PATH")]
    pub(crate) path_prefix: Option<String>,
    /// Identify clients by this forwarding header instead of the socket address:
    /// `cf-connecting-ip`, `x-real-ip`, or `x-forwarded-for`.
    #[arg(long, value_name = "HEADER", value_parser = parse_forwarded_header)]
    pub(crate) trust_forwarded: Option<ForwardedHeader>,
    /// Maximum registered rooms (`RESOURCE_EXHAUSTED` over the limit).
    #[arg(long, default_value_t = DEFAULT_MAX_ROOMS)]
    pub(crate) max_rooms: usize,
    /// Maximum concurrent streams per room.
    #[arg(long, default_value_t = DEFAULT_MAX_STREAMS_PER_ROOM)]
    pub(crate) max_streams_per_room: usize,
    /// Idle timeout in seconds before closing a stream leg or control stream.
    #[arg(long = "idle-timeout", default_value_t = DEFAULT_IDLE_TIMEOUT.as_secs(), value_name = "SECONDS")]
    pub(crate) idle_timeout: u64,
    /// Byte-rate cap per stream and direction; `0` disables it.
    #[arg(long, default_value_t = DEFAULT_STREAM_RATE_BYTES_PER_SEC)]
    pub(crate) stream_rate_bytes_per_sec: u64,
    /// Seconds shutdown waits for streams and connections to drain before cutting them.
    #[arg(long = "drain-timeout", default_value_t = DEFAULT_DRAIN_TIMEOUT.as_secs(), value_name = "SECONDS")]
    pub(crate) drain_timeout: u64,
}

impl ProxyArgs {
    fn limits(&self) -> ProxyLimits {
        ProxyLimits {
            max_rooms: self.max_rooms,
            max_streams_per_room: self.max_streams_per_room,
            idle_timeout: Duration::from_secs(self.idle_timeout),
            stream_rate_bytes_per_sec: self.stream_rate_bytes_per_sec,
            ..ProxyLimits::default()
        }
    }

    fn tls(&self) -> Option<TlsFiles> {
        match (&self.tls_cert, &self.tls_key) {
            (Some(cert), Some(key)) => Some(TlsFiles {
                cert: cert.clone(),
                key: key.clone(),
            }),
            _ => None,
        }
    }
}

fn parse_forwarded_header(text: &str) -> Result<ForwardedHeader, String> {
    text.parse()
        .map_err(|error: crate::relay_net::server::UnknownForwardedHeader| error.to_string())
}

/// Run `hya relay proxy` until SIGINT/SIGTERM, then drain and exit 0.
pub(crate) async fn cmd_proxy(args: ProxyArgs) -> anyhow::Result<()> {
    let bind: SocketAddr = args
        .bind
        .trim()
        .parse()
        .with_context(|| format!("invalid --bind address {:?}", args.bind))?;
    let secure = args.tls().is_some();
    let mut config = RelayServerConfig::new(bind)
        .trust_forwarded(args.trust_forwarded)
        .limits(args.limits())
        .drain_timeout(Duration::from_secs(args.drain_timeout));
    if let Some(prefix) = &args.path_prefix {
        config = config
            .path_prefix(prefix)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
    }
    if let Some(tls) = args.tls() {
        config = config.tls(tls);
    }
    let prefix = config.prefix().to_owned();
    let (addr, serve) = RelayServer::bind(config, shutdown_signal())
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let scheme = if secure { "https" } else { "http" };
    println!("hya proxy listening on {scheme}://{addr}{prefix}");
    serve.await;
    Ok(())
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let ctrl_c = tokio::signal::ctrl_c();
    let mut terminate = match signal(SignalKind::terminate()) {
        Ok(signal) => signal,
        Err(error) => {
            eprintln!("hya relay proxy: failed to install SIGTERM handler: {error}");
            let _ = ctrl_c.await;
            return;
        }
    };
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate.recv() => {}
    }
    eprintln!("hya relay proxy: shutting down — draining streams");
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use crate::relay_net::server::ForwardedHeader;
    use clap::Parser as _;

    #[derive(clap::Parser)]
    struct TestCli {
        #[command(flatten)]
        proxy: super::ProxyArgs,
    }

    fn parse(args: &str) -> Result<TestCli, clap::Error> {
        TestCli::try_parse_from(std::iter::once("hya-proxy-test").chain(args.split_whitespace()))
    }

    #[test]
    fn proxy_flags_defaults_overrides_and_rejections() {
        let def = parse("").unwrap().proxy;
        assert_eq!(def.bind.as_str(), "0.0.0.0:8766");
        assert_eq!(
            def.limits(),
            crate::relay_net::proxy::ProxyLimits::default()
        );
        assert_eq!(
            def.drain_timeout,
            crate::relay_net::server::DEFAULT_DRAIN_TIMEOUT.as_secs()
        );
        assert!(def.trust_forwarded.is_none() && def.tls().is_none());

        assert!(parse("--tls-cert c.pem").is_err() && parse("--tls-key k.pem").is_err());
        let tls = parse("--tls-cert c.pem --tls-key k.pem")
            .unwrap()
            .proxy
            .tls()
            .unwrap();
        assert_eq!(
            (tls.cert.to_str(), tls.key.to_str()),
            (Some("c.pem"), Some("k.pem"))
        );

        let custom = parse("--bind 127.0.0.1:0 --path-prefix /relay --max-rooms 1 --max-streams-per-room 2 --idle-timeout 6 --drain-timeout 9 --stream-rate-bytes-per-sec 7")
            .unwrap()
            .proxy;
        assert_eq!(custom.bind, "127.0.0.1:0");
        assert_eq!(custom.path_prefix.as_deref(), Some("/relay"));
        assert_eq!(custom.drain_timeout, 9);
        assert_eq!(
            custom.limits(),
            crate::relay_net::proxy::ProxyLimits {
                max_rooms: 1,
                max_streams_per_room: 2,
                idle_timeout: std::time::Duration::from_secs(6),
                stream_rate_bytes_per_sec: 7,
                ..crate::relay_net::proxy::ProxyLimits::default()
            }
        );

        assert!(
            parse("--trust-forwarded").is_err() && parse("--trust-forwarded forwarded").is_err()
        );
        for (name, header) in [
            ("cf-connecting-ip", ForwardedHeader::CfConnectingIp),
            ("x-real-ip", ForwardedHeader::XRealIp),
            ("x-forwarded-for", ForwardedHeader::XForwardedFor),
        ] {
            assert_eq!(
                parse(&format!("--trust-forwarded {name}"))
                    .unwrap()
                    .proxy
                    .trust_forwarded,
                Some(header)
            );
        }

        for retired in [
            "--host 0.0.0.0",
            "--port 8766",
            "--idle-timeout-secs 6",
            "--drain-timeout-secs 5",
        ] {
            assert!(parse(retired).is_err(), "{retired}");
        }
    }
}
