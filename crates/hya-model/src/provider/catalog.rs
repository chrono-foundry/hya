use crate::provider::{Capabilities, ProviderModel};
use hya_domain::domain::ModelRef;
use std::{collections::HashSet, sync::Arc};

pub use super::types::ModelCatalogSource;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderCatalogSource {
    Configured,
    Discovered,
    None,
    Offline,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderAuthState {
    Credentialed,
    Unauthenticated,
    AuthRequired,
    AuthRejected,
    NotApplicable,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderCatalogResult {
    Models,
    Empty,
    Unavailable,
    Invalid,
    Unsupported,
    Offline,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProviderCatalogState {
    pub provider_id: String,
    pub kind: String,
    pub supports_oauth: bool,
    pub min_output_tokens: u32,
    pub source: ProviderCatalogSource,
    pub auth: ProviderAuthState,
    pub result: ProviderCatalogResult,
}
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderCatalogSnapshot {
    models: Arc<[ProviderModel]>,
    providers: Arc<[ProviderCatalogState]>,
    default_model: ModelRef,
    notice: Option<CatalogNotice>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CatalogNotice {
    ConfigureProvider { message: String },
}
impl CatalogNotice {
    #[must_use]
    pub fn configure_provider() -> Self {
        Self::ConfigureProvider {
            message: "No live provider is available. Configure a provider to continue.".into(),
        }
    }
    #[must_use]
    pub fn message(&self) -> &str {
        match self {
            Self::ConfigureProvider { message } => message,
        }
    }
}

impl ProviderCatalogSnapshot {
    #[must_use]
    pub fn models(&self) -> &[ProviderModel] {
        &self.models
    }
    #[must_use]
    pub fn providers(&self) -> &[ProviderCatalogState] {
        &self.providers
    }
    #[must_use]
    pub fn default_model(&self) -> &ModelRef {
        &self.default_model
    }
    #[must_use]
    pub fn notice(&self) -> Option<&CatalogNotice> {
        self.notice.as_ref()
    }

    #[must_use]
    pub fn build(
        models: impl IntoIterator<Item = ProviderModel>,
        providers: impl IntoIterator<Item = ProviderCatalogState>,
        requested_default: Option<ModelRef>,
    ) -> Self {
        let mut seen = HashSet::new();
        let mut models: Vec<_> = models
            .into_iter()
            .filter(|m| {
                m.provider_id != "hya"
                    || m.model_id != "offline"
                    || m.source == ModelCatalogSource::Offline
            })
            .filter(|m| seen.insert((m.provider_id.clone(), m.model_id.clone())))
            .collect();
        let live = models
            .iter()
            .any(|m| m.source != ModelCatalogSource::Offline);
        let notice = if live {
            models.retain(|m| m.source != ModelCatalogSource::Offline);
            None
        } else {
            models = vec![ProviderModel {
                provider_id: "hya".into(),
                model_id: "offline".into(),
                capabilities: Capabilities::default(),
                reasoning_variants: Vec::new(),
                reasoning_default: None,
                reasoning: Some(false),
                display_name: None,
                source: ModelCatalogSource::Offline,
            }];
            Some(CatalogNotice::configure_provider())
        };
        models.sort_by(|a, b| {
            a.provider_id
                .cmp(&b.provider_id)
                .then(a.model_id.cmp(&b.model_id))
        });
        let mut providers: Vec<_> = providers.into_iter().collect();
        let mk = |provider_id: String, source, auth, result| ProviderCatalogState {
            provider_id,
            kind: "openai".into(),
            supports_oauth: false,
            min_output_tokens: 1,
            source,
            auth,
            result,
        };
        if !live {
            providers.retain(|p| p.provider_id != "hya");
            providers.push(mk(
                "hya".into(),
                ProviderCatalogSource::Offline,
                ProviderAuthState::NotApplicable,
                ProviderCatalogResult::Offline,
            ));
        } else {
            providers.retain(|p| p.source != ProviderCatalogSource::Offline);
            let mut ids: HashSet<_> = providers.iter().map(|p| p.provider_id.clone()).collect();
            for m in &models {
                if ids.insert(m.provider_id.clone()) {
                    let src = match m.source {
                        ModelCatalogSource::Configured => ProviderCatalogSource::Configured,
                        ModelCatalogSource::Discovered | ModelCatalogSource::Overridden => {
                            ProviderCatalogSource::Discovered
                        }
                        ModelCatalogSource::Offline => ProviderCatalogSource::Offline,
                    };
                    providers.push(mk(
                        m.provider_id.clone(),
                        src,
                        ProviderAuthState::Unauthenticated,
                        ProviderCatalogResult::Models,
                    ));
                }
            }
        }
        providers.sort_by(|a, b| a.provider_id.cmp(&b.provider_id));
        providers.dedup_by(|a, b| a.provider_id == b.provider_id);
        let mut snapshot = Self {
            models: Arc::from(models),
            providers: Arc::from(providers),
            default_model: ModelRef::new("hya/offline"),
            notice,
        };
        snapshot.default_model = snapshot.default_for(requested_default.as_ref());
        snapshot
    }

    /// The model `requested` names in this catalog, by its full or an unambiguous
    /// bare ID, else the automatic default.
    #[must_use]
    pub fn default_for(&self, requested: Option<&ModelRef>) -> ModelRef {
        let find = |s: &str| {
            if let Some(m) = self.models.iter().find(|m| {
                s.strip_prefix(m.provider_id.as_str())
                    .and_then(|r| r.strip_prefix('/'))
                    == Some(m.model_id.as_str())
            }) {
                return Some(m.model_ref());
            }
            let mut bare = self.models.iter().filter(|m| m.model_id == s);
            let m = bare.next()?;
            bare.next().is_none().then(|| m.model_ref())
        };
        requested
            .and_then(|req| {
                let s = req.as_str();
                find(s).or_else(|| {
                    let (base, effort) = s.rsplit_once('#')?;
                    Some(ModelRef::new(format!("{}#{effort}", find(base)?)))
                })
            })
            // Models that the user declared come before merely discovered ones, so
            // fetching a model list does not change the default.
            .or_else(|| {
                let declared = |m: &&ProviderModel| m.source != ModelCatalogSource::Discovered;
                let first = self.models.iter().find(declared).or(self.models.first())?;
                Some(first.model_ref())
            })
            .unwrap_or_else(|| ModelRef::new("hya/offline"))
    }
}
