use super::*;

// ---------------------------------------------------------------------------
// Codex App Zero-Pollution Seeding
// ---------------------------------------------------------------------------

pub(super) fn redirected_codex_home(dir: &Path, home: &Path) -> bool {
    [dir, home]
        .into_iter()
        .any(|path| fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()))
}

pub(super) fn native_codex_home() -> Result<PathBuf, CliError> {
    std::env::var_os("CODEX_HOME")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .map_or_else(|| user_home_dir().map(|home| home.join(".codex")), Ok)
}

#[expect(
    clippy::too_many_arguments,
    reason = "isolated CODEX_HOME builder receives validated session parameters directly"
)]
pub fn seed_codex_home(
    codex_home: &Path,
    source_codex_dir: Option<&Path>,
    gateway_base_url: &str,
    primary_model: &str,
    auth_token: &str,
    catalog_bytes: &[u8],
    no_bypass: bool,
    no_code_mode: bool,
    code_mode_only: bool,
) -> Result<(), CliError> {
    fs::create_dir_all(codex_home).map_err(|source| CliError::StateIo {
        path: codex_home.to_path_buf(),
        source,
    })?;

    // Codex may read the generated configuration from a different working directory.
    let codex_home = dunce::canonicalize(codex_home).map_err(|source| CliError::StateIo {
        path: codex_home.to_owned(),
        source,
    })?;
    let catalog_path = codex_home.join("agy-models.json");
    write_file_atomic(&catalog_path, catalog_bytes, false)?;

    let existing_toml = source_codex_dir
        .map(|d| d.join("config.toml"))
        .and_then(|p| read_bounded_utf8(&p, MAX_DESKTOP_CONFIG_BYTES).ok())
        .unwrap_or_default();
    let merged_toml = merge_isolated_codex_app_config_toml(
        &existing_toml,
        gateway_base_url,
        primary_model,
        &catalog_path,
        auth_token,
        no_bypass,
        no_code_mode,
        code_mode_only,
    );
    write_file_atomic(
        &codex_home.join("config.toml"),
        merged_toml.as_bytes(),
        true,
    )?;

    // Always synthesize a clean API-key `auth.json` (`0o600`) paired with
    // `cli_auth_credentials_store = "file"` and `forced_login_method = "api"` in `config.toml`.
    // Copying `~/.codex/auth.json` would leak the user's ChatGPT OAuth session into `app-server`,
    // causing Codex App to sign into their ChatGPT account and spawn remote cloud executors
    // instead of routing through Liftgate.
    let auth_target = codex_home.join("auth.json");
    let mut synthetic_auth = serde_json::to_vec_pretty(&json!({
        "auth_mode": "apikey",
        "OPENAI_API_KEY": auth_token,
    }))
    .map_err(|source| CliError::StateJson {
        path: auth_target.clone(),
        source,
    })?;
    synthetic_auth.push(b'\n');
    write_file_atomic(&auth_target, &synthetic_auth, true)?;

    if let Some(src_dir) = source_codex_dir {
        for doc_name in ["AGENTS.md", "instructions.md"] {
            let src_doc = src_dir.join(doc_name);
            let dest = codex_home.join(doc_name);
            if !dest.exists()
                && let Ok(bytes) = read_bounded_bytes(&src_doc, MAX_USER_DOC_COPY_BYTES)
            {
                let _ = write_file_atomic(&dest, &bytes, false);
            }
        }
    }

    Ok(())
}

// Retain the public entry point used by callers that prepare disposable homes.
pub use seed_codex_home as seed_ephemeral_codex_home;

pub(super) fn is_electron_profile_locked(profile_dir: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;

        let lockfile = profile_dir.join("lockfile");
        if !lockfile.is_file() {
            return false;
        }
        match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&lockfile)
        {
            Ok(_) => false,
            Err(err) => matches!(err.raw_os_error(), Some(32 | 33)),
        }
    }

    #[cfg(unix)]
    {
        let singleton = profile_dir.join("SingletonLock");
        let Ok(target) = fs::read_link(&singleton) else {
            return false;
        };
        let target_str = target.to_string_lossy();
        if let Some(pid_part) = target_str.rsplit('-').next()
            && let Ok(pid) = pid_part.parse::<u32>()
            && pid > 0
        {
            return is_pid_alive(pid);
        }
        !find_running_desktop_pids(DesktopKind::CodexApp, None).is_empty()
    }
}
