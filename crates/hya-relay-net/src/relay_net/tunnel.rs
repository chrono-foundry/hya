//! End-to-end encrypted Noise `NKpsk0` tunnel exposed as tokio `AsyncRead` + `AsyncWrite`.

use std::{
    fmt, io,
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    task::{Context, Poll, Waker},
};

use futures::{
    FutureExt, SinkExt, StreamExt,
    task::{ArcWake, waker},
};
use snow::{Builder, TransportState, params::NoiseParams};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::relay_net::keys::{Psk, StaticKeypair};
use crate::relay_net::link::{RelayLink, RoomId};
use crate::relay_net::proto::{Chunk, Close, Heartbeat, RelayErrorCode, chunk::Frame as CF};
use crate::relay_net::transport::{RelayTransport, TransportError};
use TunnelError as E;

pub const NOISE_PATTERN: &str = "Noise_NKpsk0_25519_ChaChaPoly_BLAKE2s";
pub const PROLOGUE_CONTEXT: &[u8] = b"hya.relay.v1/noise\0";
pub const MAX_NOISE_MESSAGE: usize = 65535;
pub const TAG_LEN: usize = 16;
pub const MAX_RECORD_PLAINTEXT: usize = MAX_NOISE_MESSAGE - TAG_LEN;
pub const DEFAULT_RECORD_PLAINTEXT: usize = 16 * 1024;

pub fn prologue(room_id: &RoomId) -> Vec<u8> {
    [PROLOGUE_CONTEXT, room_id.as_str().as_bytes()].concat()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TunnelConfig {
    max_record_plaintext: usize,
}
impl Default for TunnelConfig {
    fn default() -> Self {
        Self {
            max_record_plaintext: DEFAULT_RECORD_PLAINTEXT,
        }
    }
}
impl TunnelConfig {
    pub fn with_max_record_plaintext(self, bytes: usize) -> Result<Self, TunnelError> {
        if bytes == 0 || bytes > MAX_RECORD_PLAINTEXT {
            return Err(E::InvalidConfig(format!(
                "record size {bytes} out of range 1..={MAX_RECORD_PLAINTEXT}"
            )));
        }
        Ok(Self {
            max_record_plaintext: bytes,
        })
    }
    getters!(self; max_record_plaintext -> usize : self.max_record_plaintext);
}

err_enum!(#[derive(Clone, PartialEq, Eq)] TunnelError {
    InvalidConfig(String) => "invalid tunnel config: {0}",
    Handshake(String) => "noise handshake failed: {0}",
    Transport(String) => "relay transport failed: {0}",
    Relay { code: RelayErrorCode, message: String } => "relay error {code:?}: {message}",
    Decrypt => "tunnel record failed authentication",
    Truncated => "tunnel ended without a close record (truncated)",
    Protocol(String) => "tunnel protocol violation: {0}",
});
impl From<TransportError> for TunnelError {
    fn from(e: TransportError) -> Self {
        match e {
            TransportError::Status { code, message } => Self::Relay { code, message },
            other => Self::Transport(other.to_string()),
        }
    }
}
impl From<TunnelError> for io::Error {
    fn from(error: TunnelError) -> Self {
        use io::ErrorKind as K;
        let kind = match &error {
            E::InvalidConfig(_) => K::InvalidInput,
            E::Handshake(_) => K::PermissionDenied,
            E::Transport(_) => K::ConnectionAborted,
            E::Relay { code, .. } => match code {
                RelayErrorCode::NotFound => K::NotFound,
                RelayErrorCode::PermissionDenied | RelayErrorCode::Unauthenticated => {
                    K::PermissionDenied
                }
                RelayErrorCode::DeadlineExceeded => K::TimedOut,
                RelayErrorCode::Cancelled | RelayErrorCode::Unavailable => K::ConnectionReset,
                _ => K::Other,
            },
            E::Decrypt | E::Protocol(_) => K::InvalidData,
            E::Truncated => K::UnexpectedEof,
        };
        Self::new(kind, error)
    }
}

fn setup_err(e: snow::Error) -> TunnelError {
    E::Handshake(format!("noise setup: {e}"))
}
fn mk_c(f: CF) -> Chunk {
    Chunk { frame: Some(f) }
}

async fn next_hs<T: RelayTransport<Chunk, Chunk> + Unpin>(
    t: &mut T,
) -> Result<Vec<u8>, TunnelError> {
    loop {
        let item = t
            .next()
            .await
            .ok_or_else(|| E::Handshake("stream ended in handshake".into()))?;
        match item?.frame {
            Some(CF::Data(b)) if b.len() <= MAX_NOISE_MESSAGE => return Ok(b),
            Some(CF::Data(_)) => return Err(E::Handshake("oversized handshake".into())),
            Some(CF::Close(_)) => return Err(E::Handshake("closed in handshake".into())),
            Some(CF::Error(e)) => return Err(TransportError::from(e).into()),
            Some(CF::Heartbeat(Heartbeat { seq, pong: false })) => {
                t.send(mk_c(CF::Heartbeat(Heartbeat { seq, pong: true })))
                    .await?
            }
            _ => {}
        }
    }
}

#[derive(Default)]
struct SinkWakers(Mutex<[Option<Waker>; 2]>);
impl ArcWake for SinkWakers {
    fn wake_by_ref(arc: &Arc<Self>) {
        let woken = {
            let mut s = arc.0.lock().unwrap_or_else(PoisonError::into_inner);
            [s[0].take(), s[1].take()]
        };
        for w in woken.into_iter().flatten() {
            w.wake();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WState {
    Open,
    SendClose,
    Flushing,
    Closed,
}

pub struct NoiseStream<T> {
    transport: T,
    noise: TransportState,
    max_plain: usize,
    read_buf: Vec<u8>,
    read_pos: usize,
    read_eof: bool,
    wstate: WState,
    pending_pong: Option<u64>,
    pong_unflushed: bool,
    fatal: Option<TunnelError>,
    write_err: Option<TunnelError>,
    wakers: Arc<SinkWakers>,
    sink_waker: Waker,
}
impl<T> fmt::Debug for NoiseStream<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NoiseStream")
            .field("max_record_plaintext", &self.max_plain)
            .field("read_eof", &self.read_eof)
            .field("write_state", &self.wstate)
            .field("fatal", &self.fatal)
            .finish_non_exhaustive()
    }
}

impl<T: RelayTransport<Chunk, Chunk> + Unpin> NoiseStream<T> {
    async fn handshake(
        mut transport: T,
        room_id: &RoomId,
        key: &[u8; 32],
        psk: &Psk,
        init: bool,
        cfg: TunnelConfig,
    ) -> Result<Self, TunnelError> {
        let params: NoiseParams = NOISE_PATTERN.parse().map_err(setup_err)?;
        let pro = prologue(room_id);
        let b = Builder::new(params)
            .prologue(&pro)
            .and_then(|b| b.psk(0, psk.as_bytes()));
        let mut hs = if init {
            b.and_then(|b| b.remote_public_key(key))
                .and_then(Builder::build_initiator)
        } else {
            b.and_then(|b| b.local_private_key(key))
                .and_then(Builder::build_responder)
        }
        .map_err(setup_err)?;
        let mut buf = vec![0u8; MAX_NOISE_MESSAGE];
        if init {
            let n = hs.write_message(&[], &mut buf).map_err(setup_err)?;
            transport.send(mk_c(CF::Data(buf[..n].to_vec()))).await?;
            let reply = next_hs(&mut transport).await?;
            hs.read_message(&reply, &mut buf)
                .map_err(|_| E::Handshake("backend auth failed".into()))?;
        } else {
            let hello = next_hs(&mut transport).await?;
            if hs.read_message(&hello, &mut buf).is_err() {
                let _ = transport.send(mk_c(CF::Close(Close {}))).now_or_never();
                return Err(E::Handshake("client auth failed".into()));
            }
            let n = hs.write_message(&[], &mut buf).map_err(setup_err)?;
            transport.send(mk_c(CF::Data(buf[..n].to_vec()))).await?;
        }
        let wakers = Arc::new(SinkWakers::default());
        let (sink_waker, noise) = (
            waker(wakers.clone()),
            hs.into_transport_mode().map_err(setup_err)?,
        );
        Ok(Self {
            transport,
            noise,
            max_plain: cfg.max_record_plaintext,
            read_buf: Vec::new(),
            read_pos: 0,
            read_eof: false,
            wstate: WState::Open,
            pending_pong: None,
            pong_unflushed: false,
            fatal: None,
            write_err: None,
            wakers,
            sink_waker,
        })
    }
    pub async fn initiate(
        t: T,
        r: &RoomId,
        pk: &[u8; 32],
        psk: &Psk,
        cfg: TunnelConfig,
    ) -> Result<Self, TunnelError> {
        Self::handshake(t, r, pk, psk, true, cfg).await
    }
    pub async fn initiate_link(
        t: T,
        link: &RelayLink,
        cfg: TunnelConfig,
    ) -> Result<Self, TunnelError> {
        Self::initiate(t, link.room_id(), link.server_key(), &link.psk_key(), cfg).await
    }
    pub async fn respond(
        t: T,
        r: &RoomId,
        kp: &StaticKeypair,
        psk: &Psk,
        cfg: TunnelConfig,
    ) -> Result<Self, TunnelError> {
        Self::handshake(t, r, kp.secret(), psk, false, cfg).await
    }

    fn fail(&mut self, e: TunnelError) -> io::Error {
        let e = self.fatal.get_or_insert(e).clone();
        self.read_buf.clear();
        self.read_pos = 0;
        e.into()
    }
    fn check_w(&self) -> io::Result<()> {
        self.fatal
            .as_ref()
            .or(self.write_err.as_ref())
            .map_or(Ok(()), |e| Err(e.clone().into()))
    }
    fn poll_sink(
        &mut self,
        cx: &mut Context<'_>,
        side: usize,
        flush: bool,
    ) -> Poll<io::Result<()>> {
        {
            let mut s = self.wakers.0.lock().unwrap_or_else(PoisonError::into_inner);
            if !s[side].as_ref().is_some_and(|c| c.will_wake(cx.waker())) {
                s[side] = Some(cx.waker().clone());
            }
        }
        let sw = self.sink_waker.clone();
        let mut scx = Context::from_waker(&sw);
        let t = Pin::new(&mut self.transport);
        let res = if flush {
            t.poll_flush(&mut scx)
        } else {
            t.poll_ready(&mut scx)
        };
        res.map_err(|e| self.write_err.get_or_insert(e.into()).clone().into())
    }
    fn send_f(&mut self, f: CF) -> io::Result<()> {
        Pin::new(&mut self.transport)
            .start_send(mk_c(f))
            .map_err(|e| self.write_err.get_or_insert(e.into()).clone().into())
    }
    fn send_rec(&mut self, plain: &[u8]) -> io::Result<()> {
        let mut rec = vec![0u8; plain.len() + TAG_LEN];
        let n = match self.noise.write_message(plain, &mut rec) {
            Ok(n) => n,
            Err(e) => return Err(self.fail(E::Protocol(format!("encrypt: {e}")))),
        };
        rec.truncate(n);
        self.send_f(CF::Data(rec))
    }
    fn poll_pong(&mut self, cx: &mut Context<'_>, side: usize) -> Poll<io::Result<()>> {
        if let Some(seq) = self.pending_pong {
            if self.write_err.is_some() {
                self.pending_pong = None;
                return Poll::Ready(Ok(()));
            }
            std::task::ready!(self.poll_sink(cx, side, false))?;
            self.pending_pong = None;
            self.send_f(CF::Heartbeat(Heartbeat { seq, pong: true }))?;
            self.pong_unflushed = true;
        }
        Poll::Ready(Ok(()))
    }
    fn ready_sink(&mut self, cx: &mut Context<'_>, flush: bool) -> Poll<io::Result<()>> {
        std::task::ready!(self.poll_pong(cx, 1))?;
        self.poll_sink(cx, 1, flush)
    }
}

impl<T: RelayTransport<Chunk, Chunk> + Unpin> AsyncRead for NoiseStream<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.read_pos < this.read_buf.len() {
                let n = (this.read_buf.len() - this.read_pos).min(buf.remaining());
                buf.put_slice(&this.read_buf[this.read_pos..this.read_pos + n]);
                this.read_pos += n;
                if this.read_pos == this.read_buf.len() {
                    this.read_buf.clear();
                    this.read_pos = 0;
                }
                return Poll::Ready(Ok(()));
            }
            if let Some(e) = &this.fatal {
                return Poll::Ready(Err(e.clone().into()));
            }
            if this.read_eof {
                return Poll::Ready(Ok(()));
            }
            if this.poll_pong(cx, 0).is_ready()
                && this.pong_unflushed
                && this.write_err.is_none()
                && this.poll_sink(cx, 0, true).is_ready()
            {
                this.pong_unflushed = false;
            }
            match Pin::new(&mut this.transport).poll_next(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Err(this.fail(E::Truncated))),
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Err(this.fail(e.into()))),
                Poll::Ready(Some(Ok(Chunk { frame }))) => match frame {
                    Some(CF::Data(b)) if b.len() > MAX_NOISE_MESSAGE => {
                        return Poll::Ready(Err(this.fail(E::Protocol("oversized".into()))));
                    }
                    Some(CF::Data(b)) => {
                        this.read_buf.resize(b.len(), 0);
                        match this.noise.read_message(&b, &mut this.read_buf) {
                            Ok(n) => {
                                this.read_buf.truncate(n);
                                this.read_pos = 0;
                                this.read_eof = n == 0;
                            }
                            Err(_) => return Poll::Ready(Err(this.fail(E::Decrypt))),
                        }
                    }
                    Some(CF::Close(_)) => return Poll::Ready(Err(this.fail(E::Truncated))),
                    Some(CF::Error(e)) => {
                        return Poll::Ready(Err(this.fail(TransportError::from(e).into())));
                    }
                    Some(CF::Heartbeat(Heartbeat { seq, pong: false })) => {
                        this.pending_pong = Some(seq)
                    }
                    _ => {}
                },
            }
        }
    }
}

impl<T: RelayTransport<Chunk, Chunk> + Unpin> AsyncWrite for NoiseStream<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        this.check_w()?;
        if this.wstate != WState::Open {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "tunnel write shut down",
            )));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        std::task::ready!(this.ready_sink(cx, false))?;
        let n = buf.len().min(this.max_plain);
        this.send_rec(&buf[..n])?;
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        this.check_w()?;
        std::task::ready!(this.ready_sink(cx, true))?;
        this.pong_unflushed = false;
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.wstate == WState::Closed {
                return Poll::Ready(Ok(()));
            }
            this.check_w()?;
            match this.wstate {
                WState::Open => {
                    std::task::ready!(this.ready_sink(cx, false))?;
                    this.send_rec(&[])?;
                    this.wstate = WState::SendClose;
                }
                WState::SendClose => {
                    std::task::ready!(this.poll_sink(cx, 1, false))?;
                    this.send_f(CF::Close(Close {}))?;
                    this.wstate = WState::Flushing;
                }
                WState::Flushing => {
                    std::task::ready!(this.poll_sink(cx, 1, true))?;
                    this.pong_unflushed = false;
                    this.wstate = WState::Closed;
                }
                WState::Closed => {}
            }
        }
    }
}
