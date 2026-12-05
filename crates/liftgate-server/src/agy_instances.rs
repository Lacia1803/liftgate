//! Re-exports the [`liftgate_agy_instances`] backend coordinator specialized for
//! [`crate::error::AcpError`].

pub use liftgate_agy_instances::{AgyBackendResolveError, ManagedAgyBackend};

pub use liftgate_provider_instances::{build_agy_extra_args, ensure_instance_dir};

/// Async factory spawning or connecting a dedicated `agy acp` backend for a custom instance.
pub type AgyBackendFactory<B> =
    liftgate_agy_instances::AgyBackendFactory<B, crate::error::AcpError>;

/// Pool of live `agy acp` backends keyed by provider instance ID and launch revision.
pub type AgyBackendPool<B> = liftgate_agy_instances::AgyBackendPool<B, crate::error::AcpError>;
