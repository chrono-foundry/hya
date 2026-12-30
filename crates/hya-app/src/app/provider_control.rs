//! Live provider management behind the v2 provider routes.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Context as _;
use arc_swap::ArcSwap;
use hya_api::v2 as pb;

use super::control::ApiError;
use crate::app::auth;
use crate::app::config::{
    ConfigEditError as CE, DiscoverMode as DM, DiscoveryResult, ModelEntryOverride,
    PendingCatalogDiscovery, ProviderRebuild, SavedProviderKey, discover_pending_catalogs,
    models_path, prepare_rebuild_providers_at, provider_declarations_at,
    provider_model_references_at, rebuild_providers_at, remove_model_entry, remove_provider_entry,
    require_endpoint, set_model_entry, splice_pending_catalogs, splice_provider_rebuild,
    store_discovery, str_enum, unknown_kind, update_pending, upsert_provider_entry,
    validated_proxy,
};
use crate::app::provider_login::{AfterLogin, LoginError, LoginSnapshot, LoginStart};
use crate::app::provider_registry::ProviderKinds;

type ApiRes<T> = Result<T, ApiError>;

mod engine;
mod publication;
mod state;
use state::{ModelsMeta, ModelsRev, ProviderLockState, ProviderState};
pub use state::{ProviderCatalogHost, ProviderManager, PublishedProviders};

enum ModelsRevCheck {
    Unchanged,
    MetaOnly(Option<ModelsMeta>),
    Changed(ModelsRev),
}

struct ReloadInFlightGuard<'a>(&'a AtomicBool);

impl Drop for ReloadInFlightGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl ModelsRev {
    fn read_sync(config_file: &Path) -> anyhow::Result<Self> {
        let path = models_path(config_file)?;
        let meta = match std::fs::metadata(&path) {
            Ok(m) => Some(ModelsMeta {
                len: m.len(),
                modified: m.modified().ok(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
        };
        let contents = if meta.is_some() {
            match std::fs::read_to_string(&path) {
                Ok(t) => Some(t),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
            }
        } else {
            None
        };
        let meta = contents.is_some().then_some(meta).flatten();
        Ok(Self {
            path,
            meta,
            contents,
        })
    }

    async fn read_async(config_file: &Path) -> anyhow::Result<Self> {
        let path = models_path(config_file)?;
        let meta = match tokio::fs::metadata(&path).await {
            Ok(m) => Some(ModelsMeta {
                len: m.len(),
                modified: m.modified().ok(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
        };
        let contents = if meta.is_some() {
            match tokio::fs::read_to_string(&path).await {
                Ok(t) => Some(t),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
            }
        } else {
            None
        };
        let meta = contents.is_some().then_some(meta).flatten();
        Ok(Self {
            path,
            meta,
            contents,
        })
    }

    async fn check_async(
        config_file: &Path,
        prev: Option<&Self>,
    ) -> anyhow::Result<ModelsRevCheck> {
        let path = models_path(config_file)?;
        let meta = match tokio::fs::metadata(&path).await {
            Ok(m) => Some(ModelsMeta {
                len: m.len(),
                modified: m.modified().ok(),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("stat {}", path.display())),
        };
        if prev.is_some_and(|cur| cur.path == path && cur.meta == meta) {
            return Ok(ModelsRevCheck::Unchanged);
        }
        let contents = if meta.is_some() {
            match tokio::fs::read_to_string(&path).await {
                Ok(t) => Some(t),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
            }
        } else {
            None
        };
        let meta = contents.is_some().then_some(meta).flatten();
        if prev.is_some_and(|cur| cur.path == path && cur.contents == contents) {
            return Ok(ModelsRevCheck::MetaOnly(meta));
        }
        Ok(ModelsRevCheck::Changed(Self {
            path,
            meta,
            contents,
        }))
    }
}

str_enum!(pub enum ProviderKeySource {
    Saved => "saved", Oauth => "oauth", Config => "config", None => "none",
});

pub struct ProviderSettings {
    pub id: String,
    pub kind: String,
    pub base_url: String,
    /// Configured proxy with credentials redacted; empty when unset.
    pub proxy: String,
    pub key_source: ProviderKeySource,
}
pub struct ProviderChange {
    pub configured: bool,
    pub discovery: Option<pb::DiscoveryOutcome>,
}
fn fail(e: impl std::fmt::Display) -> ApiError {
    ApiError::internal(format!("{e:#}"))
}

fn edit_err(e: CE) -> ApiError {
    match e {
        CE::Invalid(m) => ApiError::invalid_argument(m),
        CE::NotFound(m) => ApiError::not_found(m),
        CE::Io(e) => fail(e),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn persist_provider_upsert(
    cfg_path: &Path,
    id: &str,
    kind: &str,
    url: &str,
    key: SavedProviderKey<'_>,
    proxy: Option<&str>,
    disc: Option<&DiscoveryResult>,
    kinds: &ProviderKinds,
) -> Result<(), CE> {
    if !crate::provider::valid_provider_id(id) || id == "hya" {
        return Err(CE::Invalid(format!("invalid provider id `{id}`")));
    }
    if kinds.protocol(kind).is_none() {
        return Err(CE::Invalid(unknown_kind(kind, kinds)));
    }
    require_endpoint(kinds, id, kind, url).map_err(CE::Invalid)?;
    // Checked here for a message that names the provider; models.toml
    // validation would reject it too, but only after the entry is built.
    validated_proxy(id, proxy).map_err(|e| CE::Invalid(format!("{e:#}")))?;
    upsert_provider_entry(cfg_path, id, kind, url, proxy, kinds)?;
    match key {
        SavedProviderKey::Keep => {}
        SavedProviderKey::Set(k) => {
            auth::save_token(id, k).with_context(|| format!("save key of `{id}`"))?;
        }
        SavedProviderKey::Remove => {
            auth::remove_token(id).with_context(|| format!("remove key of `{id}`"))?;
        }
    }
    if let Some(d) = disc {
        store_discovery(id, d).await;
    }
    Ok(())
}

impl ProviderManager {
    /// Manage one configuration file using a host's own provider catalog.
    #[must_use]
    pub fn with_host(
        host: Arc<dyn ProviderCatalogHost>,
        kinds: Arc<ProviderKinds>,
        config_file: PathBuf,
    ) -> Self {
        Self {
            state: Arc::new(ProviderState {
                host,
                kinds: Arc::new(ArcSwap::from(kinds)),
                lock: tokio::sync::Mutex::new(ProviderLockState::new(
                    ModelsRev::read_sync(&config_file).ok(),
                )),
                reload_in_flight: AtomicBool::new(false),
                config_file,
                logins: Default::default(),
            }),
        }
    }

    /// Starts a sign-in and returns its first state.
    ///
    /// Stop the previous interactive flow before reusing its loopback port.
    /// A sign-in that has already started saving runs to completion.
    ///
    /// * `start` - what to sign in to.
    /// * `on_refresh` - publishes the updated catalog to connected clients.
    pub fn start_login(
        &self,
        start: LoginStart,
        on_refresh: impl FnOnce() + Send + 'static,
    ) -> Result<LoginSnapshot, LoginError> {
        let kinds = self.shared_kinds().load_full();
        // The login table owns the task. Its completion must not own the
        // table or engine while waiting for an interactive reply.
        let owner = Arc::downgrade(&self.state);
        let after: AfterLogin = Box::new(move |provider: String| {
            Box::pin(async move {
                // The account is saved either way; a failed rebuild only
                // delays when its models show up.
                let Some(state) = owner.upgrade() else { return };
                let manager = ProviderManager { state };
                match manager.refresh_provider(&provider).await {
                    Ok(_) => on_refresh(),
                    Err(e) => tracing::warn!(%provider, "rebuild after sign-in failed: {e:?}"),
                }
            })
        });
        self.state
            .logins
            .start(kinds, start, self.state.config_file.clone(), after)
    }

    /// The interactive sign-ins this server runs for its clients.
    pub fn logins(&self) -> &crate::app::provider_login::ProviderLogins {
        &self.state.logins
    }

    pub fn shared_kinds(&self) -> Arc<ArcSwap<ProviderKinds>> {
        Arc::clone(&self.state.kinds)
    }

    async fn build(
        &self,
        ids: Option<&BTreeSet<String>>,
        mode: DM,
        kinds: &ProviderKinds,
    ) -> anyhow::Result<ProviderRebuild> {
        let s = self.state.host.snapshot();
        rebuild_providers_at(
            &self.state.config_file,
            ids,
            mode,
            s.catalog.as_ref(),
            s.router.as_ref(),
            kinds,
        )
        .await
    }

    pub async fn refresh_pending(
        &self,
        mut pending: Vec<PendingCatalogDiscovery>,
    ) -> anyhow::Result<bool> {
        if pending.is_empty() {
            return Ok(false);
        }
        let start_rev = {
            let guard = self.state.lock.lock().await;
            update_pending(&self.state.config_file, &mut pending)?;
            if pending.is_empty() {
                return Ok(false);
            }
            let kinds = self.state.kinds.load_full();
            for e in &mut pending {
                e.kinds = Arc::clone(&kinds);
            }
            guard.revision
        };
        let prepared = discover_pending_catalogs(pending).await?;
        let guard = self.state.lock.lock().await;
        let s = self.state.host.snapshot();
        let Some((router, catalog)) =
            splice_pending_catalogs(prepared, s.catalog.as_ref(), s.router.as_ref(), |id| {
                !guard.is_provider_stale(id, start_rev)
            })
        else {
            return Ok(false);
        };
        self.state.host.publish(PublishedProviders {
            router: Arc::new(router),
            catalog,
        });
        Ok(true)
    }

    async fn rebuild_provider_unlocked(
        &self,
        id: &str,
        mode: DM,
        kinds: &ProviderKinds,
        start_rev: u64,
    ) -> ApiRes<ProviderChange> {
        let prepared = prepare_rebuild_providers_at(
            &self.state.config_file,
            Some(&BTreeSet::from([id.to_owned()])),
            mode,
            kinds,
        )
        .await
        .map_err(fail)?;
        let change = ProviderChange {
            configured: prepared.configured.contains(id),
            discovery: prepared.discovery.get(id).map(|d| pb::DiscoveryOutcome {
                ok: d.ok(),
                result: d.label().into(),
                error_message: d.error_message().unwrap_or_default().into(),
                model_count: u32::try_from(d.model_count()).unwrap_or(u32::MAX),
            }),
        };
        let guard = self.state.lock.lock().await;
        if !guard.is_provider_stale(id, start_rev) {
            let s = self.state.host.snapshot();
            let r = splice_provider_rebuild(prepared, s.catalog.as_ref(), s.router.as_ref());
            self.state.host.publish(PublishedProviders {
                router: Arc::new(r.router),
                catalog: r.catalog,
            });
        }
        Ok(change)
    }

    async fn mutate(
        &self,
        id: &str,
        mode: DM,
        writes_models: bool,
        f: impl FnOnce() -> ApiRes<bool>,
    ) -> ApiRes<ProviderChange> {
        let (kinds, start_rev) = {
            let mut guard = self.state.lock.lock().await;
            if f()? {
                self.state.host.invalidate_catalog_inputs();
            }
            if writes_models {
                guard.models_rev = ModelsRev::read_async(&self.state.config_file).await.ok();
            }
            let start_rev = guard.bump_provider(id);
            (self.state.kinds.load_full(), start_rev)
        };
        self.rebuild_provider_unlocked(id, mode, &kinds, start_rev)
            .await
    }

    pub async fn reload_catalog(&self) -> ApiRes<bool> {
        loop {
            let (rev, start_rev, kinds) = {
                let mut guard = self.state.lock.lock().await;
                match ModelsRev::check_async(&self.state.config_file, guard.models_rev.as_ref())
                    .await
                    .map_err(fail)?
                {
                    ModelsRevCheck::Unchanged => return Ok(false),
                    ModelsRevCheck::MetaOnly(meta) => {
                        if let Some(cur) = &mut guard.models_rev {
                            cur.meta = meta;
                        }
                        return Ok(false);
                    }
                    ModelsRevCheck::Changed(rev) => {
                        (rev, guard.revision, self.state.kinds.load_full())
                    }
                }
            };
            let prepared =
                prepare_rebuild_providers_at(&self.state.config_file, None, DM::Never, &kinds)
                    .await
                    .map_err(fail)?;
            let mut guard = self.state.lock.lock().await;
            if guard.revision != start_rev {
                continue;
            }
            let s = self.state.host.snapshot();
            let r = splice_provider_rebuild(prepared, s.catalog.as_ref(), s.router.as_ref());
            let changed = s.catalog.as_ref() != r.catalog.as_ref();
            self.state.host.publish(PublishedProviders {
                router: Arc::new(r.router),
                catalog: r.catalog,
            });
            guard.models_rev = Some(rev);
            guard.bump_global();
            return Ok(changed);
        }
    }

    /// Non-blocking, coalesced reload check for read-only catalog routes.
    /// Skips waiting when another reload or mutation is active.
    pub async fn try_reload_catalog(&self) -> ApiRes<bool> {
        if self
            .state
            .reload_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(false);
        }
        let _in_flight = ReloadInFlightGuard(&self.state.reload_in_flight);
        let (rev, start_rev, kinds) = {
            let Ok(mut guard) = self.state.lock.try_lock() else {
                return Ok(false);
            };
            match ModelsRev::check_async(&self.state.config_file, guard.models_rev.as_ref())
                .await
                .map_err(fail)?
            {
                ModelsRevCheck::Unchanged => return Ok(false),
                ModelsRevCheck::MetaOnly(meta) => {
                    if let Some(cur) = &mut guard.models_rev {
                        cur.meta = meta;
                    }
                    return Ok(false);
                }
                ModelsRevCheck::Changed(rev) => (rev, guard.revision, self.state.kinds.load_full()),
            }
        };
        let prepared =
            prepare_rebuild_providers_at(&self.state.config_file, None, DM::Never, &kinds)
                .await
                .map_err(fail)?;
        let Ok(mut guard) = self.state.lock.try_lock() else {
            return Ok(false);
        };
        if guard.revision != start_rev {
            return Ok(false);
        }
        let s = self.state.host.snapshot();
        let r = splice_provider_rebuild(prepared, s.catalog.as_ref(), s.router.as_ref());
        let changed = s.catalog.as_ref() != r.catalog.as_ref();
        self.state.host.publish(PublishedProviders {
            router: Arc::new(r.router),
            catalog: r.catalog,
        });
        guard.models_rev = Some(rev);
        guard.bump_global();
        Ok(changed)
    }

    pub fn list_saved_keys(&self) -> ApiRes<Vec<String>> {
        auth::list_tokens().map_err(fail)
    }

    pub fn list_settings(&self) -> ApiRes<Vec<ProviderSettings>> {
        provider_declarations_at(&self.state.config_file)
            .map_err(fail)?
            .into_iter()
            .map(|p| {
                let key_source = match auth::load_credential(&p.id).map_err(fail)? {
                    Some(c) if !c.signed_in() => ProviderKeySource::None,
                    Some(c) if c.oauth().is_some() => ProviderKeySource::Oauth,
                    Some(_) => ProviderKeySource::Saved,
                    None if p.inline_api_key => ProviderKeySource::Config,
                    None => ProviderKeySource::None,
                };
                Ok(ProviderSettings {
                    id: p.id,
                    kind: p.kind,
                    base_url: p.base_url,
                    proxy: p.proxy,
                    key_source,
                })
            })
            .collect()
    }

    pub fn list_protocols(&self) -> Vec<pb::ProviderProtocol> {
        let k = self.state.kinds.load();
        k.labels()
            .filter_map(|l| {
                let p = k.protocol(l)?;
                (p.kind() == l).then(|| pb::ProviderProtocol {
                    kind: l.into(),
                    description: p.description().into(),
                    supports_oauth: k.supports_oauth(l),
                })
            })
            .collect()
    }

    pub async fn set_key(&self, id: &str, key: &str) -> ApiRes<ProviderChange> {
        self.mutate(id, DM::IfUncached, false, || {
            auth::save_token(id, key).map_err(fail)?;
            Ok(true)
        })
        .await
    }

    pub async fn remove_key(&self, id: &str) -> ApiRes<ProviderChange> {
        self.mutate(id, DM::Never, false, || {
            auth::remove_token(id).map_err(fail)
        })
        .await
    }

    pub async fn upsert_provider(
        &self,
        id: &str,
        kind: &str,
        url: &str,
        key: Option<&str>,
        proxy: Option<&str>,
    ) -> ApiRes<ProviderChange> {
        let (kinds, start_rev) = {
            let mut guard = self.state.lock.lock().await;
            let kinds = self.state.kinds.load_full();
            let saved = key.map_or(SavedProviderKey::Keep, SavedProviderKey::Set);
            let res = persist_provider_upsert(
                &self.state.config_file,
                id,
                kind,
                url,
                saved,
                proxy,
                None,
                &kinds,
            )
            .await;
            self.state.host.invalidate_catalog_inputs();
            res.map_err(edit_err)?;
            guard.models_rev = ModelsRev::read_async(&self.state.config_file).await.ok();
            let start_rev = guard.bump_provider(id);
            (kinds, start_rev)
        };
        self.rebuild_provider_unlocked(id, DM::ProviderUpsert, &kinds, start_rev)
            .await
    }

    /// Removes a provider's `models.toml` entry, saved credentials and
    /// cached models, then rebuilds it live (a preset id may stay served
    /// from its defaults). Returns whether the entry existed and the
    /// `config.toml` keys that still name its models.
    ///
    /// * `id` - provider id.
    pub async fn remove_provider(&self, id: &str) -> ApiRes<(bool, Vec<String>)> {
        let (removed, references, kinds, start_rev) = {
            let mut guard = self.state.lock.lock().await;
            let removed = remove_provider_entry(&self.state.config_file, id).map_err(edit_err)?;
            self.state.host.invalidate_catalog_inputs();
            guard.models_rev = ModelsRev::read_async(&self.state.config_file).await.ok();
            let start_rev = guard.bump_provider(id);
            let kinds = self.state.kinds.load_full();
            let references =
                provider_model_references_at(&self.state.config_file, id).map_err(fail)?;
            (removed, references, kinds, start_rev)
        };
        self.rebuild_provider_unlocked(id, DM::Never, &kinds, start_rev)
            .await?;
        Ok((removed, references))
    }

    pub async fn refresh_provider(&self, id: &str) -> ApiRes<ProviderChange> {
        self.mutate(id, DM::Always, false, || {
            if provider_declarations_at(&self.state.config_file)
                .map_err(fail)?
                .iter()
                .any(|p| p.id == id)
            {
                Ok(false)
            } else {
                Err(ApiError::not_found(format!(
                    "provider not configured: {id}"
                )))
            }
        })
        .await
    }

    pub async fn set_model(
        &self,
        pid: &str,
        mid: &str,
        meta: &ModelEntryOverride,
    ) -> ApiRes<ProviderChange> {
        self.mutate(pid, DM::Never, true, || {
            set_model_entry(&self.state.config_file, pid, mid, meta).map_err(edit_err)?;
            Ok(true)
        })
        .await
    }

    pub async fn remove_model(&self, pid: &str, mid: &str) -> ApiRes<ProviderChange> {
        self.mutate(pid, DM::Never, true, || {
            if remove_model_entry(&self.state.config_file, pid, mid).map_err(edit_err)? {
                Ok(true)
            } else {
                Err(ApiError::not_found(format!(
                    "no config entry for model {mid} on provider {pid}"
                )))
            }
        })
        .await
    }
}
