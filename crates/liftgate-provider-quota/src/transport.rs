//! Supervised child processes for quota reads: a bounded one-shot command and a short-lived
//! JSON-RPC session. Both run in their own process group and die with it.

use std::process::Stdio;

use liftgate_provider_stateful::{
    job::{ProcessGroupGuard, configure_command_group},
    stdio_rpc::{StatefulRpcError, StdioRpcPeer, StdioSpawnConfig},
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::{Instant, timeout_at};

use crate::{
    error::{QuotaError, bounded},
    probe::QuotaProbe,
};

const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Captured result of a one-shot command.
pub(crate) struct OneShotOutput {
    pub stdout: Vec<u8>,
    stderr: Vec<u8>,
    pub success: bool,
    code: Option<i32>,
}

impl OneShotOutput {
    pub fn into_exit_error(self, probe: &QuotaProbe) -> QuotaError {
        let stderr = String::from_utf8_lossy(&self.stderr);
        let detail = if stderr.trim().is_empty() {
            String::from_utf8_lossy(&self.stdout).into_owned()
        } else {
            stderr.into_owned()
        };
        QuotaError::Exit {
            program: probe.program.display().to_string(),
            code: self.code,
            detail: bounded(&detail),
        }
    }
}

fn command(probe: &QuotaProbe) -> Command {
    let mut cmd = Command::new(&probe.program);
    cmd.args(&probe.args)
        .current_dir(&probe.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat")
        // Keeps MSYS shells on Windows from rewriting `/usage` into a path.
        .env("MSYS_NO_PATHCONV", "1");
    for key in &probe.env_remove {
        cmd.env_remove(key);
    }
    for (key, value) in &probe.env {
        cmd.env(key, value);
    }
    configure_command_group(&mut cmd);
    cmd
}

/// Runs a command to completion with bounded stdout/stderr.
pub(crate) async fn run_one_shot(
    probe: &QuotaProbe,
    deadline: Instant,
) -> Result<OneShotOutput, QuotaError> {
    let mut child = command(probe).spawn().map_err(|source| QuotaError::Spawn {
        program: probe.program.display().to_string(),
        source,
    })?;
    // Dropped on every exit path (including the deadline), killing the whole group.
    let _group = ProcessGroupGuard::attach(&child)?;
    let stdout = child
        .stdout
        .take()
        .ok_or(QuotaError::PipeUnavailable { stream: "stdout" })?;
    let stderr = child
        .stderr
        .take()
        .ok_or(QuotaError::PipeUnavailable { stream: "stderr" })?;

    let limit = probe.limits.max_output_bytes;
    let io = async {
        let (out, err) = tokio::try_join!(
            read_bounded(stdout, limit),
            read_bounded(stderr, MAX_STDERR_BYTES)
        )?;
        let status = child.wait().await.map_err(QuotaError::Io)?;
        Ok::<_, QuotaError>((out, err, status))
    };
    let (out, err, status) =
        timeout_at(deadline, io)
            .await
            .map_err(|_| QuotaError::Timeout {
                after: probe.limits.timeout,
            })??;
    let stdout = out.ok_or(QuotaError::OutputTooLarge { limit })?;
    Ok(OneShotOutput {
        stdout,
        // Oversized stderr is only diagnostics: keep what fit.
        stderr: err.unwrap_or_default(),
        success: status.success(),
        code: status.code(),
    })
}

/// Reads at most `limit` bytes; `None` when the stream had more. Dropping the reader closes
/// the pipe, so an oversized writer gets `EPIPE` instead of blocking forever.
async fn read_bounded<R: AsyncRead + Unpin>(
    reader: R,
    limit: usize,
) -> Result<Option<Vec<u8>>, QuotaError> {
    let cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    let mut buf = Vec::new();
    reader
        .take(cap)
        .read_to_end(&mut buf)
        .await
        .map_err(QuotaError::Io)?;
    Ok((buf.len() <= limit).then_some(buf))
}

/// A JSON-RPC 2.0 stdio session that lives for one quota read.
pub(crate) struct RpcSession {
    /// Owns the child's process group; dropping it kills the CLI.
    peer: StdioRpcPeer,
    deadline: Instant,
    timeout: std::time::Duration,
}

impl RpcSession {
    pub fn spawn(probe: &QuotaProbe, deadline: Instant) -> Result<Self, QuotaError> {
        let mut env = probe.env.clone();
        env.push(("MSYS_NO_PATHCONV".to_owned(), "1".to_owned()));
        let peer = StdioRpcPeer::spawn_with_env_removed(
            &StdioSpawnConfig {
                program: probe.program.clone(),
                args: probe.args.clone(),
                cwd: probe.cwd.clone(),
                env,
                max_line_bytes: probe.limits.max_output_bytes,
            },
            &probe.env_remove,
        )
        .map_err(rpc_error)?;
        Ok(Self {
            peer,
            deadline,
            timeout: probe.limits.timeout,
        })
    }

    /// Sends a request and awaits its answer, discarding the notifications the CLI sends
    /// meanwhile so its bounded inbound queue never fills up and stalls the reader.
    pub async fn request<R: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
    ) -> Result<R, QuotaError> {
        let answer = async {
            let request = self.peer.request::<Value, R>(method, &params);
            tokio::pin!(request);
            let mut draining = true;
            loop {
                tokio::select! {
                    biased;
                    result = &mut request => break result,
                    inbound = self.peer.next_inbound(), if draining => draining = inbound.is_some(),
                }
            }
        };
        timeout_at(self.deadline, answer)
            .await
            .map_err(|_| QuotaError::Timeout {
                after: self.timeout,
            })?
            .map_err(rpc_error)
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), QuotaError> {
        timeout_at(self.deadline, self.peer.notify(method, &params))
            .await
            .map_err(|_| QuotaError::Timeout {
                after: self.timeout,
            })?
            .map_err(rpc_error)
    }
}

pub(crate) fn rpc_error(err: StatefulRpcError) -> QuotaError {
    match err {
        StatefulRpcError::Spawn { program, source } => QuotaError::Spawn { program, source },
        StatefulRpcError::Rpc { message, .. } | StatefulRpcError::RateLimited { message, .. } => {
            QuotaError::upstream(&message)
        }
        StatefulRpcError::Json(source) => QuotaError::malformed("JSON-RPC result", source),
        StatefulRpcError::Timeout { .. }
        | StatefulRpcError::ChannelClosed
        | StatefulRpcError::ProcessGroup(_) => QuotaError::Rpc(err),
    }
}
