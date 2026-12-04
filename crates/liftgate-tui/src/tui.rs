//! Interactive terminal experiences for `liftgate` (`lg`):
//! - **Cockpit** (`lg` with no arguments on a TTY): quick status & single-key launcher.
//! - **Live Dashboard** (`lg top` / `lg tui`): real-time telemetry, turn inspector,
//!   session-pool eviction, live model switching, and log viewer.
//! - **Model Picker** (`lg models --pick` / `lg m -i`): live-filtered model selector.

use std::io::{IsTerminal as _, Stdout, stdin, stdout};
use std::net::SocketAddr;
use std::sync::Once;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use liftgate_types::telemetry::{
    GatewayTelemetrySnapshot, SessionSlotState, TaskPhase, TaskProtocol, TaskSnapshot,
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Cell, Clear, Gauge, List, ListItem, ListState, Paragraph, Row,
        Table, TableState, Tabs, Wrap,
    },
};
use thiserror::Error;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::ui::{
    format_duration_secs, format_latency_ms, format_relative_ms, format_tokens, format_utc_hms,
};
use liftgate_cli_args::{RestartArgs, ServeArgs, TopArgs};
use liftgate_core::client::{DiscoveredModel, GatewayClient};
use liftgate_core::config_sync::resolve_fast_model;
use liftgate_core::daemon::{
    build_authenticated_dashboard_url, ensure_gateway_ready_for_target, is_pid_alive, open_browser,
    read_log_tail, resolve_client_api_key, restart_daemon, start_daemon, stop_daemon,
};
use liftgate_core::error::CliError;
use liftgate_core::state::{
    EffectiveTargetMode, StatePaths, format_connect_url, now_unix_ms,
    resolve_effective_target_mode, write_file_atomic,
};
use liftgate_server::title_model::title_model;
use liftgate_types::config::{AutoUpdateTarget, ModelId};
use liftgate_types::error::format_error_chain;

#[derive(Debug, Error)]
enum TuiActionError {
    #[error("Session {session_id} is active or already closed")]
    SessionInactiveOrClosed { session_id: String },
    #[error("No managed background gateway is running")]
    NoManagedDaemon,
    #[error(transparent)]
    Cli(#[from] CliError),
}

static TUI_RAW_ACTIVE: AtomicBool = AtomicBool::new(false);
static TUI_PANIC_HOOK_ONCE: Once = Once::new();

/// Returns `true` while an interactive `ratatui` alternate-screen session owns the terminal.
#[must_use]
pub fn is_tui_raw_active() -> bool {
    TUI_RAW_ACTIVE.load(Ordering::Relaxed)
}

const BRAILLE_SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn install_tui_panic_hook() {
    TUI_PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if TUI_RAW_ACTIVE.swap(false, Ordering::SeqCst) {
                let _ = disable_raw_mode();
                let mut out = stdout();
                let _ = execute!(out, LeaveAlternateScreen, cursor::Show);
            }
            prev(info);
        }));
    });
}

/// Synchronous `Drop` guard restoring terminal raw mode and alternate screen on exit.
struct TerminalSession {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalSession {
    fn enter(feature: &'static str) -> Result<Self, CliError> {
        if !stdin().is_terminal() || !stdout().is_terminal() {
            return Err(CliError::NotInteractiveTerminal { feature });
        }
        install_tui_panic_hook();
        enable_raw_mode().map_err(|source| CliError::TuiIo { source })?;
        TUI_RAW_ACTIVE.store(true, Ordering::SeqCst);

        let mut out = stdout();
        if let Err(source) = execute!(out, EnterAlternateScreen, cursor::Hide) {
            TUI_RAW_ACTIVE.store(false, Ordering::SeqCst);
            let _ = disable_raw_mode();
            return Err(CliError::TuiIo { source });
        }

        let backend = CrosstermBackend::new(out);
        match Terminal::new(backend) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(source) => {
                TUI_RAW_ACTIVE.store(false, Ordering::SeqCst);
                let _ = disable_raw_mode();
                let _ = execute!(stdout(), LeaveAlternateScreen, cursor::Show);
                Err(CliError::TuiIo { source })
            }
        }
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        if TUI_RAW_ACTIVE.swap(false, Ordering::SeqCst) {
            let _ = disable_raw_mode();
            let _ = execute!(
                self.terminal.backend_mut(),
                LeaveAlternateScreen,
                cursor::Show
            );
        }
    }
}

/// Action chosen from the bare `lg` interactive cockpit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CockpitAction {
    LaunchCodex,
    LaunchClaude,
    LaunchOpenCode,
    LaunchOmp,
    LaunchPi,
    LaunchDsh,
    LaunchCodexApp,
    LaunchClaudeDesktop,
    OpenTop,
    PickModel,
    OpenWebUi,
    StartOrRestart,
    AgyManage,
    AgyLogin,
    SyncConfig,
    Doctor,
    AutoUpdateManage,
    Upgrade,
    StopGateway,
}

struct CockpitItem {
    hotkey: char,
    label: &'static str,
    desc: &'static str,
    action: CockpitAction,
}

const COCKPIT_ITEMS: &[CockpitItem] = &[
    CockpitItem {
        hotkey: 'c',
        label: "Launch Codex CLI",
        desc: "Start Codex in current dir (auto-starts gateway, 0 file side effects)",
        action: CockpitAction::LaunchCodex,
    },
    CockpitItem {
        hotkey: 'a',
        label: "Launch Claude Code",
        desc: "Start Claude Code in current dir (auto-starts gateway, 0 file side effects)",
        action: CockpitAction::LaunchClaude,
    },
    CockpitItem {
        hotkey: 'o',
        label: "Launch OpenCode",
        desc: "Start OpenCode TUI in current dir (auto-starts gateway, 0 file side effects)",
        action: CockpitAction::LaunchOpenCode,
    },
    CockpitItem {
        hotkey: 'y',
        label: "Launch Oh My Pi (omp)",
        desc: "Start Oh My Pi TUI in current dir (auto-starts gateway, 0 file side effects)",
        action: CockpitAction::LaunchOmp,
    },
    CockpitItem {
        hotkey: 'b',
        label: "Launch Pi (pi)",
        desc: "Start Pi coding agent with QuickJS codemode (auto-starts gateway, 0 side effects)",
        action: CockpitAction::LaunchPi,
    },
    CockpitItem {
        hotkey: 'h',
        label: "Launch DeepSeek Harness (dsh)",
        desc: "Start DeepSeek Harness web profile with PTC run_code (0 file side effects)",
        action: CockpitAction::LaunchDsh,
    },
    CockpitItem {
        hotkey: 'w',
        label: "Launch Codex App",
        desc: "Open Codex App with its saved Liftgate profile and conversations",
        action: CockpitAction::LaunchCodexApp,
    },
    CockpitItem {
        hotkey: 'e',
        label: "Launch Claude Desktop",
        desc: "Open Claude Desktop GUI in auto-restoring 3P gateway mode (0 pollution)",
        action: CockpitAction::LaunchClaudeDesktop,
    },
    CockpitItem {
        hotkey: 't',
        label: "Live Terminal Dashboard",
        desc: "Real-time turns, inspector, session eviction, models & logs (TUI)",
        action: CockpitAction::OpenTop,
    },
    CockpitItem {
        hotkey: 'm',
        label: "Switch Default Model",
        desc: "Search and switch active Antigravity model interactively",
        action: CockpitAction::PickModel,
    },
    CockpitItem {
        hotkey: 'u',
        label: "Open Web Dashboard",
        desc: "Open embedded React observability dashboard in default browser",
        action: CockpitAction::OpenWebUi,
    },
    CockpitItem {
        hotkey: 's',
        label: "Start / Restart Gateway",
        desc: "Start background gateway (if offline) or restart active daemon",
        action: CockpitAction::StartOrRestart,
    },
    CockpitItem {
        hotkey: 'i',
        label: "Antigravity CLI (agy)",
        desc: "Inspect agy status, proxy & auto-update, or install agy if missing",
        action: CockpitAction::AgyManage,
    },
    CockpitItem {
        hotkey: 'l',
        label: "Antigravity Sign-In",
        desc: "Interactive Google sign-in via official `agy acp --login`",
        action: CockpitAction::AgyLogin,
    },
    CockpitItem {
        hotkey: 'g',
        label: "Configure Client Files",
        desc: "Non-destructively sync .claude, .codex, opencode.json, .omp, .pi & .dsh configuration",
        action: CockpitAction::SyncConfig,
    },
    CockpitItem {
        hotkey: 'd',
        label: "Environment Doctor",
        desc: "Check agy, claude, codex, opencode, omp, pi, dsh, proxy & login readiness",
        action: CockpitAction::Doctor,
    },
    CockpitItem {
        hotkey: 'v',
        label: "Auto-Update Manager",
        desc: "Toggle idle auto-updates for lg (on), agy (on), codex, claude, opencode, omp, pi & dsh",
        action: CockpitAction::AutoUpdateManage,
    },
    CockpitItem {
        hotkey: 'p',
        label: "Check & Upgrade CLI",
        desc: "Verify SHA256SUMS and self-upgrade lg & liftgate from GitHub Releases",
        action: CockpitAction::Upgrade,
    },
    CockpitItem {
        hotkey: 'x',
        label: "Stop Gateway Service",
        desc: "Gracefully drain & stop managed background gateway",
        action: CockpitAction::StopGateway,
    },
];

struct CockpitSummary {
    healthy: bool,
    managed: bool,
    is_remote: bool,
    pid: Option<u32>,
    endpoint: String,
    default_model: String,
    uptime_secs: Option<u64>,
    active_sessions: usize,
    idle_sessions: usize,
    total_requests: u64,
    total_tokens: u64,
    agy_installed: bool,
    agy_version: Option<String>,
    agy_proxy: Option<String>,
    lg_auto_update: bool,
    agy_auto_update: bool,
    enabled_harness_updates: usize,
    cwd_display: String,
}

async fn probe_cockpit_summary(state_paths: &StatePaths) -> CockpitSummary {
    let local_agy = liftgate_core::agy_manager::quick_local_agy_summary(state_paths, None).await;
    let settings = state_paths.read_settings().unwrap_or_default();
    let daemon = state_paths.read_daemon().ok().flatten();
    let default_serve = ServeArgs::default();
    let (client, managed_alive, is_remote) =
        match resolve_effective_target_mode(None, None, None, &settings) {
            Ok(EffectiveTargetMode::Remote { endpoint, api_key }) => {
                (GatewayClient::from_endpoint(endpoint, api_key), false, true)
            }
            _ => {
                let listen = daemon.as_ref().map_or(default_serve.listen, |d| d.listen);
                let api_key = resolve_client_api_key(None, daemon.as_ref(), listen);
                let alive = daemon.as_ref().is_some_and(|d| is_pid_alive(d.pid));
                (GatewayClient::new(listen, api_key), alive, false)
            }
        };
    let probe_dur = if is_remote {
        Duration::from_millis(900)
    } else {
        Duration::from_millis(350)
    };
    let healthy = client.check_health(probe_dur).await;
    let snap = if healthy {
        client.fetch_telemetry().await.ok()
    } else {
        None
    };

    let default_model = snap
        .as_ref()
        .map(|s| s.acp_process.default_model.clone())
        .or_else(|| {
            (!is_remote)
                .then(|| daemon.as_ref().map(|d| d.default_model.clone()))
                .flatten()
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(default_serve.default_model);

    let cwd_display = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".to_owned());

    let agy_version = snap
        .as_ref()
        .and_then(|s| s.acp_process.agent_version.clone())
        .or(local_agy.version);
    let agy_proxy = snap
        .as_ref()
        .and_then(|s| s.acp_process.agy_proxy.clone())
        .or_else(|| {
            local_agy
                .proxy
                .as_ref()
                .map(|p| p.redacted_display().into_owned())
        });
    let agy_auto_update = snap.as_ref().map_or(local_agy.auto_update_enabled, |s| {
        s.acp_process.auto_update_enabled
    });
    let lg_auto_update = settings.lg_auto_update;
    let enabled_harness_updates = [
        AutoUpdateTarget::Codex,
        AutoUpdateTarget::Claude,
        AutoUpdateTarget::Opencode,
        AutoUpdateTarget::Omp,
        AutoUpdateTarget::Pi,
        AutoUpdateTarget::Dsh,
    ]
    .into_iter()
    .filter(|&t| settings.is_auto_update_enabled(t))
    .count();

    CockpitSummary {
        healthy,
        managed: healthy && managed_alive,
        is_remote,
        pid: daemon
            .as_ref()
            .filter(|_| managed_alive)
            .map(|d| d.pid)
            .or_else(|| snap.as_ref().and_then(|s| s.acp_process.pid)),
        endpoint: format!("{}/", client.base_url()),
        default_model,
        uptime_secs: snap.as_ref().map(|s| s.acp_process.uptime_secs),
        active_sessions: snap
            .as_ref()
            .map_or(0, |s| s.session_pool.active_leased_sessions),
        idle_sessions: snap.as_ref().map_or(0, |s| {
            s.session_pool
                .idle_cached_sessions
                .saturating_add(s.session_pool.suspended_mcp_sessions)
        }),
        total_requests: snap.as_ref().map_or(0, |s| s.metrics.total_requests),
        total_tokens: snap.as_ref().map_or(0, |s| {
            s.metrics
                .total_input_tokens
                .saturating_add(s.metrics.total_output_tokens)
        }),
        agy_installed: local_agy.binary_path.is_some() || (is_remote && healthy),
        agy_version,
        agy_proxy,
        lg_auto_update,
        agy_auto_update,
        enabled_harness_updates,
        cwd_display,
    }
}

/// Opens the bare `lg` interactive command center and returns the chosen action.
pub async fn run_cockpit(state_paths: &StatePaths) -> Result<Option<CockpitAction>, CliError> {
    let summary = probe_cockpit_summary(state_paths).await;
    let mut session = TerminalSession::enter("interactive cockpit")?;
    let mut selected = 0usize;
    let mut list_state = ListState::default();
    list_state.select(Some(0));

    let chosen = loop {
        session
            .terminal
            .draw(|frame| draw_cockpit(frame, &summary, &mut list_state))
            .map_err(|source| CliError::TuiIo { source })?;

        if let Some(decision) = poll_cockpit_input(&mut selected)? {
            break decision;
        }
        list_state.select(Some(selected));
        tokio::time::sleep(Duration::from_millis(35)).await;
    };

    drop(session);
    Ok(chosen)
}

fn poll_cockpit_input(selected: &mut usize) -> Result<Option<Option<CockpitAction>>, CliError> {
    while event::poll(Duration::ZERO).map_err(|source| CliError::TuiIo { source })? {
        let Event::Key(key) = event::read().map_err(|source| CliError::TuiIo { source })? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Ok(Some(None));
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Ok(Some(None)),
            KeyCode::Up | KeyCode::Char('k') => {
                *selected = if *selected == 0 {
                    COCKPIT_ITEMS.len().saturating_sub(1)
                } else {
                    selected.saturating_sub(1)
                };
            }
            KeyCode::Down | KeyCode::Char('j') => {
                *selected = (*selected + 1) % COCKPIT_ITEMS.len();
            }
            KeyCode::Enter => {
                if let Some(item) = COCKPIT_ITEMS.get(*selected) {
                    return Ok(Some(Some(item.action)));
                }
            }
            KeyCode::Char(ch) => {
                let lower = ch.to_ascii_lowercase();
                if let Some(digit) = lower.to_digit(10)
                    && digit >= 1
                    && let Some(item) = COCKPIT_ITEMS.get((digit - 1) as usize)
                {
                    return Ok(Some(Some(item.action)));
                }
                if let Some(item) = COCKPIT_ITEMS.iter().find(|i| i.hotkey == lower) {
                    return Ok(Some(Some(item.action)));
                }
            }
            _ => {}
        }
    }
    Ok(None)
}

mod cockpit;
pub use cockpit::*;

mod monitor;
pub use monitor::*;

mod metrics;
use metrics::*;

mod tabs;
use tabs::*;

mod auto_update;
pub use auto_update::*;
