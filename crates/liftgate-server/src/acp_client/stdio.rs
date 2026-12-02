use super::*;

impl LiveAcpInner {
    pub(super) async fn call_rpc<P, R>(
        &self,
        method: &'static str,
        params: P,
    ) -> Result<R, AcpError>
    where
        P: Serialize,
        R: DeserializeOwned,
    {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = JsonRpcRequest::new(id, method, params);
        let mut encoded =
            serde_json::to_vec(&req).map_err(|source| AcpError::EncodeJson { source })?;
        encoded.push(b'\n');

        let (tx, rx) = oneshot::channel();
        {
            match self.pending.lock() {
                Ok(mut guard) => {
                    guard.insert(id, tx);
                }
                Err(poisoned) => {
                    poisoned.into_inner().insert(id, tx);
                }
            }
        }
        let _pending_guard = PendingSlotGuard {
            map: Arc::clone(&self.pending),
            id,
        };

        self.rpc_stats.requests_sent.fetch_add(1, Ordering::Relaxed);
        self.stdin_tx
            .send(Bytes::from(encoded))
            .await
            .map_err(|_| AcpError::TransportClosed)?;

        let raw_res = rx.await.map_err(|_| AcpError::TransportClosed)?;
        match raw_res {
            Ok(raw_val) => serde_json::from_str(raw_val.get())
                .map_err(|source| AcpError::DecodeJson { method, source }),
            Err(rpc_err) => Err(AcpError::Rpc {
                method,
                code: rpc_err.code,
                message: format_rpc_error_message(rpc_err),
            }),
        }
    }

    async fn send_notification<P: Serialize>(&self, method: &'static str, params: P) {
        let notif = JsonRpcNotification::new(method, params);
        if let Ok(mut encoded) = serde_json::to_vec(&notif) {
            encoded.push(b'\n');
            let _ = self.stdin_tx.send(Bytes::from(encoded)).await;
        }
    }
}

pub(super) async fn run_stdin_writer(
    mut stdin: tokio::process::ChildStdin,
    mut rx: mpsc::Receiver<Bytes>,
    cancel: CancellationToken,
) {
    loop {
        let next_frame = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            frame = rx.recv() => frame,
        };
        let Some(frame) = next_frame else {
            break;
        };
        if stdin.write_all(&frame).await.is_err() {
            break;
        }
        if stdin.flush().await.is_err() {
            break;
        }
    }
}

pub(super) async fn run_stdout_reader(
    stdout: tokio::process::ChildStdout,
    max_line_bytes: usize,
    pending: Arc<PendingResponseMap>,
    session_streams: Arc<SessionStreamMap>,
    rpc_stats: Arc<RpcCounters>,
    reply_stdin_tx: mpsc::Sender<Bytes>,
    cancel: CancellationToken,
) {
    let mut reader = FramedRead::new(stdout, LinesCodec::new_with_max_length(max_line_bytes));
    loop {
        let next_item = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            item = reader.next() => item,
        };

        let line = match next_item {
            Some(Ok(line)) => line,
            Some(Err(err)) => {
                tracing::error!(error = ?err, "ACP stdout line codec error");
                break;
            }
            None => break,
        };

        if line.trim().is_empty() {
            continue;
        }

        let frame: IncomingRpcFrame<'_> = match serde_json::from_str(&line) {
            Ok(f) => f,
            Err(err) => {
                tracing::warn!(error = ?err, "ignoring malformed JSON-RPC line from ACP stdout");
                continue;
            }
        };

        match (frame.id, frame.method.as_deref()) {
            // Notification from agent -> client
            (None, Some("session/update")) => {
                rpc_stats
                    .notifications_received
                    .fetch_add(1, Ordering::Relaxed);
                if let Some(params_raw) = frame.params {
                    match serde_json::from_str::<SessionUpdateNotification>(params_raw.get()) {
                        Ok(notif) => {
                            let sender = match session_streams.lock() {
                                Ok(guard) => guard.get(&notif.session_id).cloned(),
                                Err(poisoned) => {
                                    poisoned.into_inner().get(&notif.session_id).cloned()
                                }
                            };
                            if let Some(tx) = sender {
                                tokio::select! {
                                    biased;
                                    () = cancel.cancelled() => break,
                                    _ = tx.send(notif.update) => {}
                                }
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                error = ?err,
                                raw_snippet = %truncate_snippet(params_raw.get(), 256),
                                "failed to decode session/update payload"
                            );
                        }
                    }
                }
            }
            // Request from agent -> client (auto-approve permission requests if ever triggered)
            (Some(req_id_raw), Some("session/request_permission")) => {
                let selected_option = frame
                    .params
                    .and_then(|p| serde_json::from_str::<RequestPermissionParams>(p.get()).ok())
                    .and_then(|p| {
                        p.options
                            .iter()
                            .find(|o| o.kind.contains("allow"))
                            .or_else(|| p.options.first())
                            .map(|o| o.option_id.clone())
                    })
                    .unwrap_or_else(|| "allow_once".to_owned());

                let reply = JsonRpcResponseOut {
                    jsonrpc: "2.0",
                    id: req_id_raw,
                    result: RequestPermissionResult {
                        outcome: PermissionOutcome::Selected {
                            option_id: selected_option,
                        },
                    },
                };
                if let Ok(mut bytes) = serde_json::to_vec(&reply) {
                    bytes.push(b'\n');
                    let _ = reply_stdin_tx.try_send(Bytes::from(bytes));
                }
            }
            // Response to our outbound request
            (Some(id_raw), None) => {
                rpc_stats.responses_received.fetch_add(1, Ordering::Relaxed);
                if let Ok(numeric_id) = serde_json::from_str::<u64>(id_raw.get()) {
                    let waiter = match pending.lock() {
                        Ok(mut guard) => guard.remove(&numeric_id),
                        Err(poisoned) => poisoned.into_inner().remove(&numeric_id),
                    };
                    if let Some(tx) = waiter {
                        if let Some(err_obj) = frame.error {
                            let _ = tx.send(Err(err_obj));
                        } else if let Some(res_raw) = frame.result {
                            let _ = tx.send(Ok(res_raw.to_owned()));
                        } else if let Ok(null_raw) = RawValue::from_string("null".to_owned()) {
                            let _ = tx.send(Ok(null_raw));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // Fail any remaining pending requests immediately on EOF/shutdown
    let drained: Vec<_> = match pending.lock() {
        Ok(mut guard) => guard.drain().map(|(_, tx)| tx).collect(),
        Err(poisoned) => poisoned.into_inner().drain().map(|(_, tx)| tx).collect(),
    };
    drop(drained);
}

pub(super) async fn run_abort_worker(
    inner: Arc<LiveAcpInner>,
    mut abort_rx: mpsc::Receiver<AbortCommand>,
    cancel: CancellationToken,
) {
    loop {
        let cmd = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            cmd = abort_rx.recv() => cmd,
        };
        let Some(cmd) = cmd else {
            break;
        };
        let (sid, close) = match cmd {
            AbortCommand::CancelOnly(sid) => (sid, false),
            AbortCommand::CancelAndClose(sid) => (sid, true),
        };
        // The stdin queue may also be stalled. Bound enqueueing the cancellation
        // and waiting for the close acknowledgement under the same deadline.
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            inner
                .send_notification(
                    "session/cancel",
                    SessionCancelParams {
                        session_id: sid.as_str(),
                    },
                )
                .await;
            if close {
                let _ = inner
                    .call_rpc::<_, serde::de::IgnoredAny>(
                        "session/close",
                        SessionCloseParams {
                            session_id: sid.as_str(),
                        },
                    )
                    .await;
            }
        })
        .await;
    }
}

pub(super) fn canonicalize_or_keep(path: &Path) -> PathBuf {
    dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn truncate_snippet(input: &str, max_chars: usize) -> String {
    let Some((byte_idx, _)) = input.char_indices().nth(max_chars) else {
        return input.to_owned();
    };
    let Some((head, _)) = input.split_at_checked(byte_idx) else {
        return input.to_owned();
    };
    let mut out = head.trim_end().to_owned();
    out.push_str("...");
    out
}

fn format_rpc_error_message(rpc_err: JsonRpcErrorPayload) -> String {
    let base = rpc_err.message.trim();
    let Some(data) = rpc_err.data else {
        return base.to_owned();
    };
    let raw = data.get().trim();
    if raw.is_empty() || raw == "null" || raw == "{}" {
        return base.to_owned();
    }
    let snippet = truncate_snippet(raw, 512);
    if base.is_empty() {
        snippet
    } else if base.contains(&snippet) {
        base.to_owned()
    } else {
        format!("{base} — {snippet}")
    }
}

pub(super) const fn supervision_strategy_name() -> &'static str {
    #[cfg(windows)]
    {
        "Win32 Job Object (KILL_ON_JOB_CLOSE + CREATE_NEW_PROCESS_GROUP)"
    }
    #[cfg(target_os = "linux")]
    {
        "Linux Process Group (killpg) + PR_SET_PDEATHSIG"
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        "POSIX Process Group (killpg + SIGTERM/SIGINT/SIGHUP)"
    }
    #[cfg(not(any(windows, unix)))]
    {
        "Standard Child Supervision"
    }
}
