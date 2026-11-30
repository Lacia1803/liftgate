//! Supervised child processes for quota reads: a bounded one-shot command and a short-lived
//! JSON-RPC session. Both run in their own process group and die with it, stderr goes to null
//! (the read never keeps what a CLI writes there), and stdout is capped in total.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use liftgate_provider_stateful::{
    job::{ProcessGroupGuard, configure_command_group},
    stdio_rpc::{StatefulRpcError, StdioRpcPeer},
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};
use tokio::process::{Child, Command};
use tokio::sync::Semaphore;
use tokio::time::{Instant, timeout_at};

use crate::{
    error::{JsonFault, QuotaError},
    probe::QuotaProbe,
};

/// JSON-RPC 2.0 "Method not found".
const METHOD_NOT_FOUND: i64 = -32601;

/// Blocking threads that may walk `PATH` at once. A hung file system stalls at most these, and
/// a read waiting for one still ends at its deadline.
static LOOKUPS: Semaphore = Semaphore::const_new(2);

/// The program a probe runs: a path as given, or a bare name found on the `PATH` the child
/// gets, the way a shell would (Windows `exe`/`cmd`/`bat` shims too). Searching never runs on
/// an async worker. A name found nowhere fails as not installed.
async fn locate(probe: &QuotaProbe, deadline: Instant) -> Result<PathBuf, QuotaError> {
    let timed_out = || QuotaError::Timeout {
        after: probe.limits.timeout,
    };
    if probe.program.components().count() != 1 {
        return Ok(probe.program.clone());
    }
    let search = child_path(probe);
    let name = probe.program.clone();
    let permit = timeout_at(deadline, LOOKUPS.acquire())
        .await
        .map_err(|_elapsed| timed_out())?
        // `LOOKUPS` is never closed.
        .map_err(|_closed| QuotaError::Io(io::Error::other("lookup pool closed")))?;
    let lookup = tokio::task::spawn_blocking(move || {
        // Held until the search is over, even when its caller gave up.
        let _permit = permit;
        search.and_then(|search| find_on_path(&name, &search, cfg!(windows)))
    });
    match timeout_at(deadline, lookup).await {
        Ok(Ok(Some(found))) => Ok(found),
        Ok(Ok(None)) => Err(QuotaError::Spawn {
            program: probe.program.display().to_string(),
            source: io::Error::from(io::ErrorKind::NotFound),
        }),
        Ok(Err(join)) => Err(QuotaError::Io(io::Error::other(join))),
        Err(_elapsed) => Err(timed_out()),
    }
}

/// The `PATH` the child sees: the probe's own, else the gateway's unless the probe removes it.
fn child_path(probe: &QuotaProbe) -> Option<OsString> {
    let is_path = |key: &str| {
        if cfg!(windows) {
            key.eq_ignore_ascii_case("PATH")
        } else {
            key == "PATH"
        }
    };
    if let Some((_, value)) = probe.env.iter().rev().find(|(key, _)| is_path(key)) {
        return Some(OsString::from(value));
    }
    if probe.env_remove.iter().any(|key| is_path(key)) {
        return None;
    }
    std::env::var_os("PATH")
}

/// The first `name` on `search`. Windows starts only `exe`/`cmd`/`bat` files, which come first: an
/// npm install puts an extensionless shell script next to its `.cmd` shim.
fn find_on_path(name: &Path, search: &OsStr, windows: bool) -> Option<PathBuf> {
    let exts: &[&str] = if windows { &["exe", "cmd", "bat"] } else { &[] };
    std::env::split_paths(search).find_map(|dir| {
        exts.iter()
            .map(|ext| {
                let mut file = name.as_os_str().to_owned();
                file.push(".");
                file.push(ext);
                dir.join(file)
            })
            .chain(std::iter::once(dir.join(name)))
            .find(|path| path.is_file())
    })
}

async fn spawn(
    probe: &QuotaProbe,
    stdin: Stdio,
    deadline: Instant,
) -> Result<(Child, ProcessGroupGuard), QuotaError> {
    let program = locate(probe, deadline).await?;
    let mut cmd = Command::new(&program);
    cmd.args(&probe.args)
        .current_dir(&probe.cwd)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // Keeps MSYS shells on Windows from rewriting `/usage` into a path.
        .env("MSYS_NO_PATHCONV", "1");
    for key in &probe.env_remove {
        cmd.env_remove(key);
    }
    for (key, value) in &probe.env {
        cmd.env(key, value);
    }
    // Own process group (a Job Object on Windows), `kill_on_drop`, no git prompts or pagers.
    configure_command_group(&mut cmd);
    let child = cmd.spawn().map_err(|source| QuotaError::Spawn {
        program: probe.program.display().to_string(),
        source,
    })?;
    // Dropped on every exit path (including the deadline), killing the whole group.
    let group = ProcessGroupGuard::attach(&child)?;
    Ok((child, group))
}

/// What a finished one-shot command left behind.
pub(crate) struct OneShotOutput {
    pub stdout: Vec<u8>,
    pub status: ExitStatus,
}

impl OneShotOutput {
    /// The failure of a CLI that exited unsuccessfully without a usable answer.
    pub fn exit_error(&self, probe: &QuotaProbe) -> QuotaError {
        let program = probe.program.display().to_string();
        match self.status.code() {
            Some(code) => QuotaError::Exit { program, code },
            None => QuotaError::Killed { program },
        }
    }
}

/// Runs a command to completion, keeping at most `max_output_bytes` of its stdout.
pub(crate) async fn run_one_shot(
    probe: &QuotaProbe,
    deadline: Instant,
) -> Result<OneShotOutput, QuotaError> {
    let (mut child, _group) = spawn(probe, Stdio::null(), deadline).await?;
    let stdout = child
        .stdout
        .take()
        .ok_or(QuotaError::PipeUnavailable { stream: "stdout" })?;
    let limit = probe.limits.max_output_bytes;
    let io = async {
        // Over the limit there is nothing to wait for: `_group` kills the CLI on return.
        let stdout = read_bounded(stdout, limit)
            .await?
            .ok_or(QuotaError::OutputTooLarge { limit })?;
        let status = child.wait().await.map_err(QuotaError::Io)?;
        Ok(OneShotOutput { stdout, status })
    };
    timeout_at(deadline, io)
        .await
        .map_err(|_| QuotaError::Timeout {
            after: probe.limits.timeout,
        })?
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

/// Caps everything read from a CLI's stdout. Past the cap the stream fails, so a CLI that keeps
/// writing (one huge line, or endless small notifications) cannot make the session buffer or
/// decode more than the cap.
struct CappedReader<R> {
    inner: R,
    remaining: usize,
    tripped: Arc<AtomicBool>,
}

impl<R: AsyncRead + Unpin> AsyncRead for CappedReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.inner).poll_read(cx, buf))?;
        let read = buf.filled().len().saturating_sub(before);
        match self.remaining.checked_sub(read) {
            Some(left) => {
                self.remaining = left;
                Poll::Ready(Ok(()))
            }
            None => {
                self.tripped.store(true, Ordering::Release);
                Poll::Ready(Err(io::Error::other("quota output limit exceeded")))
            }
        }
    }
}

/// A JSON-RPC 2.0 stdio session that lives for one quota read.
pub(crate) struct RpcSession {
    /// Owns the CLI's process-group guard: dropping the session kills the whole group.
    peer: StdioRpcPeer,
    /// `kill_on_drop`; tokio reaps it after the kill.
    _child: Child,
    /// Set once stdout went past the cap.
    tripped: Arc<AtomicBool>,
    limit: usize,
    deadline: Instant,
    timeout: Duration,
}

impl RpcSession {
    pub async fn spawn(probe: &QuotaProbe, deadline: Instant) -> Result<Self, QuotaError> {
        let (mut child, group) = spawn(probe, Stdio::piped(), deadline).await?;
        let stdin = child
            .stdin
            .take()
            .ok_or(QuotaError::PipeUnavailable { stream: "stdin" })?;
        let stdout = child
            .stdout
            .take()
            .ok_or(QuotaError::PipeUnavailable { stream: "stdout" })?;
        let limit = probe.limits.max_output_bytes;
        let tripped = Arc::new(AtomicBool::new(false));
        let reader = CappedReader {
            inner: stdout,
            remaining: limit,
            tripped: Arc::clone(&tripped),
        };
        Ok(Self {
            peer: StdioRpcPeer::from_io(reader, stdin, limit, Some(group)),
            _child: child,
            tripped,
            limit,
            deadline,
            timeout: probe.limits.timeout,
        })
    }

    /// Sends a request and awaits its answer, discarding the notifications the CLI sends
    /// meanwhile so the peer's bounded inbound queue never stalls its reader.
    pub async fn request<R: DeserializeOwned>(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<R, QuotaError> {
        let answer = async {
            let request = self.peer.request::<Value, R>(method, &params);
            tokio::pin!(request);
            let mut reader_open = true;
            loop {
                tokio::select! {
                    biased;
                    result = &mut request => break result,
                    inbound = self.peer.next_inbound(), if reader_open => {
                        reader_open = inbound.is_some();
                    }
                    // The reader has stopped and the request was still unanswered when polled
                    // first above, so nobody is left to answer it.
                    () = std::future::ready(()), if !reader_open => {
                        break Err(StatefulRpcError::ChannelClosed);
                    }
                }
            }
        };
        let answer = timeout_at(self.deadline, answer)
            .await
            .map_err(|_| QuotaError::Timeout {
                after: self.timeout,
            })?;
        // A CLI past its output budget fails the read even if this answer squeezed in first.
        if self.tripped.load(Ordering::Acquire) {
            return Err(QuotaError::OutputTooLarge { limit: self.limit });
        }
        answer.map_err(|err| self.rpc_error(method, err))
    }

    pub async fn notify(&self, method: &'static str, params: Value) -> Result<(), QuotaError> {
        timeout_at(self.deadline, self.peer.notify(method, &params))
            .await
            .map_err(|_| QuotaError::Timeout {
                after: self.timeout,
            })?
            .map_err(|err| self.rpc_error(method, err))
    }

    /// Keeps the JSON-RPC method and code, never the CLI's message text.
    fn rpc_error(&self, method: &'static str, err: StatefulRpcError) -> QuotaError {
        if self.tripped.load(Ordering::Acquire) {
            return QuotaError::OutputTooLarge { limit: self.limit };
        }
        match err {
            StatefulRpcError::Spawn { program, source } => QuotaError::Spawn { program, source },
            StatefulRpcError::ProcessGroup(source) => QuotaError::ProcessGroup(source),
            StatefulRpcError::ChannelClosed => QuotaError::ChannelClosed,
            StatefulRpcError::Json(source) => QuotaError::Malformed {
                what: method,
                fault: Some(JsonFault::of(&source)),
            },
            StatefulRpcError::Rpc { code, .. } | StatefulRpcError::RateLimited { code, .. }
                if code == METHOD_NOT_FOUND =>
            {
                QuotaError::MethodNotFound { method }
            }
            StatefulRpcError::Rpc { code, .. } | StatefulRpcError::RateLimited { code, .. } => {
                QuotaError::Rpc { method, code }
            }
            StatefulRpcError::Timeout { .. } => QuotaError::Timeout {
                after: self.timeout,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_prefers_a_runnable_shim_over_an_npm_shell_script() {
        let dir = std::env::temp_dir().join(format!("liftgate-quota-shims-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for file in ["codex", "codex.cmd"] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        let search = dir.clone().into_os_string();
        let codex = Path::new("codex");
        assert_eq!(
            find_on_path(codex, &search, true),
            Some(dir.join("codex.cmd"))
        );
        assert_eq!(find_on_path(codex, &search, false), Some(dir.join("codex")));
        assert_eq!(find_on_path(Path::new("grok"), &search, true), None);
    }
}
