use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AliasActionStatus {
    Installed,
    AlreadyActive,
    Removed,
    NotPresent,
}

#[derive(Clone, Debug, Serialize)]
pub struct AliasOutcome {
    pub status: AliasActionStatus,
    pub stem: String,
    pub target_path: PathBuf,
    pub strategy: Option<&'static str>,
    pub dir_in_path: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct AliasStatusReport {
    pub stem: String,
    pub source_cli_exe: Option<PathBuf>,
    pub target_path: PathBuf,
    pub installed: bool,
    pub matches_source: bool,
    pub dir_in_path: bool,
}

fn resolve_cli_source_exe_for_alias() -> Result<PathBuf, CliError> {
    std::env::current_exe().map_err(|source| CliError::StateIo {
        path: PathBuf::from("current_exe"),
        source,
    })
}

pub fn inspect_alias_status(name: &str, dir: Option<&Path>) -> Result<AliasStatusReport, CliError> {
    let stem = validate_alias_stem(name)?;
    let source_cli_exe = resolve_cli_source_exe_for_alias().ok();
    let fallback_exe = std::env::current_exe().ok();
    let dest_dir = match dir {
        Some(d) => d.to_path_buf(),
        None => source_cli_exe
            .as_deref()
            .or(fallback_exe.as_deref())
            .and_then(Path::parent)
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf),
    };
    let target_path = alias_binary_path(&dest_dir, &stem);
    let installed = target_path.is_file();
    let matches_source = installed
        && source_cli_exe
            .as_deref()
            .is_some_and(|src| canonicalize_clean(&target_path) == canonicalize_clean(src));
    let dir_in_path = is_dir_in_path(&dest_dir);
    Ok(AliasStatusReport {
        stem,
        source_cli_exe,
        target_path,
        installed,
        matches_source,
        dir_in_path,
    })
}

pub fn execute_alias(args: &AliasArgs) -> Result<AliasOutcome, CliError> {
    let stem = validate_alias_stem(&args.name)?;
    if args.uninstall {
        let dest_dir = match &args.dir {
            Some(dir) => dir.clone(),
            None => resolve_cli_source_exe_for_alias()
                .ok()
                .or_else(|| std::env::current_exe().ok())
                .and_then(|p| p.parent().map(Path::to_path_buf))
                .unwrap_or_else(|| PathBuf::from(".")),
        };
        let target_path = alias_binary_path(&dest_dir, &stem);
        let dummy_src = target_path.clone();
        return install_or_remove_alias(&dummy_src, &target_path, &stem, args.force, true);
    }
    let exe = resolve_cli_source_exe_for_alias()?;
    let dest_dir = match &args.dir {
        Some(dir) => dir.clone(),
        None => exe
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(".")),
    };
    let target_path = alias_binary_path(&dest_dir, &stem);
    install_or_remove_alias(&exe, &target_path, &stem, args.force, false)
}

pub(super) fn validate_alias_stem(raw: &str) -> Result<String, CliError> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_suffix(".exe")
        .or_else(|| trimmed.strip_suffix(".EXE"))
        .unwrap_or(trimmed);
    let valid = !stripped.is_empty()
        && stripped
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid {
        return Err(CliError::InvalidAliasName {
            name: raw.to_owned(),
        });
    }
    Ok(stripped.to_owned())
}

pub(super) fn alias_binary_path(dir: &Path, stem: &str) -> PathBuf {
    if cfg!(windows) {
        dir.join(format!("{stem}.exe"))
    } else {
        dir.join(stem)
    }
}

fn is_dir_in_path(dir: &Path) -> bool {
    let clean_dir = canonicalize_clean(dir);
    split_expanded_path_var()
        .into_iter()
        .any(|p| canonicalize_clean(&p) == clean_dir)
}

pub(super) fn install_or_remove_alias(
    source_exe: &Path,
    target_path: &Path,
    stem: &str,
    force: bool,
    uninstall: bool,
) -> Result<AliasOutcome, CliError> {
    let clean_source = canonicalize_clean(source_exe);
    if uninstall {
        if !target_path.exists() {
            return Ok(AliasOutcome {
                status: AliasActionStatus::NotPresent,
                stem: stem.to_owned(),
                target_path: target_path.to_path_buf(),
                strategy: None,
                dir_in_path: target_path.parent().is_some_and(is_dir_in_path),
            });
        }
        fs::remove_file(target_path).map_err(|source| CliError::StateIo {
            path: target_path.to_path_buf(),
            source,
        })?;
        return Ok(AliasOutcome {
            status: AliasActionStatus::Removed,
            stem: stem.to_owned(),
            target_path: target_path.to_path_buf(),
            strategy: None,
            dir_in_path: target_path.parent().is_some_and(is_dir_in_path),
        });
    }

    if let Some(parent) = target_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| CliError::StateIo {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    if target_path.exists() {
        let clean_target = canonicalize_clean(target_path);
        if clean_target == clean_source {
            let dir_in_path = clean_target.parent().is_some_and(is_dir_in_path);
            return Ok(AliasOutcome {
                status: AliasActionStatus::AlreadyActive,
                stem: stem.to_owned(),
                target_path: clean_target,
                strategy: None,
                dir_in_path,
            });
        }
        if !force {
            return Err(CliError::AliasTargetExists {
                path: target_path.to_path_buf(),
            });
        }
        fs::remove_file(target_path).map_err(|source| CliError::StateIo {
            path: target_path.to_path_buf(),
            source,
        })?;
    }

    let strategy = link_or_copy_executable(&clean_source, target_path)?;
    let resolved_target = canonicalize_clean(target_path);
    let dir_in_path = resolved_target.parent().is_some_and(is_dir_in_path);
    Ok(AliasOutcome {
        status: AliasActionStatus::Installed,
        stem: stem.to_owned(),
        target_path: resolved_target,
        strategy: Some(strategy),
        dir_in_path,
    })
}

fn link_or_copy_executable(
    source_exe: &Path,
    target_path: &Path,
) -> Result<&'static str, CliError> {
    #[cfg(unix)]
    {
        if std::os::unix::fs::symlink(source_exe, target_path).is_ok() {
            return Ok("symbolic link");
        }
    }
    if fs::hard_link(source_exe, target_path).is_ok() {
        return Ok("hard link (zero extra disk space)");
    }
    fs::copy(source_exe, target_path).map_err(|source| CliError::StateIo {
        path: target_path.to_path_buf(),
        source,
    })?;
    Ok("standalone binary copy")
}
