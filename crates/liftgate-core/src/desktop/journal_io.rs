use super::*;

pub(super) async fn wait_for_journal_release(path: &Path) {
    // Detached watchers wait for two dead-process samples before releasing the profile.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while path.exists() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub(super) async fn finish_session_journal(
    path: &Path,
    journal: &DesktopSessionJournal,
) -> Result<(), CliError> {
    // A competing opener or stale sweep holds the profile lock only for synchronous file operations.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        match cleanup_session_journal(path, journal) {
            Err(CliError::StateIo { source, .. })
                if source.kind() == std::io::ErrorKind::WouldBlock
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            result => return result,
        }
    }
}

pub(super) fn cleanup_session_journal(
    journal_path: &Path,
    journal: &DesktopSessionJournal,
) -> Result<(), CliError> {
    let _lock = match &journal.payload {
        DesktopSessionPayload::CodexApp {
            disposable: true, ..
        } => None,
        _ => Some(lock_profile_journal(journal_path, journal.kind)?),
    };
    // A detached watcher may arrive after a new launch or an explicit Claude restore.
    match read_journal_file(journal_path) {
        Ok(current) if current.session_id == journal.session_id => {}
        Ok(_) => return Ok(()),
        Err(CliError::StateIo { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(());
        }
        Err(err) => return Err(err),
    }
    match &journal.payload {
        DesktopSessionPayload::CodexApp {
            session_dir,
            disposable: true,
            ..
        } => {
            remove_dir_all_best_effort(session_dir);
        }
        DesktopSessionPayload::CodexProfile { session_dir, .. }
        | DesktopSessionPayload::CodexApp { session_dir, .. } => {
            let home = session_dir.join("codex-home");
            if redirected_codex_home(session_dir, &home) {
                return Err(CliError::StateIo {
                    path: home,
                    source: std::io::Error::other("expected a physical Liftgate profile directory"),
                });
            }
            for name in ["auth.json", "config.toml", "agy-models.json"] {
                let path = home.join(name);
                if let Err(source) = fs::remove_file(&path)
                    && source.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(CliError::StateIo { path, source });
                }
            }
        }
        DesktopSessionPayload::ClaudeDesktop { backups } => restore_claude_desktop_backups(backups),
    }
    fs::remove_file(journal_path).map_err(|source| CliError::StateIo {
        path: journal_path.to_owned(),
        source,
    })
}

pub(super) fn lock_profile_journal(
    journal_path: &Path,
    kind: DesktopKind,
) -> Result<File, CliError> {
    let path = match kind {
        DesktopKind::CodexApp => journal_path.with_extension("lock"),
        DesktopKind::ClaudeDesktop => journal_path.with_file_name("claude-desktop.lock"),
    };
    let open_locked = || {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.try_lock().map_err(std::io::Error::from)?;
        Ok(file)
    };
    open_locked().map_err(|source| CliError::StateIo { path, source })
}

pub(super) fn restore_or_unlink_new_config_file(path: &Path, key_to_strip: &str) {
    let Ok(mut obj) = read_json_object_or_empty(path) else {
        return;
    };
    obj.remove(key_to_strip);
    if obj.is_empty() {
        let _ = fs::remove_file(path);
    } else {
        let _ = write_json_object_atomic(path, &obj, false);
    }
}

pub(super) fn remove_dir_if_empty(dir: &Path) -> std::io::Result<()> {
    let mut iter = fs::read_dir(dir)?;
    if iter.next().is_none() {
        fs::remove_dir(dir)?;
    }
    Ok(())
}

pub(super) fn remove_dir_all_best_effort(dir: &Path) {
    for attempt in 0..3u8 {
        if !dir.exists() || fs::remove_dir_all(dir).is_ok() {
            return;
        }
        if attempt < 2 {
            std::thread::sleep(Duration::from_millis(120));
        }
    }
}

pub(super) fn read_optional_json_key(
    path: &Path,
    key: &str,
) -> Result<(bool, Option<Value>), CliError> {
    if !path.is_file() {
        return Ok((false, None));
    }
    let obj = read_json_object_or_empty(path)?;
    Ok((true, obj.get(key).cloned()))
}

pub(super) fn read_json_object_or_empty(path: &Path) -> Result<Map<String, Value>, CliError> {
    let bytes = match read_bounded_bytes(path, MAX_DESKTOP_CONFIG_BYTES) {
        Ok(b) => b,
        Err(CliError::StateIo { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Map::new());
        }
        Err(err) => return Err(err),
    };
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|source| CliError::StateJson {
        path: path.to_path_buf(),
        source,
    })?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Ok(Map::new()),
    }
}

pub(super) fn patch_json_key_atomic(
    path: &Path,
    key: &str,
    new_value: Option<Value>,
    secret_mode: bool,
) -> Result<(), CliError> {
    let mut obj = read_json_object_or_empty(path)?;
    match new_value {
        Some(v) => {
            obj.insert(key.to_owned(), v);
        }
        None => {
            obj.remove(key);
        }
    }
    write_json_object_atomic(path, &obj, secret_mode)
}

pub(super) fn write_json_object_atomic(
    path: &Path,
    obj: &Map<String, Value>,
    secret_mode: bool,
) -> Result<(), CliError> {
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(obj.clone())).map_err(|source| {
        CliError::StateJson {
            path: path.to_path_buf(),
            source,
        }
    })?;
    bytes.push(b'\n');
    write_file_atomic(path, &bytes, secret_mode)
}

pub(super) fn read_journal_file(path: &Path) -> Result<DesktopSessionJournal, CliError> {
    let bytes = read_bounded_bytes(path, MAX_DESKTOP_CONFIG_BYTES)?;
    serde_json::from_slice(&bytes).map_err(|source| CliError::StateJson {
        path: path.to_path_buf(),
        source,
    })
}

pub(super) fn write_journal_file(
    path: &Path,
    journal: &DesktopSessionJournal,
) -> Result<(), CliError> {
    let mut bytes = serde_json::to_vec_pretty(journal).map_err(|source| CliError::StateJson {
        path: path.to_path_buf(),
        source,
    })?;
    bytes.push(b'\n');
    write_file_atomic(path, &bytes, true)
}

pub(super) fn read_bounded_bytes(path: &Path, limit: u64) -> Result<Vec<u8>, CliError> {
    let file = File::open(path).map_err(|source| CliError::StateIo {
        path: path.to_path_buf(),
        source,
    })?;
    let mut buf = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|source| CliError::StateIo {
            path: path.to_path_buf(),
            source,
        })?;
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > limit {
        return Err(CliError::ConfigFileTooLarge {
            path: path.to_path_buf(),
            limit,
        });
    }
    Ok(buf)
}

pub(super) fn read_bounded_utf8(path: &Path, limit: u64) -> Result<String, CliError> {
    let bytes = read_bounded_bytes(path, limit)?;
    String::from_utf8(bytes).map_err(|source| CliError::StateUtf8 {
        path: path.to_path_buf(),
        source,
    })
}
