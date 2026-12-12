//! `/v2/settings`: the user's `config.toml` and `permissions.toml` for
//! settings UIs (see `proto/hya/v2/settings.proto`).

use std::sync::atomic::Ordering;

use hya_api::v2 as pb;

use crate::app::config::user_settings::{self as us, Edit, FileSnapshot, UserFile};
use crate::server::ServerState;
use crate::server::v2::{V2Error, convert, ep};

ep!(get get_settings(st) -> pb::SettingsState {
    state(&st).await?
});

ep!(json update_settings(st, req: pb::UpdateSettingsRequest) -> pb::SettingsState {
    let file = match pb::SettingsFile::try_from(req.file) {
        Ok(pb::SettingsFile::Config) => UserFile::Config,
        Ok(pb::SettingsFile::Permissions) => UserFile::Permissions,
        _ => return Err(V2Error::invalid_argument("`file` must be CONFIG or PERMISSIONS")),
    };
    let edits: Vec<Edit> = req
        .edits
        .into_iter()
        .map(|e| {
            let value = e.value.map(|v| convert::from_pb_value(&v)).filter(|v| !v.is_null());
            (e.path, value)
        })
        .collect();
    let changed = tokio::task::spawn_blocking(move || us::update_user_file(file, &edits))
        .await
        .map_err(|e| V2Error::internal(format!("settings update task: {e}")))?
        .map_err(|e| V2Error::invalid_argument(format!("{e:#}")))?;
    if changed && file == UserFile::Config {
        st.settings_edited.store(true, Ordering::Relaxed);
    }
    state(&st).await?
});

/// Reads both user files and the overrides off the async runtime.
async fn state(st: &ServerState) -> Result<pb::SettingsState, V2Error> {
    let (config, permissions, overrides, profile) = tokio::task::spawn_blocking(|| {
        (
            us::read_user_file(UserFile::Config),
            us::read_user_file(UserFile::Permissions),
            us::overrides(),
            us::active_profile(),
        )
    })
    .await
    .map_err(|e| V2Error::internal(format!("settings read task: {e}")))?;
    Ok(pb::SettingsState {
        config: Some(file_state(pb::SettingsFile::Config, config)),
        permissions: Some(file_state(pb::SettingsFile::Permissions, permissions)),
        overrides: overrides
            .into_iter()
            .map(|o| pb::SettingsOverride {
                path: o.path,
                source: o.source,
                value: Some(convert::to_pb_value(o.value)),
            })
            .collect(),
        profile,
        restart_required: st.settings_edited.load(Ordering::Relaxed),
    })
}

fn file_state(file: pb::SettingsFile, s: FileSnapshot) -> pb::SettingsFileState {
    pb::SettingsFileState {
        file: file as i32,
        path: s.path.to_string_lossy().into_owned(),
        exists: s.exists,
        values: Some(convert::to_struct(s.values)),
        error: s.error.unwrap_or_default(),
    }
}
