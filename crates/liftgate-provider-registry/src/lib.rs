//! Multi-provider control-plane state for Liftgate.
//!
//! This crate owns everything about *which* upstream serves a request and the state that has to
//! survive between stateless HTTP turns, with no async runtime, HTTP or process dependencies:
//!
//! - [`ProviderRegistry`]: `providers.json` (profiles, active provider, optimization policy) and
//!   the owner-only (`0600`) `credentials.json` vault, persisted atomically.
//! - Request routing ([`RouteHints`] → [`ResolvedProvider`]): explicit `/p/<spec>` or header
//!   overrides first, then the provider a caller session was pinned to, then the active provider.
//! - [`affinity`]: the bounded, TTL-expiring session → provider pin store (`session-affinity.json`).
//! - [`continuation`]: `previous_response_id` history (`continuations.json`) plus Gemini thought
//!   signatures and Anthropic signed-thinking blocks that native tool continuations must replay.
//!
//! The gateway (`liftgate-server`) wraps the registry with its runtime-only resources (stateful
//! session pool, live probes) and the CLI (`lg provider`) edits it directly.

pub mod affinity;
pub mod continuation;
pub mod conversation;
pub mod error;
pub mod persist;
pub mod registry;

pub use affinity::{SESSION_AFFINITY_TTL_SECS, push_affinity_key};
pub use continuation::{
    StoredResponseContinuation, is_self_contained_continuation, lookup_by_call_id_or_stem,
    normalize_tool_call_stem,
};
pub use conversation::ConversationTurn;
pub use error::ProviderRegistryError;
pub use liftgate_route_orchestrator::{
    RouteOrchestrator, RouteOrchestratorError, SelectedRouteMember,
};
pub use persist::PersistError;
pub use registry::{
    ProviderRegistry, ProviderSnapshot, ResolvedProvider, RouteHints, launch_revision,
    provider_instance_dir, resolve_api_key, resolve_data_dir_against, which_in_path,
};

/// File names inside the Liftgate state directory (`~/.liftgate`).
pub mod files {
    /// Provider profiles, active provider and global optimization policy.
    pub const PROVIDERS: &str = "providers.json";
    /// Owner-only (`0600`) API secrets keyed by provider id.
    pub const CREDENTIALS: &str = "credentials.json";
    /// Bounded `previous_response_id` continuation history for native providers.
    pub const CONTINUATIONS: &str = "continuations.json";
    /// Caller session → provider pins.
    pub const SESSION_AFFINITY: &str = "session-affinity.json";
    /// Model orchestration routes (`route:<id>`).
    pub const ROUTES: &str = "routes.json";
}
