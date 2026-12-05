use super::*;
use crate::route::{ROUTE_SPEC_PREFIX, RouteId};

/// Parsed `/p/<spec>` route selector: `<provider_id>`, `<provider_id>@<mode>`, `route:<id>`,
/// `route:<id>@<mode>`, or `@<mode>`.
///
/// `provider` and `route` are mutually exclusive. `@<mode>` keeps the caller's pinned (or active)
/// provider and only overrides the optimization preset, so `lg cx --opt passthrough` never has to
/// guess the active provider from a local file that may not describe a remote gateway.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderRouteSpec {
    pub provider: Option<ProviderId>,
    pub route: Option<RouteId>,
    pub optimization: Option<OptimizationPolicy>,
}

impl ProviderRouteSpec {
    /// Parses a route spec; returns `None` for empty input, invalid ids, or unknown modes.
    #[must_use]
    pub fn parse(raw_spec: &str) -> Option<Self> {
        let trimmed = raw_spec.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (target_part, opt_part) = match trimmed.split_once('@') {
            Some((target, opt)) => (target.trim(), Some(opt.trim())),
            None => (trimmed, None),
        };
        let (provider, route) = if target_part.is_empty() {
            (None, None)
        } else if target_part
            .split_at_checked(ROUTE_SPEC_PREFIX.len())
            .is_some_and(|(prefix, _)| prefix.eq_ignore_ascii_case(ROUTE_SPEC_PREFIX))
        {
            (None, Some(RouteId::parse_prefixed(target_part)?))
        } else {
            (Some(ProviderId::try_new(target_part).ok()?), None)
        };
        let optimization = match opt_part {
            Some(slug) => Some(OptimizationPolicy::from_slug(slug)?),
            None => None,
        };
        if provider.is_none() && route.is_none() && optimization.is_none() {
            return None;
        }
        Some(Self {
            provider,
            route,
            optimization,
        })
    }

    /// Renders the canonical URL-safe form (`openai`, `openai@passthrough`, `route:coding`,
    /// `route:coding@passthrough`, `@passthrough`).
    #[must_use]
    pub fn to_route_segment(&self) -> String {
        let base = if let Some(route) = &self.route {
            route.to_prefixed()
        } else {
            self.provider
                .as_ref()
                .map_or_else(String::new, |p| p.as_str().to_owned())
        };
        match &self.optimization {
            Some(policy) => format!("{base}@{}", policy.mode().as_str()),
            None => base,
        }
    }
}

/// Which routing rule chose a turn's provider, in the order the gateway tries them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderRouteSource {
    /// `/p/<spec>` in the request path.
    Path,
    /// The `x-liftgate-provider` request header.
    Header,
    /// The provider the caller's session is pinned to.
    SessionPin,
    /// The active provider, used when nothing else applies.
    #[default]
    Default,
    /// A rule this build does not know, reported by a newer gateway.
    #[serde(other)]
    Unknown,
}

impl ProviderRouteSource {
    /// The caller named the provider, by path or header.
    #[must_use]
    pub const fn is_explicit(self) -> bool {
        matches!(self, Self::Path | Self::Header)
    }
}

/// Parses a URL route provider specifier that names a provider (`<provider_id>` or
/// `<provider_id>@<opt_mode>`); see [`ProviderRouteSpec::parse`] for the full grammar.
#[must_use]
pub fn parse_route_provider_spec(
    raw_spec: &str,
) -> Option<(ProviderId, Option<OptimizationPolicy>)> {
    let spec = ProviderRouteSpec::parse(raw_spec)?;
    Some((spec.provider?, spec.optimization))
}

/// Builds clean, unprefixed `<api_gateway_bridge_rules>` for native Platform HTTP APIs when
/// native tool virtualization or Code Mode enhancements are active.
#[must_use]
pub fn build_native_api_bridge_rules(
    capabilities: &ProviderCapabilities,
    orchestrator: Option<McpOrchestratorContract<'_>>,
    virtualized_hubs: &[(String, String, usize)],
    has_virtualized_dispatch: bool,
) -> Option<String> {
    if !has_virtualized_dispatch && orchestrator.is_none() {
        return None;
    }
    let mut out = String::with_capacity(768);
    out.push_str("<api_gateway_bridge_rules>\n");
    // Code Mode orchestrators (Codex `exec`, OpenCode full `execute`, OMP `eval`) batch
    // independent calls inside one script; advertising native parallel calls next to them steers
    // models into fan-outs of direct shell/read calls.
    let batches = orchestrator.is_some_and(|c| c.batches_workspace_calls());
    if !batches
        && matches!(
            capabilities.tool_dispatch,
            ToolDispatchStyle::NativeParallel
        )
    {
        out.push_str(
            "- Native parallel tool calls are supported: emit independent read, search, or check tool calls in parallel in the same turn whenever safe.\n",
        );
    }
    if let Some(contract) = orchestrator {
        match contract {
            McpOrchestratorContract::CodexExec {
                mcp_name,
                has_apply_patch,
                has_update_plan,
            } => {
                out.push_str(&format!(
                    "- Codex Code Mode (`{mcp_name}`) is the default for workspace work: run any step that needs 2+ commands, reads, searches, or checks as ONE `{mcp_name}` script (independent calls via `await Promise.all([tools.exec_command(...), ...])`, dependent calls chained in the same script) and print only what you need via `text(...)` (<= 8 KB). Call top-level `exec_command` only for a single command, an interactive PTY session (`write_stdin`), or a long-running process you poll.\n\
                     - `{mcp_name}` takes raw JavaScript in `{{\"code\": \"...\"}}` (no markdown fences; bare V8 isolate with `btoa`/`atob`, no Node `Buffer`/`require`/`fs`/`process`/`console`); `tools.exec_command(...)` resolves to `{{ output, exit_code, session_id, wall_time_seconds }}`.\n"
                ));
                if has_apply_patch {
                    out.push_str(
                        "- File edits (`apply_patch`): call top-level `apply_patch` directly for 1-4 file surgical V4A patches (`*** Begin Patch ... *** End Patch`) after reading target lines.\n",
                    );
                }
                if has_update_plan {
                    out.push_str(
                        "- Multi-step tracking: maintain live checklist progress via `update_plan` (at most one `in_progress` step) when executing 3+ step tasks outside Plan Mode.\n",
                    );
                }
            }
            McpOrchestratorContract::ClaudeBashFirst {
                bash_mcp_name,
                file_tools,
            } => {
                let reads = file_tools.parallel_read_list("");
                if file_tools.has_search_tools() {
                    out.push_str(&format!(
                        "- Compound shell work (`{bash_mcp_name}`): chain dependent shell checks with `&&` while issuing independent file {reads} calls in parallel.\n"
                    ));
                } else {
                    out.push_str(&format!(
                        "- Compound shell work (`{bash_mcp_name}`): put searches and dependent shell checks in one `{bash_mcp_name}` command chained with `&&`, while issuing independent file {reads} calls in parallel.\n"
                    ));
                }
            }
            McpOrchestratorContract::ClaudeCodeRepl { mcp_name } => {
                out.push_str(&format!(
                    "- Claude Code Mode (`{mcp_name}`) is the default for workspace work: run any step that needs 2+ shell commands, reads, searches, or checks as ONE `{mcp_name}` script (independent calls via `await Promise.all([$`cmd`.text(), view(path), ...])`, dependent calls chained in the same script, `edit(path, old, new)` / `create(path, content)` for mechanical edits) and return only what you need (<= 8 KB). Pass raw JavaScript in `code` without markdown fences; call `Read`/`Edit`/`Write`/`Bash` directly only for a single step, images/PDFs/notebooks, or edits that need checkpoints and UI diffs.\n"
                ));
            }
            McpOrchestratorContract::OpenCodeExecute {
                mcp_name,
                full_code_mode: true,
            } => {
                out.push_str(&format!(
                    "- OpenCode Code Mode (`{mcp_name}`) is the default for workspace work: run any step that needs 2+ reads, searches, shell commands, or checks as ONE `{mcp_name}` script (independent calls via `await Promise.all([tools.read(...), tools.shell(...), ...])`, dependent calls chained in the same script) and return only what you need (<= 8 KB). Pass raw JavaScript in `code` without markdown fences; call top-level tools directly only for a single step or tools not reachable inside `{mcp_name}`.\n"
                ));
            }
            McpOrchestratorContract::OpenCodeExecute { mcp_name, .. } => {
                out.push_str(&format!(
                    "- OpenCode Code Mode (`{mcp_name}`): pass raw JavaScript without markdown fences and compose multi-step `# Code Mode` catalog calls inside ONE `{mcp_name}` script.\n"
                ));
            }
            McpOrchestratorContract::OmpPolyglotEval { mcp_name, .. } => {
                out.push_str(&format!(
                    "- OMP Polyglot Code Mode (`{mcp_name}`) is the default for workspace work: run any step that needs 2+ reads, searches, or shell commands as ONE `{mcp_name}` cell (js: `await Promise.all([tool.read(...), tool.grep(...), sh(...)])`; py: `await tool.<name>(args)` / `sh(...)`), print only what you need (<= 8 KB) and keep raw state in kernel variables. Call top-level tools directly only for a single step, or for `edit`/`write` after reading the target lines via `tool.read` inside `{mcp_name}`.\n"
                ));
            }
            McpOrchestratorContract::PiCodemode {
                mcp_name,
                only_mode,
            } => {
                out.push_str(&format!(
                    "- Pi Code Mode (`{mcp_name}`) is the default for workspace work: run any step that needs 2+ reads, searches, or shell commands as ONE `{mcp_name}` QuickJS script (`await Promise.all([tools.read(...), tools.bash(...), ...])`, `text(...)` / `return`, `store`/`load`, optional line-1 `// @options: {{\"max_output_tokens\": 2000, \"timeout_ms\": 60000}}`) without markdown fences, keeping output <= 8 KB."
                ));
                if only_mode {
                    out.push_str(&format!(
                        " Direct workspace tools are hidden under `codemode.mode = \"only\"`; reach `tools.read`, `tools.bash`, `tools.edit`, `tools.write`, and MCP tools inside `{mcp_name}`.\n"
                    ));
                } else {
                    out.push_str(
                        " Call top-level `edit`/`write` directly for surgical 1-2 file mutations, or single-step calls.\n",
                    );
                }
            }
            McpOrchestratorContract::DshRunCode { mcp_name } => {
                out.push_str(&format!(
                    "- DeepSeek Harness PTC Code Mode (`{mcp_name}`) is the default for workspace work: pass `{{\"code\": \"...\", \"description\": \"...\"}}` without Markdown fences. {DSH_PTC_RUNTIME_GUIDANCE}\n"
                ));
            }
        }
    }
    if has_virtualized_dispatch {
        if !virtualized_hubs.is_empty() {
            let hubs: Vec<String> = virtualized_hubs
                .iter()
                .map(|(hub_name, ns, count)| format!("`{hub_name}` ({ns}: {count} actions)"))
                .collect();
            out.push_str(&format!(
                "- Virtualized client tool hubs: {}.\n",
                hubs.join(", ")
            ));
        }
        out.push_str(
            "- Virtualized tool discovery & dispatch: call `search_client_tools` first (0-RTT gateway-resolved) to inspect exact action names and JSON `inputSchema`s, then invoke grouped actions via `ns__<namespace>` (`{\"action\": \"<action>\", \"args\": {{ ... }}}}`) or long-tail tools via `call_client_tool` (`{\"name\": \"<exact_tool_name>\", \"arguments\": {{ ... }}}}`).\n",
        );
    }
    out.push_str("</api_gateway_bridge_rules>");
    Some(out)
}

/// Extracts the normalized hostname from an HTTP(S) base URL without trailing port or path.
#[must_use]
pub fn extract_endpoint_host(endpoint: &str) -> Option<&str> {
    let trimmed = endpoint.trim();
    let after_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .filter(|s| !s.is_empty())?;
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let host = if let Some(bracketed) = hostport.strip_prefix('[') {
        bracketed.split_once(']').map(|(h, _)| h)?
    } else {
        hostport.split_once(':').map_or(hostport, |(h, _)| h)
    };
    (!host.is_empty()).then_some(host)
}

/// Returns `true` when `endpoint` targets an official first-party OpenAI Platform host.
#[must_use]
pub fn is_official_openai_endpoint(endpoint: &str) -> bool {
    extract_endpoint_host(endpoint).is_some_and(|h| {
        h.eq_ignore_ascii_case("api.openai.com") || h.eq_ignore_ascii_case("chatgpt.com")
    })
}

/// Returns `true` when `endpoint` points to a local loopback interface (`127.0.0.1`, `localhost`, `::1`).
#[must_use]
pub fn is_loopback_endpoint(endpoint: &str) -> bool {
    extract_endpoint_host(endpoint)
        .is_some_and(|h| h == "127.0.0.1" || h == "::1" || h.eq_ignore_ascii_case("localhost"))
}

/// Returns `true` when `endpoint` targets the official first-party Anthropic API host.
#[must_use]
pub fn is_official_anthropic_endpoint(endpoint: &str) -> bool {
    extract_endpoint_host(endpoint).is_some_and(|h| h.eq_ignore_ascii_case("api.anthropic.com"))
}

/// Returns `true` when `endpoint` targets the official Google AI Studio Gemini API host.
#[must_use]
pub fn is_official_google_gemini_endpoint(endpoint: &str) -> bool {
    extract_endpoint_host(endpoint)
        .is_some_and(|h| h.eq_ignore_ascii_case("generativelanguage.googleapis.com"))
}

/// Builds concise bridge instructions specifically tailored for `codex app-server` dynamic tools.
#[must_use]
pub fn build_codex_app_server_bridge_rules(
    capabilities: &ProviderCapabilities,
    orchestrator: Option<McpOrchestratorContract<'_>>,
    virtualized_hubs: &[(String, String, usize)],
    has_virtualized_dispatch: bool,
) -> String {
    let mut out = String::with_capacity(768);
    out.push_str("<api_gateway_bridge_rules>\n");
    out.push_str(
        "- External coding harness gateway contract: execute all workspace reads, edits, and shell commands strictly via the caller's declared tools; never rely on gateway-host tools.\n",
    );
    // Code Mode orchestrators batch independent calls inside one script instead.
    if !orchestrator.is_some_and(|c| c.batches_workspace_calls()) {
        out.push_str(
            "- Emit independent read, search, and verification tool calls in parallel in the same turn whenever safe.\n",
        );
    }
    if let Some(inner) = build_native_api_bridge_rules(
        capabilities,
        orchestrator,
        virtualized_hubs,
        has_virtualized_dispatch,
    ) {
        let stripped = inner
            .trim_start_matches("<api_gateway_bridge_rules>")
            .trim_end_matches("</api_gateway_bridge_rules>")
            .trim();
        for line in stripped.lines() {
            if !line.starts_with("- Native parallel tool calls") {
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out.push_str("</api_gateway_bridge_rules>");
    out
}

/// Builds concise bridge instructions specifically tailored for `grok agent stdio` (ACP) without `agy`-specific quirks.
#[must_use]
pub fn build_grok_acp_bridge_rules(
    mcp_server_name: &str,
    orchestrator: Option<McpOrchestratorContract<'_>>,
    virtualized_hubs: &[(String, String, usize)],
    has_virtualized_dispatch: bool,
) -> String {
    let prefix = format!("{mcp_server_name}__");
    let mut out = String::with_capacity(1024);
    out.push_str("<api_gateway_bridge_rules>\n");
    out.push_str(&format!(
        "- External coding harness ACP gateway contract: caller tools are mounted on MCP server `{mcp_server_name}` as `{prefix}<tool>`: invoke them via `use_tool` with `{{\"tool_name\": \"{prefix}<tool>\", \"tool_input\": {{ ... }}}}` (use `search_tool` with `{{\"query\": \"{mcp_server_name} <keyword>\"}}` when you need an unfamiliar tool's parameter schema). Never invoke internal Grok host tools or `x.ai/*` operations.\n"
    ));
    if !orchestrator.is_some_and(|c| c.batches_workspace_calls()) {
        out.push_str(
            "- Native parallel tool calls are supported: emit independent `use_tool` calls in parallel in the same turn whenever safe.\n",
        );
    }
    if let Some(contract) = orchestrator {
        match contract {
            McpOrchestratorContract::CodexExec {
                has_apply_patch,
                has_update_plan,
                ..
            } => {
                out.push_str(&format!(
                    "- Codex Code Mode (`{prefix}exec` via `use_tool`) is the default for workspace work: run any step that needs 2+ commands, reads, searches, or checks as ONE `{prefix}exec` script (independent calls via `await Promise.all(...)`, dependent calls chained in the same script) and print only what you need via `text(...)`; call `{prefix}exec_command` only for a single command or an interactive PTY session. Pass `{{\"tool_name\": \"{prefix}exec\", \"tool_input\": {{\"code\": \"...\"}}}}` (bare V8 isolate with `btoa`/`atob`, no Node `fs`/`process`/`require`).\n"
                ));
                if has_apply_patch {
                    out.push_str(&format!(
                        "- File edits (`{prefix}apply_patch` via `use_tool`): pass `{{\"tool_name\": \"{prefix}apply_patch\", \"tool_input\": {{\"patch\": \"*** Begin Patch\\n...\\n*** End Patch\"}}}}` directly after reading target lines.\n"
                    ));
                }
                if has_update_plan {
                    out.push_str(&format!(
                        "- Multi-step plan (`{prefix}update_plan` via `use_tool` or `tools.update_plan`): keep at most one `in_progress` step.\n"
                    ));
                }
            }
            McpOrchestratorContract::ClaudeBashFirst {
                bash_mcp_name,
                file_tools,
            } => {
                let reads = file_tools.parallel_read_list(&prefix);
                if file_tools.has_search_tools() {
                    out.push_str(&format!(
                        "- Compound shell work (`{prefix}{bash_mcp_name}` via `use_tool`): chain dependent shell checks with `&&` while issuing independent {reads} calls via `use_tool` in parallel.\n"
                    ));
                } else {
                    out.push_str(&format!(
                        "- Compound shell work (`{prefix}{bash_mcp_name}` via `use_tool`): put searches and dependent shell checks in one `{prefix}{bash_mcp_name}` command chained with `&&`, while issuing independent {reads} calls via `use_tool` in parallel.\n"
                    ));
                }
            }
            McpOrchestratorContract::ClaudeCodeRepl { mcp_name } => {
                out.push_str(&format!(
                    "- Claude Code Mode (`{prefix}{mcp_name}` via `use_tool`) is the default for workspace work: run any step that needs 2+ shell commands, reads, searches, or checks as ONE `{prefix}{mcp_name}` script (`await Promise.all([$`cmd`.text(), view(path), ...])`), returning only what you need; pass raw JavaScript without markdown fences in `tool_input.code`.\n"
                ));
            }
            McpOrchestratorContract::OpenCodeExecute {
                full_code_mode: true,
                ..
            } => {
                out.push_str(&format!(
                    "- OpenCode Code Mode (`{prefix}execute` via `use_tool`) is the default for workspace work: run any step that needs 2+ reads, searches, shell commands, or checks as ONE `{prefix}execute` script (`await Promise.all([tools.read(...), tools.shell(...), ...])`), returning only what you need; pass raw JavaScript without markdown fences in `tool_input.code`.\n"
                ));
            }
            McpOrchestratorContract::OpenCodeExecute { .. } => {
                out.push_str(&format!(
                    "- OpenCode Code Mode (`{prefix}execute` via `use_tool`): pass raw JavaScript without markdown fences in `tool_input` and compose multi-step `# Code Mode` catalog calls inside ONE script.\n"
                ));
            }
            McpOrchestratorContract::OmpPolyglotEval { .. } => {
                out.push_str(&format!(
                    "- OMP Polyglot Code Mode (`{prefix}eval` via `use_tool`) is the default for workspace work: run any step that needs 2+ reads, searches, or shell commands as ONE `{prefix}eval` cell (`await Promise.all([tool.read(...), tool.grep(...), sh(...)])`), printing only what you need; call other `{prefix}*` tools directly only for a single step or for edits.\n"
                ));
            }
            McpOrchestratorContract::PiCodemode {
                mcp_name,
                only_mode,
            } => {
                out.push_str(&format!(
                    "- Pi Code Mode (`{prefix}{mcp_name}` via `use_tool`) is the default for workspace work: run any step that needs 2+ reads, searches, or shell commands as ONE `{prefix}{mcp_name}` QuickJS script (`await Promise.all([tools.read(...), tools.bash(...), ...])` in `tool_input.code` without markdown fences), returning <= 8 KB{}.\n",
                    if only_mode {
                        " (`codemode.mode = \"only\"` hides direct workspace tools; reach them via `tools.*`)"
                    } else {
                        ""
                    }
                ));
            }
            McpOrchestratorContract::DshRunCode { mcp_name } => {
                out.push_str(&format!(
                    "- DeepSeek Harness PTC Code Mode (`{prefix}{mcp_name}` via `use_tool`) is the default for workspace work: pass `tool_input` (`code` + `description`) without Markdown fences. {DSH_PTC_RUNTIME_GUIDANCE}\n"
                ));
            }
        }
    }
    if has_virtualized_dispatch {
        if !virtualized_hubs.is_empty() {
            let summary: Vec<String> = virtualized_hubs
                .iter()
                .map(|(hub, ns, cnt)| {
                    let bare = hub.strip_prefix("mcp_lg_").unwrap_or(hub.as_str());
                    let safe_hub = collapse_underscore_runs(bare);
                    format!("`{prefix}{safe_hub}` ({ns}: {cnt} actions)")
                })
                .collect();
            out.push_str(&format!(
                "- Virtualized tool hubs: {}.\n",
                summary.join(", ")
            ));
        }
        out.push_str(&format!(
            "- Virtualized lookup & dispatch: call `{prefix}search_client_tools` via `use_tool` (or `search_tool`) first to inspect schemas, then invoke `{prefix}ns_<namespace>` or `{prefix}call_client_tool` via `use_tool`.\n"
        ));
    }
    out.push_str("</api_gateway_bridge_rules>");
    out
}

fn collapse_underscore_runs(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_underscore = false;
    for ch in raw.chars() {
        if ch == '_' {
            if !prev_underscore {
                out.push('_');
            }
            prev_underscore = true;
        } else {
            prev_underscore = false;
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_route_spec_parses_orchestrated_routes_and_modes() {
        let route_only = ProviderRouteSpec::parse("route:coding").unwrap();
        assert_eq!(route_only.provider, None);
        assert_eq!(route_only.route, Some(RouteId::try_new("coding").unwrap()));
        assert_eq!(route_only.optimization, None);
        assert_eq!(route_only.to_route_segment(), "route:coding");
        assert!(parse_route_provider_spec("route:coding").is_none());

        let route_with_opt = ProviderRouteSpec::parse("route:coding@passthrough").unwrap();
        assert_eq!(route_with_opt.provider, None);
        assert_eq!(
            route_with_opt.route,
            Some(RouteId::try_new("coding").unwrap())
        );
        assert_eq!(
            route_with_opt
                .optimization
                .as_ref()
                .map(OptimizationPolicy::mode),
            Some(OptimizationMode::Passthrough)
        );
        assert_eq!(
            route_with_opt.to_route_segment(),
            "route:coding@passthrough"
        );
        assert!(parse_route_provider_spec("route:coding@passthrough").is_none());

        let upper_route = ProviderRouteSpec::parse("ROUTE:Fast_1@raw").unwrap();
        assert_eq!(upper_route.to_route_segment(), "route:fast_1@passthrough");
    }

    #[test]
    fn provider_route_spec_preserves_provider_and_opt_only_parsing() {
        let prov = ProviderRouteSpec::parse("openai").unwrap();
        assert_eq!(prov.provider, Some(ProviderId::openai()));
        assert_eq!(prov.route, None);
        assert_eq!(prov.optimization, None);
        assert_eq!(prov.to_route_segment(), "openai");

        let opt_only = ProviderRouteSpec::parse("@passthrough").unwrap();
        assert_eq!(opt_only.provider, None);
        assert_eq!(opt_only.route, None);
        assert_eq!(
            opt_only.optimization.as_ref().map(OptimizationPolicy::mode),
            Some(OptimizationMode::Passthrough)
        );
        assert_eq!(opt_only.to_route_segment(), "@passthrough");
    }

    #[test]
    fn provider_route_spec_rejects_invalid_inputs() {
        for bad in [
            "",
            "   ",
            "@",
            "route:",
            "route:@passthrough",
            "route: coding",
            "route:-bad",
            "route:coding@turbo",
            "openai@turbo",
            "bad:spec",
        ] {
            assert!(
                ProviderRouteSpec::parse(bad).is_none(),
                "expected invalid route spec: {bad:?}"
            );
        }
    }
}
