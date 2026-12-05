//! Typed failures of registry lookups, request routing and state persistence.

use std::path::PathBuf;

use thiserror::Error;

use crate::persist::PersistError;

/// Errors callers branch on: unknown or disabled providers, malformed routes, missing
/// continuation history, unreadable state files, and failed writes.
#[derive(Debug, Error)]
pub enum ProviderRegistryError {
    #[error("provider instance ID limit reached")]
    InstanceLimit,
    #[error("unknown provider `{provider_id}`")]
    UnknownProvider { provider_id: String },

    #[error(
        "invalid provider route `{spec}`; expected `<provider>`, `route:<id>`, `<provider>@<mode>`, `route:<id>@<mode>`, or `@<mode>`"
    )]
    InvalidRouteSpec { spec: String },

    #[error("unknown route `{route_id}`")]
    UnknownRoute { route_id: String },

    #[error("route `{route_id}` is disabled")]
    RouteDisabled { route_id: String },

    #[error("no eligible member available in route `{route_id}`")]
    NoEligibleRouteMember { route_id: String },

    #[error("route `{route_id}` does not allow fallback on {reason}")]
    FallbackNotAllowed {
        route_id: String,
        reason: liftgate_types::route::FallbackCondition,
    },

    #[error("invalid route configuration: {detail}")]
    InvalidRouteConfig { detail: String },

    #[error("provider `{provider_id}` is disabled")]
    ProviderDisabled { provider_id: String },

    #[error("provider `{provider_id}` is the active default and cannot be disabled")]
    ActiveProviderCannotBeDisabled { provider_id: String },

    #[error("previous response `{response_id}` was not found")]
    PreviousResponseNotFound { response_id: String },

    /// A state file exists but cannot be parsed; it is never overwritten with defaults.
    #[error("`{}` is not valid provider state; fix or remove it", path.display())]
    CorruptStateFile {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },

    #[error("failed to read `{}`", path.display())]
    ReadStateFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(transparent)]
    Persist(#[from] PersistError),
}
