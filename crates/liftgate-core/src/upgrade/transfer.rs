use super::*;

pub(super) async fn fetch_bytes_bounded(
    url: &str,
    max_bytes: u64,
    max_duration: Duration,
    proxy: Option<&str>,
    accept_github_json: bool,
) -> Result<Vec<u8>, CliError> {
    fetch_bytes_with_policy(
        url,
        max_bytes,
        max_duration,
        proxy,
        false,
        accept_github_json,
    )
    .await
}

pub(crate) async fn fetch_bytes_with_policy(
    url: &str,
    max_bytes: u64,
    max_duration: Duration,
    proxy: Option<&str>,
    force_direct_when_no_proxy: bool,
    accept_github_json: bool,
) -> Result<Vec<u8>, CliError> {
    if let Some(loopback) = parse_loopback_http_url(url) {
        return fetch_loopback_http(&loopback, max_bytes, max_duration).await;
    }
    let temp_file = std::env::temp_dir().join(format!(
        "liftgate-fetch-{}-{}.part",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let res = download_https_via_system_tool(
        url,
        &temp_file,
        max_bytes,
        max_duration,
        proxy,
        force_direct_when_no_proxy,
        accept_github_json,
        None,
    )
    .await;
    if let Err(err) = res {
        let _ = fs::remove_file(&temp_file);
        return Err(err);
    }
    let bytes = read_file_bounded(&temp_file, url, max_bytes);
    let _ = fs::remove_file(&temp_file);
    bytes
}

pub(super) async fn download_url_to_path_with_progress(
    url: &str,
    dest: &Path,
    max_bytes: u64,
    max_duration: Duration,
    proxy: Option<&str>,
    progress: Option<&DownloadProgressContext<'_>>,
) -> Result<(), CliError> {
    download_url_with_policy_and_progress(
        url,
        dest,
        max_bytes,
        max_duration,
        proxy,
        false,
        progress,
    )
    .await
}

pub(crate) async fn download_url_with_policy_and_progress(
    url: &str,
    dest: &Path,
    max_bytes: u64,
    max_duration: Duration,
    proxy: Option<&str>,
    force_direct_when_no_proxy: bool,
    progress: Option<&DownloadProgressContext<'_>>,
) -> Result<(), CliError> {
    if let Some(loopback) = parse_loopback_http_url(url) {
        return download_loopback_http_to_path(&loopback, dest, max_bytes, max_duration, progress)
            .await;
    }
    download_https_via_system_tool(
        url,
        dest,
        max_bytes,
        max_duration,
        proxy,
        force_direct_when_no_proxy,
        false,
        progress,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal transport helper carries explicit download bounds, proxy policy, and optional progress sink"
)]
async fn download_https_via_system_tool(
    url: &str,
    dest: &Path,
    max_bytes: u64,
    max_duration: Duration,
    proxy: Option<&str>,
    force_direct_when_no_proxy: bool,
    accept_github_json: bool,
    progress: Option<&DownloadProgressContext<'_>>,
) -> Result<(), CliError> {
    if !url.starts_with("https://") {
        return Err(CliError::UpgradeInvalidInput {
            source: UpgradeInputError::NonHttpsUrl {
                url: url.to_owned(),
            },
        });
    }

    let header_path = dest.with_file_name(format!(
        "liftgate-hdr-{}-{}.tmp",
        std::process::id(),
        Uuid::new_v4().simple()
    ));
    let _header_guard = TempFileGuard {
        path: header_path.clone(),
    };

    let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
    let mut cmd = Command::new(curl_bin);
    let max_secs = max_duration.as_secs().max(10).to_string();
    let max_size_str = max_bytes.to_string();
    cmd.args([
        "-sSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "8",
        "--connect-timeout",
        "15",
        "--max-time",
        &max_secs,
        "--max-filesize",
        &max_size_str,
        "--config",
        "-",
        "-D",
    ])
    .arg(&header_path)
    .arg(url)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    if let Some(p) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--proxy").arg(p);
    } else if force_direct_when_no_proxy {
        cmd.arg("--noproxy").arg("*");
    }
    suppress_windows_console(&mut cmd);

    let mut curl_cfg = String::from("user-agent = \"Liftgate-CLI-Updater\"\n");
    if accept_github_json {
        curl_cfg.push_str("header = \"Accept: application/vnd.github+json\"\n");
    }
    if is_official_github_host(url)
        && let Some(tok) = github_auth_token()
    {
        let escaped = tok.replace('\\', "\\\\").replace('"', "\\\"");
        let _ = writeln!(curl_cfg, "header = \"Authorization: Bearer {escaped}\"");
    }

    match cmd.spawn() {
        Ok(mut child) => {
            if let Some(mut stdin_pipe) = child.stdin.take() {
                let _ = stdin_pipe.write_all(curl_cfg.as_bytes()).await;
                let _ = stdin_pipe.shutdown().await;
            }

            let Some(mut stdout_pipe) = child.stdout.take() else {
                let _ = child.kill().await;
                return Err(CliError::UpgradeNetwork {
                    url: url.to_owned(),
                    source: TransferError::MissingStdoutPipe { tool: "curl" },
                });
            };
            let stderr_pipe = child.stderr.take();
            let stderr_task = tokio::spawn(async move {
                let Some(pipe) = stderr_pipe else {
                    return Vec::new();
                };
                let mut out = Vec::new();
                let mut limited = pipe.take(MAX_CURL_STDERR_BYTES as u64);
                let _ = limited.read_to_end(&mut out).await;
                out
            });
            let stderr_abort = stderr_task.abort_handle();

            let stream_res = timeout(max_duration.saturating_add(Duration::from_secs(5)), async {
                let file =
                    tokio::fs::File::create(dest)
                        .await
                        .map_err(|source| CliError::StateIo {
                            path: dest.to_path_buf(),
                            source,
                        })?;
                let mut writer = BufWriter::with_capacity(64 * 1024, file);
                let mut buf = vec![0u8; 32 * 1024];
                let mut downloaded: u64 = 0;
                let mut total_bytes = progress.and_then(|p| p.known_total_bytes);
                let mut header_checked = false;
                let mut tracker = SpeedTracker::new(Instant::now());
                let mut last_emit = Instant::now();

                if let Some(p) = progress {
                    let _ = p.tx.send_replace(TransferProgress {
                        stage: TransferStage::Downloading,
                        message: format!("Downloading {}…", p.asset_name),
                        asset_name: Some(p.asset_name.clone()),
                        target_version: p.target_version.clone(),
                        downloaded_bytes: 0,
                        total_bytes,
                        bytes_per_sec: 0.0,
                        eta_secs: None,
                    });
                }

                loop {
                    let n = stdout_pipe.read(&mut buf).await.map_err(|err| {
                        CliError::UpgradeNetwork {
                            url: url.to_owned(),
                            source: TransferError::ToolIo {
                                tool: "curl",
                                source: err,
                            },
                        }
                    })?;
                    if n == 0 {
                        break;
                    }

                    if !header_checked || total_bytes.is_none() {
                        let meta = parse_http_headers_file(&header_path);
                        if let Some(code) = meta.status_code {
                            header_checked = true;
                            if code >= 400 {
                                let _ = child.kill().await;
                                let _ = child.wait().await;
                                return Err(CliError::UpgradeNetwork {
                                    url: url.to_owned(),
                                    source: TransferError::HttpStatus { status: code },
                                });
                            }
                        }
                        if total_bytes.is_none() && meta.content_length.is_some() {
                            total_bytes = meta.content_length;
                        }
                    }

                    downloaded = downloaded.saturating_add(n as u64);
                    if downloaded > max_bytes {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                        return Err(CliError::UpgradeNetwork {
                            url: url.to_owned(),
                            source: TransferError::PayloadTooLarge {
                                limit_mib: (max_bytes / (1024 * 1024)).max(1),
                            },
                        });
                    }

                    if let Some(chunk) = buf.get(..n) {
                        writer
                            .write_all(chunk)
                            .await
                            .map_err(|source| CliError::StateIo {
                                path: dest.to_path_buf(),
                                source,
                            })?;
                    }

                    if let Some(p) = progress {
                        let now = Instant::now();
                        let rate = tracker.record(now, downloaded);
                        if now.duration_since(last_emit) >= PROGRESS_EMIT_INTERVAL
                            || downloaded == n as u64
                        {
                            last_emit = now;
                            let _ = p.tx.send_replace(TransferProgress {
                                stage: TransferStage::Downloading,
                                message: format!("Downloading {}…", p.asset_name),
                                asset_name: Some(p.asset_name.clone()),
                                target_version: p.target_version.clone(),
                                downloaded_bytes: downloaded,
                                total_bytes,
                                bytes_per_sec: rate,
                                eta_secs: estimate_eta_secs(downloaded, total_bytes, rate),
                            });
                        }
                    }
                }

                writer.flush().await.map_err(|source| CliError::StateIo {
                    path: dest.to_path_buf(),
                    source,
                })?;
                drop(writer);

                let exit_status = child.wait().await.map_err(|err| CliError::UpgradeNetwork {
                    url: url.to_owned(),
                    source: TransferError::ToolIo {
                        tool: "curl",
                        source: err,
                    },
                })?;
                let stderr_bytes = stderr_task.await.unwrap_or_default();

                let meta = parse_http_headers_file(&header_path);
                if let Some(code) = meta.status_code
                    && code >= 400
                {
                    return Err(CliError::UpgradeNetwork {
                        url: url.to_owned(),
                        source: TransferError::HttpStatus { status: code },
                    });
                }
                if !exit_status.success() {
                    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_owned();
                    return Err(CliError::UpgradeNetwork {
                        url: url.to_owned(),
                        source: if stderr.is_empty() {
                            TransferError::ToolExitStatus {
                                tool: "curl",
                                status: exit_status,
                            }
                        } else {
                            TransferError::ToolStderr {
                                tool: "curl",
                                stderr,
                            }
                        },
                    });
                }

                if let Some(p) = progress {
                    let now = Instant::now();
                    let rate = tracker.record(now, downloaded);
                    let final_total = total_bytes.or(meta.content_length).or(Some(downloaded));
                    let _ = p.tx.send_replace(TransferProgress {
                        stage: TransferStage::Downloading,
                        message: format!("Downloaded {}", p.asset_name),
                        asset_name: Some(p.asset_name.clone()),
                        target_version: p.target_version.clone(),
                        downloaded_bytes: downloaded,
                        total_bytes: final_total,
                        bytes_per_sec: rate,
                        eta_secs: Some(0),
                    });
                }
                Ok(())
            })
            .await;

            match stream_res {
                Ok(Ok(())) => Ok(()),
                Ok(Err(err)) => {
                    stderr_abort.abort();
                    let _ = fs::remove_file(dest);
                    Err(err)
                }
                Err(_) => {
                    stderr_abort.abort();
                    let _ = fs::remove_file(dest);
                    Err(CliError::UpgradeNetwork {
                        url: url.to_owned(),
                        source: TransferError::TimedOut,
                    })
                }
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            download_https_fallback(
                url,
                dest,
                max_duration,
                proxy,
                force_direct_when_no_proxy,
                progress,
            )
            .await
        }
        Err(err) => Err(CliError::UpgradeNetwork {
            url: url.to_owned(),
            source: TransferError::SpawnTool {
                tool: "curl",
                source: err,
            },
        }),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct HttpHeaderMeta {
    pub(super) status_code: Option<u16>,
    pub(super) content_length: Option<u64>,
}

/// Parses `curl -D` response headers and returns the final non-1xx, non-CONNECT HTTP block.
fn parse_http_headers_file(path: &Path) -> HttpHeaderMeta {
    let Ok(bytes) = read_file_bounded(path, "", MAX_HTTP_HEADER_FILE_BYTES) else {
        return HttpHeaderMeta::default();
    };
    parse_http_headers_text(&String::from_utf8_lossy(&bytes))
}

pub(super) fn parse_http_headers_text(text: &str) -> HttpHeaderMeta {
    let mut result = HttpHeaderMeta::default();
    let mut in_ignored_block = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("HTTP/"))
        {
            let code = line
                .split_whitespace()
                .nth(1)
                .and_then(|tok| tok.parse::<u16>().ok());
            let is_proxy_connect = line.to_ascii_lowercase().contains("connection established");
            if is_proxy_connect || code.is_some_and(|c| (100..200).contains(&c)) {
                in_ignored_block = true;
            } else {
                in_ignored_block = false;
                result = HttpHeaderMeta {
                    status_code: code,
                    content_length: None,
                };
            }
            continue;
        }
        if in_ignored_block {
            continue;
        }
        if let Some((name, val)) = line.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
            && let Ok(len) = val.trim().parse::<u64>()
        {
            result.content_length = Some(len);
        }
    }
    result
}

async fn wait_child_with_file_progress(
    tool: &'static str,
    child: tokio::process::Child,
    dest: &Path,
    max_duration: Duration,
    progress: Option<&DownloadProgressContext<'_>>,
) -> Result<std::process::Output, TransferError> {
    let Some(p) = progress else {
        return match timeout(max_duration, child.wait_with_output()).await {
            Ok(res) => res.map_err(|source| TransferError::ToolIo { tool, source }),
            Err(_) => Err(TransferError::TimedOut),
        };
    };

    let mut tracker = SpeedTracker::new(Instant::now());
    let mut wait_fut = std::pin::pin!(child.wait_with_output());
    let mut tick = tokio::time::interval(Duration::from_millis(120));
    let deadline = tokio::time::Instant::now() + max_duration;
    loop {
        tokio::select! {
            res = &mut wait_fut => {
                return res.map_err(|source| TransferError::ToolIo { tool, source });
            }
            () = tokio::time::sleep_until(deadline) => {
                return Err(TransferError::TimedOut);
            }
            _ = tick.tick() => {
                let downloaded = fs::metadata(dest).map_or(0, |m| m.len());
                let rate = tracker.record(Instant::now(), downloaded);
                let _ = p.tx.send_replace(TransferProgress {
                    stage: TransferStage::Downloading,
                    message: format!("Downloading {}…", p.asset_name),
                    asset_name: Some(p.asset_name.clone()),
                    target_version: p.target_version.clone(),
                    downloaded_bytes: downloaded,
                    total_bytes: p.known_total_bytes,
                    bytes_per_sec: rate,
                    eta_secs: estimate_eta_secs(downloaded, p.known_total_bytes, rate),
                });
            }
        }
    }
}

async fn download_https_fallback(
    url: &str,
    dest: &Path,
    max_duration: Duration,
    proxy: Option<&str>,
    force_direct_when_no_proxy: bool,
    progress: Option<&DownloadProgressContext<'_>>,
) -> Result<(), CliError> {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$ProgressPreference='SilentlyContinue'; if ($env:LG_UPG_PROXY) { Invoke-WebRequest -UseBasicParsing -Uri $env:LG_UPG_URL -OutFile $env:LG_UPG_OUT -Proxy $env:LG_UPG_PROXY } else { Invoke-WebRequest -UseBasicParsing -Uri $env:LG_UPG_URL -OutFile $env:LG_UPG_OUT }",
        ])
        .env("LG_UPG_URL", url)
        .env("LG_UPG_OUT", dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
        if let Some(p) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
            cmd.env("LG_UPG_PROXY", p);
        } else {
            cmd.env_remove("LG_UPG_PROXY");
            if force_direct_when_no_proxy {
                for &k in liftgate_proxy_env::OUTBOUND_PROXY_ENV_KEYS {
                    cmd.env_remove(k);
                }
            }
        }
        suppress_windows_console(&mut cmd);
        let child = cmd.spawn().map_err(|err| CliError::UpgradeNetwork {
            url: url.to_owned(),
            source: TransferError::SpawnTool {
                tool: "powershell.exe",
                source: err,
            },
        })?;
        let out =
            wait_child_with_file_progress("powershell.exe", child, dest, max_duration, progress)
                .await
                .map_err(|source| {
                    let _ = fs::remove_file(dest);
                    CliError::UpgradeNetwork {
                        url: url.to_owned(),
                        source,
                    }
                })?;
        if !out.status.success() {
            let _ = fs::remove_file(dest);
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            return Err(CliError::UpgradeNetwork {
                url: url.to_owned(),
                source: if stderr.is_empty() {
                    TransferError::ToolExitStatus {
                        tool: "powershell.exe",
                        status: out.status,
                    }
                } else {
                    TransferError::ToolStderr {
                        tool: "powershell.exe",
                        stderr,
                    }
                },
            });
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        for (tool, args) in [
            ("wget", vec!["--https-only", "-q", "-O"]),
            ("fetch", vec!["-q", "-o"]),
        ] {
            let mut cmd = Command::new(tool);
            if force_direct_when_no_proxy && proxy.is_none() && tool == "wget" {
                cmd.arg("--no-proxy");
            }
            cmd.args(&args)
                .arg(dest)
                .arg(url)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            if let Some(p) = proxy.map(str::trim).filter(|s| !s.is_empty()) {
                cmd.env("https_proxy", p).env("HTTPS_PROXY", p);
            } else if force_direct_when_no_proxy {
                for &k in liftgate_proxy_env::OUTBOUND_PROXY_ENV_KEYS {
                    cmd.env_remove(k);
                }
            }
            match cmd.spawn() {
                Ok(child) => {
                    let out =
                        wait_child_with_file_progress(tool, child, dest, max_duration, progress)
                            .await
                            .map_err(|source| {
                                let _ = fs::remove_file(dest);
                                CliError::UpgradeNetwork {
                                    url: url.to_owned(),
                                    source,
                                }
                            })?;
                    if out.status.success() {
                        return Ok(());
                    }
                    let _ = fs::remove_file(dest);
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                    return Err(CliError::UpgradeNetwork {
                        url: url.to_owned(),
                        source: if stderr.is_empty() {
                            TransferError::ToolExitStatus {
                                tool,
                                status: out.status,
                            }
                        } else {
                            TransferError::ToolStderr { tool, stderr }
                        },
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(CliError::UpgradeNetwork {
                        url: url.to_owned(),
                        source: TransferError::SpawnTool { tool, source: err },
                    });
                }
            }
        }
        Err(CliError::UpgradeNetwork {
            url: url.to_owned(),
            source: TransferError::NoHttpsDownloadTool,
        })
    }
}
