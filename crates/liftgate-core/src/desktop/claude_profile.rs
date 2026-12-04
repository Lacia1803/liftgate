use super::*;

// ---------------------------------------------------------------------------
// Claude Desktop 3P Profile Synthesis, Snapshot & Surgical Restore
// ---------------------------------------------------------------------------

#[must_use]
pub fn build_claude_desktop_3p_profile(
    gateway_3p_url: &str,
    api_key: &str,
    primary_model: &str,
    discovered_models: &[DiscoveredModel],
) -> Value {
    let inputs = discovered_models
        .iter()
        .map(|m| liftgate_desktop_catalog::ClaudeDesktopModelInput {
            id: m.id.clone(),
            display_name: m.display_name.clone(),
            context_window: m.context_limits().0,
        })
        .collect();
    liftgate_desktop_catalog::gateway_profile(gateway_3p_url, api_key, primary_model, inputs)
}

pub(super) fn snapshot_claude_desktop_path_sets(
    path_sets: &[ClaudeDesktopPathSet],
) -> Result<Vec<ClaudePathSetBackup>, CliError> {
    let mut backups = Vec::with_capacity(path_sets.len());
    for paths in path_sets {
        let normal_dir_existed = paths.normal_dir.is_dir();
        let threep_dir_existed = paths.threep_dir.is_dir();
        let config_library_existed = paths.config_library_dir.is_dir();

        let (normal_config_existed, prior_normal_deployment_mode) =
            read_optional_json_key(&paths.normal_config_path, "deploymentMode")?;
        let (threep_config_existed, prior_threep_deployment_mode) =
            read_optional_json_key(&paths.threep_config_path, "deploymentMode")?;

        let meta_existed = paths.meta_path.is_file();
        let (prior_applied_id, had_prior_liftgate_entry) = if meta_existed {
            let doc = read_json_object_or_empty(&paths.meta_path)?;
            let applied = doc.get("appliedId").cloned();
            let has_entry = doc
                .get("entries")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter().any(|item| {
                        item.get("id").and_then(Value::as_str)
                            == Some(LIFTGATE_CLAUDE_3P_PROFILE_ID)
                    })
                });
            (applied, has_entry)
        } else {
            (None, false)
        };

        let profile_existed = paths.profile_path.is_file();
        let prior_profile_bytes = if profile_existed {
            Some(read_bounded_bytes(
                &paths.profile_path,
                MAX_DESKTOP_CONFIG_BYTES,
            )?)
        } else {
            None
        };

        backups.push(ClaudePathSetBackup {
            paths: paths.clone(),
            normal_dir_existed,
            threep_dir_existed,
            config_library_existed,
            normal_config_existed,
            prior_normal_deployment_mode,
            threep_config_existed,
            prior_threep_deployment_mode,
            meta_existed,
            prior_applied_id,
            had_prior_liftgate_entry,
            profile_existed,
            prior_profile_bytes,
        });
    }
    Ok(backups)
}

pub(super) fn apply_claude_desktop_3p_profile(
    path_sets: &[ClaudeDesktopPathSet],
    profile_doc: &Value,
) -> Result<(), CliError> {
    let mut profile_bytes =
        serde_json::to_vec_pretty(profile_doc).map_err(|source| CliError::StateJson {
            path: PathBuf::from("liftgate-3p-profile.json"),
            source,
        })?;
    profile_bytes.push(b'\n');

    for paths in path_sets {
        patch_json_key_atomic(
            &paths.normal_config_path,
            "deploymentMode",
            Some(json!("3p")),
            false,
        )?;
        patch_json_key_atomic(
            &paths.threep_config_path,
            "deploymentMode",
            Some(json!("3p")),
            false,
        )?;

        let mut meta_obj = read_json_object_or_empty(&paths.meta_path)?;
        let mut entries = meta_obj
            .remove("entries")
            .and_then(|v| match v {
                Value::Array(arr) => Some(arr),
                _ => None,
            })
            .unwrap_or_default();
        if let Some(existing) = entries
            .iter_mut()
            .find(|e| e.get("id").and_then(Value::as_str) == Some(LIFTGATE_CLAUDE_3P_PROFILE_ID))
            .and_then(Value::as_object_mut)
        {
            existing.insert("name".to_owned(), json!(LIFTGATE_CLAUDE_3P_PROFILE_NAME));
        } else {
            entries.push(json!({
                "id": LIFTGATE_CLAUDE_3P_PROFILE_ID,
                "name": LIFTGATE_CLAUDE_3P_PROFILE_NAME,
            }));
        }
        meta_obj.insert("entries".to_owned(), Value::Array(entries));
        meta_obj.insert("appliedId".to_owned(), json!(LIFTGATE_CLAUDE_3P_PROFILE_ID));
        write_json_object_atomic(&paths.meta_path, &meta_obj, false)?;

        write_file_atomic(&paths.profile_path, &profile_bytes, true)?;
    }
    Ok(())
}

pub(super) fn restore_claude_desktop_backups(backups: &[ClaudePathSetBackup]) {
    for backup in backups {
        // Step 1: Restore or remove Liftgate's profile file.
        if backup.profile_existed {
            if let Some(bytes) = &backup.prior_profile_bytes {
                let _ = write_file_atomic(&backup.paths.profile_path, bytes, true);
            }
        } else {
            let _ = fs::remove_file(&backup.paths.profile_path);
        }

        // Step 2: Restore `_meta.json` while preserving any third-party entries added concurrently.
        if let Ok(mut meta_obj) = read_json_object_or_empty(&backup.paths.meta_path) {
            if !backup.had_prior_liftgate_entry
                && let Some(Value::Array(entries)) = meta_obj.get_mut("entries")
            {
                entries.retain(|e| {
                    e.get("id").and_then(Value::as_str) != Some(LIFTGATE_CLAUDE_3P_PROFILE_ID)
                });
            }
            if meta_obj.get("appliedId").and_then(Value::as_str)
                == Some(LIFTGATE_CLAUDE_3P_PROFILE_ID)
            {
                match &backup.prior_applied_id {
                    Some(prev) => {
                        meta_obj.insert("appliedId".to_owned(), prev.clone());
                    }
                    None => {
                        meta_obj.remove("appliedId");
                    }
                }
            }
            if !backup.meta_existed
                && meta_obj
                    .get("entries")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
            {
                meta_obj.remove("entries");
            }
            if !backup.meta_existed && meta_obj.is_empty() {
                let _ = fs::remove_file(&backup.paths.meta_path);
            } else {
                let _ = write_json_object_atomic(&backup.paths.meta_path, &meta_obj, false);
            }
        }

        if !backup.config_library_existed {
            let _ = remove_dir_if_empty(&backup.paths.config_library_dir);
        }

        // Claude writes conversations and preferences here even on a first launch.
        if !backup.threep_config_existed {
            restore_or_unlink_new_config_file(&backup.paths.threep_config_path, "deploymentMode");
        } else {
            let _ = patch_json_key_atomic(
                &backup.paths.threep_config_path,
                "deploymentMode",
                backup.prior_threep_deployment_mode.clone(),
                false,
            );
        }

        if !backup.threep_dir_existed {
            let _ = remove_dir_if_empty(&backup.paths.threep_dir);
        }

        // Step 4: Surgically restore `Claude/claude_desktop_config.json`, preserving any
        // `mcpServers` or `preferences` changes the user made during the session.
        let threep_still_present = backup.paths.threep_dir.is_dir();
        if !backup.normal_config_existed && !threep_still_present {
            restore_or_unlink_new_config_file(&backup.paths.normal_config_path, "deploymentMode");
            if !backup.normal_dir_existed {
                let _ = remove_dir_if_empty(&backup.paths.normal_dir);
            }
        } else {
            let target_mode = match &backup.prior_normal_deployment_mode {
                Some(prior) => Some(prior.clone()),
                None if threep_still_present => Some(json!("1p")),
                None => None,
            };
            let _ = patch_json_key_atomic(
                &backup.paths.normal_config_path,
                "deploymentMode",
                target_mode,
                false,
            );
        }
    }
}

pub fn force_restore_claude_desktop_sessions(state_paths: &StatePaths) -> Result<usize, CliError> {
    let dir = state_paths.desktop_journals_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(it) => it,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(source) => return Err(CliError::StateIo { path: dir, source }),
    };
    let mut count = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Ok(journal) = read_journal_file(&path)
            && journal.kind == DesktopKind::ClaudeDesktop
        {
            cleanup_session_journal(&path, &journal)?;
            count = count.saturating_add(1);
        }
    }
    Ok(count)
}
