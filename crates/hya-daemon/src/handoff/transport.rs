//! Framing, peer identity and descriptor transfer over local sockets.
//!
//! Unix uses a mode-`0600` control socket plus `SCM_RIGHTS` descriptor
//! transfer. Windows has neither: the control transport is loopback TCP
//! rendezvousing through a sidecar file (`<addr> <token>`), authenticated by a
//! per-bind token line, and FD passing is unsupported (successors bind fresh
//! listeners).
use std::io::{self, ErrorKind};
#[cfg(unix)]
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
#[cfg(not(unix))]
use std::os::windows::io::{OwnedSocket, RawSocket};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
#[cfg(not(unix))]
use rand_core::TryRngCore as _;
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use tokio::io::Interest;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
#[cfg(not(unix))]
use tokio::net::TcpListener;
#[cfg(not(unix))]
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(unix)]
use tokio::net::UnixStream;

use super::{ControlRequest, ControlResponse};

/// Hard cap on a single IPC JSON frame (32 MiB) to guard against corrupt peers.
const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// Maximum FDs transferred in one `SCM_RIGHTS` control message.
pub const MAX_HANDOFF_FDS: usize = 32;

/// Control listener type: a Unix listener on Unix, loopback TCP on Windows.
#[cfg(unix)]
pub type ControlListener = UnixListener;
/// Control listener type: a Unix listener on Unix, loopback TCP on Windows.
#[cfg(not(unix))]
pub type ControlListener = TcpListener;
/// Control/drain stream type: a Unix stream on Unix, TCP on Windows.
#[cfg(unix)]
pub type ControlStream = UnixStream;
/// Control/drain stream type: a Unix stream on Unix, TCP on Windows.
#[cfg(not(unix))]
pub type ControlStream = TcpStream;

/// Verify that the connected Unix socket peer has the same effective UID as this process.
#[cfg(unix)]
pub fn verify_peer_uid(stream: &UnixStream) -> io::Result<()> {
    let cred = stream.peer_cred()?;
    // SAFETY: geteuid has no side effects and never fails.
    let my_uid = unsafe { libc::geteuid() };
    if cred.uid() != my_uid {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "control socket peer uid {} does not match owner uid {my_uid}",
                cred.uid()
            ),
        ));
    }
    Ok(())
}

/// Bind a mode-`0600` Unix control socket and publish it atomically at `path`.
#[cfg(unix)]
pub fn bind_control_socket(path: &Path) -> Result<UnixListener> {
    let parent = path
        .parent()
        .context("control socket needs a parent directory")?;
    {
        use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("create control socket dir {}", parent.display()))?;
        let meta = std::fs::symlink_metadata(parent)
            .with_context(|| format!("stat control socket dir {}", parent.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            bail!(
                "control socket dir {} must be a real directory",
                parent.display()
            );
        }
        // SAFETY: geteuid has no side effects and never fails.
        let my_uid = unsafe { libc::geteuid() };
        if meta.uid() != my_uid {
            bail!(
                "control socket dir {} is owned by uid {}, not uid {my_uid}",
                parent.display(),
                meta.uid()
            );
        }
    }
    // A valid socket address may have no room for a PID suffix. Stage a
    // shorter sibling, then publish it only after restricting permissions.
    let staged = tempfile::Builder::new()
        .prefix(".ctl-")
        .rand_bytes(12)
        .make_in(parent, |tmp| UnixListener::bind(tmp))
        .with_context(|| format!("bind control socket for {}", path.display()))?;
    std::fs::set_permissions(staged.path(), std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("chmod 0600 {}", staged.path().display()))?;
    staged
        .persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("install control socket {}", path.display()))
}

/// Bind a loopback TCP control listener and publish `<addr> <token>` in the
/// sidecar file at `path` (the `control_socket` path from
/// `hya-install-layout`), creating its parent directory as needed.
#[cfg(not(unix))]
pub fn bind_control_socket(path: &Path) -> Result<TcpListener> {
    let parent = path
        .parent()
        .context("control socket needs a parent directory")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create control sidecar dir {}", parent.display()))?;
    let std_listener =
        std::net::TcpListener::bind("127.0.0.1:0").context("bind loopback control listener")?;
    let addr = std_listener
        .local_addr()
        .context("control listener local addr")?;
    std_listener
        .set_nonblocking(true)
        .context("set control listener nonblocking")?;
    let token = generate_control_token()?;
    std::fs::write(path, format!("{addr} {token}\n"))
        .with_context(|| format!("write control sidecar {}", path.display()))?;
    tokio::net::TcpListener::from_std(std_listener).context("adopt control listener into tokio")
}

/// Read a Windows control sidecar written by [`bind_control_socket`]:
/// `127.0.0.1:<port> <hex-token>`.
#[cfg(not(unix))]
pub fn read_control_sidecar(path: &Path) -> Result<(std::net::SocketAddr, String)> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("read control sidecar {}", path.display()))?;
    let mut parts = content.split_whitespace();
    let addr: std::net::SocketAddr = parts
        .next()
        .context("control sidecar missing listen address")?
        .parse()
        .context("control sidecar listen address is invalid")?;
    let token = parts
        .next()
        .context("control sidecar missing token")?
        .to_owned();
    Ok((addr, token))
}

/// Authenticate a Windows control connection: the client must send a first
/// line `HYA-CTL <token>` before its JSON frame. The token is compared
/// without early exit (length still leaks, but it is fixed-size hex).
#[cfg(not(unix))]
pub async fn verify_control_token(stream: &mut TcpStream, expected: &str) -> io::Result<()> {
    let mut line = Vec::with_capacity(80);
    let mut byte = [0u8; 1];
    loop {
        if stream.read(&mut byte).await? == 0 {
            return Err(io::Error::new(
                ErrorKind::UnexpectedEof,
                "control connection closed before token line",
            ));
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        if line.len() > 256 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "control token line too long",
            ));
        }
    }
    let line = std::str::from_utf8(&line)
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "control token line is not UTF-8"))?;
    let presented = line
        .trim_end_matches('\r')
        .strip_prefix("HYA-CTL ")
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::PermissionDenied,
                "control connection missing HYA-CTL token line",
            )
        })?;
    if !tokens_equal(presented, expected) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "control token mismatch",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn tokens_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(not(unix))]
fn generate_control_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    rand_core::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|err| anyhow!("generate control token: {err}"))?;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut token = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        token.push(HEX[(byte >> 4) as usize] as char);
        token.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Ok(token)
}

/// Send a JSON message with zero or more file descriptors via `SCM_RIGHTS`.
///
/// The 4-byte big-endian length header is sent via `sendmsg` carrying the `SCM_RIGHTS`
/// ancillary payload (guaranteed atomic on `AF_UNIX` `SOCK_STREAM` when writable),
/// followed by the JSON body.
#[cfg(unix)]
pub async fn send_json_with_fds<T: Serialize>(
    stream: &mut UnixStream,
    msg: &T,
    fds: &[RawFd],
) -> io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("frame too large ({} bytes)", body.len()),
        ));
    }
    if fds.len() > MAX_HANDOFF_FDS {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("too many FDs to transfer ({})", fds.len()),
        ));
    }
    let len_bytes = u32::try_from(body.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "frame length overflow"))?
        .to_be_bytes();
    if fds.is_empty() {
        stream.write_all(&len_bytes).await?;
        stream.write_all(&body).await?;
        return Ok(());
    }
    let mut sent = 0usize;
    let mut fds_sent = false;
    while sent < len_bytes.len() {
        stream.writable().await?;
        let slice = &len_bytes[sent..];
        let pass_fds = if fds_sent { &[][..] } else { fds };
        match stream.try_io(Interest::WRITABLE, || {
            sendmsg_bytes_and_fds(stream.as_raw_fd(), slice, pass_fds)
        }) {
            Ok(0) => return Err(io::Error::from(ErrorKind::WriteZero)),
            Ok(n) => {
                sent += n;
                fds_sent = true;
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
    stream.write_all(&body).await?;
    Ok(())
}

/// Send a JSON message over loopback TCP. Windows carries no FDs: a non-empty
/// `fds` slice is an unsupported error and the payload is sent as a plain frame.
#[cfg(not(unix))]
pub async fn send_json_with_fds<T: Serialize>(
    stream: &mut TcpStream,
    msg: &T,
    fds: &[RawSocket],
) -> io::Result<()> {
    if !fds.is_empty() {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "SCM_RIGHTS FD transfer is not supported on Windows; the handoff payload carries no FDs",
        ));
    }
    write_frame(stream, msg).await
}

/// Receive a JSON message along with any attached `SCM_RIGHTS` file descriptors.
#[cfg(unix)]
pub async fn recv_json_with_fds<T: for<'de> Deserialize<'de>>(
    stream: &mut UnixStream,
    max_fds: usize,
) -> io::Result<(T, Vec<OwnedFd>)> {
    let mut len_bytes = [0u8; 4];
    let mut read = 0usize;
    let mut fds = Vec::new();
    while read < len_bytes.len() {
        stream.readable().await?;
        let buf = &mut len_bytes[read..];
        match stream.try_io(Interest::READABLE, || {
            recvmsg_bytes_and_fds(stream.as_raw_fd(), buf, max_fds)
        }) {
            Ok((0, _)) => return Err(io::Error::from(ErrorKind::UnexpectedEof)),
            Ok((n, mut batch)) => {
                read += n;
                fds.append(&mut batch);
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("incoming frame too large ({len} bytes)"),
        ));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await?;
    let val = serde_json::from_slice(&body)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))?;
    Ok((val, fds))
}

/// Receive a plain JSON frame over loopback TCP. Windows transfers no FDs, so
/// the returned descriptor list is always empty.
#[cfg(not(unix))]
pub async fn recv_json_with_fds<T: for<'de> Deserialize<'de>>(
    stream: &mut TcpStream,
    _max_fds: usize,
) -> io::Result<(T, Vec<OwnedSocket>)> {
    let val = read_frame(stream).await?;
    Ok((val, Vec::new()))
}

pub(super) async fn write_frame<T: Serialize>(
    writer: &mut (impl AsyncWrite + Unpin),
    msg: &T,
) -> io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))?;
    if body.len() > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            format!("drain frame too large ({} bytes)", body.len()),
        ));
    }
    let len = u32::try_from(body.len())
        .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "frame length overflow"))?
        .to_be_bytes();
    writer.write_all(&len).await?;
    writer.write_all(&body).await?;
    Ok(())
}

pub(super) async fn read_frame<T: for<'de> Deserialize<'de>>(
    reader: &mut (impl AsyncRead + Unpin),
) -> io::Result<T> {
    let first = reader.read_u8().await?;
    read_frame_tail(reader, first).await
}

pub(super) async fn read_frame_tail<T: for<'de> Deserialize<'de>>(
    reader: &mut (impl AsyncRead + Unpin),
    first: u8,
) -> io::Result<T> {
    let mut len_bytes = [first, 0, 0, 0];
    reader.read_exact(&mut len_bytes[1..]).await?;
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            format!("incoming drain frame too large ({len} bytes)"),
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    serde_json::from_slice(&body)
        .map_err(|err| io::Error::new(ErrorKind::InvalidData, err.to_string()))
}

#[cfg(unix)]
fn sendmsg_bytes_and_fds(sock: RawFd, data: &[u8], fds: &[RawFd]) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: data.as_ptr().cast_mut().cast(),
        iov_len: data.len(),
    };
    let mut cmsg_buf = vec![
        0u8;
        if fds.is_empty() {
            0
        } else {
            // SAFETY: CMSG_SPACE is a pure size calculation.
            unsafe { libc::CMSG_SPACE(std::mem::size_of_val(fds) as u32) as usize }
        }
    ];
    // SAFETY: zeroed msghdr is valid on POSIX platforms before populating fields.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_buf.len() as _;
        // SAFETY: msg_control has CMSG_SPACE(fds) bytes properly allocated.
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            if cmsg.is_null() {
                return Err(io::Error::other("CMSG_FIRSTHDR returned null"));
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                std::mem::size_of_val(fds),
            );
        }
    }
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_NOSIGNAL;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;
    loop {
        // SAFETY: msg points to valid stack iov and heap cmsg_buf for the duration of sendmsg.
        let n = unsafe { libc::sendmsg(sock, &raw const msg, flags) };
        if n >= 0 {
            return Ok(n as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[cfg(unix)]
fn recvmsg_bytes_and_fds(
    sock: RawFd,
    buf: &mut [u8],
    max_fds: usize,
) -> io::Result<(usize, Vec<OwnedFd>)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let cmsg_space = if max_fds == 0 {
        0
    } else {
        // SAFETY: CMSG_SPACE is a pure size calculation.
        unsafe { libc::CMSG_SPACE((max_fds * std::mem::size_of::<RawFd>()) as u32) as usize }
    };
    let mut cmsg_buf = vec![0u8; cmsg_space];
    // SAFETY: zeroed msghdr is valid on POSIX platforms before populating fields.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    if !cmsg_buf.is_empty() {
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_buf.len() as _;
    }
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;

    let n = loop {
        // SAFETY: msg points to valid buf and cmsg_buf for the duration of recvmsg.
        let r = unsafe { libc::recvmsg(sock, &raw mut msg, flags) };
        if r >= 0 {
            break r as usize;
        }
        let err = io::Error::last_os_error();
        if err.kind() == ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    };

    let mut received = Vec::new();
    if !cmsg_buf.is_empty() && msg.msg_controllen > 0 {
        // SAFETY: iterate over kernel-populated control messages within cmsg_buf.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data_ptr = libc::CMSG_DATA(cmsg);
                    let header_len = libc::CMSG_LEN(0) as usize;
                    let total_len = (*cmsg).cmsg_len as usize;
                    if total_len > header_len {
                        let fd_bytes = total_len - header_len;
                        let count = fd_bytes / std::mem::size_of::<RawFd>();
                        for i in 0..count {
                            let mut raw: RawFd = -1;
                            std::ptr::copy_nonoverlapping(
                                data_ptr.add(i * std::mem::size_of::<RawFd>()),
                                (&raw mut raw).cast::<u8>(),
                                std::mem::size_of::<RawFd>(),
                            );
                            if raw >= 0 {
                                let _ = libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC);
                                received.push(OwnedFd::from_raw_fd(raw));
                            }
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&raw const msg, cmsg);
            }
        }
    }
    Ok((n, received))
}

/// Convert an `OwnedFd` received via `SCM_RIGHTS` into a non-blocking Tokio `TcpListener`.
#[cfg(unix)]
pub fn owned_fd_to_tcp_listener(fd: OwnedFd) -> Result<tokio::net::TcpListener> {
    let std_lis: std::net::TcpListener = fd.into();
    std_lis
        .set_nonblocking(true)
        .context("set received TCP listener nonblocking")?;
    tokio::net::TcpListener::from_std(std_lis).context("adopt received TCP listener into tokio")
}

/// Windows has no `SCM_RIGHTS`: a successor binds a fresh listener instead of
/// adopting a transferred descriptor.
#[cfg(not(unix))]
pub fn owned_fd_to_tcp_listener(_fd: OwnedSocket) -> Result<TcpListener> {
    bail!("SCM_RIGHTS FD transfer is not supported on Windows; bind a fresh listener instead")
}

/// Send a single request to `<db>.server.ctl.sock` and read its response (no FDs).
#[cfg(unix)]
pub async fn send_control_request(
    socket_path: &Path,
    req: &ControlRequest,
    timeout: Duration,
) -> Result<ControlResponse> {
    tokio::time::timeout(timeout, async {
        let mut stream = UnixStream::connect(socket_path)
            .await
            .with_context(|| format!("connect control socket {}", socket_path.display()))?;
        verify_peer_uid(&stream).context("verify control socket peer uid")?;
        send_json_with_fds(&mut stream, req, &[]).await?;
        let (resp, _fds): (ControlResponse, _) = recv_json_with_fds(&mut stream, 0).await?;
        Ok(resp)
    })
    .await
    .map_err(|_| anyhow!("control socket request timed out after {timeout:?}"))?
}

/// Send a single request via the Windows control sidecar at `socket_path` and
/// read its response (no FDs): connect loopback TCP, present the sidecar
/// token line, then exchange the usual JSON frame.
#[cfg(not(unix))]
pub async fn send_control_request(
    socket_path: &Path,
    req: &ControlRequest,
    timeout: Duration,
) -> Result<ControlResponse> {
    tokio::time::timeout(timeout, async {
        let (addr, token) = read_control_sidecar(socket_path)?;
        let mut stream = TcpStream::connect(addr).await.with_context(|| {
            format!("connect control sidecar {} ({addr})", socket_path.display())
        })?;
        stream
            .write_all(format!("HYA-CTL {token}\n").as_bytes())
            .await?;
        send_json_with_fds(&mut stream, req, &[]).await?;
        let (resp, _sockets): (ControlResponse, _) = recv_json_with_fds(&mut stream, 0).await?;
        Ok(resp)
    })
    .await
    .map_err(|_| anyhow!("control socket request timed out after {timeout:?}"))?
}
