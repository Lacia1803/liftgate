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
    if req.method.eq_ignore_ascii_case("HEAD") {
        cfg.push_str("head\n");
    } else {
        cfg.push_str(&format!(
            "request = {}\n",
            escape_curl_config_string(req.method)
        ));
    }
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

fn new_curl_command(req: &HttpRequestSpec) -> Command {
    let curl_bin = if cfg!(windows) { "curl.exe" } else { "curl" };
    let mut cmd = Command::new(curl_bin);
    // `--disable` MUST be the very first CLI flag so ambient `~/.curlrc` (`location`, `proxy`,
    // `include`, etc.) can never override Liftgate's non-following / vault-scoped contract.
    cmd.args(["--disable", "--globoff"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if req.force_direct_proxy && req.proxy.is_none() {
        for &key in liftgate_proxy_env::OUTBOUND_PROXY_ENV_KEYS {
            cmd.env_remove(key);
        }
    }
    configure_command_group(&mut cmd);
    cmd
}

/// curl writes these transfer counters to stderr, separately from provider-controlled headers and SSE.
fn retryable_connect_failure(exit_code: Option<i32>, counters: &str) -> bool {
    // Newer curl versions set time_pretransfer even on failed CONNECTs. Check the
    // actual uploaded bytes and origin TLS handshake instead.
    let Some((response, rest)) = counters.split_once(" 0 0.000000 ") else {
        return false;
    };
    let Some((proxy_status, request_size)) = rest.split_once(' ') else {
        return false;
    };
    let Ok(request_bytes) = request_size.parse::<u64>() else {
        return false;
    };
    match (exit_code, response, proxy_status) {
        (Some(28 | 35), "000", "000") => request_bytes == 0,
        // Some curl versions include the CONNECT headers in size_request. Before the
        // origin TLS handshake, the only HTTP request sent could have been the tunnel setup.
        (Some(28 | 35), "000", "200") => true,
        // curl reports refused CONNECT tunnels as either a connect (7) or receive (56) error.
        (Some(7 | 56), _, "502" | "503" | "504") => response == "000" || response == proxy_status,
        _ => false,
    }
}

async fn spawn_curl_sse(
    req: &HttpRequestSpec,
    config_text: &str,
    remaining: Duration,
    is_https: bool,
) -> Result<(tokio::process::Child, ProcessGroupGuard), PlatformApiError> {
    let mut cmd = new_curl_command(req);
    let connect_secs = req.connect_timeout.min(remaining).as_secs_f64().to_string();
    let max_secs = remaining.as_secs_f64().to_string();
    cmd.args(["-sS", "-N"]);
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
        "--write-out",
        "%{stderr}\nliftgate-transfer: %{response_code} %{size_upload} %{time_appconnect} %{http_connect} %{size_request}\n",
        "-D",
        "-",
        "--config",
        "-",
    ]);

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

    Ok((child, group_guard))
}

pub(super) async fn open_curl_sse(
    req: HttpRequestSpec,
    is_https: bool,
) -> Result<HttpSseStream, PlatformApiError> {
    let total_timeout_ms = u64::try_from(req.total_timeout.as_millis()).unwrap_or(u64::MAX);
    let deadline = Instant::now() + req.total_timeout;
    let temp_body = match req.body.as_deref() {
        Some(b) if !b.is_empty() => Some(write_temp_request_body(b)?),
        _ => None,
    };
    let config_text =
        build_curl_stdin_config(&req, temp_body.as_ref().and_then(|g| g.0.as_deref()));

    let timeout_error = || PlatformApiError::Timeout {
        elapsed_ms: total_timeout_ms,
    };
    let mut retried = false;
    let (headers, mut reader, mut child, group_guard) = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_error());
        }
        let (mut child, group_guard) = timeout_at(
            deadline,
            spawn_curl_sse(&req, &config_text, remaining, is_https),
        )
        .await
        .map_err(|_| timeout_error())??;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| PlatformApiError::Transport {
                message: "missing curl stdout pipe".to_owned(),
                source: None,
            })?;
        let mut reader = BufReader::new(stdout);
        let first = timeout_at(deadline, reader.fill_buf())
            .await
            .map_err(|_| timeout_error())?
            .map_err(|source| PlatformApiError::Transport {
                message: "failed reading curl response".to_owned(),
                source: Some(source),
            })?;
        if !first.is_empty() {
            let headers = timeout_at(deadline, read_http_response_headers(&mut reader))
                .await
                .map_err(|_| timeout_error())??;
            break (headers, reader, child, group_guard);
        }

        const MAX_DIAGNOSTIC_BYTES: usize = 16 * 1024;
        let mut diagnostic = String::new();
        let mut complete_diagnostic = false;
        if let Some(stderr) = child.stderr.take() {
            let mut stderr = stderr.take(MAX_DIAGNOSTIC_BYTES as u64);
            let read = stderr.read_to_string(&mut diagnostic);
            complete_diagnostic =
                matches!(timeout_at(deadline, read).await, Ok(Ok(n)) if n < MAX_DIAGNOSTIC_BYTES);
        }
        let (message, counters) = diagnostic
            .trim_end()
            .rsplit_once("\nliftgate-transfer: ")
            .unwrap_or((diagnostic.trim(), ""));
        let exit_code = if complete_diagnostic && !counters.is_empty() {
            timeout_at(deadline, child.wait())
                .await
                .ok()
                .and_then(Result::ok)
                .and_then(|status| status.code())
        } else {
            None
        };
        drop(group_guard);
        let backoff = Duration::from_millis(100 + Uuid::new_v4().as_u64_pair().0 % 100);
        if is_https
            && !retried
            && retryable_connect_failure(exit_code, counters)
            && deadline.saturating_duration_since(Instant::now()) > backoff
        {
            retried = true;
            tokio::time::sleep(backoff).await;
            continue;
        }
        return Err(PlatformApiError::Transport {
            message: if message.trim().is_empty() {
                "curl closed before HTTP response headers".to_owned()
            } else {
                message.trim().to_owned()
            },
            source: None,
        });
    };

    if !(200..300).contains(&headers.status) {
        let mut err_headers = headers;
        err_headers.chunked = false;
        let err_body = timeout_at(
            deadline.min(Instant::now() + Duration::from_secs(10)),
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
    const MAX_CURL_STDOUT_BYTES: usize = 4 * 1024 * 1024 + 64 * 1024;
    let cmd = new_curl_command(&req);
    let stdout_bytes = run_curl_oneshot(
        cmd,
        &req,
        &config_text,
        &["--http1.1", "-D", "-"],
        (5, 20),
        MAX_CURL_STDOUT_BYTES,
    )
    .await;
    drop(temp_body);
    let stdout_bytes = stdout_bytes?;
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

pub(super) async fn send_curl_head(
    req: HttpRequestSpec,
) -> Result<HttpHeadResponse, PlatformApiError> {
    let cmd = new_curl_command(&req);
    send_curl_head_with_cmd(cmd, req).await
}

#[cfg(test)]
pub(super) async fn send_curl_head_with_curl_home(
    req: HttpRequestSpec,
    curl_home: &std::path::Path,
) -> Result<HttpHeadResponse, PlatformApiError> {
    let mut cmd = new_curl_command(&req);
    cmd.env("CURL_HOME", curl_home);
    send_curl_head_with_cmd(cmd, req).await
}

async fn send_curl_head_with_cmd(
    cmd: Command,
    req: HttpRequestSpec,
) -> Result<HttpHeadResponse, PlatformApiError> {
    let config_text = build_curl_stdin_config(&req, None);
    const MAX_CURL_HEAD_STDOUT_BYTES: usize = 64 * 1024;
    let stdout_bytes = run_curl_oneshot(
        cmd,
        &req,
        &config_text,
        &[],
        (1, 1),
        MAX_CURL_HEAD_STDOUT_BYTES,
    )
    .await?;
    let mut reader = BufReader::new(stdout_bytes.as_slice());
    let headers = read_http_response_headers(&mut reader).await?;
    Ok(HttpHeadResponse {
        status: headers.status,
        location: headers.location,
        retry_after_ms: headers.retry_after_ms,
    })
}

async fn run_curl_oneshot(
    mut cmd: Command,
    req: &HttpRequestSpec,
    config_text: &str,
    extra_flags: &[&str],
    min_timeout_secs: (u64, u64),
    max_stdout_bytes: usize,
) -> Result<Vec<u8>, PlatformApiError> {
    let connect_secs = req
        .connect_timeout
        .as_secs()
        .max(min_timeout_secs.0)
        .to_string();
    let max_secs = req
        .total_timeout
        .as_secs()
        .max(min_timeout_secs.1)
        .to_string();
    cmd.args([
        "-sS",
        "--proto",
        "=http,https",
        "--suppress-connect-headers",
        "--connect-timeout",
        &connect_secs,
        "--max-time",
        &max_secs,
    ]);
    cmd.args(extra_flags);
    cmd.args(["--config", "-"]);

    let mut child = cmd.spawn().map_err(|e| PlatformApiError::Transport {
        message: "failed to spawn curl".to_owned(),
        source: Some(e),
    })?;
    let _group = ProcessGroupGuard::attach(&child).ok();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(config_text.as_bytes()).await;
        drop(stdin);
    }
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
                    if buf.len().saturating_add(slice.len()) > max_stdout_bytes {
                        return Err(PlatformApiError::Protocol {
                            message: format!(
                                "upstream curl response exceeded {max_stdout_bytes} byte limit"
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
    Ok(stdout_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_requires_curl_to_confirm_that_no_request_left_the_gateway() {
        assert!(retryable_connect_failure(
            Some(28),
            "000 0 0.000000 200 134"
        ));
        assert!(retryable_connect_failure(Some(35), "000 0 0.000000 000 0"));
        assert!(retryable_connect_failure(
            Some(56),
            "000 0 0.000000 502 134"
        ));
        assert!(retryable_connect_failure(Some(7), "000 0 0.000000 502 0"));
        assert!(!retryable_connect_failure(
            Some(28),
            "000 10 0.001111 200 148"
        ));
        assert!(!retryable_connect_failure(
            Some(28),
            "000 0 0.000000 000 148"
        ));
        assert!(!retryable_connect_failure(
            Some(28),
            "000 0 0.001111 200 134"
        ));
        assert!(!retryable_connect_failure(Some(35), ""));
    }

    #[tokio::test]
    async fn failed_connect_tunnel_is_reopened_once_on_the_same_proxy() {
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url =
            ProxyUrl::try_new(format!("http://{}", proxy.local_addr().unwrap())).unwrap();
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&attempts);
        let server = tokio::spawn(async move {
            loop {
                let (socket, _) = proxy.accept().await.unwrap();
                let status = if seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed) == 0 {
                    "502 Bad Gateway"
                } else {
                    "407 Proxy Authentication Required"
                };
                let mut reader = BufReader::new(socket);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                assert!(line.starts_with("CONNECT liftgate-test.invalid:443 "));
                loop {
                    line.clear();
                    if reader.read_line(&mut line).await.unwrap() == 0 || line.trim().is_empty() {
                        break;
                    }
                }
                reader
                    .get_mut()
                    .write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let req = HttpRequestSpec {
            method: "POST",
            url: "https://liftgate-test.invalid/v1/responses".to_owned(),
            headers: Vec::new(),
            body: Some(Bytes::from_static(b"{}")),
            proxy: Some(proxy_url),
            force_direct_proxy: false,
            connect_timeout: Duration::from_secs(2),
            total_timeout: Duration::from_secs(5),
        };
        let Err(error) = DefaultHttpTransport.open_sse(req).await else {
            panic!("the loopback proxy refused both tunnels");
        };
        server.abort();
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::Relaxed),
            2,
            "{error}"
        );
        assert!(matches!(error, PlatformApiError::Transport { .. }));
    }
}
