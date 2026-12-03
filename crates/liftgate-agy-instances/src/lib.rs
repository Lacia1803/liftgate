//! Per-instance `agy acp` backend coordinator and isolated state directory helpers.
//!
//! Owns factory dispatch, revisioned backend caching, cancel-safe pending-spawn invalidation
//! fencing, and graceful shutdown handoff so `liftgate-server` does not absorb another coordinator
//! into its compilation unit.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};

use liftgate_provider_registry::launch_revision;
use liftgate_types::config::ProxyUrl;
use liftgate_types::provider::{ProviderId, ProviderProfileConfig};
use thiserror::Error;

/// Minimal lifecycle contract for an `agy acp` backend managed by [`AgyBackendPool`].
pub trait ManagedAgyBackend: Send + Sync + 'static {
    /// Gracefully shuts down any background tasks and child subprocesses owned by this backend.
    fn shutdown(&self) -> impl Future<Output = ()> + Send {
        async {}
    }
}

impl<T: ManagedAgyBackend> ManagedAgyBackend for Arc<T> {
    fn shutdown(&self) -> impl Future<Output = ()> + Send {
        T::shutdown(self)
    }
}

impl<T: ManagedAgyBackend> ManagedAgyBackend for Option<T> {
    fn shutdown(&self) -> impl Future<Output = ()> + Send {
        let fut = self.as_ref().map(T::shutdown);
        async move {
            if let Some(f) = fut {
                f.await;
            }
        }
    }
}

/// Async factory spawning or connecting a dedicated `agy acp` backend for a custom instance.
pub type AgyBackendFactory<B, E> = Arc<
    dyn Fn(
            ProviderProfileConfig,
            Option<PathBuf>,
            Option<ProxyUrl>,
        ) -> Pin<Box<dyn Future<Output = Result<Arc<B>, E>> + Send>>
        + Send
        + Sync,
>;

/// Failure returned by [`AgyBackendPool::resolve`].
#[derive(Debug, Error)]
pub enum AgyBackendResolveError<E> {
    /// The backend factory failed to spawn or initialize the instance.
    #[error(transparent)]
    Factory(E),
    /// The provider profile was edited, removed, or drained while its backend was starting.
    #[error("agy instance `{provider_id}` was invalidated while starting")]
    Invalidated { provider_id: String },
}

#[derive(Clone)]
struct CachedAgyInstance<B> {
    launch_revision: String,
    backend: Arc<B>,
}

struct PendingSpawn {
    token: u64,
    provider_id: String,
    launch_revision: String,
    invalidated: bool,
}

struct AgyBackendPoolInner<B> {
    instances: HashMap<String, CachedAgyInstance<B>>,
    pending: Vec<PendingSpawn>,
    next_spawn_token: u64,
}

impl<B> AgyBackendPoolInner<B> {
    fn new() -> Self {
        Self {
            instances: HashMap::new(),
            pending: Vec::new(),
            next_spawn_token: 1,
        }
    }

    fn take_pending(&mut self, token: u64) -> Option<PendingSpawn> {
        let pos = self.pending.iter().position(|p| p.token == token)?;
        Some(self.pending.swap_remove(pos))
    }
}

/// Cancel-safe RAII guard ensuring an abandoned `resolve` future removes its pending spawn record.
struct PendingSpawnGuard<'a, B> {
    inner: &'a Mutex<AgyBackendPoolInner<B>>,
    token: u64,
    armed: bool,
}

impl<'a, B> PendingSpawnGuard<'a, B> {
    fn new(inner: &'a Mutex<AgyBackendPoolInner<B>>, token: u64) -> Self {
        Self {
            inner,
            token,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl<B> Drop for PendingSpawnGuard<'_, B> {
    fn drop(&mut self) {
        if self.armed {
            let mut guard = lock_inner(self.inner);
            let _ = guard.take_pending(self.token);
        }
    }
}

/// Pool of live `agy acp` backends keyed by provider instance ID and launch revision.
pub struct AgyBackendPool<B: ManagedAgyBackend, E> {
    default_backend: Arc<B>,
    factory: Option<AgyBackendFactory<B, E>>,
    inner: Mutex<AgyBackendPoolInner<B>>,
}

impl<B: ManagedAgyBackend, E> std::fmt::Debug for AgyBackendPool<B, E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (cached, pending) = {
            let guard = lock_inner(&self.inner);
            (guard.instances.len(), guard.pending.len())
        };
        f.debug_struct("AgyBackendPool")
            .field("has_factory", &self.factory.is_some())
            .field("cached_instances", &cached)
            .field("pending_spawns", &pending)
            .finish_non_exhaustive()
    }
}

fn lock_inner<B>(mutex: &Mutex<AgyBackendPoolInner<B>>) -> MutexGuard<'_, AgyBackendPoolInner<B>> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl<B: ManagedAgyBackend, E> AgyBackendPool<B, E> {
    /// Creates a pool that always returns `default_backend` (used in tests and single-instance mode).
    #[must_use]
    pub fn single(default_backend: Arc<B>) -> Self {
        Self {
            default_backend,
            factory: None,
            inner: Mutex::new(AgyBackendPoolInner::new()),
        }
    }

    /// Creates a pool that spawns per-instance backends on demand using `factory`.
    #[must_use]
    pub fn with_factory(default_backend: Arc<B>, factory: AgyBackendFactory<B, E>) -> Self {
        Self {
            default_backend,
            factory: Some(factory),
            inner: Mutex::new(AgyBackendPoolInner::new()),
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
        if let Some(entry) = lock_inner(&self.inner).instances.get(provider_id) {
            return Some(Arc::clone(&entry.backend));
        }
        if provider_id == ProviderId::AGY {
            return Some(Arc::clone(&self.default_backend));
        }
        None
    }

    /// Resolves the backend for `profile`, spawning a new one via `factory` when needed or
    /// when `launch_revision` changed.
    ///
    /// Pending spawns are fenced against concurrent [`Self::evict`], [`Self::retain_matching`],
    /// [`Self::drain_all`], and newer revision installs so a stale spawn can never overwrite a
    /// newer backend or resurrect a removed provider.
    pub async fn resolve(
        &self,
        profile: &ProviderProfileConfig,
        data_dir: Option<&Path>,
        proxy: Option<&ProxyUrl>,
    ) -> Result<Arc<B>, AgyBackendResolveError<E>> {
        if profile.is_builtin_default()
            && data_dir.is_none()
            && profile.command.is_none()
            && profile.command_args.is_empty()
            && profile.proxy.is_none()
            && !profile.force_direct_proxy
        {
            return Ok(Arc::clone(&self.default_backend));
        }
        let Some(factory) = self.factory.as_ref() else {
            return Ok(Arc::clone(&self.default_backend));
        };
        let rev = launch_revision(profile, proxy);
        let key = profile.id.as_str();

        let token = {
            let mut guard = lock_inner(&self.inner);
            if let Some(entry) = guard.instances.get(key)
                && entry.launch_revision == rev
            {
                return Ok(Arc::clone(&entry.backend));
            }
            let token = guard.next_spawn_token;
            guard.next_spawn_token = guard.next_spawn_token.wrapping_add(1);
            guard.pending.push(PendingSpawn {
                token,
                provider_id: key.to_owned(),
                launch_revision: rev.clone(),
                invalidated: false,
            });
            token
        };

        let mut pending_guard = PendingSpawnGuard::new(&self.inner, token);
        let spawned = factory(
            profile.clone(),
            data_dir.map(Path::to_path_buf),
            proxy.cloned(),
        )
        .await
        .map_err(AgyBackendResolveError::Factory)?;

        enum CommitOutcome<B> {
            Installed { replaced: Option<Arc<B>> },
            SameRevisionWinner { existing: Arc<B> },
            Invalidated,
        }

        let outcome = {
            let mut guard = lock_inner(&self.inner);
            pending_guard.disarm();
            let was_invalidated = guard
                .take_pending(token)
                .is_none_or(|pending| pending.invalidated);
            if was_invalidated {
                CommitOutcome::Invalidated
            } else if let Some(existing) = guard.instances.get(key)
                && existing.launch_revision == rev
            {
                CommitOutcome::SameRevisionWinner {
                    existing: Arc::clone(&existing.backend),
                }
            } else {
                // Fence any other still-running spawns for older/different revisions of this provider.
                for pending in &mut guard.pending {
                    if pending.provider_id == key && pending.launch_revision != rev {
                        pending.invalidated = true;
                    }
                }
                let old = guard.instances.insert(
                    key.to_owned(),
                    CachedAgyInstance {
                        launch_revision: rev,
                        backend: Arc::clone(&spawned),
                    },
                );
                CommitOutcome::Installed {
                    replaced: old.map(|entry| entry.backend),
                }
            }
        };

        match outcome {
            CommitOutcome::Installed { replaced } => {
                if let Some(old_backend) = replaced {
                    tokio::spawn(async move {
                        old_backend.shutdown().await;
                    });
                }
                Ok(spawned)
            }
            CommitOutcome::SameRevisionWinner { existing } => {
                tokio::spawn(async move {
                    spawned.shutdown().await;
                });
                Ok(existing)
            }
            CommitOutcome::Invalidated => {
                tokio::spawn(async move {
                    spawned.shutdown().await;
                });
                Err(AgyBackendResolveError::Invalidated {
                    provider_id: key.to_owned(),
                })
            }
        }
    }

    /// Evicts the cached backend for `provider_id`, invalidating any in-flight spawns for it,
    /// and returns the cached backend (if any) so the caller can evict its sessions and shut it down.
    pub fn evict(&self, provider_id: &str) -> Option<Arc<B>> {
        let mut guard = lock_inner(&self.inner);
        for pending in &mut guard.pending {
            if pending.provider_id == provider_id {
                pending.invalidated = true;
            }
        }
        guard.instances.remove(provider_id).map(|e| e.backend)
    }

    /// Removes any cached backend whose `(id, launch_revision)` is absent from `live_revisions`,
    /// invalidates any pending spawns whose revision no longer matches, and returns evicted backends.
    pub fn retain_matching(
        &self,
        live_revisions: &HashMap<String, String>,
    ) -> Vec<(String, Arc<B>)> {
        let mut guard = lock_inner(&self.inner);
        for pending in &mut guard.pending {
            if live_revisions.get(&pending.provider_id) != Some(&pending.launch_revision) {
                pending.invalidated = true;
            }
        }
        let stale_keys: Vec<String> = guard
            .instances
            .iter()
            .filter(|(id, entry)| live_revisions.get(id.as_str()) != Some(&entry.launch_revision))
            .map(|(id, _)| id.clone())
            .collect();
        let mut evicted = Vec::with_capacity(stale_keys.len());
        for key in stale_keys {
            if let Some(entry) = guard.instances.remove(&key) {
                evicted.push((key, entry.backend));
            }
        }
        evicted
    }

    /// Drains all cached custom-instance backends and invalidates all in-flight spawns (used on daemon shutdown).
    pub fn drain_all(&self) -> Vec<Arc<B>> {
        let mut guard = lock_inner(&self.inner);
        for pending in &mut guard.pending {
            pending.invalidated = true;
        }
        guard
            .instances
            .drain()
            .map(|(_, entry)| entry.backend)
            .collect()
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use liftgate_types::provider::{ProviderDriverKind, ProviderId, ProviderProfileConfig};
    use tokio::sync::Notify;

    use super::*;

    #[derive(Debug)]
    struct ShutdownTrackingBackend {
        tag: &'static str,
        shutdown_count: Arc<AtomicUsize>,
        shutdown_notify: Arc<Notify>,
    }

    impl ShutdownTrackingBackend {
        fn new(tag: &'static str) -> (Arc<Self>, Arc<AtomicUsize>, Arc<Notify>) {
            let shutdown_count = Arc::new(AtomicUsize::new(0));
            let shutdown_notify = Arc::new(Notify::new());
            let backend = Arc::new(Self {
                tag,
                shutdown_count: Arc::clone(&shutdown_count),
                shutdown_notify: Arc::clone(&shutdown_notify),
            });
            (backend, shutdown_count, shutdown_notify)
        }
    }

    impl ManagedAgyBackend for ShutdownTrackingBackend {
        async fn shutdown(&self) {
            self.shutdown_count.fetch_add(1, Ordering::SeqCst);
            self.shutdown_notify.notify_waiters();
        }
    }

    async fn wait_for_shutdown(counter: &AtomicUsize, notify: &Notify) {
        if counter.load(Ordering::SeqCst) == 0 {
            tokio::time::timeout(Duration::from_secs(2), notify.notified())
                .await
                .expect("expected backend shutdown to be invoked");
        }
    }

    #[tokio::test]
    async fn builtin_proxy_overrides_use_a_worker_with_the_requested_route() {
        let (default, _, _) = ShutdownTrackingBackend::new("default");
        let pool = AgyBackendPool::with_factory(
            default,
            Arc::new(|_, _, proxy| {
                let tag = if proxy.is_some() { "proxied" } else { "direct" };
                Box::pin(async move { Ok::<_, String>(ShutdownTrackingBackend::new(tag).0) })
            }),
        );
        let mut profile =
            ProviderProfileConfig::builtin(ProviderId::agy(), ProviderDriverKind::AgyAcp);
        let inherited = ProxyUrl::try_new("http://127.0.0.1:3128").unwrap();
        assert_eq!(
            pool.resolve(&profile, None, Some(&inherited))
                .await
                .unwrap()
                .tag,
            "default"
        );
        profile.proxy = Some(inherited);
        assert_eq!(
            pool.resolve(&profile, None, profile.proxy.as_ref())
                .await
                .unwrap()
                .tag,
            "proxied"
        );
        profile.proxy = None;
        profile.force_direct_proxy = true;
        assert_eq!(
            pool.resolve(&profile, None, None).await.unwrap().tag,
            "direct"
        );
    }

    #[tokio::test]
    async fn resolve_shuts_down_replaced_backend_when_launch_revision_changes() {
        let (default_backend, _, _) = ShutdownTrackingBackend::new("default");
        let (first_backend, first_shutdowns, first_notify) = ShutdownTrackingBackend::new("first");
        let (second_backend, second_shutdowns, _) = ShutdownTrackingBackend::new("second");

        let spawned = Arc::new(Mutex::new(vec![
            Arc::clone(&second_backend),
            Arc::clone(&first_backend),
        ]));
        let spawned_cb = Arc::clone(&spawned);
        let factory: AgyBackendFactory<ShutdownTrackingBackend, String> =
            Arc::new(move |_profile, _data_dir, _proxy| {
                let next = spawned_cb
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pop()
                    .expect("expected mock backend");
                Box::pin(async move { Ok(next) })
            });

        let pool = AgyBackendPool::with_factory(default_backend, factory);
        let mut profile = ProviderProfileConfig::builtin(
            ProviderId::try_new("agy-work").unwrap(),
            ProviderDriverKind::AgyAcp,
        );
        profile.data_dir = Some(PathBuf::from("/tmp/agy-work-rev-test"));

        let b1 = pool
            .resolve(&profile, profile.data_dir.as_deref(), None)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&b1, &first_backend));
        assert_eq!(first_shutdowns.load(Ordering::SeqCst), 0);

        // Changing command_args alters launch_revision -> resolve replaces and shuts down b1.
        profile.command_args.push("--extra-flag".to_owned());
        let b2 = pool
            .resolve(&profile, profile.data_dir.as_deref(), None)
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&b2, &second_backend));

        wait_for_shutdown(&first_shutdowns, &first_notify).await;
        assert_eq!(first_shutdowns.load(Ordering::SeqCst), 1);
        assert_eq!(second_shutdowns.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn pending_spawn_invalidated_by_evict_is_discarded_and_not_cached() {
        let (default_backend, _, _) = ShutdownTrackingBackend::new("default");
        let (stale_backend, stale_shutdowns, stale_notify) = ShutdownTrackingBackend::new("stale");

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let started_cb = Arc::clone(&started);
        let release_cb = Arc::clone(&release);
        let stale_cb = Arc::clone(&stale_backend);

        let factory: AgyBackendFactory<ShutdownTrackingBackend, String> =
            Arc::new(move |_profile, _data_dir, _proxy| {
                let started = Arc::clone(&started_cb);
                let release = Arc::clone(&release_cb);
                let backend = Arc::clone(&stale_cb);
                Box::pin(async move {
                    started.notify_one();
                    release.notified().await;
                    Ok(backend)
                })
            });

        let pool = Arc::new(AgyBackendPool::with_factory(default_backend, factory));
        let mut profile = ProviderProfileConfig::builtin(
            ProviderId::try_new("agy-work").unwrap(),
            ProviderDriverKind::AgyAcp,
        );
        profile.data_dir = Some(PathBuf::from("/tmp/agy-work-evict-fence"));

        let pool_task = Arc::clone(&pool);
        let profile_task = profile.clone();
        let resolve_handle = tokio::spawn(async move {
            pool_task
                .resolve(&profile_task, profile_task.data_dir.as_deref(), None)
                .await
        });

        started.notified().await;
        // Provider is removed/evicted while its first spawn is still in flight.
        assert!(pool.evict("agy-work").is_none());
        release.notify_one();

        let err = resolve_handle
            .await
            .unwrap()
            .expect_err("evicted pending spawn must not succeed");
        assert!(matches!(
            err,
            AgyBackendResolveError::Invalidated { ref provider_id } if provider_id == "agy-work"
        ));
        assert!(pool.cached_backend("agy-work").is_none());

        wait_for_shutdown(&stale_shutdowns, &stale_notify).await;
        assert_eq!(stale_shutdowns.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn pending_spawn_invalidated_by_retain_matching_cannot_overwrite_newer_revision() {
        let (default_backend, _, _) = ShutdownTrackingBackend::new("default");
        let (old_backend, old_shutdowns, old_notify) = ShutdownTrackingBackend::new("rev1");
        let (new_backend, new_shutdowns, _) = ShutdownTrackingBackend::new("rev2");

        let rev1_started = Arc::new(Notify::new());
        let rev1_release = Arc::new(Notify::new());
        let rev1_started_cb = Arc::clone(&rev1_started);
        let rev1_release_cb = Arc::clone(&rev1_release);
        let old_cb = Arc::clone(&old_backend);
        let new_cb = Arc::clone(&new_backend);

        let factory: AgyBackendFactory<ShutdownTrackingBackend, String> =
            Arc::new(move |profile, _data_dir, _proxy| {
                let is_rev2 = profile.command_args.iter().any(|a| a == "--rev2");
                let rev1_started = Arc::clone(&rev1_started_cb);
                let rev1_release = Arc::clone(&rev1_release_cb);
                let old_b = Arc::clone(&old_cb);
                let new_b = Arc::clone(&new_cb);
                Box::pin(async move {
                    if is_rev2 {
                        Ok(new_b)
                    } else {
                        rev1_started.notify_one();
                        rev1_release.notified().await;
                        Ok(old_b)
                    }
                })
            });

        let pool = Arc::new(AgyBackendPool::with_factory(default_backend, factory));
        let mut rev1_profile = ProviderProfileConfig::builtin(
            ProviderId::try_new("agy-work").unwrap(),
            ProviderDriverKind::AgyAcp,
        );
        rev1_profile.data_dir = Some(PathBuf::from("/tmp/agy-work-fence"));

        let mut rev2_profile = rev1_profile.clone();
        rev2_profile.command_args.push("--rev2".to_owned());

        let pool_rev1 = Arc::clone(&pool);
        let p1 = rev1_profile.clone();
        let rev1_handle =
            tokio::spawn(async move { pool_rev1.resolve(&p1, p1.data_dir.as_deref(), None).await });

        rev1_started.notified().await;

        // Provider is updated to rev2 while rev1 spawn is still in flight.
        let mut live_revs = HashMap::new();
        live_revs.insert("agy-work".to_owned(), launch_revision(&rev2_profile, None));
        assert!(pool.retain_matching(&live_revs).is_empty());

        // rev2 resolves and installs first.
        let installed = pool
            .resolve(&rev2_profile, rev2_profile.data_dir.as_deref(), None)
            .await
            .unwrap();
        assert_eq!(installed.tag, "rev2");

        // Now rev1 finishes late: it must be discarded and shut down, leaving rev2 cached.
        rev1_release.notify_one();
        let err = rev1_handle
            .await
            .unwrap()
            .expect_err("stale rev1 spawn must be rejected");
        assert!(matches!(err, AgyBackendResolveError::Invalidated { .. }));

        let cached = pool.cached_backend("agy-work").unwrap();
        assert_eq!(cached.tag, "rev2");
        assert!(Arc::ptr_eq(&cached, &new_backend));

        wait_for_shutdown(&old_shutdowns, &old_notify).await;
        assert_eq!(old_shutdowns.load(Ordering::SeqCst), 1);
        assert_eq!(new_shutdowns.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn pending_spawn_invalidated_by_drain_all_is_discarded_and_shut_down() {
        let (default_backend, _, _) = ShutdownTrackingBackend::new("default");
        let (backend, shutdowns, notify) = ShutdownTrackingBackend::new("draining");

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let started_cb = Arc::clone(&started);
        let release_cb = Arc::clone(&release);
        let backend_cb = Arc::clone(&backend);

        let factory: AgyBackendFactory<ShutdownTrackingBackend, String> =
            Arc::new(move |_profile, _data_dir, _proxy| {
                let started = Arc::clone(&started_cb);
                let release = Arc::clone(&release_cb);
                let b = Arc::clone(&backend_cb);
                Box::pin(async move {
                    started.notify_one();
                    release.notified().await;
                    Ok(b)
                })
            });

        let pool = Arc::new(AgyBackendPool::with_factory(default_backend, factory));
        let mut profile = ProviderProfileConfig::builtin(
            ProviderId::try_new("agy-work").unwrap(),
            ProviderDriverKind::AgyAcp,
        );
        profile.data_dir = Some(PathBuf::from("/tmp/agy-work-drain"));

        let pool_task = Arc::clone(&pool);
        let profile_task = profile.clone();
        let handle = tokio::spawn(async move {
            pool_task
                .resolve(&profile_task, profile_task.data_dir.as_deref(), None)
                .await
        });

        started.notified().await;
        assert!(pool.drain_all().is_empty());
        release.notify_one();

        assert!(matches!(
            handle.await.unwrap(),
            Err(AgyBackendResolveError::Invalidated { .. })
        ));
        assert!(pool.cached_backend("agy-work").is_none());

        wait_for_shutdown(&shutdowns, &notify).await;
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn build_agy_extra_args_preserves_explicit_hyphen_and_underscore_gemini_dir_flags() {
        let base_dir = Path::new("/tmp/isolated");
        let mut profile = ProviderProfileConfig::builtin(
            ProviderId::try_new("agy-2").unwrap(),
            ProviderDriverKind::AgyAcp,
        );

        assert_eq!(
            build_agy_extra_args(&profile, Some(base_dir)),
            vec!["--gemini-dir".to_owned(), "/tmp/isolated".to_owned()]
        );

        for explicit in [
            vec!["--gemini-dir".to_owned(), "/custom".to_owned()],
            vec!["--gemini_dir".to_owned(), "/custom".to_owned()],
            vec!["--gemini-dir=/custom".to_owned()],
            vec!["--gemini_dir=/custom".to_owned()],
        ] {
            profile.command_args = explicit.clone();
            assert_eq!(build_agy_extra_args(&profile, Some(base_dir)), explicit);
        }
    }
}
