use super::*;

// ---------------------------------------------------------------------------
// Process Spawning, Enumeration & Graceful Restart
// ---------------------------------------------------------------------------

pub(super) async fn spawn_desktop_application(
    #[cfg_attr(
        not(windows),
        expect(
            unused_variables,
            reason = "ephemeral launch spec directory is only used for Windows MSIX packages"
        )
    )]
    state_paths: &StatePaths,
    kind: DesktopKind,
    app_bin: &DesktopAppBinary,
    explicit_bin: Option<&Path>,
    launch_args: &[String],
    extra_env: &[(String, String)],
) -> Result<Vec<u32>, CliError> {
    let pre_pids: BTreeSet<u32> = find_running_desktop_pids(kind, explicit_bin)
        .into_iter()
        .collect();

    let direct_pid = match app_bin {
        DesktopAppBinary::Direct { executable, .. } => {
            let mut cmd = std::process::Command::new(executable);
            cmd.args(launch_args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            for (k, v) in extra_env {
                cmd.env(k, v);
            }
            configure_detached_command(&mut cmd);

            #[cfg(windows)]
            let _inherit_guard = crate::daemon::StdioInheritGuard::suspend_current();

            // Dropping a std Child leaves a zombie on Unix while lg --wait is alive.
            // Tokio reaps the child on SIGCHLD even after its handle is dropped.
            let child = tokio::process::Command::from(cmd)
                .spawn()
                .map_err(|source| CliError::DesktopAppLaunchFailed {
                    app: kind.display_name(),
                    source: DesktopLaunchError::Spawn {
                        executable: executable.clone(),
                        source,
                    },
                })?;
            #[cfg(windows)]
            drop(_inherit_guard);
            child.id()
        }
        #[cfg(windows)]
        DesktopAppBinary::WindowsMsix {
            package_family_name,
            app_id,
            executable_rel,
            executable_full,
            ..
        } => {
            spawn_windows_msix_package(
                state_paths,
                kind.display_name(),
                package_family_name,
                app_id,
                executable_rel,
                executable_full,
                launch_args,
                extra_env,
            )
            .await?
        }
    };

    // Poll briefly so packaged activators (`Invoke-CommandInDesktopPackage`, wrapper scripts) have
    // materialized the target Electron main process PID.
    let mut tracked = BTreeSet::new();
    if let Some(pid) = direct_pid.filter(|&p| p > 0 && is_pid_alive(p)) {
        tracked.insert(pid);
    }

    for _ in 0..35u8 {
        let now_pids = find_running_desktop_pids(kind, explicit_bin);
        for pid in &now_pids {
            if !pre_pids.contains(pid) {
                tracked.insert(*pid);
            }
        }
        if !tracked.is_empty() {
            break;
        }
        if pre_pids.is_empty() && !now_pids.is_empty() {
            tracked.extend(now_pids);
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    Ok(tracked.into_iter().collect())
}

#[cfg(windows)]
#[expect(
    clippy::too_many_arguments,
    reason = "MSIX in-container launcher receives resolved package descriptor and env directly"
)]
async fn spawn_windows_msix_package(
    state_paths: &StatePaths,
    app_display_name: &'static str,
    package_family_name: &str,
    app_id: &str,
    executable_rel: &str,
    executable_full: &Path,
    launch_args: &[String],
    extra_env: &[(String, String)],
) -> Result<Option<u32>, CliError> {
    use tokio::process::Command;
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

    let current_exe =
        std::env::current_exe().map_err(|source| CliError::DesktopAppLaunchFailed {
            app: app_display_name,
            source: DesktopLaunchError::LocateCurrentExe(source),
        })?;
    let ephemeral_dir = state_paths.ensure_ephemeral_dir()?;
    let nonce = Uuid::new_v4().simple();
    let spec_path = ephemeral_dir.join(format!("msix-spec-{nonce}.json"));
    let result_path = ephemeral_dir.join(format!("msix-result-{nonce}.json"));
    let _cleanup_guard = MsixTempFilesGuard {
        spec_path: spec_path.clone(),
        result_path: result_path.clone(),
    };

    let target_exe = if executable_full.is_file() || executable_full.is_absolute() {
        executable_full.to_path_buf()
    } else {
        PathBuf::from(executable_rel)
    };
    let spec = MsixLaunchSpec {
        executable: target_exe,
        args: launch_args.to_vec(),
        env: extra_env.to_vec(),
        result_path: result_path.clone(),
    };
    let mut spec_bytes = serde_json::to_vec(&spec).map_err(|source| CliError::StateJson {
        path: spec_path.clone(),
        source,
    })?;
    spec_bytes.push(b'\n');
    write_file_atomic(&spec_path, &spec_bytes, true)?;

    // Wrap the console-subsystem `liftgate.exe __desktop-msix-launch` helper inside
    // `conhost.exe --headless` so `IDesktopAppXActivator` (`svchost.exe`) never flashes a
    // visible console window, while `-PreventBreakaway` keeps the spawned GUI process inside the
    // MSIX package identity (`OpenAI.Codex` / `Claude`) with all environment variables intact.
    let (activator_cmd, activator_args) = if let Some(conhost) = windows_conhost_exe() {
        let joined = join_windows_command_line_args(&[
            "--headless".to_owned(),
            current_exe.display().to_string(),
            "__desktop-msix-launch".to_owned(),
            "--spec".to_owned(),
            spec_path.display().to_string(),
        ]);
        (conhost.display().to_string(), joined)
    } else {
        let joined = join_windows_command_line_args(&[
            "__desktop-msix-launch".to_owned(),
            "--spec".to_owned(),
            spec_path.display().to_string(),
        ]);
        (current_exe.display().to_string(), joined)
    };

    let ps_exe = windows_powershell_exe();
    let ps_script = "$ErrorActionPreference = 'Stop'; \
        $pfn = $env:__LG_MSIX_PFN; \
        $app = $env:__LG_MSIX_APP_ID; \
        $cmdExe = $env:__LG_MSIX_CMD; \
        $argStr = $env:__LG_MSIX_ARGS; \
        Remove-Item Env:__LG_MSIX_PFN, Env:__LG_MSIX_APP_ID, Env:__LG_MSIX_CMD, Env:__LG_MSIX_ARGS -ErrorAction SilentlyContinue; \
        Invoke-CommandInDesktopPackage -PackageFamilyName $pfn -AppId $app -Command $cmdExe -Args $argStr -PreventBreakaway | Out-Null";

    let mut cmd = Command::new(&ps_exe);
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", ps_script])
        .env("__LG_MSIX_PFN", package_family_name)
        .env("__LG_MSIX_APP_ID", app_id)
        .env("__LG_MSIX_CMD", &activator_cmd)
        .env("__LG_MSIX_ARGS", &activator_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);

    let output = cmd
        .output()
        .await
        .map_err(|source| CliError::DesktopAppLaunchFailed {
            app: app_display_name,
            source: DesktopLaunchError::MsixInvoke {
                executable: ps_exe,
                package_family_name: package_family_name.to_owned(),
                source,
            },
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(CliError::DesktopAppLaunchFailed {
            app: app_display_name,
            source: if detail.is_empty() {
                DesktopLaunchError::MsixExitStatus {
                    package_family_name: package_family_name.to_owned(),
                    app_id: app_id.to_owned(),
                    status: output.status,
                }
            } else {
                DesktopLaunchError::MsixReported {
                    detail: detail.to_owned(),
                }
            },
        });
    }

    for _ in 0..45u8 {
        if let Ok(raw) = read_bounded_bytes(&result_path, MAX_DESKTOP_CONFIG_BYTES)
            && let Ok(parsed) = serde_json::from_slice::<MsixLaunchResult>(&raw)
        {
            if let Some(err_detail) = parsed.error {
                return Err(CliError::DesktopAppLaunchFailed {
                    app: app_display_name,
                    source: DesktopLaunchError::MsixReported { detail: err_detail },
                });
            }
            return Ok(parsed.pid);
        }
        tokio::time::sleep(Duration::from_millis(75)).await;
    }

    Ok(None)
}

#[cfg(any(windows, test))]
#[must_use]
pub(super) fn join_windows_command_line_args(args: &[String]) -> String {
    args.iter()
        .map(|s| quote_windows_arg(s))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(any(windows, test))]
#[must_use]
pub(super) fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| c == ' ' || c == '\t' || c == '\n' || c == '\x0b' || c == '"')
    {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}
