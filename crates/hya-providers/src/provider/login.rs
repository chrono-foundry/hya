//! How a sign-in flow reaches the person signing in.
//!
//! A flow (a bundle's OAuth or device-code login) decides *what* the person
//! must do; a [`LoginInteraction`] decides *how* they are told and how their
//! answer comes back. The CLI prints to the terminal and reads stdin
//! ([`TerminalLoginInteraction`]); the server hands each step to its client
//! over the API instead, so a GUI can show it.

use std::io::{self, Read as _, Write as _};
#[cfg(unix)]
use std::os::fd::AsFd as _;
#[cfg(unix)]
use std::os::fd::AsRawFd as _;
#[cfg(windows)]
use std::os::windows::io::AsHandle as _;
use std::time::Instant;

use futures::future::BoxFuture;
use secrecy::ExposeSecret as _;

use crate::provider::OAuthError;

pub use super::authorization::{LoginInteraction, LoginPrompt, LoginWait};

/// The CLI's interaction: prints to stderr, opens the system browser, and
/// reads a pasted answer from stdin.
#[derive(Debug, Default, Clone, Copy)]
pub struct TerminalLoginInteraction;

impl LoginInteraction for TerminalLoginInteraction {
    fn prompt<'a>(
        &'a self,
        prompt: LoginPrompt,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Option<String>, OAuthError>> {
        Box::pin(async move {
            eprintln!("Open {}", prompt.url);
            if let Some(code) = &prompt.verification_code {
                eprintln!("Enter code {code}");
            }
            if prompt.open_browser {
                let target = prompt
                    .browser_url
                    .as_ref()
                    .map_or_else(|| prompt.url.clone(), |u| u.expose_secret().to_owned());
                open_in_browser(target);
            }
            match prompt.wait {
                LoginWait::Callback | LoginWait::Poll => Ok(None),
                LoginWait::Paste { prompt: extra } => {
                    if let Some(extra) = extra {
                        eprintln!("{extra}");
                    }
                    eprint!("Paste code#state or the full callback URL: ");
                    let _ = io::stderr().flush();
                    #[cfg(unix)]
                    let input = std::fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
                    #[cfg(windows)]
                    let input = std::fs::File::from(io::stdin().as_handle().try_clone_to_owned()?);
                    read_line_until(input, deadline).await.map(Some)
                }
            }
        })
    }
}

/// Opens `url` in the system browser without waiting for it.
///
/// * `url` - the page.
fn open_in_browser(url: String) {
    let cmd = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    tokio::spawn(async move {
        // A missing opener is not an error: the URL is printed above.
        let _ = tokio::process::Command::new(cmd)
            .arg(url)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await;
    });
}

/// Reads one line from `input`, giving up at `deadline`.
///
/// * `input` - a readable descriptor (stdin).
/// * `deadline` - when to stop waiting.
async fn read_line_until(
    mut input: std::fs::File,
    deadline: Instant,
) -> Result<String, OAuthError> {
    tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        let result = {
            let mut line = Vec::new();
            let mut byte = [0];
            let mut fd = libc::pollfd {
                fd: input.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(OAuthError::Timeout("OAuth login".into()));
                }
                let timeout_ms = i32::try_from(remaining.as_millis().max(1)).unwrap_or(i32::MAX);
                // Poll before each read, including when a pipe supplies only part of a line.
                // The owned file keeps the descriptor valid for the whole poll.
                let ready = unsafe { libc::poll(&mut fd, 1, timeout_ms) };
                if ready == 0 {
                    continue;
                }
                if ready < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err.into());
                }
                match input.read(&mut byte) {
                    Ok(0) => break,
                    Ok(_) if byte[0] == b'\n' => break,
                    Ok(_) => line.push(byte[0]),
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                        ) => {}
                    Err(err) => return Err(err.into()),
                }
            }
            String::from_utf8(line)
                .map_err(|_| OAuthError::Protocol("authorization input must be UTF-8".into()))
        };
        #[cfg(not(unix))]
        let result = {
            // No poll on this platform, and a blocking read cannot honor the
            // deadline while stdin stays open. Read on a side thread and
            // receive with the remaining time; on timeout the thread stays
            // blocked in `read` (detached) and its send later finds no
            // receiver, which ends it after the pasted line.
            let (tx, rx) = std::sync::mpsc::sync_channel::<io::Result<Vec<u8>>>(1);
            std::thread::spawn(move || {
                let mut line = Vec::new();
                let mut byte = [0];
                loop {
                    match input.read(&mut byte) {
                        Ok(0) => {
                            let _ = tx.send(Ok(line));
                            return;
                        }
                        Ok(_) if byte[0] == b'\n' => {
                            let _ = tx.send(Ok(line));
                            return;
                        }
                        Ok(_) => line.push(byte[0]),
                        Err(err)
                            if matches!(
                                err.kind(),
                                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                            ) => {}
                        Err(err) => {
                            let _ = tx.send(Err(err));
                            return;
                        }
                    }
                }
            });
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Ok(line)) => String::from_utf8(line)
                    .map_err(|_| OAuthError::Protocol("authorization input must be UTF-8".into())),
                Ok(Err(err)) => Err(err.into()),
                Err(_) => Err(OAuthError::Timeout("OAuth login".into())),
            }
        };
        result
    })
    .await
    .map_err(|e| OAuthError::Protocol(format!("failed reading authorization code: {e}")))?
}
