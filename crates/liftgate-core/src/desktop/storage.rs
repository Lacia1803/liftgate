use super::*;
use liftgate_launcher_history::{LauncherInventory, LauncherStorage, recent_codex_threads};

/// Only inspect known directories. The dashboard never opens transcripts, databases or vaults.
pub(crate) fn launcher_storage(
    state: &StatePaths,
    local_titles: bool,
) -> Result<LauncherInventory, CliError> {
    let home = user_home_dir()?;
    let sessions = state.desktop_dir().join("sessions");
    let mut rows = Vec::new();
    let mut add = |launcher, path: PathBuf| {
        rows.push(LauncherStorage {
            launcher,
            present: path.is_dir(),
            recent: (local_titles && matches!(launcher, "cx" | "cxa"))
                .then(|| recent_codex_threads(&path).ok())
                .flatten(),
            path,
            profile_id: None,
        });
    };
    add(
        "cxa",
        sessions.join(DEFAULT_CODEX_PROFILE).join("codex-home"),
    );
    add("cx", native_codex_home()?);
    for paths in resolve_claude_desktop_path_sets()? {
        add("cd", paths.threep_dir);
    }
    let env_dir = |name| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    add(
        "cc",
        env_dir("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude")),
    );
    add(
        "oc",
        env_dir("XDG_DATA_HOME")
            .unwrap_or_else(|| home.join(".local/share"))
            .join("opencode"),
    );
    for (launcher, config) in [
        (
            "omp",
            crate::config_sync::resolve_omp_paths(true, None)?.config_path,
        ),
        (
            "pi",
            crate::config_sync::resolve_pi_paths(true, None)?.config_path,
        ),
        (
            "dsh",
            crate::config_sync::resolve_dsh_paths(true, None)?.config_path,
        ),
    ] {
        if let Some(dir) = config.parent() {
            add(launcher, dir.to_owned());
        }
    }
    let root = canonicalize_clean(state.root());
    let command_prefix = if root == canonicalize_clean(&home.join(".liftgate")) {
        "lg".to_owned()
    } else {
        // Copyable in the host's POSIX shell or PowerShell even when the path contains quotes.
        let quote = if cfg!(windows) { "''" } else { "'\\''" };
        format!(
            "lg --state-dir '{}'",
            root.to_string_lossy().replace('\'', quote)
        )
    };
    let mut inventory = LauncherInventory {
        command_prefix,
        directories: rows,
        more_profiles: false,
    };
    inventory
        .include_saved_profiles(&sessions)
        .map_err(|source| CliError::StateIo {
            path: sessions,
            source,
        })?;
    Ok(inventory)
}
