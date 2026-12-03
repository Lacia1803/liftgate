use super::*;

const MAX_FOLDED_TOOLS_SUMMARY_BYTES: usize = 6 * 1024;

pub(super) fn build_folded_orchestrator_tools_block(
    client_tools: &[CanonicalToolSpec],
    folded_indices: &[usize],
    target_mode: VirtualizationTargetMode,
) -> String {
    let pfx = target_mode.wire_prefix();
    let mut out = String::with_capacity(1024);
    out.push_str(&format!(
        "<eval_session_tools>\n\
         Folded session tools (omitted from top-level `{pfx}*`; invoke inside `eval` via `await tool.<name>(args)` in Python/JS, or inspect full schemas with `{pfx}search_client_tools`):\n"
    ));
    let mut omitted_count: usize = 0;
    for (pos, &orig_idx) in folded_indices.iter().enumerate() {
        let Some(spec) = client_tools.get(orig_idx) else {
            continue;
        };
        let sig = summarize_folded_tool_signature(spec);
        let summary = summarize_folded_tool_hint(spec);
        let line = if summary.is_empty() {
            format!("- `tool.{}`({sig})\n", spec.name)
        } else {
            format!("- `tool.{}`({sig}): {summary}\n", spec.name)
        };
        if out.len().saturating_add(line.len()) > MAX_FOLDED_TOOLS_SUMMARY_BYTES {
            omitted_count = folded_indices.len().saturating_sub(pos);
            break;
        }
        out.push_str(&line);
    }
    if omitted_count > 0 {
        out.push_str(&format!(
            "- ... (+{omitted_count} additional folded session tools; query `{pfx}search_client_tools`)\n"
        ));
    }
    out.push_str("</eval_session_tools>");
    out
}

fn summarize_folded_tool_signature(spec: &CanonicalToolSpec) -> String {
    let CanonicalToolKind::Function { parameters_json } = &spec.kind else {
        return "raw_input".to_owned();
    };
    let Ok(val) = serde_json::from_str::<Value>(parameters_json) else {
        return "{ ... }".to_owned();
    };
    let Some(props) = val.get("properties").and_then(Value::as_object) else {
        return "{}".to_owned();
    };
    if props.is_empty() {
        return "{}".to_owned();
    }
    let required: HashSet<&str> = val
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut req_names: Vec<&str> = Vec::new();
    let mut opt_names: Vec<&str> = Vec::new();
    for key in props.keys() {
        if required.contains(key.as_str()) {
            req_names.push(key.as_str());
        } else {
            opt_names.push(key.as_str());
        }
    }
    req_names.sort_by_key(|&k| (k != "i", k));
    opt_names.sort_unstable();

    let mut parts: Vec<String> = Vec::with_capacity(req_names.len() + opt_names.len());
    for r in req_names {
        let ts_ty = props
            .get(r)
            .map_or_else(|| "unknown".to_owned(), |p| summarize_schema_ts_type(p, 0));
        parts.push(format!("{r}: {ts_ty}"));
    }
    for o in opt_names.iter().take(6) {
        let ts_ty = props
            .get(*o)
            .map_or_else(|| "unknown".to_owned(), |p| summarize_schema_ts_type(p, 0));
        parts.push(format!("{o}?: {ts_ty}"));
    }
    if opt_names.len() > 6 {
        parts.push("...".to_owned());
    }
    format!("{{ {} }}", parts.join(", "))
}

fn summarize_schema_ts_type(prop: &Value, depth: usize) -> String {
    if let Some(const_val) = prop.get("const") {
        return match const_val {
            Value::String(s) => format!("{s:?}"),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => n.to_string(),
            Value::Null => "null".to_owned(),
            _ => "unknown".to_owned(),
        };
    }
    if let Some(enum_vals) = prop.get("enum").and_then(Value::as_array)
        && !enum_vals.is_empty()
    {
        if enum_vals.len() <= 8 {
            let mut literals = Vec::with_capacity(enum_vals.len());
            for item in enum_vals {
                match item {
                    Value::String(s) => literals.push(format!("{s:?}")),
                    Value::Bool(b) => literals.push(b.to_string()),
                    Value::Number(n) => literals.push(n.to_string()),
                    Value::Null => literals.push("null".to_owned()),
                    _ => {}
                }
            }
            if !literals.is_empty() {
                return literals.join(" | ");
            }
        }
        if enum_vals.iter().all(Value::is_string) {
            return "string".to_owned();
        }
    }
    if depth <= 1 {
        for union_key in ["anyOf", "oneOf"] {
            if let Some(branches) = prop.get(union_key).and_then(Value::as_array)
                && !branches.is_empty()
                && branches.len() <= 4
            {
                let mut seen = Vec::with_capacity(branches.len());
                for b in branches {
                    let rendered = summarize_schema_ts_type(b, depth + 1);
                    if !seen.contains(&rendered) {
                        seen.push(rendered);
                    }
                }
                if !seen.is_empty() {
                    return seen.join(" | ");
                }
            }
        }
    }

    match prop.get("type") {
        Some(Value::String(ty)) => match ty.as_str() {
            "string" => "string".to_owned(),
            "integer" | "number" => "number".to_owned(),
            "boolean" => "boolean".to_owned(),
            "null" => "null".to_owned(),
            "array" => {
                if depth <= 2
                    && let Some(items) = prop.get("items")
                {
                    let inner = summarize_schema_ts_type(items, depth + 1);
                    if !inner.starts_with('{') && inner.contains(" | ") {
                        format!("({inner})[]")
                    } else {
                        format!("{inner}[]")
                    }
                } else {
                    "unknown[]".to_owned()
                }
            }
            "object" => {
                if depth <= 3
                    && let Some(sub_props) = prop.get("properties").and_then(Value::as_object)
                    && !sub_props.is_empty()
                {
                    let sub_req: HashSet<&str> = prop
                        .get("required")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let mut keys: Vec<&str> = sub_props.keys().map(String::as_str).collect();
                    keys.sort_by_key(|&k| (!sub_req.contains(k), k));
                    let mut fields = Vec::with_capacity(keys.len().min(5));
                    for k in keys.iter().take(5) {
                        let sub_ty = sub_props.get(*k).map_or_else(
                            || "unknown".to_owned(),
                            |sp| summarize_schema_ts_type(sp, depth + 1),
                        );
                        if sub_req.contains(*k) {
                            fields.push(format!("{k}: {sub_ty}"));
                        } else {
                            fields.push(format!("{k}?: {sub_ty}"));
                        }
                    }
                    if keys.len() > 5 {
                        fields.push("...".to_owned());
                    }
                    format!("{{ {} }}", fields.join(", "))
                } else {
                    "object".to_owned()
                }
            }
            _ => "unknown".to_owned(),
        },
        Some(Value::Array(arr)) => {
            let mut parts = Vec::with_capacity(arr.len());
            for v in arr {
                if let Some(s) = v.as_str() {
                    let mapped = match s {
                        "integer" => "number",
                        other => other,
                    };
                    if !parts.contains(&mapped) {
                        parts.push(mapped);
                    }
                }
            }
            if parts.is_empty() {
                "unknown".to_owned()
            } else {
                parts.join(" | ")
            }
        }
        _ => "unknown".to_owned(),
    }
}

fn summarize_folded_tool_hint(spec: &CanonicalToolSpec) -> String {
    match spec.name.as_str() {
        "read" => {
            return "Read file/dir/URI (`\"file.rs:1-80\"` returns `[FILENAME#TAG]` hashline anchors for `mcp_lg_edit`; also resolves `skill://`, `help://`, `local://`)".to_owned();
        }
        "bash" => {
            return "Run shell command (with optional `pty`/`async`/`ready`) or mounted tool-commands (`ast_edit`, `debug`, `lsp --help`)".to_owned();
        }
        _ => {}
    }
    let Some(raw) = spec.description.as_deref() else {
        return String::new();
    };
    let first_line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('<'))
        .unwrap_or_default();
    if first_line.chars().count() <= 110 {
        first_line.to_owned()
    } else {
        let mut truncated: String = first_line.chars().take(107).collect();
        truncated.push_str("...");
        truncated
    }
}

pub(super) fn build_namespace_hub_wire_tool(
    hub_mcp_name: &str,
    namespace: &str,
    actions: &[String],
    small_hub_enum_max_actions: usize,
) -> McpWireTool {
    let count = actions.len();
    let (desc, action_prop) = if count <= small_hub_enum_max_actions {
        let joined = actions.join(", ");
        (
            format!(
                "`{namespace}` tool hub ({count} actions: {joined}). Pass `action` and JSON `args`; call `{SEARCH_CLIENT_TOOLS_MCP_NAME}` with `namespace: \"{namespace}\"` to inspect exact parameter schemas."
            ),
            json!({
                "type": "string",
                "enum": actions,
                "description": format!("Action within `{namespace}` to invoke.")
            }),
        )
    } else {
        let sample: Vec<&str> = actions.iter().take(6).map(String::as_str).collect();
        (
            format!(
                "`{namespace}` tool hub ({count} actions, e.g. {}, ...). Call `{SEARCH_CLIENT_TOOLS_MCP_NAME}` with `namespace: \"{namespace}\"` and a `query` keyword FIRST to inspect exact `action` names and required `args` schemas.",
                sample.join(", ")
            ),
            json!({
                "type": "string",
                "description": format!("Exact action name within `{namespace}` (discover via `{SEARCH_CLIENT_TOOLS_MCP_NAME}`).")
            }),
        )
    };

    McpWireTool {
        name: hub_mcp_name.to_owned(),
        description: Some(desc),
        input_schema: json!({
            "type": "object",
            "properties": {
                "action": action_prop,
                "args": {
                    "type": "object",
                    "description": "JSON arguments object matching the selected action's parameter schema."
                }
            },
            "required": ["action"]
        }),
    }
}

pub(super) fn build_call_client_tool_wire_tool() -> McpWireTool {
    McpWireTool {
        name: CALL_CLIENT_TOOL_MCP_NAME.to_owned(),
        description: Some(format!(
            "Invoke any active client tool by exact `name` and JSON `arguments` object (for standalone, long-tail, or mid-session dynamically added tools). Use `{SEARCH_CLIENT_TOOLS_MCP_NAME}` first when parameter schemas are needed."
        )),
        input_schema: json!({
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Exact client tool name."
                },
                "arguments": {
                    "type": "object",
                    "description": "JSON arguments object matching the target tool's schema."
                }
            },
            "required": ["name"]
        }),
    }
}

pub(super) fn build_read_context_spill_wire_tool() -> McpWireTool {
    McpWireTool {
        name: READ_CONTEXT_SPILL_MCP_NAME.to_owned(),
        description: Some(
            "Zero-round-trip gateway reader for complete tool outputs referenced in truncation notices. Pass `path` plus `start_line`/`max_lines` or `query`.".to_owned(),
        ),
        input_schema: read_context_spill_input_schema(),
    }
}

pub(super) fn build_search_client_tools_wire_tool(
    budget: &crate::budget::VirtualizerBudget,
) -> McpWireTool {
    McpWireTool {
        name: SEARCH_CLIENT_TOOLS_MCP_NAME.to_owned(),
        description: Some(
            "Zero-round-trip local lookup across all active client tools in this session. Query by `query` keywords and/or `namespace`, or pass exact `names` to retrieve full JSON `inputSchema` and Code Mode TypeScript signatures."
                .to_owned(),
        ),
        input_schema: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Space-separated keywords matching tool name, action, parameter names, or description."
                },
                "namespace": {
                    "type": "string",
                    "description": "Optional namespace filter (e.g. 'github', 'tasks', 'workflow', 'codex_tui', 'multi_agent_v1')."
                },
                "names": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional exact tool or action names to inspect."
                },
                "limit": {
                    "type": "integer",
                    "description": format!(
                        "Maximum tools to return (1..{}, default {}).",
                        budget.max_search_limit, budget.default_search_limit
                    )
                }
            }
        }),
    }
}
