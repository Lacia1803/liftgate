use std::fs;
use std::io;
use std::path::PathBuf;

use liftgate_types::config::ProxyUrl;
use thiserror::Error;

/// Failure preparing an isolated ACP session working directory.
#[derive(Debug, Error)]
pub enum SessionCwdError {
    #[error("failed to create isolated session working directory `{}`", path.display())]
    CreateDir {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

pub const CLIENT_ENV_VARS_TO_STRIP: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "OPENAI_BASE_URL",
    "OPENAI_API_KEY",
    "AGY_API_KEY",
    "AGY_GATEWAY_API_KEY",
];

pub use liftgate_proxy_env::{OUTBOUND_PROXY_ENV_KEYS, merge_loopback_no_proxy};

pub use liftgate_executable_path::{
    canonicalize_clean, expand_percent_env_vars, is_executable_file, resolve_agy_binary,
    split_expanded_path_var,
};

/// Prepares an isolated working directory for ACP sessions across Windows, Linux, and macOS.
///
/// On multi-user Unix systems (Linux & macOS), `/tmp` is shared across UIDs; the default directory
/// is therefore scoped by effective UID (`liftgate-cwd-<uid>`) and created with mode `0o700`
/// to prevent cross-user permission collisions.
pub fn prepare_isolated_session_cwd(
    explicit: Option<PathBuf>,
) -> Result<(PathBuf, PathBuf), SessionCwdError> {
    let target = explicit.unwrap_or_else(default_isolated_cwd_path);

    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(&target)
            .map_err(|source| SessionCwdError::CreateDir {
                path: target.clone(),
                source,
            })?;
    }

    #[cfg(not(unix))]
    {
        fs::create_dir_all(&target).map_err(|source| SessionCwdError::CreateDir {
            path: target.clone(),
            source,
        })?;
    }

    let canonical = canonicalize_clean(&target);
    Ok((target, canonical))
}

fn default_isolated_cwd_path() -> PathBuf {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` is thread-safe, infallible, and takes no pointers.
        let uid = unsafe { libc::geteuid() };
        std::env::temp_dir().join(format!("liftgate-cwd-{uid}"))
    }

    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("liftgate-empty-cwd")
    }
}

/// Non-interactive git and third-party Antigravity plugin hygiene variables injected into every
/// supervised `agy` subprocess so hooks never hang on interactive prompts/pagers or spawn
/// detached background plugin auto-updaters (`agy-fast`, npm update-notifier) inside gateway turns.
pub const ACP_CHILD_ISOLATION_ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_PAGER", "cat"),
    ("AGY_FAST_AUTO_UPDATE", "off"),
    ("NO_UPDATE_NOTIFIER", "1"),
];

/// The environment every `agy` subprocess gets: gateway-client variables scrubbed, interactive
/// prompts and plugin updaters off, loopback addresses exempt from proxies, and Liftgate's
/// explicit proxy policy:
/// - `Some(proxy)`: forcibly injects `HTTP_PROXY`, `HTTPS_PROXY`, and `ALL_PROXY`.
/// - `None` (default): clears outbound proxy variables so `agy` connects directly with no proxy.
///
/// No key is both removed and set, so applying `remove` before `set` loses nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AcpChildEnv {
    /// Variables removed from the inherited environment.
    pub remove: Vec<&'static str>,
    /// Variables set on top of it.
    pub set: Vec<(&'static str, String)>,
}

/// Builds the [`AcpChildEnv`] for `agy_proxy`.
#[must_use]
pub fn acp_child_env(agy_proxy: Option<&ProxyUrl>) -> AcpChildEnv {
    let mut remove = CLIENT_ENV_VARS_TO_STRIP.to_vec();
    let mut set: Vec<(&'static str, String)> = ACP_CHILD_ISOLATION_ENV
        .iter()
        .map(|&(key, val)| (key, val.to_owned()))
        .collect();

    let merged_no_proxy = merge_loopback_no_proxy(
        std::env::var("NO_PROXY")
            .ok()
            .or_else(|| std::env::var("no_proxy").ok())
            .as_deref(),
    );
    set.push(("NO_PROXY", merged_no_proxy.clone()));
    set.push(("no_proxy", merged_no_proxy));

    match agy_proxy {
        Some(proxy) => set.extend(
            OUTBOUND_PROXY_ENV_KEYS
                .iter()
                .map(|&key| (key, proxy.as_str().to_owned())),
        ),
        None => remove.extend_from_slice(OUTBOUND_PROXY_ENV_KEYS),
    }
    AcpChildEnv { remove, set }
}

/// Applies [`acp_child_env`] to an `agy` subprocess (`tokio::process::Command`).
pub fn configure_acp_child_env(cmd: &mut tokio::process::Command, agy_proxy: Option<&ProxyUrl>) {
    let AcpChildEnv { remove, set } = acp_child_env(agy_proxy);
    for key in remove {
        cmd.env_remove(key);
    }
    for (key, val) in set {
        cmd.env(key, val);
    }
}

/// Synchronous `std::process::Command` counterpart to [`configure_acp_child_env`].
pub fn configure_acp_std_child_env(cmd: &mut std::process::Command, agy_proxy: Option<&ProxyUrl>) {
    let AcpChildEnv { remove, set } = acp_child_env(agy_proxy);
    for key in remove {
        cmd.env_remove(key);
    }
    for (key, val) in set {
        cmd.env(key, val);
    }
}

/// Opt-in helper detecting an ambient shell or OS HTTP(S) proxy URL when the user explicitly
/// runs `lg proxy system` (never applied automatically by default).
#[must_use]
pub fn detect_system_proxy_url() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Some(val) = std::env::var_os(key)
            .and_then(|v| v.into_string().ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
        {
            return Some(val);
        }
    }
    #[cfg(windows)]
    {
        detect_windows_system_proxy()
    }
    #[cfg(target_os = "macos")]
    {
        detect_macos_system_proxy()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
fn detect_macos_system_proxy() -> Option<String> {
    let out = std::process::Command::new("/usr/sbin/scutil")
        .arg("--proxy")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    parse_macos_scutil_proxy(&stdout)
}

/// Parses `scutil --proxy` dictionary output on macOS, preferring HTTPS CONNECT proxy settings,
/// then HTTP proxy settings, then SOCKS5 proxy settings (`socks5h://`).
#[must_use]
pub fn parse_macos_scutil_proxy(stdout: &str) -> Option<String> {
    // Scoped interface dictionaries can repeat the same keys. System proxy discovery
    // only uses the primary dictionary, just as it ignores per-domain exceptions.
    let mut depth = 0_u32;
    let mut settings = std::collections::BTreeMap::new();
    for line in stdout.lines().map(str::trim) {
        if line.ends_with('{') {
            depth = depth.saturating_add(1);
        } else if line == "}" {
            depth = depth.saturating_sub(1);
        } else if depth == 1
            && let Some((key, value)) = line.split_once(':')
        {
            settings.insert(key.trim(), value.trim());
        }
    }
    for (enabled, proxy, port, scheme) in [
        ("HTTPSEnable", "HTTPSProxy", "HTTPSPort", "http"),
        ("HTTPEnable", "HTTPProxy", "HTTPPort", "http"),
        ("SOCKSEnable", "SOCKSProxy", "SOCKSPort", "socks5h"),
    ] {
        if !settings
            .get(enabled)
            .is_some_and(|v| *v == "1" || v.eq_ignore_ascii_case("true"))
        {
            continue;
        }
        let (Some(&host), Some(port)) = (
            settings.get(proxy),
            settings
                .get(port)
                .and_then(|v| v.parse::<std::num::NonZeroU16>().ok()),
        ) else {
            continue;
        };
        let url = if host.parse::<std::net::Ipv6Addr>().is_ok() {
            format!("{scheme}://[{host}]:{port}")
        } else {
            format!("{scheme}://{host}:{port}")
        };
        if !host.contains(['@', '?', '#'])
            && let Ok(valid) = ProxyUrl::try_new(url)
        {
            return Some(valid.as_str().to_owned());
        }
    }
    None
}

#[cfg(windows)]
fn detect_windows_system_proxy() -> Option<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const REG_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";

    let enable_out = std::process::Command::new("reg")
        .args(["query", REG_KEY, "/v", "ProxyEnable"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !enable_out.status.success() {
        return None;
    }
    let server_out = std::process::Command::new("reg")
        .args(["query", REG_KEY, "/v", "ProxyServer"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !server_out.status.success() {
        return None;
    }

    let enable_str = String::from_utf8_lossy(&enable_out.stdout);
    let server_str = String::from_utf8_lossy(&server_out.stdout);
    parse_windows_registry_proxy(&enable_str, &server_str)
}

#[must_use]
pub fn parse_windows_registry_proxy(enable_stdout: &str, server_stdout: &str) -> Option<String> {
    let enabled = enable_stdout.lines().any(|line| {
        line.contains("ProxyEnable")
            && line
                .split_whitespace()
                .last()
                .is_some_and(|v| v.eq_ignore_ascii_case("0x1") || v == "1")
    });
    if !enabled {
        return None;
    }

    let raw_server = server_stdout.lines().find_map(|line| {
        if !line.contains("ProxyServer") {
            return None;
        }
        line.split_whitespace().last()
    })?;

    let chosen = if raw_server.contains(';') || raw_server.contains('=') {
        let mut https_target = None;
        let mut http_target = None;
        let mut fallback_target = None;
        for part in raw_server
            .split(';')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some((scheme, addr)) = part.split_once('=') {
                match scheme.trim().to_ascii_lowercase().as_str() {
                    "https" => https_target = Some(addr.trim()),
                    "http" => http_target = Some(addr.trim()),
                    _ => {
                        if fallback_target.is_none() {
                            fallback_target = Some(addr.trim());
                        }
                    }
                }
            } else if fallback_target.is_none() {
                fallback_target = Some(part);
            }
        }
        https_target.or(http_target).or(fallback_target)?
    } else {
        raw_server.trim()
    };

    if chosen.is_empty() {
        return None;
    }
    if chosen.contains("://") {
        Some(chosen.to_owned())
    } else {
        Some(format!("http://{chosen}"))
    }
}

/// Waits for an OS termination signal across Windows, Linux, and macOS so the HTTP server can
/// drain in-flight requests and cleanly tear down the `agy acp` process tree.
pub async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut sigint = signal(SignalKind::interrupt()).ok();
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();

        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("received ctrl-c, initiating graceful shutdown");
            }
            _ = recv_opt_unix_signal(&mut sigint), if sigint.is_some() => {
                tracing::info!("received SIGINT, initiating graceful shutdown");
            }
            _ = recv_opt_unix_signal(&mut sigterm), if sigterm.is_some() => {
                tracing::info!("received SIGTERM, initiating graceful shutdown");
            }
            _ = recv_opt_unix_signal(&mut sighup), if sighup.is_some() => {
                tracing::info!("received SIGHUP, initiating graceful shutdown");
            }
        }
    }

    #[cfg(windows)]
    {
        use tokio::signal::windows::{ctrl_break, ctrl_close, ctrl_shutdown};

        let mut on_break = ctrl_break().ok();
        let mut on_close = ctrl_close().ok();
        let mut on_shutdown = ctrl_shutdown().ok();

        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("received CTRL_C_EVENT, initiating graceful shutdown");
            }
            _ = recv_opt_win_break(&mut on_break), if on_break.is_some() => {
                tracing::info!("received CTRL_BREAK_EVENT, initiating graceful shutdown");
            }
            _ = recv_opt_win_close(&mut on_close), if on_close.is_some() => {
                tracing::info!("received CTRL_CLOSE_EVENT, initiating graceful shutdown");
            }
            _ = recv_opt_win_shutdown(&mut on_shutdown), if on_shutdown.is_some() => {
                tracing::info!("received CTRL_SHUTDOWN_EVENT, initiating graceful shutdown");
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(unix)]
async fn recv_opt_unix_signal(sig: &mut Option<tokio::signal::unix::Signal>) {
    if let Some(s) = sig {
        let _ = s.recv().await;
    }
}

#[cfg(windows)]
async fn recv_opt_win_break(sig: &mut Option<tokio::signal::windows::CtrlBreak>) {
    if let Some(s) = sig {
        let _ = s.recv().await;
    }
}

#[cfg(windows)]
async fn recv_opt_win_close(sig: &mut Option<tokio::signal::windows::CtrlClose>) {
    if let Some(s) = sig {
        let _ = s.recv().await;
    }
}

#[cfg(windows)]
async fn recv_opt_win_shutdown(sig: &mut Option<tokio::signal::windows::CtrlShutdown>) {
    if let Some(s) = sig {
        let _ = s.recv().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepares_isolated_cwd_cleanly() {
        let custom = std::env::temp_dir().join("liftgate-platform-test");
        let (_, canonical) = prepare_isolated_session_cwd(Some(custom.clone())).unwrap();
        assert!(canonical.is_dir());
        let _ = fs::remove_dir(&custom);
    }

    #[test]
    fn parses_windows_registry_proxy_variants() {
        let enabled_out = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings\r\n    ProxyEnable    REG_DWORD    0x1\r\n";
        let disabled_out = "\r\nHKEY_CURRENT_USER\\Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings\r\n    ProxyEnable    REG_DWORD    0x0\r\n";
        let simple_srv = "    ProxyServer    REG_SZ    127.0.0.1:10811\r\n";
        let multi_srv = "    ProxyServer    REG_SZ    http=127.0.0.1:8080;https=127.0.0.1:8443\r\n";

        assert_eq!(
            parse_windows_registry_proxy(enabled_out, simple_srv).as_deref(),
            Some("http://127.0.0.1:10811")
        );
        assert_eq!(
            parse_windows_registry_proxy(enabled_out, multi_srv).as_deref(),
            Some("http://127.0.0.1:8443")
        );
        assert!(parse_windows_registry_proxy(disabled_out, simple_srv).is_none());
    }

    #[test]
    fn parses_macos_scutil_proxy_variants() {
        let https_and_socks = "\
<dictionary> {
  ExceptionsList : <array> {
    0 : *.local
    1 : 169.254/16
  }
  FTPPassive : 1
  HTTPEnable : 1
  HTTPPort : 7890
  HTTPProxy : 127.0.0.1
  HTTPSEnable : 1
  HTTPSPort : 7897
  HTTPSProxy : 127.0.0.1
  SOCKSEnable : 1
  SOCKSPort : 7891
  SOCKSProxy : ::1
  __SCOPED__ : <dictionary> {
    en1 : <dictionary> {
      HTTPSPort : 1234
    }
  }
}
";
        assert_eq!(
            parse_macos_scutil_proxy(https_and_socks).as_deref(),
            Some("http://127.0.0.1:7897")
        );

        let socks_only = "\
<dictionary> {
  HTTPEnable : 0
  HTTPSEnable : 0
  SOCKSEnable : 1
  SOCKSPort : 1080
  SOCKSProxy : ::1
}
";
        assert_eq!(
            parse_macos_scutil_proxy(socks_only).as_deref(),
            Some("socks5h://[::1]:1080")
        );

        let disabled =
            "<dictionary> {\n  HTTPEnable : 0\n  HTTPSEnable : 0\n  SOCKSEnable : 0\n}\n";
        assert!(parse_macos_scutil_proxy(disabled).is_none());
    }

    #[test]
    fn configures_acp_child_env_isolation_and_proxy_cleanly() {
        let mut cmd = std::process::Command::new("agy");
        configure_acp_std_child_env(&mut cmd, None);
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(
            envs.get("AGY_FAST_AUTO_UPDATE").and_then(Option::as_deref),
            Some("off")
        );
        assert_eq!(
            envs.get("GIT_TERMINAL_PROMPT").and_then(Option::as_deref),
            Some("0")
        );
        assert_eq!(
            envs.get("GIT_PAGER").and_then(Option::as_deref),
            Some("cat")
        );
        assert_eq!(
            envs.get("NO_UPDATE_NOTIFIER").and_then(Option::as_deref),
            Some("1")
        );
        assert_eq!(envs.get("ANTHROPIC_BASE_URL"), Some(&None));
        assert_eq!(envs.get("HTTPS_PROXY"), Some(&None));
    }
}
