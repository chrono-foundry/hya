//! Pseudo-terminals for background `bash` jobs started with `tty: true`.

use std::fs::File;
use std::io;
#[cfg(unix)]
use std::io::{Read as _, Write as _};
#[cfg(unix)]
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
#[cfg(unix)]
use std::os::unix::process::CommandExt as _;
use std::path::Path;
#[cfg(unix)]
use std::process::Stdio;
use tokio::process::Command;

#[cfg(unix)]
const ROWS: u16 = 40;
#[cfg(unix)]
const COLS: u16 = 160;

/// The parent side of a pseudo-terminal whose terminal side is the job's
/// stdin, stdout, stderr, and controlling terminal.
#[cfg(unix)]
pub(super) struct Pty {
    master: OwnedFd,
}

/// On Windows there is no PTY yet (real ConPTY support is follow-up scope);
/// the tool stays registered and `attach` fails with a clear error instead.
#[cfg(not(unix))]
pub(super) struct Pty;

#[cfg(unix)]
fn cloexec(fd: &OwnedFd) -> io::Result<()> {
    // SAFETY: `fd` is an open descriptor owned by the caller.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
impl Pty {
    /// Open a pseudo-terminal and attach `cmd` to it. The command starts a
    /// new session (so its process group id is its pid) with the terminal
    /// as its controlling terminal; do not also set a process group on it.
    pub(super) fn attach(cmd: &mut Command) -> io::Result<Self> {
        let (mut m, mut s) = (-1, -1);
        let mut ws = libc::winsize {
            ws_row: ROWS,
            ws_col: COLS,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: the out pointers are valid; name and termios may be null.
        if unsafe {
            libc::openpty(
                &raw mut m,
                &raw mut s,
                std::ptr::null_mut(),
                std::ptr::null_mut::<libc::termios>() as _,
                (&raw mut ws) as _,
            )
        } == -1
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `openpty` returned two fresh descriptors this code owns.
        let (master, slave) = unsafe { (OwnedFd::from_raw_fd(m), OwnedFd::from_raw_fd(s)) };
        cloexec(&master)?;
        cloexec(&slave)?;
        cmd.stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave))
            .env("TERM", "dumb");
        // SAFETY: the hook runs in the forked child before exec and calls
        // only async-signal-safe functions.
        unsafe {
            cmd.as_std_mut().pre_exec(|| {
                #[allow(clippy::useless_conversion)]
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY.into(), 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(Self { master })
    }

    /// Copy the terminal's output to `log` on a dedicated thread until every
    /// process holding the terminal has closed it. Returns the writer for the
    /// job's input.
    pub(super) fn pump(self, log: &Path) -> io::Result<File> {
        let mut out = std::fs::OpenOptions::new().append(true).open(log)?;
        let mut rd = File::from(self.master.try_clone()?);
        std::thread::Builder::new()
            .name("hya-job-pty".into())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match rd.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            if out.write_all(&buf[..n]).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        // EIO: the last terminal-side descriptor closed.
                        Err(_) => break,
                    }
                }
            })?;
        Ok(File::from(self.master))
    }
}

#[cfg(not(unix))]
impl Pty {
    pub(super) fn attach(_cmd: &mut Command) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "PTY not supported on Windows yet",
        ))
    }

    pub(super) fn pump(self, _log: &Path) -> io::Result<File> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "PTY not supported on Windows yet",
        ))
    }
}
