//! Fetch provider model catalogs after OAuth login.

use std::sync::Arc;

use hya_provider::Protocol;

use super::OAuthError;

/// Fetch the models of `protocol` at `base_url` with the just-obtained access
/// token.
///
/// The protocol's catalog adapter performs endpoint construction,
/// authentication headers, and normalization; the host bounds the response
/// and pagination. Results are process-local preview data; callers must not
/// persist fetched or guessed ids into empty provider lists.
pub async fn fetch_oauth_models(
    protocol: Arc<dyn Protocol>,
    access_token: &str,
    account_id: Option<&str>,
    base_url: &str,
) -> Result<Vec<hya_provider::DiscoveredModel>, OAuthError> {
    let outcome = hya_provider::discover_models(hya_provider::CatalogDiscoveryRequest::new(
        "oauth-preview",
        protocol,
        base_url,
        Some(hya_provider::RouteCredential {
            token: access_token.to_owned(),
            account_id: account_id.map(str::to_owned),
        }),
    ))
    .await;
    preview_models_from_outcome(outcome)
}

fn preview_models_from_outcome(
    outcome: hya_provider::ProviderDiscoveryOutcome,
) -> Result<Vec<hya_provider::DiscoveredModel>, OAuthError> {
    match outcome {
        hya_provider::ProviderDiscoveryOutcome::Discovered { models, .. } => Ok(models),
        hya_provider::ProviderDiscoveryOutcome::Empty { .. } => Err(OAuthError::Protocol(
            "OAuth model catalog returned no models".into(),
        )),
        hya_provider::ProviderDiscoveryOutcome::AuthRequired => Err(OAuthError::Protocol(
            "OAuth model catalog requires authentication".into(),
        )),
        hya_provider::ProviderDiscoveryOutcome::AuthRejected => Err(OAuthError::Protocol(
            "OAuth model catalog rejected the credential".into(),
        )),
        hya_provider::ProviderDiscoveryOutcome::Failed { error } => {
            Err(OAuthError::Protocol(error.to_string()))
        }
        hya_provider::ProviderDiscoveryOutcome::Unsupported { kind } => Err(OAuthError::Protocol(
            format!("OAuth model catalog does not support kind `{kind}`"),
        )),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn oauth_preview_keeps_failure_without_a_fallback_model() {
        let result = preview_models_from_outcome(hya_provider::ProviderDiscoveryOutcome::Failed {
            error: hya_provider::CatalogFailure::BodyTooLarge,
        });
        assert!(
            matches!(result, Err(OAuthError::Protocol(message)) if message.contains("too large"))
        );
    }
}
