//! Shared sign-in protocol for terminal, remote and provider implementations.
use futures::future::BoxFuture;
use secrecy::SecretString;
use std::{fmt, time::Instant};
use thiserror::Error;
/// How a sign-in step waits for the person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginWait {
    /// The browser comes back to hya's loopback listener by itself.
    Callback,
    /// The flow polls the provider until the person approves (device code).
    Poll,
    /// The person pastes `code#state` or the full callback URL.
    Paste {
        /// Extra instructions from the flow, shown above the paste field.
        prompt: Option<String>,
    },
}

/// One step of a sign-in flow that needs the person.
#[derive(Clone, Debug)]
pub struct LoginPrompt {
    /// The page to open, without secret query parameters.
    pub url: String,
    /// The page to open in a browser on this machine; differs from `url`
    /// only by a secret hint (`id_token_hint`) that must not be shown or
    /// sent elsewhere.
    pub browser_url: Option<SecretString>,
    /// A code the person types on that page (device-code flows).
    pub verification_code: Option<String>,
    /// How the flow waits after showing the page.
    pub wait: LoginWait,
    /// Whether the flow wants the page opened in a browser right away.
    pub open_browser: bool,
}

/// Shows sign-in steps to the person and collects pasted answers.
pub trait LoginInteraction: Send + Sync + fmt::Debug {
    /// Shows one step. For [`LoginWait::Paste`] it resolves to the pasted
    /// text; for the other waits it resolves to `None` once the step is
    /// shown, and the flow then waits on its own.
    ///
    /// * `prompt` - the step.
    /// * `deadline` - when the whole sign-in times out.
    fn prompt<'a>(
        &'a self,
        prompt: LoginPrompt,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<Option<String>, OAuthError>>;
}

#[derive(Debug, Error)]
pub enum OAuthError {
    #[error(
        "OAuth credentials for provider '{provider}' require re-login ({reason}). Run: {}",
        Self::login_command(provider, oauth_type, *account)
    )]
    NeedsLogin {
        provider: String,
        oauth_type: String,
        /// The saved account to sign in to again.
        account: Option<u32>,
        reason: String,
    },
    #[error(
        "OAuth credential type for provider '{provider}' changed from '{expected}' to '{actual}'; reload provider routes before refreshing"
    )]
    TypeMismatch {
        provider: String,
        expected: String,
        actual: String,
    },
    #[error(
        "provider '{provider}' OAuth grant is valid but not entitled for API access ({detail}). Re-login will not help; use an API key path or upgrade the subscription."
    )]
    Entitlement { provider: String, detail: String },
    #[error("OAuth network error: {0}")]
    Network(String),
    #[error("OAuth protocol error: {0}")]
    Protocol(String),
    #[error("OAuth timed out: {0}")]
    Timeout(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config error: {0}")]
    Config(String),
}

impl OAuthError {
    /// The command that signs in again.
    ///
    /// * `account` - the saved account to renew.
    pub fn login_command(provider: &str, oauth_type: &str, account: Option<u32>) -> String {
        let mut command = format!("hya auth login {provider} --oauth {oauth_type}");
        if let Some(id) = account {
            command.push_str(&format!(" --account {id}"));
        }
        command
    }

    pub fn needs_login(p: impl Into<String>, t: &str, r: impl Into<String>) -> Self {
        Self::NeedsLogin {
            provider: p.into(),
            oauth_type: t.into(),
            account: None,
            reason: r.into(),
        }
    }
}
