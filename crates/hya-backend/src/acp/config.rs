//! Session modes and config options over the hya session's permission mode,
//! model, and the model's reasoning effort (its `#variant` suffix).
use agent_client_protocol::{Error, Result, v1::schema as acp};
use hya_api::sdk::Sdk;
use hya_api::v2 as pb;

use super::api;

const MODE: &str = "mode";
const MODEL: &str = "model";
pub(super) const EFFORT: &str = "effort";
/// The effort choice that names no variant: the model's own default.
const DEFAULT_EFFORT: &str = "default";

/// What the options choose from, and the session's current choices.
pub(super) struct Config {
    modes: Vec<pb::PermissionModeSummary>,
    models: Vec<pb::ModelSummary>,
    mode: String,
    /// `provider/model`.
    model: String,
    /// The model's reasoning variant; empty for its default.
    effort: String,
}

impl Config {
    pub(super) async fn read(sdk: &Sdk, session: &pb::SessionInfo) -> Result<Self> {
        let modes = sdk
            .list_session_permission_modes(&session.id)
            .await
            .map_err(api)?
            .modes;
        let mut models = Vec::new();
        let mut page = pb::PageRequest {
            cursor: String::new(),
            limit: 500,
        };
        loop {
            let response = sdk.list_models(&page).await.map_err(api)?;
            models.extend(response.models.into_iter().filter(|model| {
                matches!(
                    pb::AuthStatus::try_from(model.auth),
                    Ok(pb::AuthStatus::Credentialed | pb::AuthStatus::NotApplicable)
                )
            }));
            match response.page {
                Some(next) if next.has_more => page.cursor = next.next_cursor,
                _ => break,
            }
        }
        let mut config = Self {
            modes,
            models,
            mode: String::new(),
            model: String::new(),
            effort: String::new(),
        };
        config.follow(session);
        Ok(config)
    }

    /// Adopt the session's current choices.
    pub(super) fn follow(&mut self, session: &pb::SessionInfo) {
        self.mode.clone_from(&session.permission_mode);
        if let Some(model) = &session.model {
            self.model = format!("{}/{}", model.provider_id, model.model_id);
            self.effort.clone_from(&model.variant);
        }
    }

    /// Adopt a recorded mode or model change.
    pub(super) fn follow_update(&mut self, update: &pb::SessionUpdated) {
        if let Some(mode) = &update.permission_mode {
            self.mode.clone_from(mode);
        }
        if let Some(model) = &update.model {
            let (model, effort) = model.split_once('#').unwrap_or((model, ""));
            self.model = model.to_owned();
            self.effort = effort.to_owned();
        }
    }

    pub(super) fn mode(&self) -> &str {
        &self.mode
    }

    /// Context window of the current model; 0 when unknown.
    pub(super) fn context_limit(&self) -> u64 {
        self.current_model().map_or(0, |model| model.context_limit)
    }

    fn current_model(&self) -> Option<&pb::ModelSummary> {
        self.models.iter().find(|model| model.id == self.model)
    }

    pub(super) fn modes(&self) -> acp::SessionModeState {
        acp::SessionModeState::new(
            self.mode.clone(),
            self.modes
                .iter()
                .map(|mode| {
                    acp::SessionMode::new(mode.id.clone(), mode.title.clone())
                        .description(non_empty(&mode.description))
                })
                .collect(),
        )
    }

    pub(super) fn options(&self) -> Vec<acp::SessionConfigOption> {
        let modes = self
            .modes
            .iter()
            .map(|mode| {
                acp::SessionConfigSelectOption::new(mode.id.clone(), mode.title.clone())
                    .description(non_empty(&mode.description))
            })
            .collect::<Vec<_>>();
        let mut models = self
            .models
            .iter()
            .map(|model| {
                let name = if model.display_name.is_empty() {
                    &model.id
                } else {
                    &model.display_name
                };
                acp::SessionConfigSelectOption::new(model.id.clone(), name.clone())
                    .description(model.id.clone())
            })
            .collect::<Vec<_>>();
        // A session can run on a model the catalog no longer lists as usable.
        if self.current_model().is_none() && !self.model.is_empty() {
            models.insert(
                0,
                acp::SessionConfigSelectOption::new(self.model.clone(), self.model.clone()),
            );
        }
        let mut options = vec![
            acp::SessionConfigOption::select(MODE, "Mode", self.mode.clone(), modes)
                .category(acp::SessionConfigOptionCategory::Mode),
            acp::SessionConfigOption::select(MODEL, "Model", self.model.clone(), models)
                .category(acp::SessionConfigOptionCategory::Model),
        ];
        let efforts = self.efforts();
        if !efforts.is_empty() {
            let current = if self.effort.is_empty() {
                DEFAULT_EFFORT
            } else {
                &self.effort
            };
            let choices = std::iter::once(DEFAULT_EFFORT)
                .chain(efforts.iter().map(String::as_str))
                .map(|effort| {
                    acp::SessionConfigSelectOption::new(effort.to_owned(), effort.to_owned())
                })
                .collect::<Vec<_>>();
            options.push(
                acp::SessionConfigOption::select(
                    EFFORT,
                    "Thinking effort",
                    current.to_owned(),
                    choices,
                )
                .category(acp::SessionConfigOptionCategory::ThoughtLevel),
            );
        }
        options
    }

    /// Reasoning variants the current model accepts.
    fn efforts(&self) -> &[String] {
        self.current_model()
            .map_or(&[], |model| model.reasoning_variants.as_slice())
    }

    /// The `UpdateSession` that sets option `id` to `value`.
    pub(super) fn update(
        &self,
        session: &str,
        id: &str,
        value: &acp::SessionConfigOptionValue,
    ) -> Result<pb::UpdateSessionRequest> {
        let unknown = || Error::invalid_params().data(format!("unknown value for `{id}`"));
        let value = value.as_value_id().ok_or_else(unknown)?.0.as_ref();
        let mut request = pb::UpdateSessionRequest {
            session: session.to_owned(),
            ..Default::default()
        };
        match id {
            MODE => {
                if !self.modes.iter().any(|mode| mode.id == value) {
                    return Err(unknown());
                }
                request.permission_mode = Some(value.to_owned());
            }
            // The current model stays selectable even when the catalog no longer lists it.
            MODEL if value == self.model => request.model = Some(model_ref(value, &self.effort)),
            MODEL => {
                let model = self
                    .models
                    .iter()
                    .find(|model| model.id == value)
                    .ok_or_else(unknown)?;
                // Keep the chosen effort when the new model accepts it.
                let effort = if model.reasoning_variants.contains(&self.effort) {
                    self.effort.as_str()
                } else {
                    ""
                };
                request.model = Some(model_ref(value, effort));
            }
            EFFORT => {
                let effort = if value == DEFAULT_EFFORT {
                    ""
                } else if self.efforts().iter().any(|effort| effort == value) {
                    value
                } else {
                    return Err(unknown());
                };
                request.model = Some(model_ref(&self.model, effort));
            }
            _ => {
                return Err(Error::invalid_params().data(format!("unknown config option `{id}`")));
            }
        }
        Ok(request)
    }
}

fn model_ref(model: &str, effort: &str) -> String {
    if effort.is_empty() {
        model.to_owned()
    } else {
        format!("{model}#{effort}")
    }
}

fn non_empty(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> Config {
        Config {
            modes: vec![pb::PermissionModeSummary {
                id: "default".into(),
                title: "Default".into(),
                ..Default::default()
            }],
            models: vec![
                pb::ModelSummary {
                    id: "p/think".into(),
                    reasoning_variants: vec!["low".into(), "high".into()],
                    ..Default::default()
                },
                pb::ModelSummary {
                    id: "p/plain".into(),
                    ..Default::default()
                },
            ],
            mode: "default".into(),
            model: "p/think".into(),
            effort: "high".into(),
        }
    }

    fn set(config: &Config, id: &str, value: &str) -> Result<pb::UpdateSessionRequest> {
        config.update(
            "s",
            id,
            &acp::SessionConfigOptionValue::value_id(value.to_owned()),
        )
    }

    /// Effort is the model reference's variant: choosing it rewrites the
    /// model, and switching models keeps it only where the new model accepts it.
    #[test]
    fn effort_rides_on_the_model_reference() {
        let config = config();
        assert_eq!(
            set(&config, EFFORT, "low").ok().and_then(|r| r.model),
            Some("p/think#low".into())
        );
        assert_eq!(
            set(&config, EFFORT, DEFAULT_EFFORT)
                .ok()
                .and_then(|r| r.model),
            Some("p/think".into())
        );
        assert_eq!(
            set(&config, MODEL, "p/plain").ok().and_then(|r| r.model),
            Some("p/plain".into())
        );
        assert!(set(&config, EFFORT, "max").is_err());
        assert!(set(&config, MODE, "bypass").is_err());
        assert_eq!(config.options().len(), 3);
    }
}
