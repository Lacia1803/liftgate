use super::*;

/// Best-effort startup cleanup for Windows `.old-upgrade` backup files left behind by
/// a previous in-place self-upgrade after the old process exited.
pub fn sweep_stale_backups() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = exe.parent() else {
        return;
    };
    sweep_stale_backups_in_dir(dir);
}

pub(super) fn sweep_stale_backups_in_dir(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.contains(BACKUP_MARKER) {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Returns the packaged bundle description when `current_exe` is running from inside a
/// read-only or code-signed desktop bundle (such as a Linux AppImage mount or macOS `.app`)
/// where raw-binary in-place replacement would fail or corrupt the bundle.
#[must_use]
pub fn detect_packaged_bundle_kind(current_exe: &Path) -> Option<&'static str> {
    detect_packaged_bundle_kind_with_env(
        current_exe,
        std::env::var_os("APPIMAGE").as_deref(),
        std::env::var_os("APPDIR").as_deref(),
    )
}

pub(super) fn detect_packaged_bundle_kind_with_env(
    current_exe: &Path,
    appimage: Option<&OsStr>,
    appdir: Option<&OsStr>,
) -> Option<&'static str> {
    let normalized = current_exe.to_string_lossy().replace('\\', "/");
    for segment in normalized.split('/') {
        if segment.starts_with(".mount_") || segment.starts_with("appimage_extracted_") {
            return Some("an AppImage runtime mount");
        }
    }

    if let Some(raw_appdir) = appdir.filter(|v| !v.is_empty()) {
        let appdir_path = Path::new(raw_appdir);
        if current_exe.starts_with(appdir_path) {
            return Some("an AppImage runtime mount");
        }
        if let (Ok(canon_exe), Ok(canon_dir)) =
            (fs::canonicalize(current_exe), fs::canonicalize(appdir_path))
            && canon_exe.starts_with(&canon_dir)
        {
            return Some("an AppImage runtime mount");
        }
    }

    if let Some(raw_appimage) = appimage.filter(|v| !v.is_empty()) {
        let outer = Path::new(raw_appimage);
        if current_exe != outer && normalized.contains("/usr/bin/") {
            return Some("an AppImage runtime mount");
        }
    }

    if let Some(macos_dir) = current_exe.parent()
        && macos_dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("MacOS"))
        && let Some(contents_dir) = macos_dir.parent()
        && contents_dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("Contents"))
        && let Some(bundle_dir) = contents_dir.parent()
        && bundle_dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| {
                Path::new(n)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
            })
    {
        return Some("a signed macOS .app bundle");
    }

    None
}

pub async fn execute_upgrade(
    state_paths: &StatePaths,
    args: &UpgradeArgs,
    current_exe: &Path,
) -> Result<UpgradeOutcome, CliError> {
    execute_upgrade_with_progress(state_paths, args, current_exe, None).await
}

pub(crate) enum IdleSelfUpgradeOutcome {
    UpToDate {
        current_version: String,
        latest_version: String,
    },
    SkippedPackagedBundle {
        current_version: String,
        bundle_kind: &'static str,
    },
    DeferredBusy {
        current_version: String,
        target_version: String,
    },
    Installed {
        from_version: String,
        to_version: String,
        liftgate_exe: PathBuf,
    },
}

/// Checks GitHub Releases while idle, stages and verifies `SHA256SUMS` + `--version`, re-checks
/// `is_idle` right before modifying disk binaries, and atomically replaces `liftgate` and `lg`
/// without stopping the caller process (allowing a managed daemon to spawn a detached respawn helper).
pub(crate) async fn stage_and_install_upgrade_if_idle<F>(
    state_paths: &StatePaths,
    args: &UpgradeArgs,
    current_exe: &Path,
    mut is_idle: F,
) -> Result<IdleSelfUpgradeOutcome, CliError>
where
    F: FnMut() -> bool,
{
    validate_repo_slug(&args.repo)?;
    if let Some(bundle_kind) = detect_packaged_bundle_kind(current_exe) {
        return Ok(IdleSelfUpgradeOutcome::SkippedPackagedBundle {
            current_version: CURRENT_VERSION_RAW.to_owned(),
            bundle_kind,
        });
    }
    let desired_target = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(COMPILE_TARGET);
    validate_target_triple(desired_target)?;

    let plan = resolve_release_plan(
        &args.repo,
        None,
        desired_target,
        args.proxy.as_deref(),
        args.base_url.as_deref(),
    )
    .await?;

    let target_ver_str = plan
        .tag
        .strip_prefix('v')
        .or_else(|| plan.tag.strip_prefix('V'))
        .unwrap_or(&plan.tag)
        .to_owned();
    let current_sem = SemVer::parse(CURRENT_VERSION_RAW);
    let target_sem = SemVer::parse(&plan.tag);
    let cmp = match (&current_sem, &target_sem) {
        (Some(cur), Some(tgt)) => cur.cmp(tgt),
        _ if CURRENT_VERSION_RAW == target_ver_str => Ordering::Equal,
        _ => Ordering::Less,
    };
    if cmp != Ordering::Less {
        return Ok(IdleSelfUpgradeOutcome::UpToDate {
            current_version: CURRENT_VERSION_RAW.to_owned(),
            latest_version: target_ver_str,
        });
    }
    if !is_idle() {
        return Ok(IdleSelfUpgradeOutcome::DeferredBusy {
            current_version: CURRENT_VERSION_RAW.to_owned(),
            target_version: target_ver_str,
        });
    }

    let stage = StageDirGuard::create(state_paths)?;
    let sums_bytes = fetch_bytes_bounded(
        &plan.checksums_url,
        MAX_METADATA_BYTES,
        FETCH_METADATA_TIMEOUT,
        args.proxy.as_deref(),
        false,
    )
    .await?;
    let sums_text = String::from_utf8_lossy(&sums_bytes);
    let expected_sha256 =
        lookup_sha256_in_sums(&sums_text, &plan.archive_name).ok_or_else(|| {
            CliError::UpgradeArchive {
                asset: plan.archive_name.clone(),
                source: ArchiveError::MissingChecksumEntry {
                    tag: plan.tag.clone(),
                    asset: plan.archive_name.clone(),
                },
            }
        })?;
    if let Some(api_digest) = &plan.api_sha256
        && !api_digest.eq_ignore_ascii_case(&expected_sha256)
    {
        return Err(CliError::UpgradeChecksumMismatch {
            asset: plan.archive_name.clone(),
            expected: expected_sha256,
            actual: api_digest.clone(),
        });
    }

    let archive_path = stage.path.join(&plan.archive_name);
    download_url_to_path_with_progress(
        &plan.archive_url,
        &archive_path,
        MAX_ARCHIVE_BYTES,
        FETCH_ARCHIVE_TIMEOUT,
        args.proxy.as_deref(),
        None,
    )
    .await?;

    let actual_sha256 = compute_file_sha256(&archive_path)?;
    if !actual_sha256.eq_ignore_ascii_case(&expected_sha256) {
        return Err(CliError::UpgradeChecksumMismatch {
            asset: plan.archive_name.clone(),
            expected: expected_sha256,
            actual: actual_sha256,
        });
    }

    let staged = unpack_release_binaries(&archive_path, &plan.archive_name, &stage.path)?;
    if plan.target_triple == COMPILE_TARGET {
        smoke_check_staged_binary(&staged.liftgate_bin).await?;
    }
    let install_targets = plan_install_targets(current_exe, &staged, &plan.target_triple);
    verify_install_targets_writable(&install_targets)?;

    if !is_idle() {
        return Ok(IdleSelfUpgradeOutcome::DeferredBusy {
            current_version: CURRENT_VERSION_RAW.to_owned(),
            target_version: target_ver_str,
        });
    }

    let mut rollback_copies: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(install_targets.len());
    for (idx, (staged_src, dest_path)) in install_targets.iter().enumerate() {
        let prev_copy = stage.path.join(format!("rollback-{idx}.bin"));
        let had_prev =
            dest_path.is_file() && copy_executable_with_sync(dest_path, &prev_copy).is_ok();
        if let Err(err) = replace_executable_atomic(staged_src, dest_path) {
            for (saved_src, orig_dest) in rollback_copies.iter().rev() {
                let _ = replace_executable_atomic(saved_src, orig_dest);
            }
            return Err(err);
        }
        if had_prev {
            rollback_copies.push((prev_copy, dest_path.clone()));
        }
    }

    let liftgate_exe = install_targets
        .iter()
        .find(|(_, dest)| {
            dest.file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("liftgate"))
        })
        .or_else(|| install_targets.first())
        .map_or_else(|| current_exe.to_path_buf(), |(_, dest)| dest.clone());

    Ok(IdleSelfUpgradeOutcome::Installed {
        from_version: CURRENT_VERSION_RAW.to_owned(),
        to_version: target_ver_str,
        liftgate_exe,
    })
}

pub async fn execute_upgrade_with_progress(
    state_paths: &StatePaths,
    args: &UpgradeArgs,
    current_exe: &Path,
    progress: Option<watch::Sender<TransferProgress>>,
) -> Result<UpgradeOutcome, CliError> {
    let progress_tx = progress.as_ref();
    validate_repo_slug(&args.repo)?;
    let requested_tag = match args
        .version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(normalize_tag_input(raw)?),
        None => None,
    };
    let desired_target = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(COMPILE_TARGET);
    validate_target_triple(desired_target)?;

    if !args.check
        && let Some(bundle_kind) = detect_packaged_bundle_kind(current_exe)
    {
        let release_url = match &requested_tag {
            Some(tag) => format!("https://github.com/{}/releases/tag/{tag}", args.repo.trim()),
            None => format!("https://github.com/{}/releases", args.repo.trim()),
        };
        return Err(CliError::UpgradePackagedBundle {
            bundle_kind,
            exe_path: current_exe.to_path_buf(),
            release_url,
        });
    }

    emit_progress(
        progress_tx,
        TransferProgress::checking(format!("Querying GitHub Releases ({})…", args.repo)),
    );
    let plan = resolve_release_plan(
        &args.repo,
        requested_tag.as_deref(),
        desired_target,
        args.proxy.as_deref(),
        args.base_url.as_deref(),
    )
    .await?;

    let target_ver_str = plan
        .tag
        .strip_prefix('v')
        .or_else(|| plan.tag.strip_prefix('V'))
        .unwrap_or(&plan.tag)
        .to_owned();
    let current_sem = SemVer::parse(CURRENT_VERSION_RAW);
    let target_sem = SemVer::parse(&plan.tag);

    let cmp = match (&current_sem, &target_sem) {
        (Some(cur), Some(tgt)) => cur.cmp(tgt),
        _ if CURRENT_VERSION_RAW == target_ver_str => Ordering::Equal,
        _ => Ordering::Less,
    };
    let update_available = cmp == Ordering::Less;

    if args.check {
        let status = match cmp {
            Ordering::Less => "update_available",
            Ordering::Equal => "up_to_date",
            Ordering::Greater => "ahead_of_release",
        };
        return Ok(UpgradeOutcome {
            status,
            current_version: CURRENT_VERSION_RAW.to_owned(),
            target_version: target_ver_str,
            tag: plan.tag,
            update_available,
            upgraded: false,
            target_triple: plan.target_triple,
            archive_name: plan.archive_name,
            archive_url: plan.archive_url,
            archive_size_bytes: plan.archive_size,
            sha256: plan.api_sha256,
            release_url: plan.release_url,
            published_at: plan.published_at,
            installed_binaries: Vec::new(),
            daemon_restarted: false,
            repo: plan.repo,
            release_title: plan.release_title,
            prerelease: plan.prerelease,
            notes_excerpt: plan.notes_excerpt,
        });
    }

    // Skip download when already up-to-date (or ahead on latest) unless `--force` or explicit `--version` downgrade.
    if !args.force {
        if cmp == Ordering::Equal {
            return Ok(UpgradeOutcome {
                status: "up_to_date",
                current_version: CURRENT_VERSION_RAW.to_owned(),
                target_version: target_ver_str,
                tag: plan.tag,
                update_available: false,
                upgraded: false,
                target_triple: plan.target_triple,
                archive_name: plan.archive_name,
                archive_url: plan.archive_url,
                archive_size_bytes: plan.archive_size,
                sha256: plan.api_sha256,
                release_url: plan.release_url,
                published_at: plan.published_at,
                installed_binaries: Vec::new(),
                daemon_restarted: false,
                repo: plan.repo,
                release_title: plan.release_title,
                prerelease: plan.prerelease,
                notes_excerpt: plan.notes_excerpt,
            });
        }
        if cmp == Ordering::Greater && requested_tag.is_none() {
            return Ok(UpgradeOutcome {
                status: "ahead_of_release",
                current_version: CURRENT_VERSION_RAW.to_owned(),
                target_version: target_ver_str,
                tag: plan.tag,
                update_available: false,
                upgraded: false,
                target_triple: plan.target_triple,
                archive_name: plan.archive_name,
                archive_url: plan.archive_url,
                archive_size_bytes: plan.archive_size,
                sha256: plan.api_sha256,
                release_url: plan.release_url,
                published_at: plan.published_at,
                installed_binaries: Vec::new(),
                daemon_restarted: false,
                repo: plan.repo,
                release_title: plan.release_title,
                prerelease: plan.prerelease,
                notes_excerpt: plan.notes_excerpt,
            });
        }
    }

    let stage = StageDirGuard::create(state_paths)?;
    let (staged, verified_sha256) =
        async {
            emit_progress(
                progress_tx,
                TransferProgress::stage(
                    TransferStage::Checking,
                    format!("Fetching SHA256SUMS for {}…", plan.tag),
                    Some(plan.archive_name.clone()),
                    Some(plan.tag.clone()),
                ),
            );
            let sums_bytes = fetch_bytes_bounded(
                &plan.checksums_url,
                MAX_METADATA_BYTES,
                FETCH_METADATA_TIMEOUT,
                args.proxy.as_deref(),
                false,
            )
            .await?;
            let sums_text = String::from_utf8_lossy(&sums_bytes);
            let expected_sha256 = lookup_sha256_in_sums(&sums_text, &plan.archive_name)
                .ok_or_else(|| CliError::UpgradeArchive {
                    asset: plan.archive_name.clone(),
                    source: ArchiveError::MissingChecksumEntry {
                        tag: plan.tag.clone(),
                        asset: plan.archive_name.clone(),
                    },
                })?;

            if let Some(api_digest) = &plan.api_sha256
                && !api_digest.eq_ignore_ascii_case(&expected_sha256)
            {
                return Err(CliError::UpgradeChecksumMismatch {
                    asset: plan.archive_name.clone(),
                    expected: expected_sha256,
                    actual: api_digest.clone(),
                });
            }

            let archive_path = stage.path.join(&plan.archive_name);
            let dl_ctx = progress_tx.map(|tx| DownloadProgressContext {
                tx,
                asset_name: plan.archive_name.clone(),
                target_version: Some(plan.tag.clone()),
                known_total_bytes: plan.archive_size,
            });
            download_url_to_path_with_progress(
                &plan.archive_url,
                &archive_path,
                MAX_ARCHIVE_BYTES,
                FETCH_ARCHIVE_TIMEOUT,
                args.proxy.as_deref(),
                dl_ctx.as_ref(),
            )
            .await?;

            emit_progress(
                progress_tx,
                TransferProgress::stage(
                    TransferStage::Verifying,
                    format!("Verifying SHA-256 checksum of {}…", plan.archive_name),
                    Some(plan.archive_name.clone()),
                    Some(plan.tag.clone()),
                ),
            );
            let actual_sha256 = compute_file_sha256(&archive_path)?;
            if !actual_sha256.eq_ignore_ascii_case(&expected_sha256) {
                return Err(CliError::UpgradeChecksumMismatch {
                    asset: plan.archive_name.clone(),
                    expected: expected_sha256,
                    actual: actual_sha256,
                });
            }

            emit_progress(
                progress_tx,
                TransferProgress::stage(
                    TransferStage::Extracting,
                    format!("Unpacking release binaries from {}…", plan.archive_name),
                    Some(plan.archive_name.clone()),
                    Some(plan.tag.clone()),
                ),
            );
            let unpacked = unpack_release_binaries(&archive_path, &plan.archive_name, &stage.path)?;
            if plan.target_triple == COMPILE_TARGET {
                emit_progress(
                    progress_tx,
                    TransferProgress::stage(
                        TransferStage::Testing,
                        "Running `--version` smoke check on staged binaries…",
                        Some(plan.archive_name.clone()),
                        Some(plan.tag.clone()),
                    ),
                );
                smoke_check_staged_binary(&unpacked.liftgate_bin).await?;
            }
            Ok::<(StagedBinaries, String), CliError>((unpacked, actual_sha256))
        }
        .await?;

    emit_progress(
        progress_tx,
        TransferProgress::stage(
            TransferStage::Installing,
            format!("Installing {} & updating background gateway…", plan.tag),
            Some(plan.archive_name.clone()),
            Some(plan.tag.clone()),
        ),
    );
    // Check if a managed background daemon is running so we unlock `liftgate.exe` on Windows
    // and bring the daemon back online running the newly installed version.
    let install_targets = plan_install_targets(current_exe, &staged, &plan.target_triple);
    verify_install_targets_writable(&install_targets)?;

    let previous = if args.no_restart {
        None
    } else {
        daemon::stop_registered_daemon(state_paths).await?
    };

    let mut installed_paths = Vec::with_capacity(install_targets.len());
    let mut install_err: Option<CliError> = None;
    for (staged_src, dest_path) in &install_targets {
        match replace_executable_atomic(staged_src, dest_path) {
            Ok(()) => installed_paths.push(dest_path.display().to_string()),
            Err(err) => {
                install_err = Some(err);
                break;
            }
        }
    }
    if let Some(err) = install_err {
        if let Some(previous) = previous {
            let serve_cfg = daemon::serve_args_from_daemon_state(&previous);
            let _ = daemon::start_daemon_with_exe(state_paths, Some(current_exe), serve_cfg, false)
                .await;
        }
        return Err(err);
    }

    let mut daemon_restarted = false;
    if let Some(previous) = previous {
        let new_daemon_exe = install_targets
            .iter()
            .find(|(_, dest)| {
                dest.file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case("liftgate"))
            })
            .or_else(|| install_targets.first())
            .map_or(current_exe, |(_, dest)| dest.as_path());
        let legacy_target = target_sem
            .as_ref()
            .is_some_and(|v| (v.major, v.minor, v.patch) < (0, 3, 17));
        let restart = if legacy_target {
            restart_legacy_binary(state_paths, new_daemon_exe, previous).await
        } else {
            let serve_cfg = daemon::serve_args_from_daemon_state(&previous);
            daemon::start_daemon_with_exe(state_paths, Some(new_daemon_exe), serve_cfg, false)
                .await
                .map(|_| true)
        };
        daemon_restarted = restart.unwrap_or_else(|err| {
            tracing::warn!(error = %err, "installed release but could not restart gateway");
            false
        });
    }

    Ok(UpgradeOutcome {
        status: "upgraded",
        current_version: CURRENT_VERSION_RAW.to_owned(),
        target_version: target_ver_str,
        tag: plan.tag,
        update_available: true,
        upgraded: true,
        target_triple: plan.target_triple,
        archive_name: plan.archive_name,
        archive_url: plan.archive_url,
        archive_size_bytes: plan.archive_size,
        sha256: Some(verified_sha256),
        release_url: plan.release_url,
        published_at: plan.published_at,
        installed_binaries: installed_paths,
        daemon_restarted,
        repo: plan.repo,
        release_title: plan.release_title,
        prerelease: plan.prerelease,
        notes_excerpt: plan.notes_excerpt,
    })
}

/// Releases before 0.3.17 launch their own daemon via the public restart command.
/// Restore only its configuration. A concurrent replacement keeps its state and PID.
async fn restart_legacy_binary(
    paths: &StatePaths,
    exe: &Path,
    mut previous: crate::state::DaemonState,
) -> Result<bool, CliError> {
    let _control = daemon::registration::control_lock(paths).await?;
    if paths.read_daemon()?.is_some() {
        return Ok(false);
    }
    previous.pid = 0;
    previous.shutdown_token.clear();
    paths.write_daemon(&previous)?;
    let status = Command::new(exe)
        .arg("--state-dir")
        .arg(paths.root())
        .arg("restart")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map_err(|source| CliError::DaemonSpawn { source })?;
    Ok(status.success())
}
