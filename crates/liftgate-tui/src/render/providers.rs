use super::*;

pub async fn run_provider(state_paths: &StatePaths, args: ProviderArgs) -> Result<(), CliError> {
    let ProviderArgs { action, json } = args;
    let secret = provider_secret_input(state_paths, action.as_ref())?;
    let outcome = execute_provider_command(state_paths, action, secret).await?;
    if json {
        let rendered = match &outcome {
            ProviderCommandOutcome::List(r) => serde_json::to_string_pretty(r),
            ProviderCommandOutcome::Show(r) => serde_json::to_string_pretty(r),
            ProviderCommandOutcome::Mutated(r) => serde_json::to_string_pretty(r),
            ProviderCommandOutcome::Login(r) => serde_json::to_string_pretty(r),
            ProviderCommandOutcome::Test(r) => serde_json::to_string_pretty(r),
            ProviderCommandOutcome::Models(r) => serde_json::to_string_pretty(r),
            ProviderCommandOutcome::Opt(r) => serde_json::to_string_pretty(r),
        };
        println!("{}", rendered.unwrap_or_else(|_| "{}".to_owned()));
        return Ok(());
    }
    let bin = invoked_bin_name();
    match outcome {
        ProviderCommandOutcome::List(report) => render_provider_list(&report, &bin),
        ProviderCommandOutcome::Show(report) => render_provider_detail(&report),
        ProviderCommandOutcome::Mutated(report) => {
            ui::headline(Tone::Ok, &report.headline);
            ui::kv("Default", &report.active_provider);
            ui::kv("Gateway", gateway_sync_label(report.sync));
            if let Some(hint) = &report.hint {
                ui::note(Tone::Warn, hint);
            }
        }
        ProviderCommandOutcome::Login(report) => {
            ui::headline(
                Tone::Ok,
                &format!(
                    "Saved credentials for `{}` ({})",
                    report.provider_id, report.auth_source
                ),
            );
            ui::kv("Gateway", gateway_sync_label(report.sync));
            if let Some(row) = &report.test {
                render_provider_test_row(row);
            }
            ui::cmd_hint(
                "Start a session on it",
                &format!("{bin} cx -P {}", report.provider_id),
            );
        }
        ProviderCommandOutcome::Test(report) => {
            if let [row] = report.results.as_slice() {
                render_provider_test_row(row);
            } else {
                let mut table = ui::new_table(&["Provider", "Result", "Latency", "Detail"]);
                for row in &report.results {
                    let (cell, detail) = if row.ok {
                        let detail = row.report.as_ref().map_or_else(String::new, |r| {
                            r.models_discovered
                                .map(|n| format!("{n} models"))
                                .or_else(|| r.binary.clone())
                                .unwrap_or_default()
                        });
                        (ui::status_cell("ok", Tone::Ok), detail)
                    } else {
                        (
                            ui::status_cell(
                                row.error_kind.as_deref().unwrap_or("failed"),
                                Tone::Err,
                            ),
                            row.error.clone().unwrap_or_default(),
                        )
                    };
                    let latency = row
                        .report
                        .as_ref()
                        .map_or_else(String::new, |r| format!("{} ms", r.latency_ms));
                    table.add_row(vec![
                        Cell::new(&row.provider_id),
                        cell,
                        ui::right_cell(latency),
                        Cell::new(detail),
                    ]);
                }
                println!("{table}");
            }
        }
        ProviderCommandOutcome::Models(report) => {
            ui::headline(
                Tone::Ok,
                &format!(
                    "Models of `{}` ({})",
                    report.provider_id,
                    report.driver.display_name()
                ),
            );
            ui::kv("Default", &report.default_model);
            if let Some(ref fm) = report.fast_model {
                ui::kv("Fast", fm);
            }
            let mut table = ui::new_table(&["Model", "Name", "Context", "Auto-compact"]);
            for m in &report.models {
                let model_cell = if m.id == report.default_model {
                    ui::accent_cell(format!("{} ★", m.id))
                } else {
                    Cell::new(&m.id)
                };
                table.add_row(vec![
                    model_cell,
                    Cell::new(&m.display_name),
                    ui::right_cell(format!("{}k", m.context_window_tokens / 1_000)),
                    ui::right_cell(format!("{}k", m.auto_compact_token_limit / 1_000)),
                ]);
            }
            println!("{table}");
        }
        ProviderCommandOutcome::Opt(report) => {
            let verb = if report.updated {
                "Optimization set to"
            } else {
                "Optimization is"
            };
            ui::headline(Tone::Ok, &format!("{verb} `{}`", report.mode.as_str()));
            let on_off = |on: bool, on_label: &'static str, off_label: &'static str| {
                if on { on_label } else { off_label }
            };
            ui::kv(
                "Prompts",
                on_off(
                    report.policy.prompt_distillation,
                    "distilled into compact harness contracts",
                    "forwarded verbatim",
                ),
            );
            ui::kv(
                "Tools",
                on_off(
                    report.policy.tool_virtualization,
                    "large catalogs folded behind 0-RTT search",
                    "every schema forwarded as-is",
                ),
            );
            ui::kv(
                "Code Mode",
                on_off(
                    report.policy.code_mode_enhancements,
                    "healed & steered",
                    "untouched",
                ),
            );
            ui::kv(
                "Billing noise",
                on_off(report.policy.strip_billing_noise, "stripped", "kept"),
            );
            ui::kv(
                "Media",
                on_off(
                    report.policy.media_retention,
                    "only the 10 most recent attachments forwarded",
                    "every attachment forwarded",
                ),
            );
            ui::kv(
                "Spill",
                match report.policy.spill_truncation {
                    None => "per provider limits",
                    Some(true) => "always",
                    Some(false) => "never",
                },
            );
            if let Some(sync) = report.sync {
                ui::kv("Gateway", gateway_sync_label(sync));
            } else {
                ui::cmd_hint(
                    "Observe raw harness traffic",
                    &format!("{bin} provider opt passthrough"),
                );
            }
        }
    }
    Ok(())
}

/// Hidden terminal prompt for `login` / `add --api-key-stdin`; piped input is read by the engine.
fn provider_secret_input(
    state_paths: &StatePaths,
    action: Option<&ProviderCommand>,
) -> Result<SecretInput, CliError> {
    let needs_secret = match action {
        Some(ProviderCommand::Login(args)) => {
            if args.env.is_some() || args.cli {
                false
            } else {
                let is_agy_driver = liftgate_types::provider::ProviderId::try_new(&args.id)
                    .ok()
                    .and_then(|id| {
                        let reg = liftgate_server::provider_runtime::ProviderRuntimeRegistry::load_from_dir(
                            state_paths.root(),
                            &liftgate_types::config::ModelId::fallback_primary(),
                            None,
                        )
                        .ok()?;
                        reg.profile(&id).map(|p| {
                            p.driver == liftgate_types::provider::ProviderDriverKind::AgyAcp
                        })
                    })
                    .unwrap_or(false);
                !is_agy_driver
            }
        }
        Some(ProviderCommand::Add(args)) => args.api_key_stdin,
        _ => false,
    };
    if !needs_secret || !stdin().is_terminal() {
        return Ok(SecretInput::Stdin);
    }
    let id = match action {
        Some(ProviderCommand::Login(args)) => args.id.as_str(),
        Some(ProviderCommand::Add(args)) => args.id.as_deref().unwrap_or("provider"),
        _ => "provider",
    };
    let secret = ui::prompt_hidden(&format!("API key for `{id}` (input hidden): "))
        .map_err(|source| CliError::ReadApiKey { source })?;
    Ok(SecretInput::Provided(secret))
}

const fn gateway_sync_label(sync: GatewaySync) -> &'static str {
    match sync {
        GatewaySync::Reloaded => "applied to the running gateway",
        GatewaySync::ReloadFailed => "saved; restart the gateway to apply (`lg restart`)",
        GatewaySync::Offline => "saved; applies when the gateway starts",
        GatewaySync::Remote => "applied on the remote gateway",
    }
}

fn readiness_cell(status: ProviderReadiness, auth_source: &str) -> Cell {
    match status {
        ProviderReadiness::Ready => ui::status_cell("ready", Tone::Ok),
        ProviderReadiness::MissingCredentials => {
            ui::status_cell(&format!("needs key ({auth_source})"), Tone::Warn)
        }
        ProviderReadiness::Disabled => ui::status_cell("disabled", Tone::Muted),
        ProviderReadiness::Unknown => ui::status_cell("unknown", Tone::Muted),
    }
}

fn render_provider_list(report: &ProviderListReport, bin: &str) {
    let snap = &report.snapshot;
    let source = match report.source {
        RegistrySource::Gateway => "running gateway",
        RegistrySource::RemoteGateway => "remote gateway",
        RegistrySource::LocalFile => "providers.json (gateway not running)",
    };
    ui::headline(
        Tone::Ok,
        &format!(
            "Providers · default `{}` · optimization `{}`",
            snap.active_provider,
            snap.optimization_mode.as_str()
        ),
    );
    ui::kv("Source", source);
    let mut table = ui::new_table(&[
        "",
        "Provider",
        "Kind",
        "Default model",
        "Status",
        "Endpoint",
    ]);
    for p in &snap.providers {
        let marker = if p.active {
            ui::accent_cell("★")
        } else {
            Cell::new("")
        };
        let kind = match p.family {
            liftgate_types::provider::ProviderFamily::StatefulSession => "stdio session",
            liftgate_types::provider::ProviderFamily::StatelessHttp => "HTTP API",
        };
        let id_cell = if p.active {
            ui::accent_cell(&p.id)
        } else {
            Cell::new(&p.id)
        };
        table.add_row(vec![
            marker,
            id_cell,
            ui::dim_cell(format!("{kind} · {}", p.driver.as_str())),
            Cell::new(&p.default_model),
            readiness_cell(p.status, &p.auth_source),
            ui::dim_cell(p.endpoint.clone().unwrap_or_else(|| match &p.data_dir {
                Some(dir) => format!("isolated: {dir}"),
                None => "local CLI (stdio)".to_owned(),
            })),
        ]);
    }
    println!("{table}");
    println!();
    ui::cmd_hint(
        "Run one session on a provider",
        &format!("{bin} cx -P <id>   ·   {bin} cc -P <id>@passthrough"),
    );
    ui::cmd_hint(
        "Add a key / change the default",
        &format!("{bin} provider login <id>   ·   {bin} provider use <id>"),
    );
    ui::cmd_hint(
        "Details & base URLs for SDKs",
        &format!("{bin} provider show <id>"),
    );
}

fn render_provider_detail(report: &ProviderDetailReport) {
    let p = &report.provider;
    let caps = &report.capabilities;
    let active = if p.active { " · default" } else { "" };
    ui::headline(
        Tone::Ok,
        &format!("{} (`{}`){active}", p.display_name, p.id),
    );
    let status = match p.status {
        ProviderReadiness::Ready => "ready".to_owned(),
        ProviderReadiness::MissingCredentials => format!("needs an API key ({})", p.auth_source),
        ProviderReadiness::Disabled => "disabled".to_owned(),
        ProviderReadiness::Unknown => "unknown".to_owned(),
    };
    ui::kv("Status", &status);
    ui::kv(
        "Driver",
        &format!("{} ({})", p.driver.display_name(), p.wire_protocol.as_str()),
    );
    match &p.endpoint {
        Some(ep) => ui::kv("Endpoint", ep),
        None => ui::kv(
            "Executable",
            report.command.as_deref().unwrap_or("(default)"),
        ),
    }
    if let Some(dir) = &p.data_dir {
        ui::kv("Profile dir", dir);
    }
    ui::kv("Credentials", &p.auth_source);
    ui::kv("Default model", &p.default_model);
    if let Some(fm) = &p.fast_model {
        ui::kv("Fast model", fm);
    }
    let inherited = if report.optimization_inherited {
        " (global)"
    } else {
        " (provider override)"
    };
    ui::kv(
        "Optimization",
        &format!("{}{inherited}", report.optimization_mode.as_str()),
    );

    ui::section("Capabilities");
    let tools = match caps.tool_wire_mode {
        liftgate_types::provider::ToolWireMode::AcpLoopbackMcp => "loopback MCP (`mcp_lg_*`)",
        liftgate_types::provider::ToolWireMode::NativeApiTools => "native API tools",
    };
    ui::kv("Tools", tools);
    ui::kv(
        "Parallel calls",
        match caps.tool_dispatch {
            liftgate_types::provider::ToolDispatchStyle::NativeParallel => "yes",
            liftgate_types::provider::ToolDispatchStyle::SerialHighCost => {
                "serial (batched by the gateway)"
            }
        },
    );
    ui::kv(
        "Prompt cache",
        match caps.cache_semantics {
            liftgate_types::provider::PromptCacheSemantics::ImplicitPrefix => "implicit prefix",
            liftgate_types::provider::PromptCacheSemantics::ExplicitBreakpoints => {
                "explicit breakpoints (aligned by the gateway)"
            }
        },
    );
    ui::kv(
        "Context window",
        &format!("{}k tokens", caps.default_context_window_tokens / 1_000),
    );
    ui::kv(
        "Web search",
        if caps.supports_native_web_search {
            "native"
        } else {
            "gateway only"
        },
    );

    ui::section(&format!("Models ({})", report.models.len()));
    for m in report.models.iter().take(8) {
        let star = if m.id == p.default_model { " ★" } else { "" };
        ui::kv(
            &format!("{}k", m.context_window_tokens / 1_000),
            &format!("{}{star}", m.id),
        );
    }
    if report.models.len() > 8 {
        ui::note(
            Tone::Muted,
            &format!(
                "… {} more: `lg provider models {}`",
                report.models.len() - 8,
                p.id
            ),
        );
    }

    ui::section("Use it");
    ui::kv_accent(
        "Launcher",
        &format!("{}   (or cc / oc / omp / cxa / cd)", report.usage.launch),
    );
    ui::kv_accent("OpenAI SDK", &report.usage.openai_base_url);
    ui::kv_accent("Anthropic SDK", &report.usage.anthropic_base_url);
    if p.isolated_state {
        match p.driver {
            liftgate_types::provider::ProviderDriverKind::AgyAcp => {
                ui::cmd_hint(
                    "Sign in to this isolated instance",
                    &format!("lg provider login {}", p.id),
                );
            }
            liftgate_types::provider::ProviderDriverKind::CodexAppServer => {
                ui::cmd_hint(
                    "Sign in to this isolated instance",
                    &format!("lg provider login {} --cli", p.id),
                );
            }
            _ => {}
        }
    }
}

fn render_provider_test_row(row: &ProviderTestRow) {
    if row.ok {
        let detail = row.report.as_ref().map_or_else(String::new, |r| {
            let mut parts = vec![format!("{} ms", r.latency_ms)];
            if let Some(n) = r.models_discovered {
                parts.push(format!("{n} models"));
            }
            if let Some(bin) = &r.binary {
                parts.push(bin.clone());
            }
            parts.join(" · ")
        });
        ui::headline(
            Tone::Ok,
            &format!("`{}` is reachable  {detail}", row.provider_id),
        );
    } else {
        ui::headline(
            Tone::Err,
            &format!(
                "`{}` failed: {}",
                row.provider_id,
                row.error_kind.as_deref().unwrap_or("error")
            ),
        );
        if let Some(err) = &row.error {
            ui::note(Tone::Muted, err);
        }
    }
}
