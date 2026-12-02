use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use bytes::Bytes;
use liftgate_types::{
    acp::{
        ACP_PROTOCOL_VERSION, AcpPromptBlock, AntigravityNewMeta, AvailableModel,
        ClientCapabilities, ClientInfo, FsCapabilities, IncomingRpcFrame, InitializeParams,
        InitializeResult, JsonRpcErrorPayload, JsonRpcNotification, JsonRpcRequest,
        JsonRpcResponseOut, McpServerConfig, PermissionOutcome, PromptTurnResult,
        RequestPermissionParams, RequestPermissionResult, SessionCancelParams, SessionCloseParams,
        SessionNewMeta, SessionNewParams, SessionNewResult, SessionPromptParams,
        SessionSetModeParams, SessionSetModelParams, SessionUpdateNotification,
        SessionUpdatePayload, SystemPromptAppendMeta,
    },
    config::{AcpModeId, GatewayLimits, ModelId, ProxyUrl, SessionId},
    telemetry::{AcpProcessTelemetry, StderrLogEntry},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
};
use tokio_stream::StreamExt;
use tokio_util::{
    codec::{FramedRead, LinesCodec},
    sync::{CancellationToken, DropGuard},
};

use crate::{
    error::AcpError,
    job::{ProcessGroupGuard, configure_command_group},
    platform::configure_acp_child_env,
    session_pool::SessionPool,
    telemetry::unix_timestamp_ms,
};

const MAX_STDERR_LINES: usize = 100;

/// How a backend launches `agy`, so `agy /usage` quota reads run the same program behind the
/// same proxy as its turns.
#[derive(Clone, Debug)]
pub struct AgyLaunch {
    pub binary: PathBuf,
    pub proxy: Option<ProxyUrl>,
}

/// Static-dispatch trait abstracting ACP agent operations so HTTP handlers & session pooling
/// run with zero `dyn` overhead and deterministic mockability in tests.
pub trait AcpBackend: Send + Sync + 'static {
    fn available_models(&self) -> Vec<AvailableModel>;

    /// How this backend starts `agy acp`, reused for `agy /usage` quota reads.
    fn agy_launch(&self) -> Option<AgyLaunch> {
        None
    }

    /// Returns cached models or triggers a one-shot warm-up probe when empty (e.g. right after sign-in).
    fn refresh_models_if_empty(&self) -> impl Future<Output = Vec<AvailableModel>> + Send {
        let current = self.available_models();
        async move { current }
    }

    fn create_session(
        &self,
        system_append: &str,
    ) -> impl Future<Output = Result<SessionNewResult, AcpError>> + Send;

    /// Creates a new isolated ACP session wired to optional loopback MCP servers (`mcpServers`).
    fn create_session_with_mcp(
        &self,
        system_append: &str,
        mcp_servers: &[McpServerConfig],
    ) -> impl Future<Output = Result<SessionNewResult, AcpError>> + Send {
        let _ = mcp_servers;
        self.create_session(system_append)
    }

    fn set_session_model(
        &self,
        session_id: &SessionId,
        model_id: &ModelId,
    ) -> impl Future<Output = Result<(), AcpError>> + Send;

    fn set_session_mode(
        &self,
        session_id: &SessionId,
        mode_id: &AcpModeId,
    ) -> impl Future<Output = Result<(), AcpError>> + Send;

    fn start_prompt(
        &self,
        session_id: &SessionId,
        prompt: &[AcpPromptBlock],
        updates_tx: mpsc::Sender<SessionUpdatePayload>,
    ) -> impl Future<Output = Result<PromptTurnResult, AcpError>> + Send;

    /// Cancels only the currently running `session/prompt` turn on `session_id` without closing
    /// the session, used to immediately halt runaway post-tool hallucinations.
    fn cancel_prompt_nonblocking(&self, _session_id: &SessionId) {}

    /// Sends a non-destructive `session/cancel` (`CancelOnly`, without `session/close`) and
    /// returns `true` when the backend supports draining the cancelled `session/prompt` turn
    /// and returning the live warm session back to `SessionPool`.
    fn cancel_prompt_for_reuse(&self, _session_id: &SessionId) -> bool {
        false
    }

    /// Non-blocking synchronous cancellation & session teardown safe to call from `Drop`.
    fn abort_session_nonblocking(&self, session_id: &SessionId);

    fn close_session(
        &self,
        session_id: &SessionId,
    ) -> impl Future<Output = Result<(), AcpError>> + Send;

    /// Gracefully shuts down any background tasks and child subprocesses owned by this backend.
    fn shutdown(&self) -> impl Future<Output = ()> + Send {
        async {}
    }

    /// Returns recent `agy acp` stderr lines emitted at or after `since_unix_ms`.
    fn recent_stderr_since(&self, _since_unix_ms: u64) -> Vec<String> {
        Vec::new()
    }

    /// Snapshot of ACP master process health and JSON-RPC statistics for the companion UI.
    fn process_telemetry(&self, default_model: &str, acp_mode: &str) -> AcpProcessTelemetry {
        AcpProcessTelemetry {
            connected: true,
            pid: None,
            binary_path: "mock-acp".to_owned(),
            session_cwd: String::new(),
            os: Cow::Borrowed(std::env::consts::OS),
            arch: Cow::Borrowed(std::env::consts::ARCH),
            supervision_strategy: Cow::Borrowed(supervision_strategy_name()),
            protocol_version: ACP_PROTOCOL_VERSION,
            agent_name: Some("Mock ACP Agent".to_owned()),
            agent_version: Some("0.1.0".to_owned()),
            started_at_unix_ms: 0,
            uptime_secs: 0,
            default_model: default_model.to_owned(),
            acp_mode: acp_mode.to_owned(),
            rpc_requests_sent: 0,
            rpc_responses_received: 0,
            rpc_notifications_received: 0,
            rpc_pending_in_flight: 0,
            active_prompt_streams: 0,
            recent_stderr: Vec::new(),
            agy_proxy: None,
            auto_update_enabled: false,
            latest_known_version: None,
            last_update_check_unix_ms: None,
            last_auto_update_unix_ms: None,
            last_auto_updated_from: None,
            auto_update_note: None,
        }
    }
}

impl<T: AcpBackend> AcpBackend for Option<T> {
    fn available_models(&self) -> Vec<AvailableModel> {
        self.as_ref()
            .map_or_else(Vec::new, AcpBackend::available_models)
    }

    fn agy_launch(&self) -> Option<AgyLaunch> {
        self.as_ref().and_then(AcpBackend::agy_launch)
    }

    fn refresh_models_if_empty(&self) -> impl Future<Output = Vec<AvailableModel>> + Send {
        let inner = self.as_ref().map(AcpBackend::refresh_models_if_empty);
        async move {
            match inner {
                Some(fut) => fut.await,
                None => Vec::new(),
            }
        }
    }

    fn create_session(
        &self,
        system_append: &str,
    ) -> impl Future<Output = Result<SessionNewResult, AcpError>> + Send {
        let fut = self.as_ref().map(|b| b.create_session(system_append));
        async move {
            match fut {
                Some(f) => f.await,
                None => Err(AcpError::Rpc {
                    method: "session/new",
                    code: -32000,
                    message: "Antigravity CLI (`agy`) is not installed; run `lg agy install` or select another provider (`lg provider use <id>`, or `-P <id>` on a launcher)".to_owned(),
                }),
            }
        }
    }

    fn create_session_with_mcp(
        &self,
        system_append: &str,
        mcp_servers: &[McpServerConfig],
    ) -> impl Future<Output = Result<SessionNewResult, AcpError>> + Send {
        let fut = self
            .as_ref()
            .map(|b| b.create_session_with_mcp(system_append, mcp_servers));
        async move {
            match fut {
                Some(f) => f.await,
                None => Err(AcpError::Rpc {
                    method: "session/new",
                    code: -32000,
                    message: "Antigravity CLI (`agy`) is not installed; run `lg agy install` or select another provider (`lg provider use <id>`, or `-P <id>` on a launcher)".to_owned(),
                }),
            }
        }
    }

    fn set_session_model(
        &self,
        session_id: &SessionId,
        model_id: &ModelId,
    ) -> impl Future<Output = Result<(), AcpError>> + Send {
        let fut = self
            .as_ref()
            .map(|b| b.set_session_model(session_id, model_id));
        async move {
            match fut {
                Some(f) => f.await,
                None => Ok(()),
            }
        }
    }

    fn set_session_mode(
        &self,
        session_id: &SessionId,
        mode_id: &AcpModeId,
    ) -> impl Future<Output = Result<(), AcpError>> + Send {
        let fut = self
            .as_ref()
            .map(|b| b.set_session_mode(session_id, mode_id));
        async move {
            match fut {
                Some(f) => f.await,
                None => Ok(()),
            }
        }
    }

    fn start_prompt(
        &self,
        session_id: &SessionId,
        prompt: &[AcpPromptBlock],
        updates_tx: mpsc::Sender<SessionUpdatePayload>,
    ) -> impl Future<Output = Result<PromptTurnResult, AcpError>> + Send {
        let fut = self
            .as_ref()
            .map(|b| b.start_prompt(session_id, prompt, updates_tx));
        async move {
            match fut {
                Some(f) => f.await,
                None => Err(AcpError::Rpc {
                    method: "session/prompt",
                    code: -32000,
                    message: "Antigravity CLI (`agy`) is not installed".to_owned(),
                }),
            }
        }
    }

    fn cancel_prompt_nonblocking(&self, session_id: &SessionId) {
        if let Some(b) = self.as_ref() {
            b.cancel_prompt_nonblocking(session_id);
        }
    }

    fn cancel_prompt_for_reuse(&self, session_id: &SessionId) -> bool {
        self.as_ref()
            .is_some_and(|b| b.cancel_prompt_for_reuse(session_id))
    }

    fn abort_session_nonblocking(&self, session_id: &SessionId) {
        if let Some(b) = self.as_ref() {
            b.abort_session_nonblocking(session_id);
        }
    }

    fn close_session(
        &self,
        session_id: &SessionId,
    ) -> impl Future<Output = Result<(), AcpError>> + Send {
        let fut = self.as_ref().map(|b| b.close_session(session_id));
        async move {
            match fut {
                Some(f) => f.await,
                None => Ok(()),
            }
        }
    }

    fn shutdown(&self) -> impl Future<Output = ()> + Send {
        let fut = self.as_ref().map(AcpBackend::shutdown);
        async move {
            if let Some(f) = fut {
                f.await;
            }
        }
    }

    fn recent_stderr_since(&self, since_unix_ms: u64) -> Vec<String> {
        self.as_ref()
            .map_or_else(Vec::new, |b| b.recent_stderr_since(since_unix_ms))
    }

    fn process_telemetry(&self, default_model: &str, acp_mode: &str) -> AcpProcessTelemetry {
        match self.as_ref() {
            Some(b) => b.process_telemetry(default_model, acp_mode),
            None => AcpProcessTelemetry {
                connected: false,
                pid: None,
                binary_path: "not installed".to_owned(),
                session_cwd: String::new(),
                os: Cow::Borrowed(std::env::consts::OS),
                arch: Cow::Borrowed(std::env::consts::ARCH),
                supervision_strategy: Cow::Borrowed(supervision_strategy_name()),
                protocol_version: ACP_PROTOCOL_VERSION,
                agent_name: None,
                agent_version: None,
                started_at_unix_ms: 0,
                uptime_secs: 0,
                default_model: default_model.to_owned(),
                acp_mode: acp_mode.to_owned(),
                rpc_requests_sent: 0,
                rpc_responses_received: 0,
                rpc_notifications_received: 0,
                rpc_pending_in_flight: 0,
                active_prompt_streams: 0,
                recent_stderr: Vec::new(),
                agy_proxy: None,
                auto_update_enabled: false,
                latest_known_version: None,
                last_update_check_unix_ms: None,
                last_auto_update_unix_ms: None,
                last_auto_updated_from: None,
                auto_update_note: None,
            },
        }
    }
}

#[derive(Default)]
struct RpcCounters {
    requests_sent: AtomicU64,
    responses_received: AtomicU64,
    notifications_received: AtomicU64,
}

type PendingResponseMap =
    Mutex<HashMap<u64, oneshot::Sender<Result<Box<RawValue>, JsonRpcErrorPayload>>>>;
type SessionStreamMap = Mutex<HashMap<SessionId, mpsc::Sender<SessionUpdatePayload>>>;

/// Configuration for launching the `agy acp` subprocess.
#[derive(Clone, Debug)]
pub struct LiveAcpConfig {
    pub binary_path: PathBuf,
    pub extra_args: Vec<String>,
    pub session_cwd: PathBuf,
    pub spill_dir: Option<PathBuf>,
    pub limits: GatewayLimits,
    pub agy_proxy: Option<ProxyUrl>,
    pub auto_update_enabled: bool,
}

#[derive(Clone, Debug, Default)]
struct AutoUpdateTelemetryState {
    latest_known_version: Option<String>,
    last_update_check_unix_ms: Option<u64>,
    last_auto_update_unix_ms: Option<u64>,
    last_auto_updated_from: Option<String>,
    auto_update_note: Option<String>,
}

/// Synchronous rollback guard for an in-place `agy` executable swap.
///
/// If dropped before [`Self::commit`], synchronously restores `backup_path` back to `target_path`.
pub struct BinarySwapGuard {
    target_path: PathBuf,
    backup_path: Option<PathBuf>,
    committed: bool,
}

impl BinarySwapGuard {
    #[must_use]
    pub fn new(target_path: PathBuf, backup_path: Option<PathBuf>) -> Self {
        Self {
            target_path,
            backup_path,
            committed: false,
        }
    }

    /// Disarms rollback and cleans up the temporary backup file on a best-effort basis.
    pub fn commit(mut self) {
        self.committed = true;
        if let Some(bak) = &self.backup_path {
            let _ = std::fs::remove_file(bak);
        }
    }
}

impl Drop for BinarySwapGuard {
    fn drop(&mut self) {
        if !self.committed
            && let Some(bak) = &self.backup_path
            && bak.exists()
        {
            for attempt in 0..15u8 {
                if self.target_path.exists() {
                    let _ = std::fs::remove_file(&self.target_path);
                }
                if std::fs::rename(bak, &self.target_path).is_ok() || !bak.exists() {
                    break;
                }
                if attempt < 14 {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        }
    }
}

/// Self-healing supervised `agy acp --process-per-session --dangerously-skip-permissions` client over stdio.
pub struct LiveAcpClient {
    cfg: LiveAcpConfig,
    auto_update_enabled: std::sync::atomic::AtomicBool,
    next_gen_id: AtomicU64,
    generation: std::sync::RwLock<Arc<LiveAcpGeneration>>,
    respawn_lock: tokio::sync::Mutex<()>,
    models_tx: watch::Sender<Arc<[AvailableModel]>>,
    models_rx: watch::Receiver<Arc<[AvailableModel]>>,
    auto_update_state: Mutex<AutoUpdateTelemetryState>,
}

struct LiveAcpGeneration {
    id: u64,
    inner: Arc<LiveAcpInner>,
    tasks: Mutex<JoinSet<()>>,
    cancel: CancellationToken,
    _cancel_guard: DropGuard,
}

struct LiveAcpInner {
    next_id: AtomicU64,
    stdin_tx: mpsc::Sender<Bytes>,
    abort_tx: mpsc::Sender<AbortCommand>,
    pending: Arc<PendingResponseMap>,
    session_streams: Arc<SessionStreamMap>,
    child_pid: Option<u32>,
    binary_path: Arc<str>,
    session_cwd: Arc<str>,
    started_at_unix_ms: u64,
    agent_meta: Mutex<(u32, Option<String>, Option<String>)>,
    rpc_stats: Arc<RpcCounters>,
    stderr_log: Arc<Mutex<VecDeque<StderrLogEntry>>>,
    _job_guard: ProcessGroupGuard,
}

enum AbortCommand {
    CancelOnly(SessionId),
    CancelAndClose(SessionId),
}

struct StreamSlotGuard {
    map: Arc<SessionStreamMap>,
    session_id: SessionId,
}

impl Drop for StreamSlotGuard {
    fn drop(&mut self) {
        match self.map.lock() {
            Ok(mut guard) => {
                let _ = guard.remove(&self.session_id);
            }
            Err(poisoned) => {
                let _ = poisoned.into_inner().remove(&self.session_id);
            }
        }
    }
}

struct PendingSlotGuard {
    map: Arc<PendingResponseMap>,
    id: u64,
}

impl Drop for PendingSlotGuard {
    fn drop(&mut self) {
        match self.map.lock() {
            Ok(mut guard) => {
                let _ = guard.remove(&self.id);
            }
            Err(poisoned) => {
                let _ = poisoned.into_inner().remove(&self.id);
            }
        }
    }
}

mod generation;

mod lifecycle;

mod stdio;
use stdio::*;
