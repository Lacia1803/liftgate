use std::fs;
use std::io;
use std::path::{Path, PathBuf};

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

pub const OUTBOUND_PROXY_ENV_KEYS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

/// Resolves the `agy` CLI executable across Windows, Linux, and macOS.
///
/// Discovery priority:
/// 1. Explicit `--agy-bin` / `AGY_BIN` path (if provided; returns `None` if invalid rather than
///    silently falling back to a different binary).
/// 2. Standard `PATH` lookup (`;` on Windows, `:` on Linux/macOS), checking executable bits on Unix
///    and standard executable extensions on Windows.
/// 3. Well-known per-OS installation directories (so `systemd` on Linux, `launchd` on macOS, and
///    GUI/service launchers on Windows work even with a minimal `PATH`).
#[must_use]
pub fn resolve_agy_binary(explicit: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return is_executable_file(&path).then(|| canonicalize_clean(&path));
    }

    if let Some(found) = search_path_entries(split_expanded_path_var()) {
        return Some(found);
    }

    for candidate in platform_default_candidates() {
        if is_executable_file(&candidate) {
            return Some(canonicalize_clean(&candidate));
        }
    }

    None
}

/// Splits the current `PATH` environment variable into directories, expanding `%VAR%` placeholders
/// on Windows when unexpanded user/system registry entries are present.
#[must_use]
pub fn split_expanded_path_var() -> Vec<PathBuf> {
    let Some(path_var) = std::env::var_os("PATH") else {
        return Vec::new();
    };
    #[cfg(windows)]
    {
        std::env::split_paths(&path_var)
            .map(|entry| {
                if let Some(raw) = entry.to_str()
                    && raw.contains('%')
                {
                    return PathBuf::from(expand_percent_env_vars(raw));
                }
                entry
            })
            .collect()
    }
    #[cfg(not(windows))]
    {
        std::env::split_paths(&path_var).collect()
    }
}

/// Expands `%VAR%` tokens using process environment variables, preserving unknown or malformed
/// tokens unchanged.
#[must_use]
pub fn expand_percent_env_vars(input: &str) -> String {
    if !input.contains('%') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some((before, after_first)) = rest.split_once('%') {
        out.push_str(before);
        if let Some((var_name, after_second)) = after_first.split_once('%') {
            if var_name.is_empty() {
                out.push_str("%%");
                rest = after_second;
                continue;
            }
            if !var_name.contains([' ', '\t', '/', '\\'])
                && let Ok(val) = std::env::var(var_name)
            {
                out.push_str(&val);
                rest = after_second;
                continue;
            }
            out.push('%');
            rest = after_first;
        } else {
            out.push('%');
            out.push_str(after_first);
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out
}

fn search_path_entries(dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
    for dir in dirs {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for bin_name in executable_names() {
            let candidate = dir.join(bin_name);
            if is_executable_file(&candidate) {
                return Some(canonicalize_clean(&candidate));
            }
        }
    }
    None
}

#[cfg(windows)]
fn executable_names() -> &'static [&'static str] {
    &["agy.exe", "agy.cmd", "agy.bat"]
}

#[cfg(not(windows))]
fn executable_names() -> &'static [&'static str] {
    &["agy"]
}

/// Checks whether `path` is a regular file (or symlink to one) that is executable by the OS.
#[must_use]
pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
    }

    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn platform_default_candidates() -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(8);

    #[cfg(windows)]
    {
        if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
            let base = PathBuf::from(local_app_data);
            out.push(base.join("agy").join("bin").join("agy.exe"));
            out.push(
                base.join("Programs")
                    .join("Antigravity")
                    .join("bin")
                    .join("agy.exe"),
            );
            out.push(
                base.join("Programs")
                    .join("Antigravity")
                    .join("bin")
                    .join("agy.cmd"),
            );
        }
        if let Some(user_profile) = std::env::var_os("USERPROFILE") {
            let home = PathBuf::from(user_profile);
            out.push(home.join(".antigravity").join("bin").join("agy.exe"));
            out.push(home.join(".local").join("bin").join("agy.exe"));
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Some(home_os) = std::env::var_os("HOME") {
            let home = PathBuf::from(home_os);
            out.push(home.join(".local/bin/agy"));
            out.push(home.join(".antigravity/bin/agy"));
            out.push(home.join("Applications/Antigravity.app/Contents/Resources/app/bin/agy"));
        }
        out.push(PathBuf::from("/opt/homebrew/bin/agy"));
        out.push(PathBuf::from("/usr/local/bin/agy"));
        out.push(PathBuf::from(
            "/Applications/Antigravity.app/Contents/Resources/app/bin/agy",
        ));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(home_os) = std::env::var_os("HOME") {
            let home = PathBuf::from(home_os);
            out.push(home.join(".local/bin/agy"));
            out.push(home.join(".antigravity/bin/agy"));
        }
        out.push(PathBuf::from("/usr/local/bin/agy"));
        out.push(PathBuf::from("/usr/bin/agy"));
        out.push(PathBuf::from("/opt/antigravity/bin/agy"));
        out.push(PathBuf::from("/usr/share/antigravity/bin/agy"));
        out.push(PathBuf::from("/snap/bin/agy"));
    }

    out
}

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

/// Canonicalizes `path` while avoiding Windows `\\?\` verbatim prefixes that some child CLIs mishandle.
#[must_use]
pub fn canonicalize_clean(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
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

/// Ensures `127.0.0.1`, `localhost`, and `::1` are present in a comma-separated `NO_PROXY` value.
#[must_use]
pub fn merge_loopback_no_proxy(existing: Option<&str>) -> String {
    let mut entries: Vec<String> = existing
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    for required in ["127.0.0.1", "localhost", "::1"] {
        if !entries.iter().any(|e| e.eq_ignore_ascii_case(required)) {
            entries.push(required.to_owned());
        }
    }
    entries.join(",")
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
    #[cfg(not(windows))]
    {
        None
    }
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
    fn rejects_missing_explicit_binary() {
        let missing = std::env::temp_dir().join("nonexistent-agy-binary-xyz-999");
        assert!(resolve_agy_binary(Some(missing)).is_none());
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
    fn expands_percent_env_tokens_safely() {
        let path_val = std::env::var("PATH").unwrap_or_default();
        let expanded = expand_percent_env_vars(
            "100% %PATH%/bin/%DEFINITELY_MISSING_VAR_XYZ_999%/%%tail%unclosed",
        );
        assert_eq!(
            expanded,
            format!("100% {path_val}/bin/%DEFINITELY_MISSING_VAR_XYZ_999%/%%tail%unclosed")
        );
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
