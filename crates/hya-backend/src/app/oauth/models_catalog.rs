//! Fetch provider model catalogs after OAuth login.

use std::sync::Arc;

use crate::provider::Protocol;

use super::OAuthError;

/// Fetch the models of `protocol` at `base_url` with the just-obtained access
/// token.
///
/// The protocol's catalog adapter performs endpoint construction,
/// authentication headers, and normalization; the host bounds the response
/// and pagination. Results are process-local preview data; callers must not
/// persist fetched or guessed ids into empty provider lists.
pub(crate) async fn fetch_oauth_models(
    protocol: Arc<dyn Protocol>,
    access_token: &str,
    account_id: Option<&str>,
    base_url: &str,
) -> Result<Vec<crate::provider::DiscoveredModel>, OAuthError> {
    let outcome = crate::provider::discover_models(crate::provider::CatalogDiscoveryRequest::new(
        "oauth-preview",
        protocol,
        base_url,
        Some(crate::provider::RouteCredential::new(
            access_token,
            account_id.map(str::to_owned),
        )),
    ))
    .await;
    preview_models_from_outcome(outcome)
}

pub(super) fn preview_models_from_outcome(
    outcome: crate::provider::ProviderDiscoveryOutcome,
) -> Result<Vec<crate::provider::DiscoveredModel>, OAuthError> {
    match outcome {
        crate::provider::ProviderDiscoveryOutcome::Discovered { models, .. } => Ok(models),
        crate::provider::ProviderDiscoveryOutcome::Empty { .. } => Err(OAuthError::Protocol(
            "OAuth model catalog returned no models".into(),
        )),
        crate::provider::ProviderDiscoveryOutcome::AuthRequired => Err(OAuthError::Protocol(
            "OAuth model catalog requires authentication".into(),
        )),
        crate::provider::ProviderDiscoveryOutcome::AuthRejected => Err(OAuthError::Protocol(
            "OAuth model catalog rejected the credential".into(),
        )),
        crate::provider::ProviderDiscoveryOutcome::Failed { error } => {
            Err(OAuthError::Protocol(error.to_string()))
        }
        crate::provider::ProviderDiscoveryOutcome::Unsupported { kind } => {
            Err(OAuthError::Protocol(format!(
                "OAuth model catalog does not support kind `{kind}`"
            )))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn oauth_preview_keeps_failure_without_a_fallback_model() {
        let result =
            preview_models_from_outcome(crate::provider::ProviderDiscoveryOutcome::Failed {
                error: crate::provider::CatalogFailure::BodyTooLarge,
            });
        assert!(
            matches!(result, Err(OAuthError::Protocol(message)) if message.contains("too large"))
        );
    }
}
