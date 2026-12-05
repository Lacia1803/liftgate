//! `providers.json` + `credentials.json` registry, request routing and session pinning.

use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasher, RandomState};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

use liftgate_route_orchestrator::{RouteOrchestrator, RouteOrchestratorError};
use liftgate_types::acp::AvailableModel;
use liftgate_types::canonical::{
    CanonicalMessage, CanonicalPart, CanonicalRole, NormalizedTurnRequest,
};
use liftgate_types::config::{ModelId, ProxyUrl};
use liftgate_types::provider::{
    ApiKeySource, OptimizationMode, OptimizationPolicy, ProviderCapabilities, ProviderDriverKind,
    ProviderId, ProviderModelEntry, ProviderProfileConfig, ProviderRegistryConfig,
    ProviderRouteSource, ProviderRouteSpec,
};
use liftgate_types::route::{
    FallbackCondition, RouteConfig, RouteCooldownSnapshot, RouteFallbackEvent, RouteId,
    RouteRegistryConfig,
};
use liftgate_types::telemetry::{ProviderReadiness, ProviderTelemetrySummary};
use serde::{Deserialize, Serialize};

use crate::affinity::{SessionAffinityStore, unix_now_secs};
use crate::continuation::{
    AnthropicThinkingCache, ResponseContinuationStore, StoredResponseContinuation,
    ThoughtSignatureCache, collect_signatures_for, is_self_contained_continuation,
    restore_thinking_into,
};
use crate::conversation::{ConversationTracker, ConversationTurn};
use crate::error::ProviderRegistryError;
use crate::files;
use crate::persist::{read_json_strict, write_json_private};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct StoredCredentialsFile {
    #[serde(default)]
    keys: BTreeMap<String, String>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone)]
struct RegistryInner {
    config: ProviderRegistryConfig,
    credentials: StoredCredentialsFile,
    routes: RouteRegistryConfig,
    providers_path: Option<PathBuf>,
    credentials_path: Option<PathBuf>,
    routes_path: Option<PathBuf>,
    default_proxy: Option<ProxyUrl>,
}

impl RegistryInner {
    fn reserved_dirs(&self) -> std::collections::HashSet<PathBuf> {
        self.config
            .providers
            .iter()
            .flat_map(|p| {
                self.resolved_data_dir(p).into_iter().chain(
                    liftgate_provider_instances::absolute_agy_state_dirs(p).map(clean_lexical_path),
                )
            })
            .collect()
    }

    fn state_dir_occupied(
        path: PathBuf,
        reserved: &std::collections::HashSet<PathBuf>,
    ) -> Result<bool, ProviderRegistryError> {
        if reserved.contains(&path) {
            return Ok(true);
        }
        match std::fs::symlink_metadata(&path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(source) => Err(ProviderRegistryError::ReadStateFile { path, source }),
        }
    }

    fn fresh_instance_id(
        &self,
        driver: ProviderDriverKind,
    ) -> Result<ProviderId, ProviderRegistryError> {
        let root = self.state_root();
        let taken: std::collections::HashSet<_> = self
            .config
            .providers
            .iter()
            .map(|p| p.id.as_str())
            .chain(self.credentials.keys.keys().map(String::as_str))
            .collect();
        let reserved = self.reserved_dirs();
        let prefix = driver.default_instance_id_prefix();
        for n in 2..=65_535 {
            let Ok(id) = ProviderId::try_new(format!("{prefix}-{n}")) else {
                break;
            };
            if taken.contains(id.as_str()) {
                continue;
            }
            if let Some(root) = &root
                && Self::state_dir_occupied(provider_instance_dir(root, &id), &reserved)?
            {
                continue;
            }
            return Ok(id);
        }
        Err(ProviderRegistryError::InstanceLimit)
    }

    fn readiness(&self, profile: &ProviderProfileConfig) -> ProviderReadiness {
        ProviderReadiness::derive(profile.enabled, self.auth_configured(profile))
    }

    fn auth_configured(&self, profile: &ProviderProfileConfig) -> bool {
        match &profile.auth {
            ApiKeySource::None => true,
            ApiKeySource::Env { .. } | ApiKeySource::Stored => {
                resolve_api_key(&profile.id, &profile.auth, &self.credentials.keys).is_some()
            }
        }
    }

    fn effective_proxy(&self, profile: &ProviderProfileConfig) -> Option<ProxyUrl> {
        if profile.force_direct_proxy {
            None
        } else {
            profile.proxy.clone().or_else(|| self.default_proxy.clone())
        }
    }

    fn providers_write(&self) -> Option<(PathBuf, ProviderRegistryConfig)> {
        self.providers_path
            .clone()
            .map(|path| (path, self.config.clone()))
    }

    fn credentials_write(&self) -> Option<(PathBuf, StoredCredentialsFile)> {
        self.credentials_path
            .clone()
            .map(|path| (path, self.credentials.clone()))
    }

    fn routes_write(&self) -> Option<(PathBuf, RouteRegistryConfig)> {
        self.routes_path
            .clone()
            .map(|path| (path, self.routes.clone()))
    }

    fn state_root(&self) -> Option<PathBuf> {
        self.providers_path
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
    }

    fn normalize_explicit_data_dir(&self, explicit: &Path) -> PathBuf {
        if explicit.is_absolute() {
            return clean_lexical_path(explicit);
        }
        if let Some(root) = self.state_root() {
            return resolve_data_dir_against(&root, explicit);
        }
        std::env::current_dir()
            .map(|cwd| resolve_data_dir_against(&cwd, explicit))
            .unwrap_or_else(|_| clean_lexical_path(explicit))
    }

    fn resolved_data_dir(&self, profile: &ProviderProfileConfig) -> Option<PathBuf> {
        if let Some(explicit) = profile.explicit_data_dir() {
            return Some(self.normalize_explicit_data_dir(explicit));
        }
        if profile.uses_default_isolated_dir() {
            return self
                .state_root()
                .map(|root| provider_instance_dir(&root, &profile.id));
        }
        None
    }
}

/// Provider profile, capabilities, effective optimization policy and runtime secret resolved
/// for one request.
#[derive(Clone, Debug)]
pub struct ResolvedProvider {
    pub profile: ProviderProfileConfig,
    /// The routing rule that chose `profile`.
    pub route: ProviderRouteSource,
    pub capabilities: ProviderCapabilities,
    pub optimization: OptimizationPolicy,
    pub api_key: Option<String>,
    pub effective_proxy: Option<ProxyUrl>,
    pub route_id: Option<RouteId>,
    pub pinned_model: Option<ModelId>,
}

/// Process-local cache scope for signed history from one provider account and model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SignatureScope(pub(crate) u64);

impl ResolvedProvider {
    #[must_use]
    pub fn signature_scope(&self, model: &ModelId) -> SignatureScope {
        SignatureScope(PROCESS_HASH_KEY.hash_one((
            &self.profile.id,
            self.profile.driver,
            self.profile.effective_endpoint(),
            &self.api_key,
            model,
        )))
    }
}

/// Transport-agnostic routing inputs extracted from one HTTP request.
#[derive(Clone, Copy, Debug, Default)]
pub struct RouteHints<'a> {
    /// `<spec>` of a `/p/<spec>/…` URL.
    pub url_spec: Option<&'a str>,
    /// `x-liftgate-provider` header.
    pub provider_header: Option<&'a str>,
    /// `x-liftgate-optimization` header.
    pub optimization_header: Option<&'a str>,
    /// Caller session keys (headers, body metadata, `resp:` ids, `conv:` anchors), most specific first.
    pub session_keys: &'a [String],
}

/// Redacted registry view served by `/api/telemetry/providers` and `lg provider list`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProviderSnapshot {
    pub active_provider: String,
    pub optimization_mode: OptimizationMode,
    pub optimization_policy: OptimizationPolicy,
    pub providers: Vec<ProviderTelemetrySummary>,
}

/// Thread-safe provider registry with owner-only credential vault and cross-turn state stores.
pub struct ProviderRegistry {
    inner: RwLock<RegistryInner>,
    /// Orders snapshot persistence and reload across writers without blocking read-only routing.
    file_mutation: Mutex<()>,
    /// Model lists discovered live from HTTP providers' model endpoints (not persisted).
    discovered: RwLock<HashMap<ProviderId, Vec<ProviderModelEntry>>>,
    continuations: Mutex<ResponseContinuationStore>,
    session_affinity: Mutex<SessionAffinityStore>,
    conversations: Mutex<ConversationTracker>,
    thought_signatures: Mutex<ThoughtSignatureCache>,
    anthropic_thinking: Mutex<AnthropicThinkingCache>,
    orchestrator: RouteOrchestrator,
}

impl std::fmt::Debug for ProviderRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderRegistry").finish_non_exhaustive()
    }
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::in_memory(ProviderRegistryConfig::default(), None)
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl ProviderRegistry {
    /// Builds a registry that never touches disk (tests and embedded use).
    #[must_use]
    pub fn in_memory(config: ProviderRegistryConfig, default_proxy: Option<ProxyUrl>) -> Self {
        Self {
            file_mutation: Mutex::default(),
            inner: RwLock::new(RegistryInner {
                config: config.normalized(),
                credentials: StoredCredentialsFile::default(),
                routes: RouteRegistryConfig::default(),
                providers_path: None,
                credentials_path: None,
                routes_path: None,
                default_proxy,
            }),
            discovered: RwLock::new(HashMap::new()),
            continuations: Mutex::new(ResponseContinuationStore::default()),
            session_affinity: Mutex::new(SessionAffinityStore::default()),
            conversations: Mutex::new(ConversationTracker::default()),
            thought_signatures: Mutex::new(ThoughtSignatureCache::default()),
            anthropic_thinking: Mutex::new(AnthropicThinkingCache::default()),
            orchestrator: RouteOrchestrator::new(),
        }
    }

    /// Loads `providers.json`, `credentials.json`, and `routes.json` from `state_dir` (built-in
    /// defaults when absent). A present but unparsable file is an error, never silently replaced.
    pub fn load_from_dir(
        state_dir: &Path,
        fallback_agy_model: &ModelId,
        default_proxy: Option<ProxyUrl>,
    ) -> Result<Self, ProviderRegistryError> {
        let state_dir_buf = if state_dir.is_absolute() {
            clean_lexical_path(state_dir)
        } else {
            std::env::current_dir()
                .map(|cwd| resolve_data_dir_against(&cwd, state_dir))
                .unwrap_or_else(|_| clean_lexical_path(state_dir))
        };
        let state_dir = state_dir_buf.as_path();
        let providers_path = state_dir.join(files::PROVIDERS);
        let credentials_path = state_dir.join(files::CREDENTIALS);
        let routes_path = state_dir.join(files::ROUTES);
        let config = match read_json_strict::<ProviderRegistryConfig>(&providers_path)? {
            Some(cfg) => cfg.normalized(),
            None => {
                let mut cfg = ProviderRegistryConfig::default();
                if let Some(agy) = cfg.get_mut(&ProviderId::agy()) {
                    agy.default_model = fallback_agy_model.clone();
                }
                cfg
            }
        };
        let credentials =
            read_json_strict::<StoredCredentialsFile>(&credentials_path)?.unwrap_or_default();
        let routes = read_json_strict::<RouteRegistryConfig>(&routes_path)?
            .unwrap_or_default()
            .normalized();
        Ok(Self {
            file_mutation: Mutex::default(),
            inner: RwLock::new(RegistryInner {
                config,
                credentials,
                routes,
                providers_path: Some(providers_path),
                credentials_path: Some(credentials_path),
                routes_path: Some(routes_path),
                default_proxy,
            }),
            discovered: RwLock::new(HashMap::new()),
            continuations: Mutex::new(ResponseContinuationStore::load_from_path(
                state_dir.join(files::CONTINUATIONS),
            )),
            session_affinity: Mutex::new(SessionAffinityStore::load_from_path(
                state_dir.join(files::SESSION_AFFINITY),
            )),
            conversations: Mutex::new(ConversationTracker::default()),
            thought_signatures: Mutex::new(ThoughtSignatureCache::default()),
            anthropic_thinking: Mutex::new(AnthropicThinkingCache::default()),
            orchestrator: RouteOrchestrator::new(),
        })
    }

    fn read_guard(&self) -> RwLockReadGuard<'_, RegistryInner> {
        self.inner
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write_guard(&self) -> RwLockWriteGuard<'_, RegistryInner> {
        self.inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Serializes writers of `providers.json` / `credentials.json` / `routes.json` (and reloads)
    /// without blocking readers of the in-memory state.
    fn lock_files(&self) -> std::sync::MutexGuard<'_, ()> {
        self.file_mutation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Applies `change` to the newest on-disk state while holding the file lock, writes what
    /// changed and only then publishes it. An edit another process saved since the last load is
    /// kept, a failed write leaves the running registry unchanged, and a state file that no
    /// longer parses is reported instead of being overwritten.
    fn commit<T>(
        &self,
        change: impl FnOnce(&mut RegistryInner) -> Result<T, ProviderRegistryError>,
    ) -> Result<T, ProviderRegistryError> {
        let _files = self.lock_files();
        let mut next = self.read_guard().clone();
        if let Some(path) = &next.providers_path
            && let Some(config) = read_json_strict::<ProviderRegistryConfig>(path)?
        {
            next.config = config.normalized();
        }
        if let Some(path) = &next.credentials_path {
            // As on reload: a deleted vault holds no keys.
            next.credentials = read_json_strict::<StoredCredentialsFile>(path)?.unwrap_or_default();
        }
        if let Some(path) = &next.routes_path {
            next.routes = read_json_strict::<RouteRegistryConfig>(path)?
                .map(RouteRegistryConfig::normalized)
                .unwrap_or_default();
        }
        let (config, credentials, routes) = (
            next.config.clone(),
            next.credentials.clone(),
            next.routes.clone(),
        );
        let out = change(&mut next)?;
        if next.credentials != credentials {
            persist(next.credentials_write())?;
        }
        if next.config != config {
            persist(next.providers_write())?;
        }
        if next.routes != routes {
            persist(next.routes_write())?;
        }
        *self.write_guard() = next;
        Ok(out)
    }

    /// Re-reads `providers.json` / `credentials.json` / `routes.json` after an out-of-process edit
    /// (`lg provider`). Returns `Ok(false)` for in-memory registries; on a corrupt file the current
    /// state is kept.
    pub fn reload_from_disk(&self) -> Result<bool, ProviderRegistryError> {
        let _files = self.lock_files();
        let (prov_path, cred_path, routes_path) = {
            let guard = self.read_guard();
            let Some(prov_path) = guard.providers_path.clone() else {
                return Ok(false);
            };
            (
                prov_path,
                guard.credentials_path.clone(),
                guard.routes_path.clone(),
            )
        };
        let config = read_json_strict::<ProviderRegistryConfig>(&prov_path)?;
        let credentials = match cred_path {
            Some(ref path) => read_json_strict::<StoredCredentialsFile>(path)?,
            None => None,
        };
        let routes = match routes_path {
            Some(ref path) => read_json_strict::<RouteRegistryConfig>(path)?,
            None => None,
        };
        let mut guard = self.write_guard();
        if let Some(cfg) = config {
            guard.config = cfg.normalized();
        }
        guard.credentials = credentials.unwrap_or_default();
        if let Some(routes_cfg) = routes {
            guard.routes = routes_cfg.normalized();
        } else if guard.routes_path.is_some() {
            guard.routes = RouteRegistryConfig::default();
        }
        Ok(true)
    }

    #[must_use]
    pub fn config_snapshot(&self) -> ProviderRegistryConfig {
        self.read_guard().config.clone()
    }

    #[must_use]
    pub fn state_root(&self) -> Option<PathBuf> {
        self.read_guard().state_root()
    }

    #[must_use]
    pub fn resolved_data_dir(&self, profile: &ProviderProfileConfig) -> Option<PathBuf> {
        self.read_guard().resolved_data_dir(profile)
    }

    #[must_use]
    pub fn effective_proxy_for(&self, profile: &ProviderProfileConfig) -> Option<ProxyUrl> {
        self.read_guard().effective_proxy(profile)
    }

    /// Suggests an unused ID without adopting another account's retained state directory.
    /// Suggestions are advisory. Dashboard creates check again while holding the mutation lock.
    pub fn fresh_instance_id(
        &self,
        driver: ProviderDriverKind,
    ) -> Result<ProviderId, ProviderRegistryError> {
        self.read_guard().fresh_instance_id(driver)
    }

    #[must_use]
    pub fn default_instance_data_dir(
        &self,
        driver: ProviderDriverKind,
        id: &ProviderId,
    ) -> Option<PathBuf> {
        if driver.uses_isolated_state_dir() && id.as_str() != driver.default_instance_id_prefix() {
            self.state_root()
                .map(|root| provider_instance_dir(&root, id))
        } else {
            None
        }
    }

    /// Every profile (in `providers.json` order) with its effective proxy, read under one lock
    /// so a concurrent edit cannot pair one profile's settings with another's. No credentials
    /// are resolved.
    #[must_use]
    pub fn profiles_with_effective_proxy(&self) -> Vec<(ProviderProfileConfig, Option<ProxyUrl>)> {
        let guard = self.read_guard();
        guard
            .config
            .providers
            .iter()
            .map(|profile| (profile.clone(), guard.effective_proxy(profile)))
            .collect()
    }

    #[must_use]
    pub fn active_provider(&self) -> ProviderId {
        self.read_guard().config.active_provider.clone()
    }

    /// Makes `id` the default for requests without an explicit route or session pin.
    pub fn set_active_provider(&self, id: &ProviderId) -> Result<(), ProviderRegistryError> {
        self.commit(|next| {
            let profile = next.config.get(id).ok_or_else(|| unknown_provider(id))?;
            if !profile.enabled {
                return Err(ProviderRegistryError::ProviderDisabled {
                    provider_id: id.as_str().to_owned(),
                });
            }
            next.config.active_provider = id.clone();
            Ok(())
        })
    }

    /// Replaces the global optimization policy (`Optimized` / `Passthrough` / `Custom`).
    pub fn set_optimization_policy(
        &self,
        policy: OptimizationPolicy,
    ) -> Result<(), ProviderRegistryError> {
        self.commit(|next| {
            next.config.optimization = policy;
            Ok(())
        })
    }

    /// Enables or disables `id`. The active provider cannot be disabled.
    pub fn set_provider_enabled(
        &self,
        id: &ProviderId,
        enabled: bool,
    ) -> Result<(), ProviderRegistryError> {
        self.commit(|next| {
            let is_active = &next.config.active_provider == id;
            let profile = next
                .config
                .get_mut(id)
                .ok_or_else(|| unknown_provider(id))?;
            if !enabled && is_active {
                return Err(ProviderRegistryError::ActiveProviderCannotBeDisabled {
                    provider_id: id.as_str().to_owned(),
                });
            }
            profile.enabled = enabled;
            Ok(())
        })
    }

    /// Creates a fresh profile without adopting a removed instance's on-disk login.
    pub fn add_driver_instance(
        &self,
        driver: ProviderDriverKind,
    ) -> Result<ProviderId, ProviderRegistryError> {
        self.commit(|next| {
            let id = next.fresh_instance_id(driver)?;
            next.config
                .upsert(liftgate_provider_instances::new_instance(
                    id.clone(),
                    driver,
                ));
            Ok(id)
        })
    }

    /// Inserts or replaces `profile`. `secret`: `None` keeps the vault, `Some("")` removes the
    /// stored key, anything else stores it (trimmed) in `credentials.json`.
    pub fn upsert_provider(
        &self,
        profile: ProviderProfileConfig,
        secret: Option<String>,
    ) -> Result<(), ProviderRegistryError> {
        self.write_profile(profile, secret, false).map(|_| ())
    }

    /// Returns false if the ID, vault entry or implicit login directory is already occupied.
    /// A losing create never updates the winning profile or its credentials.
    pub fn create_provider(
        &self,
        profile: ProviderProfileConfig,
        secret: Option<String>,
    ) -> Result<bool, ProviderRegistryError> {
        self.write_profile(profile, secret, true)
    }

    fn write_profile(
        &self,
        mut profile: ProviderProfileConfig,
        secret: Option<String>,
        create: bool,
    ) -> Result<bool, ProviderRegistryError> {
        self.commit(|next| {
            if create {
                if next.config.get(&profile.id).is_some()
                    || next.credentials.keys.contains_key(profile.id.as_str())
                {
                    return Ok(false);
                }
                if profile.uses_default_isolated_dir()
                    && profile.explicit_data_dir().is_none()
                    && let Some(dir) = next.resolved_data_dir(&profile)
                    && RegistryInner::state_dir_occupied(dir, &next.reserved_dirs())?
                {
                    return Ok(false);
                }
            }
            if !profile.enabled && profile.id == next.config.active_provider {
                return Err(ProviderRegistryError::ActiveProviderCannotBeDisabled {
                    provider_id: profile.id.as_str().to_owned(),
                });
            }
            if let Some(explicit) = profile.explicit_data_dir() {
                profile.data_dir = Some(next.normalize_explicit_data_dir(explicit));
            }
            let id = profile.id.as_str().to_owned();
            next.config.upsert(profile);
            if let Some(secret) = secret {
                let trimmed = secret.trim();
                if trimmed.is_empty() {
                    next.credentials.keys.remove(&id);
                } else {
                    next.credentials.keys.insert(id, trimmed.to_owned());
                }
            }
            Ok(true)
        })
    }

    /// Removes a custom provider, or resets a built-in one to factory defaults, and clears its
    /// stored secret. Returns `false` when there was nothing to remove.
    pub fn remove_provider(&self, id: &ProviderId) -> Result<bool, ProviderRegistryError> {
        self.commit(|next| {
            let had_cred = next.credentials.keys.remove(id.as_str()).is_some();
            let before_len = next.config.providers.len();
            next.config.providers.retain(|p| &p.id != id);
            let removed_profile = next.config.providers.len() != before_len;
            if !removed_profile && !had_cred {
                return Ok(false);
            }
            next.config = std::mem::take(&mut next.config).normalized();
            Ok(true)
        })
    }

    /// Returns all configured model routes in persisted order.
    #[must_use]
    pub fn routes(&self) -> Vec<RouteConfig> {
        self.read_guard().routes.routes.clone()
    }

    /// Returns a configured route by identifier.
    #[must_use]
    pub fn route(&self, id: &RouteId) -> Option<RouteConfig> {
        self.read_guard().routes.get(id).cloned()
    }

    /// Inserts or replaces a model route after validating that it has at least one member and
    /// every referenced provider exists.
    pub fn upsert_route(&self, route: RouteConfig) -> Result<(), ProviderRegistryError> {
        if route.members.is_empty() {
            return Err(ProviderRegistryError::InvalidRouteConfig {
                detail: format!("route `{}` must define at least one member", route.id),
            });
        }
        self.commit(|next| {
            for member in &route.members {
                if next.config.get(&member.provider).is_none() {
                    return Err(unknown_provider(&member.provider));
                }
            }
            next.routes.upsert(route);
            next.routes = std::mem::take(&mut next.routes).normalized();
            Ok(())
        })
    }

    /// Removes a configured route by identifier. Returns `false` if no such route existed.
    pub fn remove_route(&self, id: &RouteId) -> Result<bool, ProviderRegistryError> {
        self.commit(|next| Ok(next.routes.remove(id)))
    }

    /// Enables or disables a configured route.
    pub fn set_route_enabled(
        &self,
        id: &RouteId,
        enabled: bool,
    ) -> Result<(), ProviderRegistryError> {
        self.commit(|next| {
            let route = next.routes.get_mut(id).ok_or_else(|| unknown_route(id))?;
            route.enabled = enabled;
            Ok(())
        })
    }

    /// Returns a reference to the in-memory route orchestrator.
    #[must_use]
    pub fn orchestrator(&self) -> &RouteOrchestrator {
        &self.orchestrator
    }

    /// Returns currently active route member cooldowns sorted by soonest expiry first.
    #[must_use]
    pub fn active_route_cooldowns(&self) -> Vec<RouteCooldownSnapshot> {
        self.orchestrator.active_cooldowns(unix_now_secs())
    }

    /// Returns recent route fallback events ordered newest first.
    #[must_use]
    pub fn recent_route_fallbacks(&self) -> Vec<RouteFallbackEvent> {
        self.orchestrator.recent_fallback_events()
    }

    /// Clears any passive cooldown recorded for `(provider, model)`.
    pub fn clear_route_cooldown(&self, provider: &ProviderId, model: Option<&ModelId>) {
        self.orchestrator.clear_cooldown(provider, model);
    }

    /// Resolves the provider for a request: an explicit `/p/<spec>` or `x-liftgate-provider`
    /// override first (direct provider or `route:<id>`), then the provider a caller session is
    /// pinned to, then the active provider. The returned flag is `true` when the provider or route
    /// was chosen explicitly by the caller.
    pub fn resolve(
        &self,
        hints: &RouteHints<'_>,
    ) -> Result<(ResolvedProvider, bool), ProviderRegistryError> {
        let route_spec = match hints.url_spec.map(str::trim).filter(|s| !s.is_empty()) {
            Some(spec) => Some(ProviderRouteSpec::parse(spec).ok_or_else(|| {
                ProviderRegistryError::InvalidRouteSpec {
                    spec: spec.to_owned(),
                }
            })?),
            None => None,
        };
        let (header_provider, header_route) = match hints
            .provider_header
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => {
                if let Some(route_id) = RouteId::parse_prefixed(raw) {
                    (None, Some(route_id))
                } else {
                    let provider_id = ProviderId::try_new(raw).map_err(|_| {
                        ProviderRegistryError::InvalidRouteSpec {
                            spec: raw.to_owned(),
                        }
                    })?;
                    (Some(provider_id), None)
                }
            }
            None => (None, None),
        };
        let header_opt = hints
            .optimization_header
            .and_then(OptimizationPolicy::from_slug);
        let route_opt = route_spec.as_ref().and_then(|r| r.optimization.clone());
        let url_provider = route_spec.as_ref().and_then(|r| r.provider.clone());
        let url_route = route_spec.and_then(|r| r.route);
        let explicit_provider = match (url_provider, header_provider) {
            (Some(id), _) => Some((id, ProviderRouteSource::Path)),
            (None, Some(id)) => Some((id, ProviderRouteSource::Header)),
            (None, None) => None,
        };
        let explicit_route = match (url_route, header_route) {
            (Some(id), _) => Some((id, ProviderRouteSource::Path)),
            (None, Some(id)) => Some((id, ProviderRouteSource::Header)),
            (None, None) => None,
        };

        let guard = self.read_guard();
        let (target_id, pinned_opt, resolved_route_id, pinned_model, source) =
            if let Some((id, source)) = explicit_provider {
                (id, None, None, None, source)
            } else if let Some((route_id, source)) = explicit_route {
                let route_cfg = guard
                    .routes
                    .get(&route_id)
                    .ok_or_else(|| unknown_route(&route_id))?;
                if !route_cfg.enabled {
                    return Err(ProviderRegistryError::RouteDisabled {
                        route_id: route_id.as_str().to_owned(),
                    });
                }
                let pinned = if hints.session_keys.is_empty() {
                    None
                } else {
                    lock(&self.session_affinity).lookup(hints.session_keys)
                };
                if let Some(binding) = pinned
                    && binding.route_id.as_ref() == Some(&route_id)
                    && guard
                        .config
                        .get(&binding.provider_id)
                        .is_some_and(|p| p.enabled)
                {
                    (
                        binding.provider_id,
                        Some(binding.optimization),
                        Some(route_id),
                        binding.model,
                        source,
                    )
                } else {
                    let selected = self
                        .orchestrator
                        .select_initial(route_cfg, unix_now_secs(), |pid| {
                            guard
                                .config
                                .get(pid)
                                .is_some_and(|p| guard.readiness(p).is_ready())
                        })
                        .map_err(map_orchestrator_error)?;
                    (
                        selected.provider,
                        selected.optimization,
                        Some(route_cfg.id.clone()),
                        selected.model,
                        source,
                    )
                }
            } else {
                let pinned = if hints.session_keys.is_empty() {
                    None
                } else {
                    lock(&self.session_affinity).lookup(hints.session_keys)
                };
                match pinned {
                    Some(binding)
                        if guard
                            .config
                            .get(&binding.provider_id)
                            .is_some_and(|p| p.enabled) =>
                    {
                        (
                            binding.provider_id,
                            Some(binding.optimization),
                            binding.route_id,
                            binding.model,
                            ProviderRouteSource::SessionPin,
                        )
                    }
                    _ => (
                        guard.config.active_provider.clone(),
                        None,
                        None,
                        None,
                        ProviderRouteSource::Default,
                    ),
                }
            };

        let profile = guard
            .config
            .get(&target_id)
            .cloned()
            .ok_or_else(|| unknown_provider(&target_id))?;
        if !profile.enabled {
            return Err(ProviderRegistryError::ProviderDisabled {
                provider_id: profile.id.as_str().to_owned(),
            });
        }
        let optimization = header_opt
            .or(route_opt)
            .or(pinned_opt)
            .or_else(|| profile.optimization.clone())
            .unwrap_or_else(|| guard.config.optimization.clone());
        let capabilities = profile.capabilities();
        let api_key = resolve_api_key(&profile.id, &profile.auth, &guard.credentials.keys);
        let effective_proxy = guard.effective_proxy(&profile);
        Ok((
            ResolvedProvider {
                profile,
                route: source,
                capabilities,
                optimization,
                api_key,
                effective_proxy,
                route_id: resolved_route_id,
                pinned_model,
            },
            source.is_explicit(),
        ))
    }

    /// Resolves a fallback member within `route_id` after `failed_provider` fails with `reason`.
    /// Records a passive cooldown on `(failed_provider, failed_model)` and returns the selected
    /// replacement provider.
    pub fn resolve_route_fallback(
        &self,
        route_id: &RouteId,
        failed_provider: &ProviderId,
        failed_model: Option<&ModelId>,
        reason: FallbackCondition,
        excluded_providers: &[ProviderId],
        override_optimization: Option<&OptimizationPolicy>,
    ) -> Result<ResolvedProvider, ProviderRegistryError> {
        let guard = self.read_guard();
        let route_cfg = guard
            .routes
            .get(route_id)
            .ok_or_else(|| unknown_route(route_id))?;
        let selected = self
            .orchestrator
            .select_fallback(
                route_cfg,
                failed_provider,
                failed_model,
                reason,
                excluded_providers,
                unix_now_secs(),
                |pid| {
                    guard
                        .config
                        .get(pid)
                        .is_some_and(|p| guard.readiness(p).is_ready())
                },
            )
            .map_err(map_orchestrator_error)?;
        let profile = guard
            .config
            .get(&selected.provider)
            .cloned()
            .ok_or_else(|| unknown_provider(&selected.provider))?;
        if !profile.enabled {
            return Err(ProviderRegistryError::ProviderDisabled {
                provider_id: profile.id.as_str().to_owned(),
            });
        }
        let optimization = override_optimization
            .cloned()
            .or(selected.optimization)
            .or_else(|| profile.optimization.clone())
            .unwrap_or_else(|| guard.config.optimization.clone());
        let capabilities = profile.capabilities();
        let api_key = resolve_api_key(&profile.id, &profile.auth, &guard.credentials.keys);
        let effective_proxy = guard.effective_proxy(&profile);
        Ok(ResolvedProvider {
            profile,
            route: ProviderRouteSource::Default,
            capabilities,
            optimization,
            api_key,
            effective_proxy,
            route_id: Some(route_id.clone()),
            pinned_model: selected.model,
        })
    }

    /// Records a route fallback telemetry event in the orchestrator's bounded history ring.
    pub fn record_route_fallback_event(&self, event: RouteFallbackEvent) {
        self.orchestrator.record_fallback_event(event);
    }

    /// Pins caller session `keys` to `resolved` so later turns of the same session keep using it
    /// even if the active provider changes. Existing pins are only replaced when `overwrite`.
    pub fn record_session_affinity(
        &self,
        keys: &[String],
        resolved: &ResolvedProvider,
        overwrite: bool,
    ) {
        if keys.is_empty() {
            return;
        }
        let to_write = lock(&self.session_affinity).bind_keys(
            keys,
            &resolved.profile.id,
            &resolved.optimization,
            resolved.route_id.as_ref(),
            resolved.pinned_model.as_ref(),
            overwrite,
        );
        if let Some((path, snapshot)) = to_write {
            // Losing a pin only costs routing stickiness after a restart; never fail the turn.
            let _ = write_json_private(&path, &snapshot);
        }
    }

    /// The persisted profile of `id` (never contains secrets).
    #[must_use]
    pub fn profile(&self, id: &ProviderId) -> Option<ProviderProfileConfig> {
        self.read_guard().config.get(id).cloned()
    }

    /// Whether a key for `id` is stored in the vault (the key itself is never returned).
    #[must_use]
    pub fn has_stored_key(&self, id: &ProviderId) -> bool {
        self.read_guard()
            .credentials
            .keys
            .get(id.as_str())
            .is_some_and(|k| !k.trim().is_empty())
    }

    /// Records the model list an HTTP provider currently serves (replacing any previous list).
    pub fn set_discovered_models(&self, id: &ProviderId, models: Vec<ProviderModelEntry>) {
        let mut guard = self
            .discovered
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if models.is_empty() {
            guard.remove(id);
        } else {
            guard.insert(id.clone(), models);
        }
    }

    /// The live-merged catalog of `id` (see [`ProviderProfileConfig::merged_models`]).
    #[must_use]
    pub fn catalog_for(&self, id: &ProviderId) -> Option<Vec<ProviderModelEntry>> {
        let profile = self.read_guard().config.get(id).cloned()?;
        let discovered = self
            .discovered
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(profile.merged_models(discovered.get(id).map(Vec::as_slice)))
    }

    /// The catalog `id` would serve without its `custom_models` overrides: curated, discovered
    /// and driver-default limits, so editors can show what an override replaces.
    #[must_use]
    pub fn default_catalog_for(&self, id: &ProviderId) -> Option<Vec<ProviderModelEntry>> {
        let mut profile = self.read_guard().config.get(id).cloned()?;
        profile.custom_models.clear();
        let discovered = self
            .discovered
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(profile.merged_models(discovered.get(id).map(Vec::as_slice)))
    }

    /// Returns `(default_model, available_models)` advertised for `target_id`.
    #[must_use]
    pub fn models_for_provider(
        &self,
        target_id: &ProviderId,
        agy_models: &[AvailableModel],
        fallback_agy_default: &ModelId,
    ) -> (ModelId, Vec<AvailableModel>) {
        let guard = self.read_guard();
        let Some(profile) = guard.config.get(target_id) else {
            return (fallback_agy_default.clone(), agy_models.to_vec());
        };
        let discovered = self
            .discovered
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let live = discovered.get(target_id).map(Vec::as_slice);
        let catalog = || -> Vec<AvailableModel> {
            profile
                .merged_models(live)
                .into_iter()
                .map(|m| AvailableModel {
                    model_id: m.id,
                    name: m.display_name,
                })
                .collect()
        };
        match profile.driver {
            ProviderDriverKind::AgyAcp => {
                let default_model = if target_id.as_str() == ProviderId::AGY {
                    fallback_agy_default.clone()
                } else {
                    profile.default_model.clone()
                };
                if agy_models.is_empty() {
                    (default_model, catalog())
                } else {
                    (default_model, agy_models.to_vec())
                }
            }
            ProviderDriverKind::OpenAiResponses
            | ProviderDriverKind::AnthropicMessages
            | ProviderDriverKind::GoogleGemini
            | ProviderDriverKind::CodexAppServer
            | ProviderDriverKind::GrokAcp => (profile.default_model.clone(), catalog()),
        }
    }

    /// Readiness of `id`, or `None` when unknown.
    #[must_use]
    pub fn readiness(&self, id: &ProviderId) -> Option<ProviderReadiness> {
        let guard = self.read_guard();
        guard.config.get(id).map(|p| guard.readiness(p))
    }

    /// Redacted view of every provider (secrets are never included).
    #[must_use]
    pub fn snapshot(&self) -> ProviderSnapshot {
        let guard = self.read_guard();
        let opt_policy = guard.config.optimization.clone();
        let providers = guard
            .config
            .providers
            .iter()
            .map(|p| {
                let caps = p.capabilities();
                let eff_opt = p.optimization.as_ref().unwrap_or(&opt_policy);
                let auth_configured = guard.auth_configured(p);
                let data_dir = guard.resolved_data_dir(p);
                ProviderTelemetrySummary {
                    id: p.id.as_str().to_owned(),
                    display_name: if p.display_name.is_empty() {
                        p.driver.display_name().to_owned()
                    } else {
                        p.display_name.clone()
                    },
                    driver: p.driver,
                    family: caps.family,
                    wire_protocol: caps.wire_protocol,
                    tool_wire_mode: caps.tool_wire_mode,
                    enabled: p.enabled,
                    active: p.id == guard.config.active_provider,
                    status: guard.readiness(p),
                    auth_configured,
                    auth_source: p.auth.summary_label(),
                    endpoint: p.effective_endpoint().map(str::to_owned),
                    default_model: p.default_model.as_str().to_owned(),
                    fast_model: p.fast_model.as_ref().map(|m| m.as_str().to_owned()),
                    title_model: p.title_model.as_ref().map(|m| m.as_str().to_owned()),
                    spill_enabled: caps.effective_spill_limit(eff_opt).is_some(),
                    launch_revision: Some(launch_revision(p, guard.effective_proxy(p).as_ref())),
                    is_builtin: p.is_builtin_default(),
                    isolated_state: data_dir.is_some(),
                    data_dir: data_dir.map(|path| path.display().to_string()),
                }
            })
            .collect();
        ProviderSnapshot {
            active_provider: guard.config.active_provider.as_str().to_owned(),
            optimization_mode: opt_policy.mode(),
            optimization_policy: opt_policy,
            providers,
        }
    }

    /// `(profile, api_key, effective_proxy)` for a live connectivity probe.
    pub fn probe_target(
        &self,
        id: &ProviderId,
    ) -> Result<(ProviderProfileConfig, Option<String>, Option<ProxyUrl>), ProviderRegistryError>
    {
        let guard = self.read_guard();
        let profile = guard
            .config
            .get(id)
            .cloned()
            .ok_or_else(|| unknown_provider(id))?;
        let api_key = resolve_api_key(&profile.id, &profile.auth, &guard.credentials.keys);
        let proxy = guard.effective_proxy(&profile);
        Ok((profile, api_key, proxy))
    }

    /// Prepends the stored history of `req.previous_response_id` when the client only sent the
    /// new turn. Auxiliary requests and self-contained histories are left untouched.
    pub fn restore_continuation_into_request(
        &self,
        req: &mut NormalizedTurnRequest,
    ) -> Result<(), ProviderRegistryError> {
        if req.auxiliary_task.is_some() {
            return Ok(());
        }
        let Some(prev_id) = req
            .previous_response_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(());
        };
        let self_contained = is_self_contained_continuation(&req.messages);
        let Some(prior) = lock(&self.continuations).get(prev_id) else {
            if self_contained {
                return Ok(());
            }
            return Err(ProviderRegistryError::PreviousResponseNotFound {
                response_id: prev_id.to_owned(),
            });
        };
        let already_has_full_history = self_contained
            && req.messages.iter().any(|m| {
                m.role == CanonicalRole::User
                    && m.parts.iter().any(|p| matches!(p, CanonicalPart::Text(_)))
            });
        if !already_has_full_history {
            let has_prior_base_dev = !prior.developer_slots.is_empty()
                || prior.messages.iter().any(|m| {
                    m.parts.iter().any(|p| {
                        matches!(p, CanonicalPart::Text(t) if t.contains("<developer_instructions>"))
                    })
                });
            if has_prior_base_dev {
                req.system_instructions = None;
            }
            req.prepend_history_with_slots(prior.messages, prior.developer_slots);
        }
        if req.client_tools.is_empty() && !prior.client_tools.is_empty() {
            req.client_tools = prior.client_tools;
        }
        if req.detected_harness.is_none() {
            req.detected_harness = prior.detected_harness;
        }
        Ok(())
    }

    /// Records one turn of a stateless-provider conversation identified by `keys` (session ids,
    /// `resp:` response ids, first-message anchors; most specific first).
    pub fn record_conversation_turn(&self, keys: &[String]) -> ConversationTurn {
        lock(&self.conversations).record_turn(keys)
    }

    /// Stores the conversation of a completed response for later `previous_response_id` turns.
    pub fn save_continuation(&self, response_id: String, entry: StoredResponseContinuation) {
        let to_write = lock(&self.continuations).insert(response_id, entry);
        if let Some((path, snapshot)) = to_write {
            // The in-memory copy serves this process; disk only helps after a restart.
            let _ = write_json_private(&path, &snapshot);
        }
    }

    pub fn save_thought_signature(&self, scope: SignatureScope, call_id: &str, signature: String) {
        if !signature.is_empty() {
            lock(&self.thought_signatures).insert(scope, call_id.to_owned(), signature);
        }
    }

    #[must_use]
    pub fn collect_thought_signatures(
        &self,
        scope: SignatureScope,
        messages: &[CanonicalMessage],
    ) -> HashMap<String, String> {
        collect_signatures_for(&lock(&self.thought_signatures), scope, messages)
    }

    pub fn save_anthropic_thinking(
        &self,
        scope: SignatureScope,
        call_id: String,
        blocks: Vec<CanonicalPart>,
    ) {
        if !blocks.is_empty() {
            lock(&self.anthropic_thinking).insert(scope, call_id, blocks);
        }
    }

    pub fn restore_anthropic_thinking(
        &self,
        scope: SignatureScope,
        messages: &mut [CanonicalMessage],
    ) {
        restore_thinking_into(&lock(&self.anthropic_thinking), scope, messages);
    }
}

fn unknown_provider(id: &ProviderId) -> ProviderRegistryError {
    ProviderRegistryError::UnknownProvider {
        provider_id: id.as_str().to_owned(),
    }
}

fn unknown_route(id: &RouteId) -> ProviderRegistryError {
    ProviderRegistryError::UnknownRoute {
        route_id: id.as_str().to_owned(),
    }
}

fn map_orchestrator_error(err: RouteOrchestratorError) -> ProviderRegistryError {
    match err {
        RouteOrchestratorError::NoEligibleMember { route_id } => {
            ProviderRegistryError::NoEligibleRouteMember {
                route_id: route_id.as_str().to_owned(),
            }
        }
        RouteOrchestratorError::RouteDisabled { route_id } => {
            ProviderRegistryError::RouteDisabled {
                route_id: route_id.as_str().to_owned(),
            }
        }
        RouteOrchestratorError::FallbackNotAllowed { route_id, reason } => {
            ProviderRegistryError::FallbackNotAllowed {
                route_id: route_id.as_str().to_owned(),
                reason,
            }
        }
    }
}

fn persist<T: Serialize>(write: Option<(PathBuf, T)>) -> Result<(), ProviderRegistryError> {
    if let Some((path, value)) = write {
        write_json_private(&path, &value)?;
    }
    Ok(())
}

/// Lexically normalizes `.` and `..` path components without requiring the path to exist.
fn clean_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut comps: Vec<Component<'_>> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => match comps.last() {
                Some(Component::Normal(_)) => {
                    comps.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                Some(Component::ParentDir | Component::CurDir) | None => {
                    comps.push(Component::ParentDir);
                }
            },
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                comps.push(comp);
            }
        }
    }
    if comps.is_empty() {
        PathBuf::from(".")
    } else {
        comps.iter().collect()
    }
}

/// Resolves `dir` against `base` when `dir` is relative, cleaning lexical `.` and `..` segments
/// without touching the filesystem.
#[must_use]
pub fn resolve_data_dir_against(base: &Path, dir: &Path) -> PathBuf {
    let joined = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        base.join(dir)
    };
    clean_lexical_path(&joined)
}

pub use liftgate_provider_instances::provider_instance_dir;

/// Random process-local key for opaque provider revisions and signature scopes.
static PROCESS_HASH_KEY: LazyLock<RandomState> = LazyLock::new(RandomState::new);

/// Opaque revision of the settings that decide which account `profile` signs in to and how
/// its CLI is reached (driver, command, arguments, credential source, endpoint, data
/// directory / isolation, and the effective `proxy`). A keyed hash, so dashboards can notice
/// a change without learning the command line or proxy behind it.
#[must_use]
pub fn launch_revision(profile: &ProviderProfileConfig, proxy: Option<&ProxyUrl>) -> String {
    let revision = PROCESS_HASH_KEY.hash_one((
        profile.driver,
        &profile.command,
        &profile.command_args,
        profile.auth.summary_label(),
        profile.force_direct_proxy,
        &profile.endpoint,
        proxy,
        &profile.data_dir,
        profile.uses_default_isolated_dir(),
    ));
    format!("{revision:016x}")
}

/// Resolves the API key of `auth` at request time (`GEMINI_API_KEY` falls back to `GOOGLE_API_KEY`).
#[must_use]
pub fn resolve_api_key(
    id: &ProviderId,
    auth: &ApiKeySource,
    stored: &BTreeMap<String, String>,
) -> Option<String> {
    let env_value = |var: &str| {
        std::env::var(var)
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    match auth {
        ApiKeySource::None => None,
        ApiKeySource::Env { var } => env_value(var).or_else(|| {
            (var == "GEMINI_API_KEY")
                .then(|| env_value("GOOGLE_API_KEY"))
                .flatten()
        }),
        ApiKeySource::Stored => stored
            .get(id.as_str())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
    }
}

/// Finds `bin` (a bare name or a path) the way a shell would, including Windows `PATHEXT` shims.
#[must_use]
pub fn which_in_path(bin: &str) -> Option<PathBuf> {
    let trimmed = bin.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = Path::new(trimmed);
    if candidate.components().count() > 1 {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let path_os = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_os) {
        // Windows starts only these, and an npm install puts an extensionless shell script
        // next to its `.cmd` shim.
        if cfg!(windows) {
            for ext in ["exe", "cmd", "bat"] {
                let with_ext = dir.join(format!("{trimmed}.{ext}"));
                if with_ext.is_file() {
                    return Some(with_ext);
                }
            }
        }
        let full = dir.join(trimmed);
        if full.is_file() {
            return Some(full);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry_with(active: &str) -> ProviderRegistry {
        let cfg = ProviderRegistryConfig {
            active_provider: ProviderId::try_new(active).unwrap(),
            ..ProviderRegistryConfig::default()
        };
        ProviderRegistry::in_memory(cfg, None)
    }

    #[test]
    fn launch_revision_tracks_the_proxy_without_revealing_it() {
        let profile = ProviderProfileConfig::builtin(
            ProviderId::try_new("codex-app-server").unwrap(),
            ProviderDriverKind::CodexAppServer,
        );
        let proxy = ProxyUrl::try_new("http://user:secret@10.0.0.1:7890").unwrap();
        let direct = launch_revision(&profile, None);
        let proxied = launch_revision(&profile, Some(&proxy));
        assert_ne!(direct, proxied, "a proxy-only edit changes the revision");
        assert_eq!(direct, launch_revision(&profile, None));
        assert!(!proxied.contains("secret") && !proxied.contains("10.0.0.1"));
    }

    #[test]
    fn signed_history_is_bound_to_the_resolved_account_endpoint_and_model() {
        let reg = registry_with("gemini");
        let (mut provider, _) = reg.resolve(&RouteHints::default()).unwrap();
        let model = ModelId::try_new("gemini-4-carbon").unwrap();
        provider.api_key = Some("first-test-account".into());
        let first = provider.signature_scope(&model);
        assert_eq!(provider.clone().signature_scope(&model), first);
        assert_ne!(
            provider.signature_scope(&ModelId::fallback_primary()),
            first
        );
        provider.api_key = Some("second-test-account".into());
        let second = provider.signature_scope(&model);
        assert_ne!(second, first);
        provider.profile.endpoint = Some("https://example.test".into());
        assert_ne!(provider.signature_scope(&model), second);
    }

    #[test]
    fn explicit_route_beats_pin_beats_active() {
        let reg = registry_with("agy");
        let keys = vec!["sess:id:session-1".to_owned()];
        let (first, explicit) = reg
            .resolve(&RouteHints {
                url_spec: Some("openai"),
                session_keys: &keys,
                ..RouteHints::default()
            })
            .unwrap();
        assert!(explicit);
        assert_eq!(first.profile.id, ProviderId::openai());
        assert_eq!(first.route, ProviderRouteSource::Path);
        reg.record_session_affinity(&keys, &first, true);

        let (pinned, explicit) = reg
            .resolve(&RouteHints {
                session_keys: &keys,
                ..RouteHints::default()
            })
            .unwrap();
        assert!(!explicit);
        assert_eq!(pinned.profile.id, ProviderId::openai());
        assert_eq!(pinned.route, ProviderRouteSource::SessionPin);

        let (fresh, _) = reg.resolve(&RouteHints::default()).unwrap();
        assert_eq!(fresh.profile.id, ProviderId::agy());
        assert_eq!(fresh.route, ProviderRouteSource::Default);
        let (named, _) = reg
            .resolve(&RouteHints {
                provider_header: Some("openai"),
                ..RouteHints::default()
            })
            .unwrap();
        assert_eq!(named.route, ProviderRouteSource::Header);
    }

    #[test]
    fn optimization_only_route_keeps_provider_and_overrides_mode() {
        let reg = registry_with("gemini");
        let (resolved, explicit) = reg
            .resolve(&RouteHints {
                url_spec: Some("@passthrough"),
                ..RouteHints::default()
            })
            .unwrap();
        assert!(!explicit);
        assert_eq!(resolved.profile.id, ProviderId::gemini());
        assert_eq!(resolved.optimization.mode(), OptimizationMode::Passthrough);
        assert!(matches!(
            reg.resolve(&RouteHints {
                url_spec: Some("openai@turbo"),
                ..RouteHints::default()
            }),
            Err(ProviderRegistryError::InvalidRouteSpec { .. })
        ));
    }

    #[test]
    fn disabled_providers_are_rejected_and_active_cannot_be_disabled() {
        let reg = registry_with("agy");
        assert!(matches!(
            reg.set_provider_enabled(&ProviderId::agy(), false),
            Err(ProviderRegistryError::ActiveProviderCannotBeDisabled { .. })
        ));
        reg.set_provider_enabled(&ProviderId::openai(), false)
            .unwrap();
        assert_eq!(
            reg.readiness(&ProviderId::openai()),
            Some(ProviderReadiness::Disabled)
        );
        assert!(matches!(
            reg.resolve(&RouteHints {
                url_spec: Some("openai"),
                ..RouteHints::default()
            }),
            Err(ProviderRegistryError::ProviderDisabled { .. })
        ));
        assert!(matches!(
            reg.set_active_provider(&ProviderId::openai()),
            Err(ProviderRegistryError::ProviderDisabled { .. })
        ));
    }

    #[test]
    fn corrupt_providers_file_is_reported_not_replaced() {
        let dir = std::env::temp_dir().join(format!("lg-registry-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(files::PROVIDERS);
        std::fs::write(&path, b"{ \"active_provider\": ").unwrap();
        let err = ProviderRegistry::load_from_dir(&dir, &ModelId::fallback_primary(), None)
            .expect_err("corrupt file must not load");
        assert!(matches!(
            err,
            ProviderRegistryError::CorruptStateFile { .. }
        ));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"{ \"active_provider\": ".to_vec()
        );

        std::fs::remove_file(&path).unwrap();
        let reg =
            ProviderRegistry::load_from_dir(&dir, &ModelId::fallback_primary(), None).unwrap();
        let mut profile = reg
            .config_snapshot()
            .get(&ProviderId::openai())
            .cloned()
            .unwrap();
        profile.auth = ApiKeySource::Stored;
        reg.upsert_provider(profile, Some(" sk-test ".to_owned()))
            .unwrap();
        assert_eq!(
            reg.readiness(&ProviderId::openai()),
            Some(ProviderReadiness::Ready)
        );
        let reloaded =
            ProviderRegistry::load_from_dir(&dir, &ModelId::fallback_primary(), None).unwrap();
        let (_, key, _) = reloaded.probe_target(&ProviderId::openai()).unwrap();
        assert_eq!(key.as_deref(), Some("sk-test"));
        assert!(reloaded.remove_provider(&ProviderId::openai()).unwrap());
        let (_, key, _) = reloaded.probe_target(&ProviderId::openai()).unwrap();
        assert!(key.is_none() || std::env::var("OPENAI_API_KEY").is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn provider_instance_dir_and_resolved_data_dir_respect_builtin_http_and_overrides() {
        let dir = std::env::temp_dir().join(format!("lg-instance-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let reg =
            ProviderRegistry::load_from_dir(&dir, &ModelId::fallback_primary(), None).unwrap();

        let custom_id = ProviderId::try_new("codex-app-server-2").unwrap();
        assert_eq!(
            provider_instance_dir(&dir, &custom_id),
            dir.join("providers").join("codex-app-server-2")
        );
        assert_eq!(reg.state_root().as_deref(), Some(dir.as_path()));

        // Built-in stateful profile uses no isolated data_dir unless overridden.
        let builtin_codex = reg.profile(&ProviderId::codex_app_server()).unwrap();
        assert_eq!(reg.resolved_data_dir(&builtin_codex), None);
        assert_eq!(
            reg.default_instance_data_dir(
                ProviderDriverKind::CodexAppServer,
                &ProviderId::codex_app_server()
            ),
            None
        );

        // Custom stateful profile gets default isolated dir under state_root/providers/<id>.
        let custom_codex =
            ProviderProfileConfig::builtin(custom_id.clone(), ProviderDriverKind::CodexAppServer);
        assert_eq!(
            reg.resolved_data_dir(&custom_codex),
            Some(dir.join("providers").join("codex-app-server-2"))
        );
        assert_eq!(
            reg.default_instance_data_dir(ProviderDriverKind::CodexAppServer, &custom_id),
            Some(dir.join("providers").join("codex-app-server-2"))
        );

        // Custom HTTP profile does not use an isolated state dir unless explicitly configured.
        let http_id = ProviderId::try_new("openai-2").unwrap();
        let custom_http =
            ProviderProfileConfig::builtin(http_id.clone(), ProviderDriverKind::OpenAiResponses);
        assert_eq!(reg.resolved_data_dir(&custom_http), None);
        assert_eq!(
            reg.default_instance_data_dir(ProviderDriverKind::OpenAiResponses, &http_id),
            None
        );

        // Explicit data_dir override takes precedence for any driver.
        let override_dir = dir.join("custom-codex-home");
        let mut overridden = custom_codex;
        overridden.data_dir = Some(override_dir.clone());
        assert_eq!(reg.resolved_data_dir(&overridden), Some(override_dir));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn concurrent_driver_instances_skip_retained_state_and_survive_reload()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("lg-instance-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(root.join("providers").join("agy-2"))?;
        let reg = ProviderRegistry::load_from_dir(&root, &ModelId::fallback_primary(), None)?;
        let driver = ProviderDriverKind::AgyAcp;
        let mut claimed =
            liftgate_provider_instances::new_instance(ProviderId::try_new("other")?, driver);
        claimed.data_dir = Some(root.join("providers/agy-3"));
        reg.upsert_provider(claimed, None)?;
        let mut legacy =
            liftgate_provider_instances::new_instance(ProviderId::try_new("legacy")?, driver);
        legacy.command_args = vec![format!(
            "--gemini_dir={}",
            root.join("providers/agy-4").display()
        )];
        reg.upsert_provider(legacy, None)?;
        let suggestion = reg.fresh_instance_id(driver)?;
        assert_eq!(suggestion.as_str(), "agy-5");
        for n in 2..5 {
            let reserved = ProviderId::try_new(format!("agy-{n}"))?;
            assert!(!reg.create_provider(
                liftgate_provider_instances::new_instance(reserved.clone(), driver),
                Some("test-only".into())
            )?);
            assert!(!reg.has_stored_key(&reserved));
        }
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let reg = &reg;
                scope.spawn(move || assert!(reg.add_driver_instance(driver).is_ok()));
            }
        });
        // A form opened before quick-create cannot overwrite its winner or attach a key.
        let mut stale = liftgate_provider_instances::new_instance(suggestion.clone(), driver);
        stale.display_name = "stale form".to_owned();
        assert!(!reg.create_provider(stale, Some("test-only".into()))?);
        assert!(!reg.has_stored_key(&suggestion));
        assert!(
            reg.profile(&suggestion)
                .is_some_and(|p| p.display_name != "stale form")
        );
        let reloaded = ProviderRegistry::load_from_dir(&root, &ModelId::fallback_primary(), None)?;
        for n in 5..9 {
            let id = ProviderId::try_new(format!("agy-{n}"))?;
            assert!(
                reloaded
                    .profile(&id)
                    .is_some_and(|p| p.uses_default_isolated_dir())
            );
        }
        assert_eq!(reloaded.active_provider(), ProviderId::agy());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn an_upsert_cannot_disable_the_active_provider() {
        let reg = ProviderRegistry::in_memory(ProviderRegistryConfig::default(), None);
        let mut active = reg
            .config_snapshot()
            .get(&reg.active_provider())
            .cloned()
            .unwrap();
        active.enabled = false;
        let err = reg.upsert_provider(active, None).unwrap_err();
        assert!(matches!(
            err,
            ProviderRegistryError::ActiveProviderCannotBeDisabled { .. }
        ));
    }

    #[test]
    fn writes_start_from_disk_and_never_replace_a_corrupt_file() {
        let dir = std::env::temp_dir().join(format!("lg-commit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let load =
            || ProviderRegistry::load_from_dir(&dir, &ModelId::fallback_primary(), None).unwrap();
        let (ours, theirs) = (load(), load());
        // Another process (say `lg provider add`) saves an instance after we loaded.
        let added_elsewhere = theirs
            .add_driver_instance(ProviderDriverKind::AgyAcp)
            .unwrap();
        let added_here = ours
            .add_driver_instance(ProviderDriverKind::AgyAcp)
            .unwrap();
        assert_ne!(added_elsewhere, added_here);
        let saved = load();
        assert!(saved.profile(&added_elsewhere).is_some() && saved.profile(&added_here).is_some());

        // A hand edit that no longer parses is reported; neither the file nor memory changes.
        let providers = dir.join(files::PROVIDERS);
        std::fs::write(&providers, b"{ not json").unwrap();
        let codex = ProviderId::codex_app_server();
        let err = ours.set_provider_enabled(&codex, false).unwrap_err();
        assert!(matches!(
            err,
            ProviderRegistryError::CorruptStateFile { .. }
        ));
        assert_eq!(std::fs::read(&providers).unwrap(), b"{ not json");
        assert!(ours.profile(&codex).unwrap().enabled);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fresh_instance_id_and_data_dir_persistence_round_trip() {
        let dir = std::env::temp_dir().join(format!("lg-persist-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let reg =
            ProviderRegistry::load_from_dir(&dir, &ModelId::fallback_primary(), None).unwrap();

        let next_id = reg
            .fresh_instance_id(ProviderDriverKind::CodexAppServer)
            .unwrap();
        assert_eq!(next_id.as_str(), "codex-app-server-2");

        let explicit_dir = dir.join("explicit-codex");
        let mut profile =
            ProviderProfileConfig::builtin(next_id.clone(), ProviderDriverKind::CodexAppServer);
        profile.display_name =
            ProviderDriverKind::CodexAppServer.default_instance_display_name(&next_id);
        profile.data_dir = Some(explicit_dir.clone());

        let builtin_rev =
            launch_revision(&reg.profile(&ProviderId::codex_app_server()).unwrap(), None);
        let custom_rev = launch_revision(&profile, None);
        assert_ne!(builtin_rev, custom_rev);

        reg.upsert_provider(profile, None).unwrap();
        assert_eq!(
            reg.fresh_instance_id(ProviderDriverKind::CodexAppServer)
                .unwrap()
                .as_str(),
            "codex-app-server-3"
        );

        let reloaded =
            ProviderRegistry::load_from_dir(&dir, &ModelId::fallback_primary(), None).unwrap();
        let loaded_profile = reloaded.profile(&next_id).unwrap();
        assert_eq!(
            loaded_profile.data_dir.as_deref(),
            Some(explicit_dir.as_path())
        );

        let snap = reloaded.snapshot();
        let builtin_summary = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::CODEX_APP_SERVER)
            .unwrap();
        assert!(builtin_summary.is_builtin);
        assert!(!builtin_summary.isolated_state);
        assert_eq!(builtin_summary.data_dir, None);

        let custom_summary = snap
            .providers
            .iter()
            .find(|p| p.id == "codex-app-server-2")
            .unwrap();
        assert!(!custom_summary.is_builtin);
        assert!(custom_summary.isolated_state);
        assert_eq!(
            custom_summary.data_dir.as_deref(),
            Some(explicit_dir.display().to_string().as_str())
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn relative_data_dir_override_normalizes_against_state_root() {
        let dir = std::env::temp_dir().join(format!("lg-rel-data-dir-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let reg =
            ProviderRegistry::load_from_dir(&dir, &ModelId::fallback_primary(), None).unwrap();

        let id = ProviderId::try_new("codex-rel").unwrap();
        let mut profile =
            ProviderProfileConfig::builtin(id.clone(), ProviderDriverKind::CodexAppServer);
        profile.data_dir = Some(PathBuf::from("./codex-work"));

        // Even before upsert (e.g. hand-edited providers.json), resolved_data_dir resolves
        // relative paths stably against state_root.
        let expected = dir.join("codex-work");
        assert_eq!(reg.resolved_data_dir(&profile), Some(expected.clone()));
        assert!(expected.is_absolute());

        // Persisting via upsert_provider also stores the normalized absolute path.
        reg.upsert_provider(profile, None).unwrap();
        let persisted = reg.profile(&id).unwrap();
        assert_eq!(persisted.data_dir.as_deref(), Some(expected.as_path()));

        let reloaded =
            ProviderRegistry::load_from_dir(&dir, &ModelId::fallback_primary(), None).unwrap();
        assert_eq!(
            reloaded.resolved_data_dir(&reloaded.profile(&id).unwrap()),
            Some(expected)
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    fn make_ready_provider(reg: &ProviderRegistry, id: &ProviderId) {
        let mut profile = reg.profile(id).expect("provider must exist");
        profile.auth = ApiKeySource::Stored;
        profile.enabled = true;
        reg.upsert_provider(profile, Some("sk-test-key".to_owned()))
            .unwrap();
    }

    fn route_member(
        provider: ProviderId,
        model: Option<ModelId>,
        weight: u32,
        role: liftgate_types::route::RouteMemberRole,
    ) -> liftgate_types::route::RouteMemberConfig {
        liftgate_types::route::RouteMemberConfig {
            provider,
            model,
            weight,
            role,
            budget: None,
        }
    }

    fn sample_route(
        id: &str,
        strategy: liftgate_types::route::RouteStrategy,
        members: Vec<liftgate_types::route::RouteMemberConfig>,
        fallback_on: Vec<FallbackCondition>,
    ) -> RouteConfig {
        RouteConfig {
            id: RouteId::try_new(id).unwrap(),
            strategy,
            members,
            fallback_on,
            optimization: None,
            cooldown_secs: liftgate_types::route::DEFAULT_ROUTE_COOLDOWN_SECS,
            enabled: true,
        }
    }

    #[test]
    fn routes_json_round_trip_and_corrupt_file_detection() {
        let dir = std::env::temp_dir().join(format!("lg-routes-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let routes_path = dir.join(files::ROUTES);

        // Corrupt routes.json returns CorruptStateFile and is not overwritten.
        std::fs::write(&routes_path, b"{ \"routes\": [").unwrap();
        let err = ProviderRegistry::load_from_dir(&dir, &ModelId::fallback_primary(), None)
            .expect_err("corrupt routes.json must fail to load");
        assert!(matches!(
            err,
            ProviderRegistryError::CorruptStateFile { .. }
        ));
        assert_eq!(std::fs::read(&routes_path).unwrap(), b"{ \"routes\": [");

        std::fs::remove_file(&routes_path).unwrap();
        let reg =
            ProviderRegistry::load_from_dir(&dir, &ModelId::fallback_primary(), None).unwrap();
        assert!(reg.routes().is_empty());

        let coding_id = RouteId::try_new("coding").unwrap();
        let gpt = ModelId::try_new("gpt-5.4").unwrap();
        let route = sample_route(
            "coding",
            liftgate_types::route::RouteStrategy::Priority,
            vec![
                route_member(
                    ProviderId::openai(),
                    Some(gpt.clone()),
                    1,
                    liftgate_types::route::RouteMemberRole::Primary,
                ),
                route_member(
                    ProviderId::anthropic(),
                    None,
                    1,
                    liftgate_types::route::RouteMemberRole::Fallback,
                ),
            ],
            vec![FallbackCondition::QuotaExhausted],
        );
        reg.upsert_route(route).unwrap();
        assert_eq!(reg.routes().len(), 1);

        let reloaded =
            ProviderRegistry::load_from_dir(&dir, &ModelId::fallback_primary(), None).unwrap();
        let loaded_route = reloaded
            .route(&coding_id)
            .expect("route should persist across reload");
        assert_eq!(loaded_route.members.len(), 2);
        assert_eq!(loaded_route.members[0].model, Some(gpt));

        reloaded.set_route_enabled(&coding_id, false).unwrap();
        assert!(!reloaded.route(&coding_id).unwrap().enabled);
        assert!(reloaded.remove_route(&coding_id).unwrap());
        assert!(!reloaded.remove_route(&coding_id).unwrap());
        assert!(reloaded.route(&coding_id).is_none());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upsert_route_rejects_empty_members_and_unknown_providers() {
        let reg = registry_with("agy");
        let empty = sample_route(
            "empty",
            liftgate_types::route::RouteStrategy::Priority,
            vec![],
            vec![],
        );
        assert!(matches!(
            reg.upsert_route(empty),
            Err(ProviderRegistryError::InvalidRouteConfig { .. })
        ));

        let unknown_member = sample_route(
            "bad-member",
            liftgate_types::route::RouteStrategy::Priority,
            vec![route_member(
                ProviderId::try_new("nonexistent-provider").unwrap(),
                None,
                1,
                liftgate_types::route::RouteMemberRole::Primary,
            )],
            vec![],
        );
        assert!(matches!(
            reg.upsert_route(unknown_member),
            Err(ProviderRegistryError::UnknownProvider { .. })
        ));
    }

    #[test]
    fn resolve_route_via_url_spec_and_provider_header_sets_route_and_model() {
        let reg = registry_with("agy");
        make_ready_provider(&reg, &ProviderId::openai());
        make_ready_provider(&reg, &ProviderId::anthropic());

        let gpt = ModelId::try_new("gpt-5.4").unwrap();
        let route = sample_route(
            "coding",
            liftgate_types::route::RouteStrategy::Priority,
            vec![
                route_member(
                    ProviderId::openai(),
                    Some(gpt.clone()),
                    1,
                    liftgate_types::route::RouteMemberRole::Primary,
                ),
                route_member(
                    ProviderId::anthropic(),
                    None,
                    1,
                    liftgate_types::route::RouteMemberRole::Fallback,
                ),
            ],
            vec![FallbackCondition::QuotaExhausted],
        );
        reg.upsert_route(route).unwrap();

        let (via_url, explicit) = reg
            .resolve(&RouteHints {
                url_spec: Some("route:coding"),
                ..RouteHints::default()
            })
            .unwrap();
        assert!(explicit);
        assert_eq!(via_url.profile.id, ProviderId::openai());
        assert_eq!(
            via_url.route_id.as_ref().map(RouteId::as_str),
            Some("coding")
        );
        assert_eq!(via_url.pinned_model.as_ref(), Some(&gpt));

        let (via_header, explicit) = reg
            .resolve(&RouteHints {
                provider_header: Some("route:coding"),
                ..RouteHints::default()
            })
            .unwrap();
        assert!(explicit);
        assert_eq!(via_header.profile.id, ProviderId::openai());
        assert_eq!(
            via_header.route_id.as_ref().map(RouteId::as_str),
            Some("coding")
        );
        assert_eq!(via_header.pinned_model.as_ref(), Some(&gpt));
    }

    #[test]
    fn route_session_affinity_stays_sticky_and_direct_provider_overrides() {
        let reg = registry_with("agy");
        make_ready_provider(&reg, &ProviderId::openai());
        make_ready_provider(&reg, &ProviderId::anthropic());

        let route = sample_route(
            "weighted",
            liftgate_types::route::RouteStrategy::Weighted,
            vec![
                route_member(
                    ProviderId::openai(),
                    Some(ModelId::try_new("gpt-5.4").unwrap()),
                    1,
                    liftgate_types::route::RouteMemberRole::Primary,
                ),
                route_member(
                    ProviderId::anthropic(),
                    Some(ModelId::try_new("claude-sonnet-4-6").unwrap()),
                    1,
                    liftgate_types::route::RouteMemberRole::Primary,
                ),
            ],
            vec![FallbackCondition::QuotaExhausted],
        );
        reg.upsert_route(route).unwrap();

        let keys = vec!["sess:id:route-sticky-1".to_owned()];
        let (first, explicit) = reg
            .resolve(&RouteHints {
                url_spec: Some("route:weighted"),
                session_keys: &keys,
                ..RouteHints::default()
            })
            .unwrap();
        assert!(explicit);
        assert_eq!(
            first.route_id.as_ref().map(RouteId::as_str),
            Some("weighted")
        );
        reg.record_session_affinity(&keys, &first, true);

        // Subsequent turns on the same route stay pinned to the initial member.
        for _ in 0..20 {
            let (next, explicit) = reg
                .resolve(&RouteHints {
                    url_spec: Some("route:weighted"),
                    session_keys: &keys,
                    ..RouteHints::default()
                })
                .unwrap();
            assert!(explicit);
            assert_eq!(next.profile.id, first.profile.id);
            assert_eq!(next.pinned_model, first.pinned_model);
            assert_eq!(next.route_id, first.route_id);
        }

        // An unrouted turn with the same session key also preserves the route pin.
        let (implicit, explicit) = reg
            .resolve(&RouteHints {
                session_keys: &keys,
                ..RouteHints::default()
            })
            .unwrap();
        assert!(!explicit);
        assert_eq!(implicit.profile.id, first.profile.id);
        assert_eq!(implicit.route_id, first.route_id);
        assert_eq!(implicit.pinned_model, first.pinned_model);

        // Explicit direct provider overrides the pinned route.
        let (direct, explicit) = reg
            .resolve(&RouteHints {
                url_spec: Some("gemini"),
                session_keys: &keys,
                ..RouteHints::default()
            })
            .unwrap();
        assert!(explicit);
        assert_eq!(direct.profile.id, ProviderId::gemini());
        assert_eq!(direct.route_id, None);
        assert_eq!(direct.pinned_model, None);
    }

    #[test]
    fn resolve_route_fallback_marks_cooldown_selects_fallback_and_respects_gating() {
        let reg = registry_with("agy");
        make_ready_provider(&reg, &ProviderId::openai());
        make_ready_provider(&reg, &ProviderId::anthropic());

        let coding_id = RouteId::try_new("coding").unwrap();
        let gpt = ModelId::try_new("gpt-5.4").unwrap();
        let sonnet = ModelId::try_new("claude-sonnet-4-6").unwrap();
        let route = sample_route(
            "coding",
            liftgate_types::route::RouteStrategy::Priority,
            vec![
                route_member(
                    ProviderId::openai(),
                    Some(gpt.clone()),
                    1,
                    liftgate_types::route::RouteMemberRole::Primary,
                ),
                route_member(
                    ProviderId::anthropic(),
                    Some(sonnet.clone()),
                    1,
                    liftgate_types::route::RouteMemberRole::Fallback,
                ),
            ],
            vec![FallbackCondition::QuotaExhausted],
        );
        reg.upsert_route(route).unwrap();

        // Disallowed condition is rejected without marking a cooldown.
        assert!(matches!(
            reg.resolve_route_fallback(
                &coding_id,
                &ProviderId::openai(),
                Some(&gpt),
                FallbackCondition::RateLimited,
                &[],
                None,
            ),
            Err(ProviderRegistryError::FallbackNotAllowed {
                reason: FallbackCondition::RateLimited,
                ..
            })
        ));
        assert!(reg.active_route_cooldowns().is_empty());

        // Allowed condition marks cooldown and selects the fallback member.
        let fallback = reg
            .resolve_route_fallback(
                &coding_id,
                &ProviderId::openai(),
                Some(&gpt),
                FallbackCondition::QuotaExhausted,
                &[],
                None,
            )
            .unwrap();
        assert_eq!(fallback.profile.id, ProviderId::anthropic());
        assert_eq!(fallback.route_id.as_ref(), Some(&coding_id));
        assert_eq!(fallback.pinned_model.as_ref(), Some(&sonnet));

        let cooldowns = reg.active_route_cooldowns();
        assert_eq!(cooldowns.len(), 1);
        assert_eq!(cooldowns[0].provider, ProviderId::openai());
        assert_eq!(cooldowns[0].model, Some(gpt.clone()));

        reg.clear_route_cooldown(&ProviderId::openai(), Some(&gpt));
        assert!(reg.active_route_cooldowns().is_empty());
    }
}
