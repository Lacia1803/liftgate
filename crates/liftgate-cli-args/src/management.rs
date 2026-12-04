use super::*;

#[derive(Clone, Debug, Default, Args)]
pub struct ProxyArgs {
    /// Proxy URL (`http://127.0.0.1:7890`, `socks5://127.0.0.1:1080`), port shorthand (`7890`),
    /// `status` (show without saving), `system` (import OS/env proxy), or `off` / `clear` / `none` (disable proxy).
    pub target: Option<String>,

    /// Clear the configured proxy so `agy` connects directly (default behavior).
    #[arg(long, visible_aliases = ["clear", "unset", "disable"])]
    pub off: bool,

    /// Detect and save the current system or shell proxy for `agy`.
    #[arg(long)]
    pub from_system: bool,

    /// Probe connectivity to the official Antigravity release endpoint using the effective proxy.
    #[arg(long)]
    pub test: bool,

    /// Do not automatically restart a running managed background gateway after updating proxy settings.
    #[arg(long)]
    pub no_restart: bool,

    /// Emit structured JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Default, Args)]
pub struct AgyArgs {
    /// Optional explicit path to `agy` executable.
    #[arg(long, global = true, env = "AGY_BIN")]
    pub agy_bin: Option<PathBuf>,

    /// Emit structured JSON output.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub action: Option<AgyCommand>,
}

#[derive(Clone, Debug, Subcommand)]
pub enum AgyCommand {
    /// Inspect `agy` presence, version, latest release, login status, forced proxy & auto-update policy.
    #[command(visible_aliases = ["st", "info", "check"])]
    Status(AgyStatusArgs),

    /// Download, SHA-512 verify, and install the official Antigravity CLI (`agy`) for this platform.
    #[command(visible_aliases = ["get", "download"])]
    Install(AgyInstallArgs),

    /// Check (`-c`) or update the installed `agy` CLI to the latest official release.
    #[command(visible_aliases = ["upgrade", "up", "upg"])]
    Update(AgyUpdateArgs),

    /// Sign in to Antigravity interactively (`agy acp --login`) with Liftgate's proxy configuration applied.
    #[command(visible_aliases = ["auth", "signin"])]
    Login(AgyLoginArgs),

    /// View or toggle background idle auto-updating of `agy` CLI (`on` by default, `off` to disable).
    #[command(name = "auto-update", visible_aliases = ["autoupdate", "auto"])]
    AutoUpdate(AgyAutoUpdateArgs),

    /// View, set, or clear the forced outbound proxy injected into `agy` (`none` by default).
    #[command(visible_alias = "px")]
    Proxy(ProxyArgs),

    /// List account models directly via `agy models` with Liftgate's proxy configuration applied.
    #[command(visible_aliases = ["m", "ls"])]
    Models,

    /// Forward `mcp` subcommands (`list`, `add`, `remove`, `enable`, `disable`) to `agy` with proxy applied.
    Mcp(AgyForwardArgs),

    /// Forward `plugin` subcommands (`list`, `install`, `uninstall`, `enable`, `disable`) to `agy` with proxy applied.
    #[command(visible_alias = "plugins")]
    Plugin(AgyForwardArgs),

    /// Show Antigravity CLI release notes via `agy changelog` with proxy applied.
    Changelog,

    /// Run `agy` interactively or pass arbitrary flags/prompts with Liftgate's proxy configuration applied.
    #[command(visible_alias = "exec")]
    Run(AgyForwardArgs),

    /// Forward any other subcommand directly to `agy` with Liftgate's proxy configuration applied.
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

#[derive(Clone, Debug, Default, Args)]
pub struct AgyStatusArgs {
    /// Skip querying the remote Antigravity manifest for the latest available version.
    #[arg(long)]
    pub offline: bool,

    /// Skip probing `agy models` when the local gateway is offline.
    #[arg(long)]
    pub no_auth_check: bool,
}

#[derive(Clone, Debug, Default, Args)]
pub struct AgyInstallArgs {
    /// Only check the latest official `agy` release for this platform without installing.
    #[arg(short = 'c', long)]
    pub check: bool,

    /// Reinstall/overwrite even if `agy` is already on the latest version.
    #[arg(short = 'f', long)]
    pub force: bool,

    /// Custom installation directory (defaults to `%LOCALAPPDATA%\agy\bin` on Windows, `~/.local/bin` on Unix).
    #[arg(short = 'd', long)]
    pub dir: Option<PathBuf>,

    /// One-off proxy override for downloading the `agy` manifest and binary.
    #[arg(long)]
    pub proxy: Option<String>,

    /// Skip running `agy install --skip-aliases` shell PATH setup after placing the binary.
    #[arg(long)]
    pub skip_path: bool,

    /// Internal/mirror manifest base URL override for self-hosted mirrors and integration tests.
    #[arg(long, hide = true, env = "LIFTGATE_AGY_MANIFEST_BASE_URL")]
    pub manifest_base_url: Option<String>,
}

#[derive(Clone, Debug, Default, Args)]
pub struct AgyUpdateArgs {
    /// Only check whether a newer official `agy` build is available without updating.
    #[arg(short = 'c', long)]
    pub check: bool,

    /// Re-download and reinstall even if `agy` is already on the latest version.
    #[arg(short = 'f', long)]
    pub force: bool,

    /// One-off proxy override for checking and downloading the update.
    #[arg(long)]
    pub proxy: Option<String>,

    /// Do not automatically restart a running managed background gateway after updating `agy`.
    #[arg(long)]
    pub no_restart: bool,

    /// Internal/mirror manifest base URL override for self-hosted mirrors and integration tests.
    #[arg(long, hide = true, env = "LIFTGATE_AGY_MANIFEST_BASE_URL")]
    pub manifest_base_url: Option<String>,
}

#[derive(Clone, Debug, Default, Args)]
pub struct AgyLoginArgs {
    /// Automatically download and install `agy` first if it is missing on this machine.
    #[arg(long)]
    pub install: bool,

    /// One-off proxy override injected into `agy acp --login`.
    #[arg(long)]
    pub proxy: Option<String>,

    /// Do not restart a running managed background gateway after signing in.
    #[arg(long)]
    pub no_restart: bool,

    /// Target a specific `agy-acp` provider instance (defaults to `agy`).
    #[arg(short = 'P', long, value_name = "PROVIDER_ID")]
    pub provider: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum AutoUpdateToggle {
    /// Print current background idle auto-update setting and live daemon status.
    #[default]
    #[value(aliases = ["st", "show"])]
    Status,
    /// Enable background idle auto-updating of `agy` CLI (default).
    #[value(aliases = ["true", "1", "enable", "enabled"])]
    On,
    /// Disable background idle auto-updating of `agy` CLI.
    #[value(aliases = ["false", "0", "disable", "disabled"])]
    Off,
}

#[derive(Clone, Debug, Default, Args)]
pub struct AgyAutoUpdateArgs {
    /// Desired state (`on`, `off`, or `status`). Omit to inspect current status.
    #[arg(value_enum, default_value_t = AutoUpdateToggle::Status)]
    pub mode: AutoUpdateToggle,

    /// Do not automatically restart a running managed background gateway after changing the setting.
    #[arg(long)]
    pub no_restart: bool,
}

#[derive(Clone, Debug, Default, Args)]
pub struct AgyForwardArgs {
    /// Arguments forwarded verbatim to `agy`.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "AGY_ARGS"
    )]
    pub args: Vec<OsString>,
}

#[derive(Clone, Debug, Args)]
pub struct AliasArgs {
    /// Short executable name to install (without `.exe`).
    #[arg(short = 'n', long, default_value = "lg")]
    pub name: String,

    /// Destination directory on PATH (defaults to the directory containing the current binary).
    #[arg(long)]
    pub dir: Option<PathBuf>,

    /// Replace an existing executable at the destination path.
    #[arg(short = 'f', long)]
    pub force: bool,

    /// Remove the installed alias binary.
    #[arg(long, visible_alias = "remove")]
    pub uninstall: bool,
}

#[derive(Clone, Debug, Args)]
pub struct UpgradeArgs {
    /// Only check whether a newer release is available without downloading or modifying binaries.
    #[arg(short = 'c', long)]
    pub check: bool,

    /// Target a specific release version/tag (e.g. `v0.1.0` or `0.1.0`) instead of `latest`.
    #[arg(long, visible_alias = "tag")]
    pub version: Option<String>,

    /// Re-download and reinstall even if already on (or ahead of) the target release.
    #[arg(short = 'f', long)]
    pub force: bool,

    /// Override platform target triple (defaults to this binary's compile-time target).
    #[arg(long)]
    pub target: Option<String>,

    /// GitHub `owner/repo` slug hosting official releases.
    #[arg(
        long,
        env = "LIFTGATE_UPDATE_REPO",
        default_value = "acking-you/liftgate"
    )]
    pub repo: String,

    /// Optional HTTP/HTTPS/SOCKS5 proxy URL for GitHub API and asset downloads.
    #[arg(long)]
    pub proxy: Option<String>,

    /// Do not automatically restart a running managed background gateway daemon after upgrading.
    #[arg(long)]
    pub no_restart: bool,

    /// Output structured JSON for scripting and automation.
    #[arg(long)]
    pub json: bool,

    /// Internal/mirror base URL override (used for self-hosted mirrors and integration tests).
    #[arg(long, hide = true, env = "LIFTGATE_UPDATE_BASE_URL")]
    pub base_url: Option<String>,
}

#[derive(Clone, Debug, Default, Args)]
pub struct AutoUpdateArgs {
    #[command(subcommand)]
    pub action: Option<AutoUpdateCommand>,

    /// Emit structured JSON status when run non-interactively.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Subcommand)]
pub enum AutoUpdateCommand {
    /// Open the dedicated interactive Auto-Update Manager TUI.
    #[command(visible_aliases = ["ui", "manage"])]
    Tui,

    /// Inspect auto-update toggles, check interval, installed versions, and update history.
    #[command(visible_alias = "st")]
    Status(AutoUpdateStatusArgs),

    /// Enable idle auto-update for one or more targets (`lg`, `agy`, `codex`, `claude`, `opencode`, `omp`, or `--all`).
    #[command(visible_alias = "on")]
    Enable(AutoUpdateTargetsArgs),

    /// Disable idle auto-update for one or more targets (`lg`, `agy`, `codex`, `claude`, `opencode`, `omp`, or `--all`).
    #[command(visible_alias = "off")]
    Disable(AutoUpdateTargetsArgs),

    /// Configure the periodic idle check interval in minutes (`5..=1440`, `30` by default).
    Interval(AutoUpdateIntervalArgs),

    /// Reset all auto-update switches to defaults (`lg` & `agy` enabled; harnesses disabled).
    Reset(AutoUpdateStatusArgs),

    /// Check (or check & install) updates right now for specified or enabled targets.
    #[command(visible_aliases = ["now", "check-now"])]
    Run(AutoUpdateRunArgs),
}

#[derive(Clone, Copy, Debug, Default, Args)]
pub struct AutoUpdateStatusArgs {
    /// Emit structured JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Default, Args)]
pub struct AutoUpdateTargetsArgs {
    /// Target names (`lg`, `agy`, `codex`, `claude`, `opencode`, `omp`, or `all`).
    pub targets: Vec<String>,

    /// Apply to all 6 managed targets (`lg`, `agy`, `codex`, `claude`, `opencode`, `omp`).
    #[arg(long)]
    pub all: bool,

    /// Emit structured JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Copy, Debug, Args)]
pub struct AutoUpdateIntervalArgs {
    /// Periodic idle check interval in minutes (`5..=1440`).
    pub minutes: u64,

    /// Emit structured JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Debug, Default, Args)]
pub struct AutoUpdateRunArgs {
    /// Optional target names (`lg`, `agy`, `codex`, `claude`, `opencode`, `omp`). Defaults to all enabled targets.
    pub targets: Vec<String>,

    /// Check/update every supported target regardless of its saved toggle.
    #[arg(long)]
    pub all: bool,

    /// Only check versions without installing updates where supported.
    #[arg(short = 'c', long)]
    pub check: bool,

    /// Emit structured JSON output.
    #[arg(long)]
    pub json: bool,
}

impl Default for UpgradeArgs {
    fn default() -> Self {
        let repo = std::env::var("LIFTGATE_UPDATE_REPO")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "acking-you/liftgate".to_owned());
        let base_url = std::env::var("LIFTGATE_UPDATE_BASE_URL")
            .ok()
            .filter(|s| !s.trim().is_empty());
        Self {
            check: false,
            version: None,
            force: false,
            target: None,
            repo,
            proxy: None,
            no_restart: false,
            json: false,
            base_url,
        }
    }
}

#[derive(Clone, Debug, Args)]
#[command(after_help = "Examples:
  lg provider                          List providers, readiness and the active default
  lg provider login openai             Store an API key (hidden prompt) and test it
  lg provider use anthropic            Make a provider the default for new sessions
  lg provider add my-vllm --driver openai --endpoint http://127.0.0.1:8000/v1 -m qwen3-coder
  lg cx -P openai                      Run one Codex session on a provider (no global change)
  lg cc -P anthropic@passthrough       ...and forward the harness context verbatim")]
pub struct ProviderArgs {
    #[command(subcommand)]
    pub action: Option<ProviderCommand>,

    /// Emit machine-readable JSON (applies to every subcommand).
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Clone, Debug, Subcommand)]
pub enum ProviderCommand {
    /// List providers with readiness, default model, credentials and the active default.
    #[command(visible_alias = "ls")]
    List,

    /// Show one provider in detail: capabilities, models, credentials and how to route to it.
    #[command(visible_alias = "info")]
    Show(ProviderIdArg),

    /// Register a custom provider or reconfigure a built-in one.
    #[command(visible_alias = "set")]
    Add(Box<ProviderAddArgs>),

    /// Store an API key in the owner-only vault (hidden prompt, or stdin when piped) and test it.
    #[command(visible_alias = "key")]
    Login(ProviderLoginArgs),

    /// Forget the API key stored for a provider.
    Logout(ProviderIdArg),

    /// Make a provider the default for sessions started without `--provider`.
    #[command(visible_alias = "select")]
    Use(ProviderIdArg),

    /// Allow requests to a provider again.
    Enable(ProviderIdArg),

    /// Reject requests to a provider (the active provider cannot be disabled).
    Disable(ProviderIdArg),

    /// Check connectivity: HTTP `/models` reachability, credentials, or stdio binary presence.
    Test(ProviderTestArgs),

    /// List a provider's models and context windows.
    Models(ProviderOptionalIdArg),

    /// View or change how much the gateway rewrites harness context (`optimized` / `passthrough`).
    #[command(visible_alias = "optimization")]
    Opt(ProviderOptArgs),

    /// Remove a custom provider, or reset a built-in one to defaults, and forget its stored key.
    #[command(visible_aliases = ["rm", "delete"])]
    Remove(ProviderRemoveArgs),
}

#[derive(Clone, Debug, Args)]
pub struct ProviderRemoveArgs {
    /// Provider id (`agy`, `openai`, `anthropic`, `gemini`, `codex-app-server`, `grok-acp`, or a custom id).
    pub id: String,

    /// Also delete the managed isolated profile directory under `~/.liftgate/providers/<id>/`.
    #[arg(long)]
    pub purge: bool,
}

#[derive(Clone, Debug, Args)]
pub struct ProviderIdArg {
    /// Provider id (`agy`, `openai`, `anthropic`, `gemini`, `codex-app-server`, `grok-acp`, or a custom id).
    pub id: String,
}

#[derive(Clone, Debug, Args)]
pub struct ProviderOptionalIdArg {
    /// Provider id (defaults to the active provider).
    pub id: Option<String>,
}

#[derive(Clone, Debug, Args)]
pub struct ProviderAddArgs {
    /// Provider id slug (built-in `openai`, `anthropic`, `gemini`, `codex-app-server`, `grok-acp`, or a custom id; omit with `--driver` or `--from` to auto-generate).
    pub id: Option<String>,

    /// Wire driver for custom ids: `openai` (Responses), `anthropic` (Messages), `gemini`, `codex-app-server`, `grok-acp`, or `agy-acp`.
    #[arg(long)]
    pub driver: Option<String>,

    /// Clone settings from an existing provider instance (excluding stored keys and data directory).
    #[arg(long, value_name = "PROVIDER_ID")]
    pub from: Option<String>,

    /// Friendly display name.
    #[arg(long)]
    pub name: Option<String>,

    /// Base URL of an HTTP provider (e.g. `https://api.openai.com/v1` or an OpenAI-compatible server).
    #[arg(long)]
    pub endpoint: Option<String>,

    /// Default model for sessions on this provider.
    #[arg(short = 'm', long)]
    pub default_model: Option<String>,

    /// Fast model for auxiliary requests (titles, classifiers, web search); empty clears it.
    #[arg(long)]
    pub fast_model: Option<String>,

    /// Session title model; empty clears it.
    #[arg(long)]
    pub title_model: Option<String>,

    /// Read the API key from this environment variable at request time (e.g. `OPENAI_API_KEY`).
    #[arg(long, conflicts_with_all = ["api_key_stdin", "clear_auth"])]
    pub api_key_env: Option<String>,

    /// Read the API key from standard input and store it in the owner-only (`0600`) vault (never argv).
    #[arg(long, conflicts_with_all = ["api_key_env", "clear_auth"])]
    pub api_key_stdin: bool,

    /// Send requests without an API key and forget any stored key.
    #[arg(long, conflicts_with_all = ["api_key_env", "api_key_stdin"])]
    pub clear_auth: bool,

    /// Outbound proxy for this provider (`http://…`, `socks5://…`, a port such as `7890`, `direct`, or `inherit`).
    #[arg(long)]
    pub proxy: Option<String>,

    /// Executable for stdio providers (`agy`, `codex`, `grok`).
    #[arg(long)]
    pub bin: Option<PathBuf>,

    /// Custom isolated state directory override for stateful CLI instances (`agy-acp`, `codex-app-server`, `grok-acp`).
    #[arg(long, value_name = "DIR")]
    pub data_dir: Option<PathBuf>,

    /// Optimization preset for this provider (`optimized`, `passthrough`, or `inherit` the global one).
    #[arg(long)]
    pub opt: Option<String>,

    /// Also make this provider the default for new sessions.
    #[arg(long = "use", visible_alias = "activate")]
    pub make_active: bool,
}

#[derive(Clone, Debug, Args)]
pub struct ProviderLoginArgs {
    /// Provider id to store a key or run CLI sign-in for.
    pub id: String,

    /// Bind the key to an environment variable instead of storing it (e.g. `OPENAI_API_KEY`).
    #[arg(long, value_name = "VAR")]
    pub env: Option<String>,

    /// Run interactive CLI sign-in (`agy acp --login` or `codex login`) instead of storing an API key.
    #[arg(long)]
    pub cli: bool,

    /// Skip the connectivity test after storing the key.
    #[arg(long)]
    pub no_test: bool,
}

#[derive(Clone, Debug, Args)]
pub struct ProviderTestArgs {
    /// Provider id to test (defaults to the active provider).
    #[arg(conflicts_with = "all")]
    pub id: Option<String>,

    /// Test every enabled provider.
    #[arg(long)]
    pub all: bool,
}

#[derive(Clone, Debug, Args)]
pub struct ProviderOptArgs {
    /// Preset to apply (`optimized` or `passthrough`); omit to show the current policy.
    pub mode: Option<String>,

    /// Distill harness system prompts into compact contracts.
    #[arg(long, value_name = "BOOL")]
    pub prompt_distillation: Option<bool>,
    /// Fold large tool catalogs behind 0-RTT search and namespace hubs.
    #[arg(long, value_name = "BOOL")]
    pub tool_virtualization: Option<bool>,
    /// Heal Code Mode scripts and steer orchestration.
    #[arg(long, value_name = "BOOL")]
    pub code_mode: Option<bool>,
    /// Strip billing headers and terminal noise from prompts and tool output.
    #[arg(long, value_name = "BOOL")]
    pub strip_billing: Option<bool>,
    /// Spill oversized tool output to disk (`true`/`false`; omit to follow the provider's limits).
    #[arg(long, value_name = "BOOL")]
    pub spill: Option<bool>,
    /// Forward only the 10 most recent images (and other media) of a conversation.
    #[arg(long, value_name = "BOOL")]
    pub media_retention: Option<bool>,
}

#[derive(Clone, Debug, Args)]
pub struct CompletionsArgs {
    /// Target shell (`bash`, `zsh`, `fish`, `powershell`, `elvish`).
    #[arg(value_enum)]
    pub shell: Shell,

    /// Binary name to bind completions to (defaults to invoked command name, e.g. `lg` or `liftgate`).
    #[arg(long)]
    pub bin: Option<String>,
}

#[derive(Clone, Debug, Default, Args)]
#[command(
    after_help = "Examples:\n  lg route\n  lg route add coding --strategy weighted --member agy=70 --member openai:gpt-5.4=30 --fallback anthropic\n  lg route show coding\n  lg cx -P route:coding"
)]
pub struct RouteArgs {
    #[command(subcommand)]
    pub action: Option<RouteCommand>,

    /// Emit structured JSON output.
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Clone, Debug, Subcommand)]
pub enum RouteCommand {
    /// List configured orchestration routes, members, and active cooldowns.
    #[command(visible_alias = "ls")]
    List,

    /// Show full configuration, member health, cooldowns, and recent fallbacks for one route.
    #[command(visible_alias = "info")]
    Show(RouteIdArg),

    /// Create or update an orchestration route (`route:<id>`).
    #[command(visible_alias = "set")]
    Add(Box<RouteAddArgs>),

    /// Enable a disabled route.
    Enable(RouteIdArg),

    /// Disable a route without deleting it.
    Disable(RouteIdArg),

    /// Delete a route from `routes.json`.
    #[command(visible_aliases = ["rm", "delete"])]
    Remove(RouteIdArg),

    /// Clear an active in-memory member cooldown on the running gateway.
    #[command(name = "clear-cooldown", visible_aliases = ["unblock", "reset-cooldown"])]
    ClearCooldown(RouteClearCooldownArgs),
}

#[derive(Clone, Debug, Args)]
pub struct RouteIdArg {
    /// Route id (e.g. `coding` or `route:coding`).
    pub id: String,
}

#[derive(Clone, Debug, Args)]
pub struct RouteAddArgs {
    /// Route id (e.g. `coding` or `route:coding`).
    pub id: String,

    /// Selection strategy across primary members (`weighted` or `priority`).
    #[arg(long, default_value = "weighted")]
    pub strategy: String,

    /// Primary member spec: `<provider>[:<model>][=<weight>]` (repeatable, default weight 1).
    #[arg(short = 'm', long = "member")]
    pub members: Vec<String>,

    /// Fallback member spec: `<provider>[:<model>]` (repeatable).
    #[arg(short = 'f', long = "fallback")]
    pub fallbacks: Vec<String>,

    /// Conditions that trigger fallback (`quota_exhausted`, `budget_exceeded`, `rate_limited`).
    #[arg(long = "fallback-on", value_delimiter = ',')]
    pub fallback_on: Vec<String>,

    /// Passive cooldown duration in seconds after a fallback trigger.
    #[arg(long, default_value_t = liftgate_config_defaults::DEFAULT_ROUTE_COOLDOWN_SECS)]
    pub cooldown: u64,

    /// Optional optimization preset override for this route (`optimized` or `passthrough`).
    #[arg(long)]
    pub opt: Option<String>,

    /// Create the route in a disabled state.
    #[arg(long)]
    pub disabled: bool,
}

#[derive(Clone, Debug, Args)]
pub struct RouteClearCooldownArgs {
    /// Provider id whose cooldown should be cleared.
    pub provider_id: String,

    /// Optional model id to narrow cooldown clearing to a single provider:model member.
    #[arg(long)]
    pub model: Option<String>,
}
