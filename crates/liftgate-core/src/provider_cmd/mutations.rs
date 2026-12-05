use super::*;

fn driver_for(id: &ProviderId, explicit: Option<&str>) -> Result<ProviderDriverKind, CliError> {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return ProviderDriverKind::from_slug(raw).ok_or_else(|| CliError::UnknownProviderDriver {
            raw: raw.to_owned(),
        });
    }
    match id.as_str() {
        ProviderId::AGY => Ok(ProviderDriverKind::AgyAcp),
        ProviderId::OPENAI => Ok(ProviderDriverKind::OpenAiResponses),
        ProviderId::ANTHROPIC => Ok(ProviderDriverKind::AnthropicMessages),
        ProviderId::GEMINI => Ok(ProviderDriverKind::GoogleGemini),
        ProviderId::CODEX_APP_SERVER => Ok(ProviderDriverKind::CodexAppServer),
        ProviderId::GROK_ACP => Ok(ProviderDriverKind::GrokAcp),
        other => Err(CliError::CustomProviderNeedsDriver {
            id: other.to_owned(),
        }),
    }
}

fn read_secret(input: SecretInput) -> Result<String, CliError> {
    let raw = match input {
        SecretInput::Provided(secret) => secret,
        SecretInput::Stdin => {
            let mut buf = String::new();
            std::io::stdin()
                .take(MAX_STDIN_SECRET_BYTES)
                .read_to_string(&mut buf)
                .map_err(|source| CliError::ReadApiKey { source })?;
            buf
        }
    };
    let secret = raw.trim().to_owned();
    if secret.is_empty() {
        return Err(CliError::EmptyApiKey);
    }
    Ok(secret)
}

fn readiness_hint(
    id: &ProviderId,
    readiness: Option<ProviderReadiness>,
    profile: Option<&ProviderProfileConfig>,
    is_new: bool,
) -> Option<String> {
    if is_new
        && let Some(p) = profile
        && p.driver == ProviderDriverKind::AgyAcp
        && (p.uses_default_isolated_dir() || p.explicit_data_dir().is_some())
    {
        return Some(format!(
            "Sign in to this instance with `lg provider login {id}`."
        ));
    }
    match readiness? {
        ProviderReadiness::MissingCredentials => {
            if let Some(p) = profile
                && p.driver == ProviderDriverKind::CodexAppServer
                && (p.uses_default_isolated_dir() || p.explicit_data_dir().is_some())
            {
                Some(format!(
                    "`{id}` has no credentials yet: run `lg provider login {id} --cli` or `lg provider login {id}`."
                ))
            } else {
                Some(format!(
                    "`{id}` has no API key yet: run `lg provider login {id}`."
                ))
            }
        }
        ProviderReadiness::Disabled => Some(format!(
            "`{id}` is disabled: run `lg provider enable {id}`."
        )),
        ProviderReadiness::Ready | ProviderReadiness::Unknown => None,
    }
}

fn apply_proxy_flag(profile: &mut ProviderProfileConfig, raw: &str) -> Result<(), CliError> {
    match raw.to_ascii_lowercase().as_str() {
        "off" | "none" | "direct" => {
            profile.proxy = None;
            profile.force_direct_proxy = true;
        }
        "inherit" => {
            profile.proxy = None;
            profile.force_direct_proxy = false;
        }
        _ => {
            profile.proxy = Some(ProxyUrl::try_new(raw)?);
            profile.force_direct_proxy = false;
        }
    }
    Ok(())
}

fn optional_model(raw: &str) -> Result<Option<ModelId>, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        Ok(None)
    } else {
        Ok(Some(ModelId::try_new(trimmed)?))
    }
}

pub(super) async fn add_provider(
    state_paths: &StatePaths,
    link: &GatewayLink,
    args: ProviderAddArgs,
    secret: SecretInput,
) -> Result<ProviderMutationReport, CliError> {
    link.require_local()?;
    let reg = load_local_registry(state_paths)?;
    let cloned_from = match args
        .from
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw_from) => {
            let from_id = parse_provider_id(raw_from)?;
            let mut src = reg
                .config_snapshot()
                .get(&from_id)
                .cloned()
                .ok_or_else(|| unknown_provider(&from_id))?;
            liftgate_provider_instances::detach_state_dir(&mut src);
            Some(src)
        }
        None => None,
    };

    let explicit_driver = args
        .driver
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            ProviderDriverKind::from_slug(raw).ok_or_else(|| CliError::UnknownProviderDriver {
                raw: raw.to_owned(),
            })
        })
        .transpose()?;

    let explicit_id = args.id.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let id = match explicit_id {
        Some(raw) => parse_provider_id(raw)?,
        None => {
            let driver = explicit_driver
                .or_else(|| cloned_from.as_ref().map(|p| p.driver))
                .ok_or(CliError::ProviderAddNeedsIdOrDriver)?;
            reg.fresh_instance_id(driver).map_err(registry_error)?
        }
    };

    let existing = reg.config_snapshot().get(&id).cloned();
    let is_new = existing.is_none();
    let mut profile = match existing {
        Some(mut profile) => {
            if let Some(driver) = explicit_driver {
                profile.driver = driver;
            }
            profile
        }
        None => match cloned_from {
            Some(mut src) => {
                src.id = id.clone();
                if let Some(driver) = explicit_driver {
                    src.driver = driver;
                }
                src.display_name = src.driver.default_instance_display_name(&id);
                src
            }
            None => {
                let driver = driver_for(&id, args.driver.as_deref())?;
                liftgate_provider_instances::new_instance(id.clone(), driver)
            }
        },
    };

    if let Some(name) = args
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        name.clone_into(&mut profile.display_name);
    }
    if let Some(ep) = args.endpoint.as_deref().map(str::trim) {
        profile.endpoint = (!ep.is_empty()).then(|| ep.to_owned());
    }
    if let Some(model) = args
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        profile.default_model = ModelId::try_new(model)?;
    }
    if let Some(raw) = args.fast_model.as_deref() {
        profile.fast_model = optional_model(raw)?;
    }
    if let Some(raw) = args.title_model.as_deref() {
        profile.title_model = optional_model(raw)?;
    }
    if let Some(bin) = args.bin {
        profile.command = Some(bin);
    }
    if let Some(dir) = args.data_dir {
        profile.data_dir = normalize_cli_data_dir(&dir);
    }
    if let Some(raw) = args
        .proxy
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        apply_proxy_flag(&mut profile, raw)?;
    }
    if let Some(raw) = args.opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        profile.optimization = if matches!(raw.to_ascii_lowercase().as_str(), "inherit" | "clear") {
            None
        } else {
            Some(OptimizationPolicy::from_slug(raw).ok_or_else(|| {
                CliError::InvalidOptimizationMode {
                    raw: raw.to_owned(),
                }
            })?)
        };
    }

    let secret_to_store = if args.api_key_stdin {
        profile.auth = ApiKeySource::Stored;
        Some(read_secret(secret)?)
    } else if let Some(var) = args
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        profile.auth = ApiKeySource::Env {
            var: var.to_owned(),
        };
        None
    } else if args.clear_auth {
        profile.auth = ApiKeySource::None;
        Some(String::new())
    } else {
        None
    };

    let saved_profile = profile.clone();
    if explicit_id.is_none() {
        // The dashboard may have taken the chosen ID while a key was being typed: never overwrite.
        if !reg
            .create_provider(profile, secret_to_store)
            .map_err(registry_error)?
        {
            return Err(CliError::ProviderIdTaken { id: id.to_string() });
        }
    } else {
        reg.upsert_provider(profile, secret_to_store)
            .map_err(registry_error)?;
    }
    if args.make_active {
        reg.set_active_provider(&id).map_err(registry_error)?;
    }
    let sync = link.sync_local_change().await;
    Ok(ProviderMutationReport {
        headline: if is_new {
            format!("Added provider `{id}`")
        } else {
            format!("Updated provider `{id}`")
        },
        provider_id: id.as_str().to_owned(),
        active_provider: reg.active_provider().as_str().to_owned(),
        sync,
        hint: readiness_hint(&id, reg.readiness(&id), Some(&saved_profile), is_new),
    })
}

pub(super) async fn login_provider(
    state_paths: &StatePaths,
    link: &GatewayLink,
    args: ProviderLoginArgs,
    secret: SecretInput,
) -> Result<ProviderLoginReport, CliError> {
    link.require_local()?;
    let id = parse_provider_id(&args.id)?;
    let reg = load_local_registry(state_paths)?;
    let mut profile = reg
        .config_snapshot()
        .get(&id)
        .cloned()
        .ok_or_else(|| unknown_provider(&id))?;
    if profile.driver == ProviderDriverKind::AgyAcp {
        let settings = state_paths.read_settings()?;
        let data_dir = reg.resolved_data_dir(&profile);
        if let Some(ref dir) = data_dir {
            liftgate_provider_instances::ensure_instance_dir(dir).map_err(|source| {
                CliError::StateIo {
                    path: dir.clone(),
                    source,
                }
            })?;
        }
        let agy_bin = profile
            .command
            .as_ref()
            .and_then(|p| resolve_effective_agy_bin(Some(p.clone()), &settings))
            .or_else(|| resolve_effective_agy_bin(None, &settings))
            .ok_or(CliError::AgyBinaryNotFound)?;
        let extra_args =
            liftgate_provider_instances::build_agy_extra_args(&profile, data_dir.as_deref());
        let mut argv = vec![
            std::ffi::OsString::from("acp"),
            std::ffi::OsString::from("--login"),
        ];
        argv.extend(extra_args.into_iter().map(std::ffi::OsString::from));
        let proxy = reg.effective_proxy_for(&profile);
        let code =
            crate::agy_manager::spawn_interactive_agy(&agy_bin, &argv, proxy.as_ref()).await?;
        if code != 0 {
            return Err(CliError::ProviderCliLoginFailed {
                id: id.as_str().to_owned(),
                exit_code: code,
            });
        }
        let sync = link.sync_local_change().await;
        let test = if args.no_test {
            None
        } else {
            Some(probe_one(link, Some(&reg), state_paths, &id).await)
        };
        return Ok(ProviderLoginReport {
            provider_id: id.as_str().to_owned(),
            auth_source: if data_dir.is_some() {
                "isolated agy login".to_owned()
            } else {
                "agy login".to_owned()
            },
            sync,
            test,
        });
    }
    if args.cli {
        if profile.driver != ProviderDriverKind::CodexAppServer {
            return Err(CliError::ProviderCliLoginUnsupported {
                id: id.as_str().to_owned(),
                driver: profile.driver.as_str(),
            });
        }
        let data_dir = reg.resolved_data_dir(&profile);
        if let Some(ref dir) = data_dir {
            liftgate_provider_instances::ensure_instance_dir(dir).map_err(|source| {
                CliError::StateIo {
                    path: dir.clone(),
                    source,
                }
            })?;
        }
        let resolved = crate::harness::resolve_codex_command(profile.command.as_deref())?;
        let mut cmd = tokio::process::Command::new(&resolved.program);
        cmd.args(&resolved.prefix_args)
            .arg("login")
            .stdin(std::process::Stdio::inherit())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit());
        if let Some(ref dir) = data_dir {
            cmd.env("CODEX_HOME", dir);
        }
        let proxy = reg.effective_proxy_for(&profile);
        for &key in liftgate_proxy_env::OUTBOUND_PROXY_ENV_KEYS {
            if let Some(px) = &proxy {
                cmd.env(key, px.as_str());
            } else if profile.force_direct_proxy {
                cmd.env_remove(key);
            }
        }
        let status = cmd
            .status()
            .await
            .map_err(|source| CliError::HarnessSpawn {
                tool: "codex",
                path: resolved.program,
                source,
            })?;
        if !status.success() {
            return Err(CliError::ProviderCliLoginFailed {
                id: id.as_str().to_owned(),
                exit_code: status.code().unwrap_or(1),
            });
        }
        select_codex_cli_auth(&reg, profile)?;
        let sync = link.sync_local_change().await;
        let test = if args.no_test {
            None
        } else {
            Some(probe_one(link, Some(&reg), state_paths, &id).await)
        };
        return Ok(ProviderLoginReport {
            provider_id: id.as_str().to_owned(),
            auth_source: if data_dir.is_some() {
                "isolated codex login".to_owned()
            } else {
                "codex login".to_owned()
            },
            sync,
            test,
        });
    }
    let secret_to_store = match args.env.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(var) => {
            profile.auth = ApiKeySource::Env {
                var: var.to_owned(),
            };
            None
        }
        None => {
            profile.auth = ApiKeySource::Stored;
            Some(read_secret(secret)?)
        }
    };
    let auth_source = profile.auth.summary_label();
    reg.upsert_provider(profile, secret_to_store)
        .map_err(registry_error)?;
    let sync = link.sync_local_change().await;
    let test = if args.no_test {
        None
    } else {
        Some(probe_one(link, Some(&reg), state_paths, &id).await)
    };
    Ok(ProviderLoginReport {
        provider_id: id.as_str().to_owned(),
        auth_source,
        sync,
        test,
    })
}

pub(super) async fn logout_provider(
    state_paths: &StatePaths,
    link: &GatewayLink,
    raw_id: &str,
) -> Result<ProviderMutationReport, CliError> {
    link.require_local()?;
    let id = parse_provider_id(raw_id)?;
    let reg = load_local_registry(state_paths)?;
    let mut profile = reg
        .config_snapshot()
        .get(&id)
        .cloned()
        .ok_or_else(|| unknown_provider(&id))?;
    if matches!(profile.auth, ApiKeySource::Stored) {
        profile.auth = ProviderProfileConfig::builtin(id.clone(), profile.driver).auth;
    }
    reg.upsert_provider(profile, Some(String::new()))
        .map_err(registry_error)?;
    let readiness = reg.readiness(&id);
    let profile_after = reg.config_snapshot().get(&id).cloned();
    let sync = link.sync_local_change().await;
    Ok(ProviderMutationReport {
        headline: format!("Forgot the stored API key of `{id}`"),
        provider_id: id.as_str().to_owned(),
        active_provider: reg.active_provider().as_str().to_owned(),
        sync,
        hint: readiness_hint(&id, readiness, profile_after.as_ref(), false),
    })
}

pub(super) async fn use_provider(
    state_paths: &StatePaths,
    link: &GatewayLink,
    raw_id: &str,
) -> Result<ProviderMutationReport, CliError> {
    let id = parse_provider_id(raw_id)?;
    let headline = format!("New sessions now use `{id}`; running sessions keep their provider");
    if let GatewayLink::Remote(client) = link {
        client.set_active_provider(id.as_str()).await?;
        let snap = snapshot_from_telemetry(client.fetch_telemetry().await?);
        let readiness = snap
            .providers
            .iter()
            .find(|p| p.id == id.as_str())
            .map(|p| p.status);
        return Ok(ProviderMutationReport {
            headline,
            provider_id: id.as_str().to_owned(),
            active_provider: snap.active_provider,
            sync: GatewaySync::Remote,
            hint: readiness_hint(&id, readiness, None, false),
        });
    }
    let reg = load_local_registry(state_paths)?;
    reg.set_active_provider(&id).map_err(registry_error)?;
    let profile_after = reg.config_snapshot().get(&id).cloned();
    let sync = link.sync_local_change().await;
    Ok(ProviderMutationReport {
        headline,
        provider_id: id.as_str().to_owned(),
        active_provider: id.as_str().to_owned(),
        sync,
        hint: readiness_hint(&id, reg.readiness(&id), profile_after.as_ref(), false),
    })
}

pub(super) async fn set_enabled(
    state_paths: &StatePaths,
    link: &GatewayLink,
    raw_id: &str,
    enabled: bool,
) -> Result<ProviderMutationReport, CliError> {
    link.require_local()?;
    let id = parse_provider_id(raw_id)?;
    let reg = load_local_registry(state_paths)?;
    reg.set_provider_enabled(&id, enabled)
        .map_err(registry_error)?;
    let profile_after = reg.config_snapshot().get(&id).cloned();
    let sync = link.sync_local_change().await;
    Ok(ProviderMutationReport {
        headline: if enabled {
            format!("Enabled provider `{id}`")
        } else {
            format!("Disabled provider `{id}`; requests routed to it are rejected")
        },
        provider_id: id.as_str().to_owned(),
        active_provider: reg.active_provider().as_str().to_owned(),
        sync,
        hint: if enabled {
            readiness_hint(&id, reg.readiness(&id), profile_after.as_ref(), false)
        } else {
            None
        },
    })
}

fn normalize_cli_data_dir_with_base(
    dir: &std::path::Path,
    base: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    if dir.to_string_lossy().trim().is_empty() {
        return None;
    }
    if let Some(cwd) = base {
        Some(liftgate_server::provider_runtime::resolve_data_dir_against(
            cwd, dir,
        ))
    } else {
        Some(dir.to_path_buf())
    }
}

fn normalize_cli_data_dir(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    let cwd = std::env::current_dir().ok();
    normalize_cli_data_dir_with_base(dir, cwd.as_deref())
}

fn select_codex_cli_auth(
    reg: &liftgate_server::provider_runtime::ProviderRuntimeRegistry,
    mut profile: ProviderProfileConfig,
) -> Result<(), CliError> {
    let id = profile.id.clone();
    if !matches!(profile.auth, ApiKeySource::None) || reg.has_stored_key(&id) {
        profile.auth = ApiKeySource::None;
        reg.upsert_provider(profile, Some(String::new()))
            .map_err(registry_error)?;
    }
    Ok(())
}

pub(super) async fn remove_provider(
    state_paths: &StatePaths,
    link: &GatewayLink,
    args: ProviderRemoveArgs,
) -> Result<ProviderMutationReport, CliError> {
    link.require_local()?;
    let id = parse_provider_id(&args.id)?;
    let reg = load_local_registry(state_paths)?;
    let is_builtin = ProviderId::is_builtin_id_or_alias(id.as_str());
    let profile = reg.profile(&id);
    let data_dir = profile.as_ref().and_then(|p| reg.resolved_data_dir(p));
    if !reg.remove_provider(&id).map_err(registry_error)? {
        return Err(unknown_provider(&id));
    }
    let mut hint = None;
    if !is_builtin
        && let Some(dir) = data_dir
        && dir.exists()
    {
        if profile
            .as_ref()
            .and_then(ProviderProfileConfig::explicit_data_dir)
            .is_some()
        {
            hint = Some(format!(
                "Custom data directory `{}` was preserved.",
                dir.display()
            ));
        } else if args.purge {
            // A second profile may explicitly point into this managed directory, including via a symlink.
            let managed = liftgate_executable_path::canonicalize_clean(&dir);
            let shared_by = reg.config_snapshot().providers.into_iter().find(|p| {
                reg.resolved_data_dir(p).is_some_and(|other| {
                    let other = liftgate_executable_path::canonicalize_clean(&other);
                    other.starts_with(&managed) || managed.starts_with(&other)
                })
            });
            if let Some(peer) = shared_by {
                hint = Some(format!(
                    "Preserved `{}` because provider `{}` uses this directory tree.",
                    dir.display(),
                    peer.id
                ));
            } else if let Err(err) = std::fs::remove_dir_all(&dir)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                return Err(CliError::StateIo {
                    path: dir,
                    source: err,
                });
            }
        } else {
            hint = Some(format!(
                "Isolated profile data was left at `{}`; delete it manually if no longer needed.",
                dir.display()
            ));
        }
    }
    let sync = link.sync_local_change().await;
    Ok(ProviderMutationReport {
        headline: if is_builtin {
            format!("Reset built-in provider `{id}` to defaults and forgot its stored key")
        } else {
            format!("Removed provider `{id}`")
        },
        provider_id: id.as_str().to_owned(),
        active_provider: reg.active_provider().as_str().to_owned(),
        sync,
        hint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "liftgate-provider-mutations-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn remove_without_purge_leaves_managed_dir_and_does_not_suggest_rerunning_purge() {
        let root = unique_temp_dir("remove-hint");
        let state_paths = StatePaths::resolve(Some(root.clone())).unwrap();
        let reg = load_local_registry(&state_paths).unwrap();

        let id_keep = ProviderId::try_new("agy-keep").unwrap();
        let prof_keep = ProviderProfileConfig::builtin(id_keep.clone(), ProviderDriverKind::AgyAcp);
        let managed_keep = reg
            .default_instance_data_dir(ProviderDriverKind::AgyAcp, &id_keep)
            .unwrap();
        std::fs::create_dir_all(&managed_keep).unwrap();
        reg.upsert_provider(prof_keep, None).unwrap();

        let id_purge = ProviderId::try_new("agy-purge").unwrap();
        let prof_purge =
            ProviderProfileConfig::builtin(id_purge.clone(), ProviderDriverKind::AgyAcp);
        let managed_purge = reg
            .default_instance_data_dir(ProviderDriverKind::AgyAcp, &id_purge)
            .unwrap();
        std::fs::create_dir_all(&managed_purge).unwrap();
        reg.upsert_provider(prof_purge, None).unwrap();

        let report_keep = remove_provider(
            &state_paths,
            &GatewayLink::Offline,
            ProviderRemoveArgs {
                id: "agy-keep".to_owned(),
                purge: false,
            },
        )
        .await
        .unwrap();
        assert!(managed_keep.exists());
        let hint = report_keep
            .hint
            .expect("should inform user where data remains");
        assert!(hint.contains(&managed_keep.display().to_string()));
        assert!(
            !hint.contains("--purge"),
            "hint must not instruct re-running --purge after profile removal: {hint}"
        );

        // Re-running remove with --purge on an already removed provider errors cleanly.
        let retry = remove_provider(
            &state_paths,
            &GatewayLink::Offline,
            ProviderRemoveArgs {
                id: "agy-keep".to_owned(),
                purge: true,
            },
        )
        .await;
        assert!(retry.is_err());

        // Removing with --purge deletes the managed directory and emits no leftover hint.
        let report_purge = remove_provider(
            &state_paths,
            &GatewayLink::Offline,
            ProviderRemoveArgs {
                id: "agy-purge".to_owned(),
                purge: true,
            },
        )
        .await
        .unwrap();
        assert!(!managed_purge.exists());
        assert!(report_purge.hint.is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn purging_an_instance_preserves_another_profiles_nested_state() {
        let root = unique_temp_dir("purge-shared");
        let paths = StatePaths::resolve(Some(root.clone())).unwrap();
        let reg = load_local_registry(&paths).unwrap();
        let owner = ProviderProfileConfig::builtin(
            ProviderId::try_new("agy-owner").unwrap(),
            ProviderDriverKind::AgyAcp,
        );
        let shared = reg
            .resolved_data_dir(&owner)
            .unwrap()
            .join("second-account");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join("marker"), b"peer state").unwrap();
        reg.upsert_provider(owner, None).unwrap();
        let mut peer = ProviderProfileConfig::builtin(
            ProviderId::try_new("agy-peer").unwrap(),
            ProviderDriverKind::AgyAcp,
        );
        peer.data_dir = Some(shared.clone());
        reg.upsert_provider(peer, None).unwrap();
        let report = remove_provider(
            &paths,
            &GatewayLink::Offline,
            ProviderRemoveArgs {
                id: "agy-owner".into(),
                purge: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(shared.join("marker")).unwrap(), b"peer state");
        assert!(report.hint.unwrap().contains("agy-peer"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn codex_cli_login_switches_stored_and_env_auth_to_none_and_clears_vault() {
        let temp = unique_temp_dir("codex-cli-auth");
        let reg = liftgate_server::provider_runtime::ProviderRuntimeRegistry::load_from_dir(
            &temp,
            &ModelId::fallback_primary(),
            None,
        )
        .unwrap();

        // Case 1: Codex profile with ApiKeySource::Stored and a vaulted key.
        let stored_id = ProviderId::try_new("codex-stored").unwrap();
        let mut stored_prof =
            ProviderProfileConfig::builtin(stored_id.clone(), ProviderDriverKind::CodexAppServer);
        stored_prof.auth = ApiKeySource::Stored;
        reg.upsert_provider(stored_prof.clone(), Some("sk-old-secret".to_owned()))
            .unwrap();
        assert!(reg.has_stored_key(&stored_id));

        select_codex_cli_auth(&reg, stored_prof).unwrap();
        let after_stored = reg.profile(&stored_id).unwrap();
        assert_eq!(after_stored.auth, ApiKeySource::None);
        assert!(!reg.has_stored_key(&stored_id));
        let (resolved_stored, _) = reg
            .resolve(&liftgate_server::provider_runtime::RouteHints {
                url_spec: Some("codex-stored"),
                ..Default::default()
            })
            .unwrap();
        assert!(resolved_stored.api_key.is_none());

        // Case 2: Codex profile with ApiKeySource::Env.
        let env_id = ProviderId::try_new("codex-env").unwrap();
        let mut env_prof =
            ProviderProfileConfig::builtin(env_id.clone(), ProviderDriverKind::CodexAppServer);
        env_prof.auth = ApiKeySource::Env {
            var: "OPENAI_API_KEY".to_owned(),
        };
        reg.upsert_provider(env_prof.clone(), None).unwrap();

        select_codex_cli_auth(&reg, env_prof).unwrap();
        let after_env = reg.profile(&env_id).unwrap();
        assert_eq!(after_env.auth, ApiKeySource::None);
        let (resolved_env, _) = reg
            .resolve(&liftgate_server::provider_runtime::RouteHints {
                url_spec: Some("codex-env"),
                ..Default::default()
            })
            .unwrap();
        assert!(resolved_env.api_key.is_none());

        let _ = std::fs::remove_dir_all(&temp);
    }

    #[test]
    fn normalize_cli_data_dir_resolves_relative_override_against_base() {
        let base = std::env::temp_dir().join("liftgate-cli-cwd-base");
        let resolved =
            normalize_cli_data_dir_with_base(std::path::Path::new("./codex-work"), Some(&base))
                .unwrap();
        assert_eq!(resolved, base.join("codex-work"));
        assert!(resolved.is_absolute());
        assert_eq!(
            normalize_cli_data_dir_with_base(std::path::Path::new("   "), Some(&base)),
            None
        );
    }
}
