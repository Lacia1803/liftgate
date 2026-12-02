use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use liftgate_server::{
    acp_client::AcpBackend,
    error::AcpError,
    routes::{ADMIN_SHUTDOWN_HEADER, AdminShutdownHandle, AppState, EmbeddedUiAsset, build_router},
    session_pool::SessionPool,
    telemetry::{CacheTelemetryConfig, TelemetryHub},
    turn_runner::GatewayRuntimeConfig,
};
use liftgate_types::{
    acp::{
        AcpChunkContent, AcpPromptBlock, AcpUsage, AvailableModel, McpServerConfig, ModelsCatalog,
        ModesCatalog, PromptTurnResult, SessionNewResult, SessionUpdateNotification,
        SessionUpdatePayload,
    },
    config::{
        AcpModeId, CacheHitThresholdBps, GatewayLimits, LowCacheRecordLimit, ModelId, SessionId,
    },
    test_support::{mock_acp_usage, mock_available_models},
};
use serde_json::{Value, json, value::RawValue};
use tokio::sync::mpsc;
use tower::ServiceExt;

/// Scripted behavior for a single mock ACP turn.
enum MockScript {
    Immediate {
        thoughts: Vec<String>,
        chunks_template: Vec<String>,
    },
    ImmediateWithExactUsage {
        usage: AcpUsage,
        reply: String,
    },
    ImmediateWithUsage {
        usage_updates: Vec<(u64, u64)>,
        chunks_template: Vec<String>,
    },
    ChunksThenHang {
        chunks_template: Vec<String>,
    },
    PacedChunks {
        chunk_delay: Duration,
        chunks_template: Vec<String>,
    },
    UpdatesThenHang {
        initial_chunk_template: String,
        trailing_updates: Vec<SessionUpdatePayload>,
    },
    RawJsonUpdateFrames {
        frames: Vec<Value>,
        usage: AcpUsage,
    },
    WebSearchSplitDelta {
        query: String,
        answer: String,
    },
    RpcError {
        code: i64,
        message: String,
    },
    HangForever,
    QueuedAtDeadline(String),
    SoftCancellableHang {
        cancel_rx: Arc<tokio::sync::Notify>,
        cancelled_usage: AcpUsage,
        initial_updates: Vec<SessionUpdatePayload>,
    },
    McpInteractive {
        steps: Vec<McpMockStep>,
        cancelled_usage: AcpUsage,
    },
}

enum McpMockStep {
    CallTool {
        usage_used: u64,
        thoughts: Vec<String>,
        pre_text_templates: Vec<String>,
        mcp_name: String,
        arguments: Value,
        expect_reply_substrings: Vec<&'static str>,
    },
    FinalReply {
        usage_used: u64,
        thoughts: Vec<String>,
        chunks_template: Vec<String>,
        final_usage: AcpUsage,
    },
    StallUntilCancelled {
        pre_updates: Vec<SessionUpdatePayload>,
        entered_stall: Option<Arc<tokio::sync::Notify>>,
    },
}

async fn post_loopback_mcp_raw(url: &str, body_bytes: &[u8]) -> (u16, Vec<u8>) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let rest = url
        .strip_prefix("http://")
        .expect("loopback MCP URL must start with http://");
    let (host_port, path) = rest.split_once('/').map_or((rest, "/"), |(hp, p)| (hp, p));
    let req_path = if path.starts_with('/') {
        path.to_owned()
    } else {
        format!("/{path}")
    };
    let mut stream = tokio::net::TcpStream::connect(host_port)
        .await
        .expect("must connect to loopback MCP listener");
    let header = format!(
        "POST {req_path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body_bytes.len()
    );
    stream.write_all(header.as_bytes()).await.unwrap();
    if let Err(err) = stream.write_all(body_bytes).await {
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
            ),
            "unexpected loopback MCP write error: {err}"
        );
    }
    let _ = stream.flush().await;

    let mut raw_resp = Vec::new();
    if let Err(err) = stream.read_to_end(&mut raw_resp).await {
        assert!(
            matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
            ) && !raw_resp.is_empty(),
            "unexpected loopback MCP read error: {err} (bytes_read={})",
            raw_resp.len()
        );
    }
    let sep = raw_resp
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("HTTP response header separator");
    let head_str = String::from_utf8_lossy(&raw_resp[..sep]);
    let status = head_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("HTTP status code");
    let resp_body = raw_resp[sep + 4..].to_vec();
    (status, resp_body)
}

async fn post_loopback_mcp_json(url: &str, payload: &Value) -> (u16, Option<Value>) {
    let bytes = serde_json::to_vec(payload).unwrap();
    let (status, resp_bytes) = post_loopback_mcp_raw(url, &bytes).await;
    let parsed = if resp_bytes.is_empty() {
        None
    } else {
        Some(serde_json::from_slice(&resp_bytes).unwrap())
    };
    (status, parsed)
}

struct RecordedPrompt {
    session_id: String,
    text_joined: String,
    image_blocks: Vec<(String, usize)>,
}

struct MockAcpBackend {
    next_session_num: AtomicUsize,
    aborted_count: AtomicUsize,
    fail_model_on_session: Option<&'static str>,
    soft_cancel_enabled: std::sync::atomic::AtomicBool,
    soft_cancel_notify_slot: Mutex<Option<Arc<tokio::sync::Notify>>>,
    session_cancel_notifiers: Mutex<std::collections::HashMap<String, Arc<tokio::sync::Notify>>>,
    session_nonces: Mutex<Vec<(String, String)>>,
    session_mcp_servers: Mutex<Vec<(String, Vec<McpServerConfig>)>>,
    recorded_system_appends: Mutex<Vec<String>>,
    recorded_models: Mutex<Vec<String>>,
    recorded_prompts: Mutex<Vec<RecordedPrompt>>,
    scripts: Mutex<VecDeque<MockScript>>,
}

impl MockAcpBackend {
    fn new(scripts: Vec<MockScript>) -> Self {
        Self {
            next_session_num: AtomicUsize::new(1),
            aborted_count: AtomicUsize::new(0),
            fail_model_on_session: None,
            soft_cancel_enabled: std::sync::atomic::AtomicBool::new(false),
            soft_cancel_notify_slot: Mutex::new(None),
            session_cancel_notifiers: Mutex::new(std::collections::HashMap::new()),
            session_nonces: Mutex::new(Vec::new()),
            session_mcp_servers: Mutex::new(Vec::new()),
            recorded_system_appends: Mutex::new(Vec::new()),
            recorded_models: Mutex::new(Vec::new()),
            recorded_prompts: Mutex::new(Vec::new()),
            scripts: Mutex::new(VecDeque::from(scripts)),
        }
    }

    fn enable_soft_cancel(&self) {
        self.soft_cancel_enabled.store(true, Ordering::SeqCst);
    }

    fn enable_soft_cancel_with_notify(&self, notify: Arc<tokio::sync::Notify>) {
        self.soft_cancel_enabled.store(true, Ordering::SeqCst);
        *self.soft_cancel_notify_slot.lock().unwrap() = Some(notify);
    }

    fn extract_nonce(system_append: &str) -> String {
        let marker = "<agy_tool_call_";
        if let Some((_, after)) = system_append.split_once(marker)
            && let Some((nonce, _)) = after.split_once('>')
        {
            return nonce.to_owned();
        }
        "none".to_owned()
    }
}

impl liftgate_server::agy_instances::ManagedAgyBackend for MockAcpBackend {}

impl AcpBackend for MockAcpBackend {
    fn available_models(&self) -> Vec<AvailableModel> {
        mock_available_models()
    }

    async fn create_session(&self, system_append: &str) -> Result<SessionNewResult, AcpError> {
        self.create_session_with_mcp(system_append, &[]).await
    }

    async fn create_session_with_mcp(
        &self,
        system_append: &str,
        mcp_servers: &[McpServerConfig],
    ) -> Result<SessionNewResult, AcpError> {
        let n = self.next_session_num.fetch_add(1, Ordering::SeqCst);
        let sid_str = format!("sess_{n}");
        let nonce = Self::extract_nonce(system_append);
        self.recorded_system_appends
            .lock()
            .unwrap()
            .push(system_append.to_owned());
        self.session_nonces
            .lock()
            .unwrap()
            .push((sid_str.clone(), nonce));
        self.session_mcp_servers
            .lock()
            .unwrap()
            .push((sid_str.clone(), mcp_servers.to_vec()));
        self.session_cancel_notifiers
            .lock()
            .unwrap()
            .insert(sid_str.clone(), Arc::new(tokio::sync::Notify::new()));

        Ok(SessionNewResult {
            session_id: SessionId::try_new(sid_str).unwrap(),
            models: ModelsCatalog {
                available_models: mock_available_models(),
                current_model_id: Some("gemini-4-carbon-medium".to_owned()),
            },
            modes: ModesCatalog::default(),
        })
    }

    async fn set_session_model(
        &self,
        session_id: &SessionId,
        model_id: &ModelId,
    ) -> Result<(), AcpError> {
        if self.fail_model_on_session == Some(session_id.as_str()) {
            return Err(AcpError::TransportClosed);
        }
        self.recorded_models
            .lock()
            .unwrap()
            .push(model_id.as_str().to_owned());
        Ok(())
    }

    async fn set_session_mode(
        &self,
        _session_id: &SessionId,
        _mode_id: &AcpModeId,
    ) -> Result<(), AcpError> {
        Ok(())
    }

    async fn start_prompt(
        &self,
        session_id: &SessionId,
        prompt: &[AcpPromptBlock],
        updates_tx: mpsc::Sender<SessionUpdatePayload>,
    ) -> Result<PromptTurnResult, AcpError> {
        let joined = prompt
            .iter()
            .filter_map(|b| match b {
                AcpPromptBlock::Text { text } => Some(text.as_str()),
                AcpPromptBlock::Image { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let image_blocks = prompt
            .iter()
            .filter_map(|b| match b {
                AcpPromptBlock::Image { data, mime_type } => Some((mime_type.clone(), data.len())),
                AcpPromptBlock::Text { .. } => None,
            })
            .collect::<Vec<_>>();

        self.recorded_prompts.lock().unwrap().push(RecordedPrompt {
            session_id: session_id.as_str().to_owned(),
            text_joined: joined,
            image_blocks,
        });

        let turn_cancel = Arc::new(tokio::sync::Notify::new());
        self.session_cancel_notifiers
            .lock()
            .unwrap()
            .insert(session_id.as_str().to_owned(), Arc::clone(&turn_cancel));

        let nonce = self
            .session_nonces
            .lock()
            .unwrap()
            .iter()
            .find(|(sid, _)| sid == session_id.as_str())
            .map(|(_, n)| n.clone())
            .unwrap_or_default();

        let script = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(MockScript::Immediate {
                thoughts: vec![],
                chunks_template: vec!["OK".to_owned()],
            });

        match script {
            MockScript::Immediate {
                thoughts,
                chunks_template,
            } => {
                for th in thoughts {
                    let _ = updates_tx
                        .send(SessionUpdatePayload::AgentThoughtChunk {
                            content: AcpChunkContent {
                                content_type: "text".to_owned(),
                                text: th,
                            },
                        })
                        .await;
                }
                for raw_chunk in chunks_template {
                    let hydrated = raw_chunk.replace("{NONCE}", &nonce);
                    let _ = updates_tx
                        .send(SessionUpdatePayload::AgentMessageChunk {
                            content: AcpChunkContent {
                                content_type: "text".to_owned(),
                                text: hydrated,
                            },
                        })
                        .await;
                }
                Ok(PromptTurnResult {
                    stop_reason: "end_turn".to_owned(),
                    usage: mock_acp_usage(100, 25, 10),
                    error: None,
                })
            }
            MockScript::ImmediateWithExactUsage { usage, reply } => {
                let hydrated = reply.replace("{NONCE}", &nonce);
                let _ = updates_tx
                    .send(SessionUpdatePayload::AgentMessageChunk {
                        content: AcpChunkContent {
                            content_type: "text".to_owned(),
                            text: hydrated,
                        },
                    })
                    .await;
                Ok(PromptTurnResult {
                    stop_reason: "end_turn".to_owned(),
                    usage,
                    error: None,
                })
            }
            MockScript::ImmediateWithUsage {
                usage_updates,
                chunks_template,
            } => {
                if let Some(&(first_used, first_size)) = usage_updates.first() {
                    let _ = updates_tx
                        .send(SessionUpdatePayload::UsageUpdate {
                            used: first_used,
                            size: first_size,
                        })
                        .await;
                }
                for raw_chunk in chunks_template {
                    let hydrated = raw_chunk.replace("{NONCE}", &nonce);
                    let _ = updates_tx
                        .send(SessionUpdatePayload::AgentMessageChunk {
                            content: AcpChunkContent {
                                content_type: "text".to_owned(),
                                text: hydrated,
                            },
                        })
                        .await;
                }
                for &(used, size) in usage_updates.iter().skip(1) {
                    let _ = updates_tx
                        .send(SessionUpdatePayload::UsageUpdate { used, size })
                        .await;
                }
                Ok(PromptTurnResult {
                    stop_reason: "end_turn".to_owned(),
                    usage: mock_acp_usage(100, 25, 10),
                    error: None,
                })
            }
            MockScript::ChunksThenHang { chunks_template } => {
                for raw_chunk in chunks_template {
                    let hydrated = raw_chunk.replace("{NONCE}", &nonce);
                    let _ = updates_tx
                        .send(SessionUpdatePayload::AgentMessageChunk {
                            content: AcpChunkContent {
                                content_type: "text".to_owned(),
                                text: hydrated,
                            },
                        })
                        .await;
                }
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(PromptTurnResult::default())
            }
            MockScript::PacedChunks {
                chunk_delay,
                chunks_template,
            } => {
                for (idx, raw_chunk) in chunks_template.into_iter().enumerate() {
                    if idx > 0 {
                        tokio::time::sleep(chunk_delay).await;
                    }
                    let hydrated = raw_chunk.replace("{NONCE}", &nonce);
                    let _ = updates_tx
                        .send(SessionUpdatePayload::AgentMessageChunk {
                            content: AcpChunkContent {
                                content_type: "text".to_owned(),
                                text: hydrated,
                            },
                        })
                        .await;
                }
                Ok(PromptTurnResult {
                    stop_reason: "end_turn".to_owned(),
                    usage: mock_acp_usage(100, 40, 10),
                    error: None,
                })
            }
            MockScript::UpdatesThenHang {
                initial_chunk_template,
                trailing_updates,
            } => {
                let hydrated = initial_chunk_template.replace("{NONCE}", &nonce);
                let _ = updates_tx
                    .send(SessionUpdatePayload::AgentMessageChunk {
                        content: AcpChunkContent {
                            content_type: "text".to_owned(),
                            text: hydrated,
                        },
                    })
                    .await;
                for upd in trailing_updates {
                    let _ = updates_tx.send(upd).await;
                }
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(PromptTurnResult::default())
            }
            MockScript::RawJsonUpdateFrames { frames, usage } => {
                for frame in frames {
                    let raw_params = json!({
                        "sessionId": session_id.as_str(),
                        "update": frame,
                    })
                    .to_string();
                    let notif: SessionUpdateNotification = serde_json::from_str(&raw_params)
                        .expect("mock raw JSON session/update frame must deserialize");
                    let _ = updates_tx.send(notif.update).await;
                }
                Ok(PromptTurnResult {
                    stop_reason: "end_turn".to_owned(),
                    usage,
                    error: None,
                })
            }
            MockScript::WebSearchSplitDelta { query, answer } => {
                let tc_notif: SessionUpdateNotification = serde_json::from_str(
                    &json!({
                        "sessionId": session_id.as_str(),
                        "update": {
                            "sessionUpdate": "tool_call",
                            "toolCallId": "search_1",
                            "name": "search_web",
                            "args": { "query": query },
                            "status": "in_progress",
                            "kind": "search",
                            "title": format!("\"{query}\" on Web"),
                            "rawInput": { "query": query }
                        }
                    })
                    .to_string(),
                )
                .expect("real agy acp search_web tool_call frame must deserialize");
                let _ = updates_tx.send(tc_notif.update).await;
                // ACP `tool_call_update` omits unchanged `kind` and `rawInput`
                let _ = updates_tx
                    .send(SessionUpdatePayload::ToolCallUpdate {
                        tool_call_id: "search_1".to_owned(),
                        name: String::new(),
                        status: "completed".to_owned(),
                        kind: String::new(),
                        title: String::new(),
                        args: None,
                        raw_input: None,
                    })
                    .await;
                let _ = updates_tx
                    .send(SessionUpdatePayload::AgentMessageChunk {
                        content: AcpChunkContent {
                            content_type: "text".to_owned(),
                            text: answer,
                        },
                    })
                    .await;
                Ok(PromptTurnResult {
                    stop_reason: "end_turn".to_owned(),
                    usage: mock_acp_usage(80, 20, 0),
                    error: None,
                })
            }
            MockScript::RpcError { code, message } => Err(AcpError::Rpc {
                method: "session/prompt",
                code,
                message,
            }),
            MockScript::QueuedAtDeadline(text) => {
                updates_tx
                    .send(SessionUpdatePayload::Unknown)
                    .await
                    .unwrap();
                updates_tx
                    .send(SessionUpdatePayload::AgentMessageChunk {
                        content: AcpChunkContent {
                            content_type: "text".into(),
                            text,
                        },
                    })
                    .await
                    .unwrap();
                // Advance before yielding so the queue and watchdog become ready together.
                tokio::time::advance(Duration::from_secs(60)).await;
                tokio::time::sleep(Duration::from_secs(1)).await;
                Ok(PromptTurnResult {
                    stop_reason: "end_turn".into(),
                    ..Default::default()
                })
            }
            MockScript::HangForever => {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(PromptTurnResult::default())
            }
            MockScript::SoftCancellableHang {
                cancel_rx,
                cancelled_usage,
                initial_updates,
            } => {
                for mut upd in initial_updates {
                    if let SessionUpdatePayload::AgentMessageChunk { content } = &mut upd {
                        content.text = content.text.replace("{NONCE}", &nonce);
                    }
                    let _ = updates_tx.send(upd).await;
                }
                cancel_rx.notified().await;
                Ok(PromptTurnResult {
                    stop_reason: "cancelled".to_owned(),
                    usage: cancelled_usage,
                    error: None,
                })
            }
            MockScript::McpInteractive {
                steps,
                cancelled_usage,
            } => {
                let mcp_url = self
                    .session_mcp_servers
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(sid, _)| sid == session_id.as_str())
                    .and_then(|(_, cfgs)| cfgs.first())
                    .and_then(|cfg| cfg.url.clone())
                    .expect("McpInteractive requires loopback MCP server URL on session/new");
                let sess_cancel = self
                    .session_cancel_notifiers
                    .lock()
                    .unwrap()
                    .get(session_id.as_str())
                    .cloned()
                    .unwrap_or_else(|| Arc::new(tokio::sync::Notify::new()));

                // Simulate exact `agy acp` v1.5.14 MCP handshake on `session/new`:
                // 1) `server/discover` -> `-32601`
                let (disc_status, disc_body) = post_loopback_mcp_json(
                    &mcp_url,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "server/discover",
                        "params": { "protocolVersion": "2026-07-28" }
                    }),
                )
                .await;
                assert_eq!(disc_status, 200);
                assert_eq!(disc_body.unwrap()["error"]["code"], -32601);

                // 2) `initialize` -> `"2025-11-25"`
                let (init_status, init_body) = post_loopback_mcp_json(
                    &mcp_url,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "initialize",
                        "params": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": {},
                            "clientInfo": { "name": "antigravity-client", "version": "1.0.0" }
                        }
                    }),
                )
                .await;
                assert_eq!(init_status, 200);
                assert_eq!(
                    init_body.unwrap()["result"]["protocolVersion"],
                    "2025-11-25"
                );

                // 3) `notifications/initialized` -> `202 Accepted`
                let (notif_status, notif_body) = post_loopback_mcp_json(
                    &mcp_url,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/initialized"
                    }),
                )
                .await;
                assert_eq!(notif_status, 202);
                assert!(notif_body.is_none());

                // 4) `tools/list` -> `200 OK`
                let (list_status, list_body) = post_loopback_mcp_json(
                    &mcp_url,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "tools/list",
                        "params": {}
                    }),
                )
                .await;
                assert_eq!(list_status, 200);
                assert!(list_body.unwrap()["result"]["tools"].is_array());

                for (step_idx, step) in steps.into_iter().enumerate() {
                    match step {
                        McpMockStep::CallTool {
                            usage_used,
                            thoughts,
                            pre_text_templates,
                            mcp_name,
                            arguments,
                            expect_reply_substrings,
                        } => {
                            if usage_used > 0 {
                                let _ = updates_tx
                                    .send(SessionUpdatePayload::UsageUpdate {
                                        used: usage_used,
                                        size: 1_048_576,
                                    })
                                    .await;
                            }
                            for th in thoughts {
                                let _ = updates_tx
                                    .send(SessionUpdatePayload::AgentThoughtChunk {
                                        content: AcpChunkContent {
                                            content_type: "text".to_owned(),
                                            text: th,
                                        },
                                    })
                                    .await;
                            }
                            for tmpl in pre_text_templates {
                                let hydrated = tmpl.replace("{NONCE}", &nonce);
                                let _ = updates_tx
                                    .send(SessionUpdatePayload::AgentMessageChunk {
                                        content: AcpChunkContent {
                                            content_type: "text".to_owned(),
                                            text: hydrated,
                                        },
                                    })
                                    .await;
                            }
                            let acp_tc_id = format!("tc_mcp_{}_{}", session_id.as_str(), step_idx);
                            let raw_args = RawValue::from_string(arguments.to_string()).unwrap();
                            let _ = updates_tx
                                .send(SessionUpdatePayload::ToolCall {
                                    tool_call_id: acp_tc_id.clone(),
                                    name: format!("mcp_lg_{mcp_name}"),
                                    status: "in_progress".to_owned(),
                                    kind: "other".to_owned(),
                                    title: format!("Run {mcp_name}"),
                                    args: None,
                                    raw_input: Some(raw_args),
                                })
                                .await;

                            let rpc_call_payload = json!({
                                "jsonrpc": "2.0",
                                "id": 100 + step_idx,
                                "method": "tools/call",
                                "params": {
                                    "name": mcp_name,
                                    "arguments": arguments
                                }
                            });
                            let call_res = tokio::select! {
                                biased;
                                () = sess_cancel.notified() => None,
                                out = post_loopback_mcp_json(&mcp_url, &rpc_call_payload) => Some(out),
                            };
                            let Some((call_status, Some(call_json))) = call_res else {
                                return Ok(PromptTurnResult {
                                    stop_reason: "cancelled".to_owned(),
                                    usage: cancelled_usage,
                                    error: None,
                                });
                            };
                            assert_eq!(call_status, 200);
                            if call_json.get("error").is_some() {
                                return Ok(PromptTurnResult {
                                    stop_reason: "cancelled".to_owned(),
                                    usage: cancelled_usage,
                                    error: None,
                                });
                            }
                            let joined_texts = call_json["result"]["content"]
                                .as_array()
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(|item| item.get("text").and_then(Value::as_str))
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                })
                                .unwrap_or_default();
                            for needle in &expect_reply_substrings {
                                assert!(
                                    joined_texts.contains(needle),
                                    "expected MCP tools/call text `{joined_texts}` to contain `{needle}`"
                                );
                            }
                            let is_err = call_json["result"]["isError"].as_bool().unwrap_or(false);
                            let _ = updates_tx
                                .send(SessionUpdatePayload::ToolCallUpdate {
                                    tool_call_id: acp_tc_id,
                                    name: String::new(),
                                    status: if is_err {
                                        "failed".to_owned()
                                    } else {
                                        "completed".to_owned()
                                    },
                                    kind: String::new(),
                                    title: String::new(),
                                    args: None,
                                    raw_input: None,
                                })
                                .await;
                        }
                        McpMockStep::FinalReply {
                            usage_used,
                            thoughts,
                            chunks_template,
                            final_usage,
                        } => {
                            if usage_used > 0 {
                                let _ = updates_tx
                                    .send(SessionUpdatePayload::UsageUpdate {
                                        used: usage_used,
                                        size: 1_048_576,
                                    })
                                    .await;
                            }
                            for th in thoughts {
                                let _ = updates_tx
                                    .send(SessionUpdatePayload::AgentThoughtChunk {
                                        content: AcpChunkContent {
                                            content_type: "text".to_owned(),
                                            text: th,
                                        },
                                    })
                                    .await;
                            }
                            for tmpl in chunks_template {
                                let hydrated = tmpl.replace("{NONCE}", &nonce);
                                let _ = updates_tx
                                    .send(SessionUpdatePayload::AgentMessageChunk {
                                        content: AcpChunkContent {
                                            content_type: "text".to_owned(),
                                            text: hydrated,
                                        },
                                    })
                                    .await;
                            }
                            return Ok(PromptTurnResult {
                                stop_reason: "end_turn".to_owned(),
                                usage: final_usage,
                                error: None,
                            });
                        }
                        McpMockStep::StallUntilCancelled {
                            pre_updates,
                            entered_stall,
                        } => {
                            for mut upd in pre_updates {
                                if let SessionUpdatePayload::AgentMessageChunk { content } =
                                    &mut upd
                                {
                                    content.text = content.text.replace("{NONCE}", &nonce);
                                }
                                let _ = updates_tx.send(upd).await;
                            }
                            if let Some(n) = entered_stall {
                                n.notify_waiters();
                                n.notify_one();
                            }
                            tokio::select! {
                                () = sess_cancel.notified() => {}
                                () = tokio::time::sleep(Duration::from_secs(3600)) => {}
                            }
                            return Ok(PromptTurnResult {
                                stop_reason: "cancelled".to_owned(),
                                usage: cancelled_usage,
                                error: None,
                            });
                        }
                    }
                }

                Ok(PromptTurnResult {
                    stop_reason: "end_turn".to_owned(),
                    usage: cancelled_usage,
                    error: None,
                })
            }
        }
    }

    fn cancel_prompt_for_reuse(&self, session_id: &SessionId) -> bool {
        if self.soft_cancel_enabled.load(Ordering::SeqCst) {
            if let Some(custom) = self.soft_cancel_notify_slot.lock().unwrap().as_ref() {
                custom.notify_one();
            }
            if let Some(sess_n) = self
                .session_cancel_notifiers
                .lock()
                .unwrap()
                .get(session_id.as_str())
            {
                sess_n.notify_waiters();
                sess_n.notify_one();
            }
            true
        } else {
            false
        }
    }

    fn abort_session_nonblocking(&self, session_id: &SessionId) {
        self.aborted_count.fetch_add(1, Ordering::SeqCst);
        if let Some(sess_n) = self
            .session_cancel_notifiers
            .lock()
            .unwrap()
            .get(session_id.as_str())
        {
            sess_n.notify_waiters();
            sess_n.notify_one();
        }
    }

    async fn close_session(&self, _session_id: &SessionId) -> Result<(), AcpError> {
        Ok(())
    }
}

fn test_app_with_key(
    backend: Arc<MockAcpBackend>,
    timeout_secs: u64,
    api_key: Option<&str>,
) -> axum::Router {
    build_router(test_state(backend, timeout_secs, api_key))
}

fn test_state(
    backend: Arc<MockAcpBackend>,
    timeout_secs: u64,
    api_key: Option<&str>,
) -> AppState<MockAcpBackend> {
    let limits =
        GatewayLimits::try_new(16 * 1024 * 1024, 12 * 1024 * 1024, 64, 16, 64, timeout_secs)
            .unwrap();
    let spill_dir = std::env::temp_dir().join("liftgate-protocol-test-spills");

    AppState {
        backend: Arc::clone(&backend),
        agy_backends: Arc::new(liftgate_server::agy_instances::AgyBackendPool::single(
            Arc::clone(&backend),
        )),
        pool: Arc::new(SessionPool::new(limits)),
        telemetry: Arc::new(TelemetryHub::new()),
        config: GatewayRuntimeConfig {
            title_model_file: None,
            spill_dir: Some(spill_dir),
            settings_path: None,
            default_model: ModelId::try_new("gemini-4-carbon-high").unwrap(),
            acp_mode: AcpModeId::try_new("auto").unwrap(),
            api_key: api_key.map(Arc::<str>::from),
            limits,
            vision_offload: Arc::new(AtomicBool::new(false)),
            mcp_tool_bridge: Arc::new(AtomicBool::new(true)),
            mcp_server: None,
            isolated_session_cwd: None,
        },
        ui_dist_dir: None,
        embedded_ui: &[],
        admin_shutdown: None,
    }
}

async fn post_turn(app: &axum::Router, uri: &str, body: Value) -> axum::response::Response {
    let mut request = Request::post(uri).header("content-type", "application/json");
    if uri == "/v1/responses" {
        request = request.header("originator", "Codex Desktop");
    }
    app.clone()
        .oneshot(request.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap()
}

fn test_app(backend: Arc<MockAcpBackend>, timeout_secs: u64) -> axum::Router {
    test_app_with_key(backend, timeout_secs, None)
}

mod context_window;

mod protocol_sessions;

mod hosted_search;

mod recovery;

mod gateway_admin;

mod cold_replay;

mod multimodal;

mod desktop;

mod tool_streaming;

mod request_limits;

mod cache_telemetry;

mod cache_capture;

mod mcp_protocol;
use mcp_protocol::*;

mod mcp_messages;

mod mcp_unwind;

mod mcp_arguments;

mod mcp_catalog;

mod mcp_profiles;

mod mcp_claude;

mod elastic_io;
use elastic_io::*;

mod continuations;

mod web_events;

mod desktop_streaming;
