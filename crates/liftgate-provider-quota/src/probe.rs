//! The [`QuotaSource`] contract, its zero-sized implementations, and [`QuotaDriver`], the
//! closed set of sources a provider driver maps to.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use liftgate_provider_stateful::adapters::StatefulDialect;
use liftgate_types::{
    acp::{ACP_PROTOCOL_VERSION, InitializeResult},
    provider::ProviderDriverKind,
    quota::QuotaSnapshot,
};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout_at};

use crate::{
    agy::{AGY_USAGE_ARGS, parse_agy_usage},
    codex::{parse_codex_account, parse_codex_rate_limits},
    error::QuotaError,
    grok::parse_grok_billing,
    transport::{RpcSession, run_one_shot},
};

/// Bounds for one quota read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct QuotaLimits {
    /// Deadline for the whole read (spawn, handshake, answer), computed once.
    pub timeout: Duration,
    /// Cap on everything the CLI writes to stdout during the read.
    pub max_output_bytes: usize,
}

impl Default for QuotaLimits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            max_output_bytes: 1024 * 1024,
        }
    }
}

/// Which credentials the provider's CLI signs in with for a turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProbeLogin {
    /// The CLI's own sign-in (`agy` Google login, `codex login`, `grok login`).
    Cli,
    /// An API key, which has no plan quota: the read answers `unsupported` without starting
    /// the CLI (and without the key ever reaching the probe).
    ApiKey,
    /// Quota probing is not supported for this provider configuration; answers `unsupported`
    /// without starting the CLI.
    Unsupported { reason: &'static str },
}

/// How to launch a provider's CLI for a quota read. Equal probes give equal answers, so the
/// cache keys on it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct QuotaProbe {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Working directory: the gateway's isolated empty session directory.
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    /// Variables removed from the inherited environment before `env` is applied.
    pub env_remove: Vec<String>,
    pub login: ProbeLogin,
    pub limits: QuotaLimits,
}

/// What a read has learned about the login it reads, which decides whether the last good answer
/// may stand in when the read then fails.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoginSeen {
    /// Nothing about the login: a passing failure keeps the probe's last good answer.
    #[default]
    Unseen,
    /// The CLI answered which login it uses without a stable id for the workspace it reads
    /// (Codex `account/read`), so an earlier answer may belong to another account or workspace,
    /// and a failure keeps none.
    Unconfirmed,
}

/// Reads the remaining plan allowance of one provider account through its official CLI.
///
/// The built-in sources are zero-sized and [`QuotaDriver`] dispatches to them with a
/// `match`, so a read costs exactly the CLI round trip.
pub trait QuotaSource {
    /// Arguments that start the CLI in the mode this source talks to.
    fn default_args(&self, program: &Path) -> Vec<String>;

    /// Whether a provider profile's own `command_args` start that same mode.
    fn accepts_profile_args(&self) -> bool;

    /// Environment variables that make the CLI sign in with an API key instead of its own
    /// login when they are set. A turn child inherits them from the gateway, so a probe that
    /// would inherit one too is an API-key login.
    fn env_api_keys(&self) -> &'static [&'static str] {
        &[]
    }

    /// Reads the quota; `deadline` bounds every step of the read. A source records in `login`
    /// what the CLI said about its login as soon as it says it, so the record outlives a later
    /// failure or timeout.
    fn read(
        &self,
        probe: &QuotaProbe,
        deadline: Instant,
        login: &mut LoginSeen,
    ) -> impl Future<Output = Result<QuotaSnapshot, QuotaError>> + Send;
}

/// Reads `source` within `probe.limits.timeout` and normalizes the answer (shorter windows
/// first). API-key logins answer `unsupported` before anything starts. Every spawned CLI is
/// killed with its process group when the read finishes, fails, times out or is dropped.
pub async fn read_quota<S: QuotaSource + Sync>(
    source: &S,
    probe: &QuotaProbe,
) -> Result<QuotaSnapshot, QuotaError> {
    let deadline = Instant::now() + probe.limits.timeout;
    read_quota_until(source, probe, deadline, &mut LoginSeen::default()).await
}

/// [`read_quota`] bounded by `deadline` instead, recording what the CLI says about its login.
/// Nothing starts once `deadline` has passed.
pub(crate) async fn read_quota_until<S: QuotaSource + Sync>(
    source: &S,
    probe: &QuotaProbe,
    deadline: Instant,
    login: &mut LoginSeen,
) -> Result<QuotaSnapshot, QuotaError> {
    match probe.login {
        ProbeLogin::ApiKey => {
            return Err(QuotaError::Unsupported {
                reason: "API-key logins have no plan quota",
            });
        }
        ProbeLogin::Unsupported { reason } => {
            return Err(QuotaError::Unsupported { reason });
        }
        ProbeLogin::Cli => {}
    }
    // `timeout_at` polls the read before its deadline, and that first poll spawns the CLI.
    if Instant::now() >= deadline {
        return Err(QuotaError::Timeout {
            after: probe.limits.timeout,
        });
    }
    let mut snapshot = timeout_at(deadline, source.read(probe, deadline, login))
        .await
        .unwrap_or(Err(QuotaError::Timeout {
            after: probe.limits.timeout,
        }))?;
    for group in &mut snapshot.groups {
        group
            .meters
            .sort_by_key(|m| m.window_mins.map_or(u64::MAX, u64::from));
    }
    Ok(snapshot)
}

/// `agy -p /usage --output-format json`: a slash command the CLI answers locally, without a
/// model turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct AgyUsage;

/// `codex app-server` `account/read` + `account/rateLimits/read`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CodexRateLimits;

/// `grok agent stdio` ACP extension `_x.ai/billing`, the request Grok's own `/usage` makes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct GrokBilling;

impl QuotaSource for AgyUsage {
    fn default_args(&self, _program: &Path) -> Vec<String> {
        AGY_USAGE_ARGS.map(str::to_owned).to_vec()
    }

    /// Profile args configure `agy acp`, not the `/usage` command.
    fn accepts_profile_args(&self) -> bool {
        false
    }

    async fn read(
        &self,
        probe: &QuotaProbe,
        deadline: Instant,
        _login: &mut LoginSeen,
    ) -> Result<QuotaSnapshot, QuotaError> {
        let out = run_one_shot(probe, deadline).await?;
        let parsed = parse_agy_usage(&String::from_utf8_lossy(&out.stdout));
        if out.status.success() {
            return parsed;
        }
        match parsed {
            // A failing CLI that still printed its JSON verdict explains itself best.
            Err(err @ (QuotaError::Reported { .. } | QuotaError::SignedOut)) => Err(err),
            // A failed run never counts as an answer, whatever it printed.
            Ok(_) | Err(_) => Err(out.exit_error(probe)),
        }
    }
}

impl QuotaSource for CodexRateLimits {
    /// The same mode and flags as a turn (`codex app-server` with the browser and shell
    /// features off).
    fn default_args(&self, program: &Path) -> Vec<String> {
        StatefulDialect::CodexAppServer.default_args_for_program(program, false)
    }

    fn accepts_profile_args(&self) -> bool {
        true
    }

    // `codex app-server` signs in with a key only through `account/login/start`, and
    // `account/read` reports which login it uses, so no variable needs checking up front.

    async fn read(
        &self,
        probe: &QuotaProbe,
        deadline: Instant,
        login: &mut LoginSeen,
    ) -> Result<QuotaSnapshot, QuotaError> {
        let rpc = RpcSession::spawn(probe, deadline).await?;
        let _: Value = rpc
            .request(
                "initialize",
                json!({"clientInfo": {"name": "liftgate", "title": "Liftgate", "version": env!("CARGO_PKG_VERSION")}}),
            )
            .await?;
        rpc.notify("initialized", json!({})).await?;
        let account = rpc.request("account/read", json!({})).await?;
        // `account/read` names the login but not the workspace (only its display name), and a
        // switched workspace would show another allowance. Recorded before the login is judged,
        // so an API key or a sign-out ends the fallback like any later failure.
        *login = LoginSeen::Unconfirmed;
        let plan = parse_codex_account(account)?;
        let limits = rpc
            .request(
                "account/rateLimits/read",
                json!({"excludeResetCreditDetails": true}),
            )
            .await?;
        parse_codex_rate_limits(limits, plan)
    }
}

impl QuotaSource for GrokBilling {
    fn default_args(&self, program: &Path) -> Vec<String> {
        StatefulDialect::GrokAcp.default_args_for_program(program, false)
    }

    fn accepts_profile_args(&self) -> bool {
        true
    }

    /// `grok` reads `XAI_API_KEY` from its environment (that is how API-key profiles reach it).
    fn env_api_keys(&self) -> &'static [&'static str] {
        ProviderDriverKind::GrokAcp.child_api_key_envs()
    }

    async fn read(
        &self,
        probe: &QuotaProbe,
        deadline: Instant,
        _login: &mut LoginSeen,
    ) -> Result<QuotaSnapshot, QuotaError> {
        let rpc = RpcSession::spawn(probe, deadline).await?;
        let init: InitializeResult = rpc
            .request(
                "initialize",
                json!({
                    "protocolVersion": ACP_PROTOCOL_VERSION,
                    "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                    "clientInfo": {"name": "liftgate", "version": env!("CARGO_PKG_VERSION")},
                    "_meta": {"startupHints": {"nonInteractive": true}},
                }),
            )
            .await?;
        // ACP: the agent answers with the version it speaks; a client that does not speak it
        // goes no further.
        if init.protocol_version != ACP_PROTOCOL_VERSION {
            return Err(QuotaError::ProtocolVersion {
                version: init.protocol_version,
                expected: ACP_PROTOCOL_VERSION,
            });
        }
        let billing = rpc
            .request("_x.ai/billing", json!({}))
            .await
            .map_err(|err| match err {
                // ACP's "Authentication required": `grok` has no account to bill.
                QuotaError::Rpc {
                    code: ACP_AUTH_REQUIRED,
                    ..
                } => QuotaError::SignedOut,
                other => other,
            })?;
        parse_grok_billing(billing)
    }
}

/// The ACP error code for "Authentication required" (`grok agent stdio` only; other JSON-RPC
/// servers use `-32000` for anything).
const ACP_AUTH_REQUIRED: i64 = -32000;

/// The quota source of each stateful provider driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QuotaDriver {
    Agy(AgyUsage),
    Codex(CodexRateLimits),
    Grok(GrokBilling),
}

impl QuotaDriver {
    /// `None` for metered HTTP APIs, which have no plan allowance to read.
    #[must_use]
    pub const fn for_driver(kind: ProviderDriverKind) -> Option<Self> {
        match kind {
            ProviderDriverKind::AgyAcp => Some(Self::Agy(AgyUsage)),
            ProviderDriverKind::CodexAppServer => Some(Self::Codex(CodexRateLimits)),
            ProviderDriverKind::GrokAcp => Some(Self::Grok(GrokBilling)),
            ProviderDriverKind::OpenAiResponses
            | ProviderDriverKind::AnthropicMessages
            | ProviderDriverKind::GoogleGemini => None,
        }
    }
}

impl QuotaSource for QuotaDriver {
    fn default_args(&self, program: &Path) -> Vec<String> {
        match self {
            Self::Agy(s) => s.default_args(program),
            Self::Codex(s) => s.default_args(program),
            Self::Grok(s) => s.default_args(program),
        }
    }

    fn accepts_profile_args(&self) -> bool {
        match self {
            Self::Agy(s) => s.accepts_profile_args(),
            Self::Codex(s) => s.accepts_profile_args(),
            Self::Grok(s) => s.accepts_profile_args(),
        }
    }

    fn env_api_keys(&self) -> &'static [&'static str] {
        match self {
            Self::Agy(s) => s.env_api_keys(),
            Self::Codex(s) => s.env_api_keys(),
            Self::Grok(s) => s.env_api_keys(),
        }
    }

    async fn read(
        &self,
        probe: &QuotaProbe,
        deadline: Instant,
        login: &mut LoginSeen,
    ) -> Result<QuotaSnapshot, QuotaError> {
        match self {
            Self::Agy(s) => s.read(probe, deadline, login).await,
            Self::Codex(s) => s.read(probe, deadline, login).await,
            Self::Grok(s) => s.read(probe, deadline, login).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use liftgate_types::quota::QuotaFailureKind;

    use super::*;

    const ALL: [QuotaDriver; 3] = [
        QuotaDriver::Agy(AgyUsage),
        QuotaDriver::Codex(CodexRateLimits),
        QuotaDriver::Grok(GrokBilling),
    ];

    fn probe(program: &str, args: &[&str]) -> QuotaProbe {
        QuotaProbe {
            program: PathBuf::from(program),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            cwd: std::env::temp_dir(),
            env: Vec::new(),
            env_remove: Vec::new(),
            login: ProbeLogin::Cli,
            limits: QuotaLimits::default(),
        }
    }

    #[test]
    fn dispatch_adds_no_state() {
        assert_eq!(
            size_of::<AgyUsage>() + size_of::<CodexRateLimits>() + size_of::<GrokBilling>(),
            0
        );
        assert_eq!(size_of::<QuotaDriver>(), 1);
    }

    #[test]
    fn only_stateful_drivers_have_a_quota_source() {
        for kind in ProviderDriverKind::ALL {
            let stateful = matches!(
                kind,
                ProviderDriverKind::AgyAcp
                    | ProviderDriverKind::CodexAppServer
                    | ProviderDriverKind::GrokAcp
            );
            assert_eq!(
                QuotaDriver::for_driver(kind).is_some(),
                stateful,
                "{kind:?}"
            );
        }
    }

    #[tokio::test]
    async fn missing_cli_is_not_installed() {
        for driver in ALL {
            let err = read_quota(&driver, &probe("/definitely/not/a/liftgate-cli", &[]))
                .await
                .unwrap_err();
            assert_eq!(err.kind(), QuotaFailureKind::NotInstalled, "{driver:?}");
        }
    }

    #[tokio::test]
    async fn a_bare_name_missing_from_the_child_path_is_not_installed() {
        let empty = std::env::temp_dir().join("liftgate-quota-empty-path");
        std::fs::create_dir_all(&empty).unwrap();
        let mut on_empty = probe("liftgate-definitely-missing-cli", &[]);
        on_empty.env = vec![("PATH".to_owned(), empty.display().to_string())];
        let mut no_path = probe("liftgate-definitely-missing-cli", &[]);
        no_path.env_remove = vec!["PATH".to_owned()];
        for p in [on_empty, no_path] {
            for driver in ALL {
                let err = read_quota(&driver, &p).await.unwrap_err();
                assert_eq!(err.kind(), QuotaFailureKind::NotInstalled, "{driver:?}");
            }
        }
    }

    #[tokio::test]
    async fn api_key_logins_are_unsupported_without_spawning() {
        let mut p = probe("/definitely/not/a/liftgate-cli", &[]);
        p.login = ProbeLogin::ApiKey;
        for driver in ALL {
            let err = read_quota(&driver, &p).await.unwrap_err();
            // A spawn attempt would have failed with "not installed" instead.
            assert_eq!(err.kind(), QuotaFailureKind::Unsupported, "{driver:?}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn one_shot_output_is_bounded_parsed_and_sorted() {
        let mut p = probe("/bin/sh", &["-c", "head -c 4096 /dev/zero"]);
        p.limits.max_output_bytes = 1024;
        let err = read_quota(&AgyUsage, &p).await.unwrap_err();
        assert!(
            matches!(err, QuotaError::OutputTooLarge { limit: 1024 }),
            "{err:?}"
        );

        let ok = probe(
            "/bin/sh",
            &[
                "-c",
                r#"echo '{"status":"SUCCESS","command":{"data":{"groups":[{"name":"G","buckets":[{"id":"w","window":"weekly","remaining_fraction":1},{"id":"h","window":"5h","remaining_fraction":1}]}]}}}'"#,
            ],
        );
        let snap = read_quota(&AgyUsage, &ok).await.unwrap();
        let ids: Vec<&str> = snap.groups[0]
            .meters
            .iter()
            .map(|m| m.id.as_str())
            .collect();
        assert_eq!(ids, ["h", "w"], "shorter windows first");

        let failed = probe("/bin/sh", &["-c", "echo 'token sk-123' >&2; exit 3"]);
        let failure = read_quota(&AgyUsage, &failed)
            .await
            .unwrap_err()
            .to_failure();
        assert_eq!(failure.message, "`/bin/sh` exited with status 3");
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn a_hung_cli_times_out_and_is_killed() {
        use std::io::Read;

        let dir = std::env::temp_dir().join(format!("liftgate-quota-hung-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("alive");
        for driver in [QuotaDriver::Agy(AgyUsage), QuotaDriver::Grok(GrokBilling)] {
            // The CLI holds the FIFO open for as long as it lives.
            let _ = std::fs::remove_file(&fifo);
            let made = std::process::Command::new("mkfifo").arg(&fifo).status();
            assert!(made.unwrap().success());
            let script = format!("exec 3>'{}'; exec sleep 600", fifo.display());
            let p = probe("/bin/sh", &["-c", script.as_str()]);
            let read = tokio::spawn(async move { read_quota(&driver, &p).await });
            // Opening the FIFO waits until the CLI has opened its end; a blocking task keeps the
            // paused clock still meanwhile. Then the clock jumps to the deadline.
            let path = fifo.clone();
            let opened = tokio::task::spawn_blocking(move || std::fs::File::open(path)).await;
            let mut alive = opened.unwrap().unwrap();
            let err = read.await.unwrap().unwrap_err();
            assert_eq!(err.kind(), QuotaFailureKind::Timeout, "{driver:?}");
            // Its process group was killed with the read: nothing holds the FIFO open any more.
            let since = std::time::Instant::now();
            let closed = tokio::task::spawn_blocking(move || alive.read_to_end(&mut Vec::new()));
            assert_eq!(closed.await.unwrap().unwrap(), 0);
            assert!(
                since.elapsed() < Duration::from_secs(60),
                "{driver:?}: the CLI outlived its read"
            );
        }
        let _ = std::fs::remove_file(&fifo);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rpc_sources_speak_their_protocol_and_skip_notifications() {
        // A scripted `codex app-server` that interleaves notifications with its answers.
        let codex = r#"read -r a; echo '{"method":"remoteControl/status/changed","params":{}}'; echo '{"id":1,"result":{}}'; read -r b; read -r c; echo '{"method":"account/updated","params":{}}'; echo '{"id":2,"result":{"account":{"type":"chatgpt","planType":"plus"},"requiresOpenaiAuth":true}}'; read -r d; echo '{"id":3,"result":{"rateLimits":{"primary":{"usedPercent":40,"windowDurationMins":300}}}}'; sleep 5"#;
        let snap = read_quota(&CodexRateLimits, &probe("/bin/sh", &["-c", codex]))
            .await
            .unwrap();
        assert_eq!(snap.plan.as_deref(), Some("plus"));
        assert!((snap.groups[0].meters[0].remaining.unwrap().get() - 0.6).abs() < 1e-9);

        // An older CLI without the method is "unsupported", not a transient upstream error.
        let grok = r#"read -r a; echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'; read -r b; echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32601,"message":"Method not found"}}'; sleep 5"#;
        let err = read_quota(&GrokBilling, &probe("/bin/sh", &["-c", grok]))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), QuotaFailureKind::Unsupported);
        assert_eq!(
            err.to_failure().message,
            "this CLI version has no `_x.ai/billing` method"
        );

        // Other JSON-RPC errors keep their code, never the CLI's message text.
        let failing = r#"read -r a; echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'; read -r b; echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32603,"message":"proxy http://user:secret@10.0.0.1 refused"}}'; sleep 5"#;
        let failure = read_quota(&GrokBilling, &probe("/bin/sh", &["-c", failing]))
            .await
            .unwrap_err()
            .to_failure();
        assert_eq!(failure.kind, QuotaFailureKind::Upstream);
        assert_eq!(
            failure.message,
            "`_x.ai/billing` failed with JSON-RPC error -32603"
        );

        // ACP's "Authentication required" means signed out (a lasting state, not a hiccup).
        let signed_out = r#"read -r a; echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'; read -r b; echo '{"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":"Authentication required"}}'; sleep 5"#;
        let err = read_quota(&GrokBilling, &probe("/bin/sh", &["-c", signed_out]))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), QuotaFailureKind::SignedOut);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grok_reads_billing_only_after_a_handshake_in_its_protocol() {
        // Answers billing to anyone who asks; the read must not ask.
        let billing = r#"read -r b; echo '{"jsonrpc":"2.0","id":2,"result":{"planName":"SuperGrok"}}'; sleep 5"#;
        for init in [
            r#"{}"#,
            r#"{"protocolVersion":"1"}"#,
            r#"{"protocolVersion":2}"#,
        ] {
            let script = format!(
                r#"read -r a; echo '{{"jsonrpc":"2.0","id":1,"result":{init}}}'; {billing}"#
            );
            let err = read_quota(&GrokBilling, &probe("/bin/sh", &["-c", &script]))
                .await
                .unwrap_err();
            assert_eq!(err.kind(), QuotaFailureKind::Malformed, "{init}: {err:?}");
        }
        let script = format!(
            r#"read -r a; echo '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":2}}}}'; {billing}"#
        );
        let err = read_quota(&GrokBilling, &probe("/bin/sh", &["-c", &script]))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                QuotaError::ProtocolVersion {
                    version: 2,
                    expected: 1
                }
            ),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn a_read_past_its_deadline_starts_nothing() {
        let p = probe("/definitely/not/a/liftgate-cli", &[]);
        let err = read_quota_until(&AgyUsage, &p, Instant::now(), &mut LoginSeen::default())
            .await
            .unwrap_err();
        // Spawning would have failed with "not installed" instead.
        assert_eq!(err.kind(), QuotaFailureKind::Timeout);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_marks_its_login_seen_once_account_read_answers() {
        // Signed in, then the rate-limit read fails: the answer cannot be pinned to a workspace.
        let codex = r#"read -r a; echo '{"id":1,"result":{}}'; read -r b; read -r c; echo '{"id":2,"result":{"account":{"type":"chatgpt","email":"a@example.com","planType":"pro"},"requiresOpenaiAuth":true}}'; read -r d; echo '{"id":3,"error":{"code":-32603,"message":"backend unavailable"}}'; sleep 5"#;
        let p = probe("/bin/sh", &["-c", codex]);
        let deadline = Instant::now() + p.limits.timeout;
        let mut login = LoginSeen::default();
        let err = read_quota_until(&CodexRateLimits, &p, deadline, &mut login)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), QuotaFailureKind::Upstream);
        assert_eq!(login, LoginSeen::Unconfirmed);

        // An API key or a sign-out is an answer about the login too.
        for account in [
            r#"{"account":{"type":"apiKey"},"requiresOpenaiAuth":true}"#,
            r#"{"account":null,"requiresOpenaiAuth":true}"#,
        ] {
            let script = format!(
                r#"read -r a; echo '{{"id":1,"result":{{}}}}'; read -r b; read -r c; echo '{{"id":2,"result":{account}}}'; sleep 5"#
            );
            let p = probe("/bin/sh", &["-c", &script]);
            let deadline = Instant::now() + p.limits.timeout;
            let mut login = LoginSeen::default();
            let err = read_quota_until(&CodexRateLimits, &p, deadline, &mut login)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    err.kind(),
                    QuotaFailureKind::Unsupported | QuotaFailureKind::SignedOut
                ),
                "{account}: {err:?}"
            );
            assert_eq!(login, LoginSeen::Unconfirmed, "{account}");
        }

        // Failing before `account/read` answers leaves the login unseen.
        let early =
            r#"read -r a; echo '{"id":1,"error":{"code":-32603,"message":"boom"}}'; sleep 5"#;
        let p = probe("/bin/sh", &["-c", early]);
        let mut login = LoginSeen::default();
        let deadline = Instant::now() + p.limits.timeout;
        assert!(
            read_quota_until(&CodexRateLimits, &p, deadline, &mut login)
                .await
                .is_err()
        );
        assert_eq!(login, LoginSeen::Unseen);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_rpc_cli_that_exits_after_its_handshake_fails_fast() {
        // Answers `initialize`, then exits before the billing request arrives.
        let p = probe(
            "/bin/sh",
            &[
                "-c",
                r#"read -r a; echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'"#,
            ],
        );
        let started = std::time::Instant::now();
        let err = read_quota(&GrokBilling, &p).await.unwrap_err();
        assert!(matches!(err, QuotaError::ChannelClosed), "{err:?}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "waited for the deadline"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rpc_output_is_capped_in_total_not_per_line() {
        // Every notification line is small; together they pass the cap before any answer.
        let flood = r#"read -r a; while :; do echo '{"method":"noise","params":{"pad":"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"}}'; done"#;
        let mut p = probe("/bin/sh", &["-c", flood]);
        p.limits.max_output_bytes = 64 * 1024;
        let err = read_quota(&GrokBilling, &p).await.unwrap_err();
        assert!(
            matches!(err, QuotaError::OutputTooLarge { limit } if limit == 64 * 1024),
            "{err:?}"
        );
    }
}
