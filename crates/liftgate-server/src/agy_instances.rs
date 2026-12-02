//! Per-instance `agy acp` backend pool and isolated state directory helpers.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};

use liftgate_provider_registry::launch_revision;
use liftgate_types::config::ProxyUrl;
use liftgate_types::provider::{ProviderId, ProviderProfileConfig};

use crate::acp_client::AcpBackend;
use crate::error::AcpError;

/// Async factory spawning or connecting a dedicated `agy acp` backend for a custom instance.
pub type AgyBackendFactory<B> = Arc<
    dyn Fn(
            ProviderProfileConfig,
            Option<PathBuf>,
            Option<ProxyUrl>,
        ) -> Pin<Box<dyn Future<Output = Result<Arc<B>, AcpError>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
struct CachedAgyInstance<B> {
    launch_revision: String,
    backend: Arc<B>,
}

/// Pool of live `agy acp` backends keyed by provider instance ID and launch revision.
pub struct AgyBackendPool<B: AcpBackend> {
    default_backend: Arc<B>,
    factory: Option<AgyBackendFactory<B>>,
    instances: Mutex<HashMap<String, CachedAgyInstance<B>>>,
}

impl<B: AcpBackend> std::fmt::Debug for AgyBackendPool<B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = lock_instances(&self.instances).len();
        f.debug_struct("AgyBackendPool")
            .field("has_factory", &self.factory.is_some())
            .field("cached_instances", &count)
            .finish_non_exhaustive()
    }
}

fn lock_instances<B>(
    mutex: &Mutex<HashMap<String, CachedAgyInstance<B>>>,
) -> MutexGuard<'_, HashMap<String, CachedAgyInstance<B>>> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl<B: AcpBackend> AgyBackendPool<B> {
    /// Creates a pool that always returns `default_backend` (used in tests and single-instance mode).
    #[must_use]
    pub fn single(default_backend: Arc<B>) -> Self {
        Self {
            default_backend,
            factory: None,
            instances: Mutex::new(HashMap::new()),
        }
    }

    /// Creates a pool that spawns per-instance backends on demand using `factory`.
    #[must_use]
    pub fn with_factory(default_backend: Arc<B>, factory: AgyBackendFactory<B>) -> Self {
        Self {
            default_backend,
            factory: Some(factory),
            instances: Mutex::new(HashMap::new()),
        }
    }

    #[must_use]
    pub fn default_backend(&self) -> &Arc<B> {
        &self.default_backend
    }

    /// Returns the cached backend for `provider_id`, or `default_backend` for the built-in
    /// `agy` provider if not overridden.
    #[must_use]
    pub fn cached_backend(&self, provider_id: &str) -> Option<Arc<B>> {
        if let Some(entry) = lock_instances(&self.instances).get(provider_id) {
            return Some(Arc::clone(&entry.backend));
        }
        if provider_id == ProviderId::AGY {
            return Some(Arc::clone(&self.default_backend));
        }
        None
    }

    /// Resolves the backend for `profile`, spawning a new one via `factory` when needed or
    /// when `launch_revision` changed.
    pub async fn resolve(
        &self,
        profile: &ProviderProfileConfig,
        data_dir: Option<&Path>,
        proxy: Option<&ProxyUrl>,
    ) -> Result<Arc<B>, AcpError> {
        if profile.is_builtin_default()
            && data_dir.is_none()
            && profile.command.is_none()
            && profile.command_args.is_empty()
        {
            return Ok(Arc::clone(&self.default_backend));
        }
        let Some(factory) = self.factory.as_ref() else {
            return Ok(Arc::clone(&self.default_backend));
        };
        let rev = launch_revision(profile, proxy);
        let key = profile.id.as_str();
        if let Some(entry) = lock_instances(&self.instances).get(key)
            && entry.launch_revision == rev
        {
            return Ok(Arc::clone(&entry.backend));
        }

        let spawned = factory(
            profile.clone(),
            data_dir.map(Path::to_path_buf),
            proxy.cloned(),
        )
        .await?;

        let winner = {
            let mut guard = lock_instances(&self.instances);
            if let Some(existing) = guard.get(key)
                && existing.launch_revision == rev
            {
                Some(Arc::clone(&existing.backend))
            } else {
                guard.insert(
                    key.to_owned(),
                    CachedAgyInstance {
                        launch_revision: rev,
                        backend: Arc::clone(&spawned),
                    },
                );
                None
            }
        };
        if let Some(existing) = winner {
            tokio::spawn(async move {
                spawned.shutdown().await;
            });
            return Ok(existing);
        }
        Ok(spawned)
    }

    /// Removes and returns the cached backend for `provider_id`, if any.
    pub fn evict(&self, provider_id: &str) -> Option<Arc<B>> {
        lock_instances(&self.instances)
            .remove(provider_id)
            .map(|entry| entry.backend)
    }

    /// Drains and returns all cached custom instance backends for graceful shutdown.
    pub fn drain_all(&self) -> Vec<Arc<B>> {
        lock_instances(&self.instances)
            .drain()
            .map(|(_, entry)| entry.backend)
            .collect()
    }

    /// Retains only cached instances present in `live_revisions` with a matching revision,
    /// returning the removed `(provider_id, backend)` pairs.
    pub fn retain_matching(
        &self,
        live_revisions: &HashMap<String, String>,
    ) -> Vec<(String, Arc<B>)> {
        let mut guard = lock_instances(&self.instances);
        let stale_keys: Vec<String> = guard
            .iter()
            .filter_map(|(id, entry)| {
                let keep = live_revisions
                    .get(id)
                    .is_some_and(|rev| rev == &entry.launch_revision);
                (!keep).then(|| id.clone())
            })
            .collect();
        let mut removed = Vec::with_capacity(stale_keys.len());
        for id in stale_keys {
            if let Some(entry) = guard.remove(&id) {
                removed.push((id, entry.backend));
            }
        }
        removed
    }
}

/// Ensures `dir` exists (and sets `0700` permissions on Unix).
pub fn ensure_instance_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Builds `agy acp` extra CLI arguments, prepending `--gemini-dir <dir>` when `data_dir` is set
/// and not already present in `profile.command_args`.
#[must_use]
pub fn build_agy_extra_args(
    profile: &ProviderProfileConfig,
    data_dir: Option<&Path>,
) -> Vec<String> {
    let mut args = profile.command_args.clone();
    let has_gemini_dir = args.iter().any(|arg| {
        arg == "--gemini-dir"
            || arg == "--gemini_dir"
            || arg.starts_with("--gemini-dir=")
            || arg.starts_with("--gemini_dir=")
    });
    if let Some(dir) = data_dir
        && !has_gemini_dir
    {
        let mut prefixed = Vec::with_capacity(args.len() + 2);
        prefixed.push("--gemini-dir".to_owned());
        prefixed.push(dir.to_string_lossy().into_owned());
        prefixed.extend(args);
        args = prefixed;
    }
    args
}
