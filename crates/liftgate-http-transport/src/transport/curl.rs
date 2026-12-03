use super::*;

fn escape_curl_config_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 8);
    out.push('"');
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

struct TempBodyGuard(Option<std::path::PathBuf>);

impl Drop for TempBodyGuard {
    fn drop(&mut self) {
        if let Some(ref p) = self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn write_temp_request_body(bytes: &[u8]) -> Result<TempBodyGuard, PlatformApiError> {
    let path = std::env::temp_dir().join(format!("liftgate-req-{}.json", Uuid::new_v4()));
    #[cfg(unix)]
    {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| PlatformApiError::Transport {
                message: "failed creating temporary request payload file".to_owned(),
                source: Some(e),
            })?;
        f.write_all(bytes)
            .map_err(|e| PlatformApiError::Transport {
                message: "failed writing temporary request payload".to_owned(),
                source: Some(e),
            })?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&path, bytes).map_err(|e| PlatformApiError::Transport {
            message: "failed writing temporary request payload".to_owned(),
            source: Some(e),
        })?;
    }
    Ok(TempBodyGuard(Some(path)))
}

fn build_curl_stdin_config(req: &HttpRequestSpec, body_file: Option<&std::path::Path>) -> String {
    let mut cfg = String::with_capacity(1024);
    cfg.push_str(&format!("url = {}\n", escape_curl_config_string(&req.url)));
    cfg.push_str(&format!(
        "request = {}\n",
        escape_curl_config_string(req.method)
    ));
    for (k, v) in &req.headers {
        cfg.push_str(&format!(
            "header = {}\n",
            escape_curl_config_string(&format!("{k}: {v}"))
        ));
    }
    if body_file.is_some()
        && !req
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("expect"))
    {
        cfg.push_str("header = \"Expect:\"\n");
    }
    if let Some(proxy) = &req.proxy {
        cfg.push_str(&format!(
            "proxy = {}\n",
            escape_curl_config_string(proxy.as_str())
        ));
    } else if req.force_direct_proxy {
        cfg.push_str("noproxy = \"*\"\n");
    }
    if let Some(path) = body_file {
        cfg.push_str(&format!(
            "data-binary = {}\n",
            escape_curl_config_string(&format!("@{}", path.display()))
        ));
    }
    cfg
}

pub(super) async fn open_curl_sse(req: HttpRequestSpec) -> Result<HttpSseStream, PlatformApiError> {
    let total_timeout_ms = u64::try_from(req.total_timeout.as_millis()).unwrap_or(u64::MAX);
    let deadline = Instant::now() + req.total_timeout;
    let temp_body = match req.body.as_deref() {
        Some(b) if !b.is_empty() => Some(write_temp_request_body(b)?),
        _ => None,
    };
    let config_text =
        build_curl_stdin_config(&req, temp_body.as_ref().and_then(|g| g.0.as_deref()));

    let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
    let mut cmd = Command::new(curl_bin);
    let connect_secs = req.connect_timeout.as_secs().max(5).to_string();
    let max_secs = req.total_timeout.as_secs().max(30).to_string();
    let is_https = req
        .url
        .trim_start()
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"));
    cmd.args(["-q", "-sS", "-N"]);
    if !is_https {
        cmd.arg("--http1.1");
    }
    cmd.args([
        "--proto",
        "=http,https",
        "--suppress-connect-headers",
        "--keepalive-time",
        "15",
        "--connect-timeout",
        &connect_secs,
        "--max-time",
        &max_secs,
        "-D",
        "-",
        "--config",
        "-",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    if req.force_direct_proxy && req.proxy.is_none() {
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            cmd.env_remove(key);
        }
    }
    configure_command_group(&mut cmd);

    let mut child = cmd.spawn().map_err(|e| PlatformApiError::Transport {
        message: "failed to spawn curl for HTTPS SSE transport".to_owned(),
        source: Some(e),
    })?;
    let group_guard =
        ProcessGroupGuard::attach(&child).map_err(|e| PlatformApiError::Transport {
            message: format!("failed to attach curl process group: {e}"),
            source: None,
        })?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(config_text.as_bytes())
            .await
            .map_err(|e| PlatformApiError::Transport {
                message: "failed writing curl stdin config".to_owned(),
                source: Some(e),
            })?;
        drop(stdin);
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| PlatformApiError::Transport {
            message: "missing curl stdout pipe".to_owned(),
            source: None,
        })?;
    let mut stderr = child.stderr.take();
    let mut reader = BufReader::new(stdout);

    let headers = match timeout_at(deadline, read_http_response_headers(&mut reader)).await {
        Ok(Ok(h)) => h,
        Ok(Err(err)) => {
            let mut err_buf = String::new();
            if let Some(ref mut se) = stderr {
                let _ = tokio::io::AsyncReadExt::take(se, 16 * 1024)
                    .read_to_string(&mut err_buf)
                    .await;
            }
            if !err_buf.trim().is_empty() {
                return Err(PlatformApiError::Transport {
                    message: err_buf.trim().to_owned(),
                    source: None,
                });
            }
            return Err(err);
        }
        Err(_) => {
            return Err(PlatformApiError::Timeout {
                elapsed_ms: total_timeout_ms,
            });
        }
    };

    if !(200..300).contains(&headers.status) {
        let mut err_headers = headers;
        err_headers.chunked = false;
        let err_read_limit = Duration::from_secs(10).min(req.total_timeout);
        let err_body = timeout(
            err_read_limit,
            read_http_body_bounded(&mut reader, &err_headers, MAX_ERROR_BODY_BYTES),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
        return Err(PlatformApiError::from_http_status(
            err_headers.status,
            err_headers.retry_after_ms,
            &err_body,
        ));
    }

    let (tx, rx) = mpsc::channel(128);
    let cancel = CancellationToken::new();
    let cancel_child = cancel.clone();
    let cancel_guard = cancel.drop_guard();

    tokio::spawn(async move {
        let _keep_group = group_guard;
        let _keep_body = temp_body;
        let res = pump_http1_sse_body(
            &mut reader,
            false,
            deadline,
            total_timeout_ms,
            &tx,
            &cancel_child,
        )
        .await;
        let result = match res {
            Ok(()) => tokio::select! {
                biased;
                () = cancel_child.cancelled() => return,
                status = timeout_at(deadline, child.wait()) => match status {
                    Ok(Ok(status)) if status.success() => Ok(()),
                    Ok(Ok(status)) => Err(PlatformApiError::Transport {
                        message: format!("curl stream ended with {status}"), source: None,
                    }),
                    Ok(Err(source)) => Err(PlatformApiError::Transport {
                        message: "failed waiting for curl stream".to_owned(), source: Some(source),
                    }),
                    Err(_) => Err(PlatformApiError::Timeout { elapsed_ms: total_timeout_ms }),
                },
            },
            Err(err) => Err(err),
        };
        if let Err(err) = result {
            let _ = tx.send(Err(err)).await;
        }
    });

    Ok(HttpSseStream {
        status: headers.status,
        frames_rx: rx,
        _cancel_guard: cancel_guard,
    })
}

pub(super) async fn send_curl_buffered(
    req: HttpRequestSpec,
) -> Result<HttpJsonResponse, PlatformApiError> {
    let temp_body = match req.body.as_deref() {
        Some(b) if !b.is_empty() => Some(write_temp_request_body(b)?),
        _ => None,
    };
    let config_text =
        build_curl_stdin_config(&req, temp_body.as_ref().and_then(|g| g.0.as_deref()));

    let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
    let mut cmd = Command::new(curl_bin);
    let connect_secs = req.connect_timeout.as_secs().max(5).to_string();
    let max_secs = req.total_timeout.as_secs().max(20).to_string();
    cmd.args([
        "-q",
        "-sS",
        "--http1.1",
        "--proto",
        "=http,https",
        "--suppress-connect-headers",
        "--connect-timeout",
        &connect_secs,
        "--max-time",
        &max_secs,
        "-D",
        "-",
        "--config",
        "-",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    if req.force_direct_proxy && req.proxy.is_none() {
        for key in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            cmd.env_remove(key);
        }
    }
    configure_command_group(&mut cmd);

    let mut child = cmd.spawn().map_err(|e| PlatformApiError::Transport {
        message: "failed to spawn curl".to_owned(),
        source: Some(e),
    })?;
    let _group = ProcessGroupGuard::attach(&child).ok();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(config_text.as_bytes()).await;
        drop(stdin);
    }
    const MAX_CURL_STDOUT_BYTES: usize = 4 * 1024 * 1024 + 64 * 1024;
    const MAX_CURL_STDERR_BYTES: usize = 16 * 1024;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let read_res = timeout(req.total_timeout, async {
        let stdout_fut = async {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stdout_pipe {
                let mut chunk = [0u8; 8192];
                loop {
                    let n = tokio::io::AsyncReadExt::read(pipe, &mut chunk)
                        .await
                        .map_err(|e| PlatformApiError::Transport {
                            message: "curl stdout read failed".to_owned(),
                            source: Some(e),
                        })?;
                    if n == 0 {
                        break;
                    }
                    let Some(slice) = chunk.get(..n) else {
                        break;
                    };
                    if buf.len().saturating_add(slice.len()) > MAX_CURL_STDOUT_BYTES {
                        return Err(PlatformApiError::Protocol {
                            message: format!(
                                "upstream curl response exceeded {} byte limit",
                                MAX_CURL_STDOUT_BYTES
                            ),
                        });
                    }
                    buf.extend_from_slice(slice);
                }
            }
            Ok::<Vec<u8>, PlatformApiError>(buf)
        };
        let stderr_fut = async {
            let mut buf = Vec::new();
            if let Some(ref mut pipe) = stderr_pipe {
                let mut chunk = [0u8; 4096];
                while let Ok(n) = tokio::io::AsyncReadExt::read(pipe, &mut chunk).await {
                    if n == 0 {
                        break;
                    }
                    if let Some(slice) = chunk.get(..n) {
                        let remaining = MAX_CURL_STDERR_BYTES.saturating_sub(buf.len());
                        let take = remaining.min(slice.len());
                        if let Some(sub) = slice.get(..take) {
                            buf.extend_from_slice(sub);
                        }
                    }
                }
            }
            Ok::<Vec<u8>, PlatformApiError>(buf)
        };
        let (stdout_bytes, stderr_bytes) = tokio::try_join!(stdout_fut, stderr_fut)?;
        let status = child
            .wait()
            .await
            .map_err(|e| PlatformApiError::Transport {
                message: "curl wait failed".to_owned(),
                source: Some(e),
            })?;
        Ok::<(std::process::ExitStatus, Vec<u8>, Vec<u8>), PlatformApiError>((
            status,
            stdout_bytes,
            stderr_bytes,
        ))
    })
    .await;
    drop(temp_body);
    let (exit_status, stdout_bytes, stderr_bytes) = match read_res {
        Ok(Ok(tuple)) => tuple,
        Ok(Err(err)) => {
            let _ = child.start_kill();
            return Err(err);
        }
        Err(_) => {
            let _ = child.start_kill();
            return Err(PlatformApiError::Timeout {
                elapsed_ms: u64::try_from(req.total_timeout.as_millis()).unwrap_or(u64::MAX),
            });
        }
    };

    if !exit_status.success() && stdout_bytes.is_empty() {
        return Err(PlatformApiError::Transport {
            message: String::from_utf8_lossy(&stderr_bytes).trim().to_owned(),
            source: None,
        });
    }
    let mut reader = BufReader::new(stdout_bytes.as_slice());
    let mut headers = read_http_response_headers(&mut reader).await?;
    headers.chunked = false;
    let body = read_http_body_bounded(&mut reader, &headers, 4 * 1024 * 1024).await?;
    Ok(HttpJsonResponse {
        status: headers.status,
        retry_after_ms: headers.retry_after_ms,
        body,
    })
}
