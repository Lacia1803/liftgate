//! Interactive and terminal-window launcher for DeepSeek Harness (`lg dsh`).

use std::ffi::OsString;
use std::path::PathBuf;

use liftgate_harness::dsh::{
    DSH_EPHEMERAL_API_KEY_ENV, DshInvocationKind, build_dsh_boot_argv,
    build_dsh_ephemeral_overlay_yaml, classify_dsh_invocation,
};
use liftgate_proxy_env::merge_endpoint_no_proxy;

use crate::cli::{DshArgs, PLACEHOLDER_API_KEY, normalize_optional_api_key};
use crate::config_sync::{HarnessSyncParams, resolve_fast_model, strip_agy_provider_prefix};
use crate::daemon::ensure_gateway_ready_for_provider_target;
use crate::error::CliError;
use crate::state::{EphemeralFileGuard, StatePaths};
use crate::terminal::TerminalLaunchSpec;

use super::{command_from_terminal_spec, resolve_dsh_command, spawn_and_wait_interactive};

pub async fn run_dsh(state_paths: &StatePaths, args: DshArgs) -> Result<i32, CliError> {
    let (spec, ephemeral_guards) = build_dsh_invocation(state_paths, &args, None, false).await?;
    let cmd = command_from_terminal_spec(&spec);
    let exit_code = spawn_and_wait_interactive(state_paths, "dsh", &spec.program, cmd).await?;
    drop(ephemeral_guards);
    Ok(exit_code)
}

/// Prepares an isolated [`TerminalLaunchSpec`] for launching DeepSeek Harness (`dsh`) in a native
/// terminal window with zero project or `$DSH_HOME` side effects.
pub async fn prepare_dsh_terminal_spec(
    state_paths: &StatePaths,
    args: &DshArgs,
    cwd: Option<PathBuf>,
    hold_open: bool,
) -> Result<TerminalLaunchSpec, CliError> {
    let (mut spec, guards) = build_dsh_invocation(state_paths, args, cwd, hold_open).await?;
    for guard in guards {
        spec.cleanup_files.push(guard.disarm());
    }
    Ok(spec)
}

pub(super) async fn build_dsh_invocation(
    state_paths: &StatePaths,
    args: &DshArgs,
    cwd: Option<PathBuf>,
    hold_open: bool,
) -> Result<(TerminalLaunchSpec, Vec<EphemeralFileGuard>), CliError> {
    let resolved_cmd = resolve_dsh_command(args.dsh_bin.as_deref())?;
    let parsed = match classify_dsh_invocation(&args.passthrough_args) {
        DshInvocationKind::DirectPassthrough => {
            let mut full_args: Vec<OsString> = resolved_cmd
                .prefix_args
                .iter()
                .map(OsString::from)
                .collect();
            full_args.extend(args.passthrough_args.iter().map(OsString::from));
            return Ok((
                TerminalLaunchSpec {
                    title: "Liftgate · DeepSeek Harness (dsh)".to_owned(),
                    program: resolved_cmd.program,
                    args: full_args,
                    cwd,
                    env_set: Vec::new(),
                    env_remove: Vec::new(),
                    cleanup_files: Vec::new(),
                    hold_open_on_exit: hold_open,
                },
                Vec::new(),
            ));
        }
        DshInvocationKind::GatewaySession(parsed) => parsed,
    };

    let requested_model = args
        .model
        .as_deref()
        .map(strip_agy_provider_prefix)
        .filter(|s| !s.is_empty());

    let target = ensure_gateway_ready_for_provider_target(
        state_paths,
        args.listen,
        args.remote.as_deref(),
        args.api_key.clone(),
        requested_model,
        args.provider.as_deref(),
        args.opt.as_deref(),
        true,
    )
    .await?;

    let primary_model = requested_model
        .map(str::to_owned)
        .unwrap_or_else(|| target.default_model.clone());
    let discovered_models = target
        .client
        .fetch_models_for_route(target.route_spec.as_deref())
        .await
        .unwrap_or_default();
    let fast_model = resolve_fast_model(
        args.fast_model.as_deref().map(strip_agy_provider_prefix),
        &primary_model,
        &discovered_models,
    );
    let auth_token = normalize_optional_api_key(target.api_key.as_deref())
        .unwrap_or_else(|| PLACEHOLDER_API_KEY.to_owned());

    let sync_params = HarnessSyncParams {
        gateway_base_url: target.scoped_base_url(),
        api_key: auth_token.clone(),
        primary_model: primary_model.clone(),
        fast_model,
        no_bypass: args.no_bypass,
        no_code_mode: args.no_code_mode,
        discovered_models,
    };

    let overlay_yaml = build_dsh_ephemeral_overlay_yaml(&sync_params, !args.no_code_mode);
    let overlay_guard =
        EphemeralFileGuard::create(state_paths, "dsh-overlay", "yml", overlay_yaml.as_bytes())?;

    let no_proxy = merge_endpoint_no_proxy(
        std::env::var("NO_PROXY")
            .ok()
            .or_else(|| std::env::var("no_proxy").ok())
            .as_deref(),
        Some(target.client.base_url()),
    );

    let env_set = vec![
        (DSH_EPHEMERAL_API_KEY_ENV.to_owned(), auth_token),
        ("NO_PROXY".to_owned(), no_proxy.clone()),
        ("no_proxy".to_owned(), no_proxy),
    ];

    let full_args = build_dsh_boot_argv(&resolved_cmd.prefix_args, &parsed, overlay_guard.path());

    Ok((
        TerminalLaunchSpec {
            title: format!(
                "Liftgate · DeepSeek Harness ({} · {primary_model})",
                parsed.profile
            ),
            program: resolved_cmd.program,
            args: full_args,
            cwd,
            env_set,
            env_remove: Vec::new(),
            cleanup_files: Vec::new(),
            hold_open_on_exit: hold_open,
        },
        vec![overlay_guard],
    ))
}
