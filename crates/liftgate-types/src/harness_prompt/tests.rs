use serde_json::json;

use super::*;

fn fn_spec(name: &str, desc: &str, schema: serde_json::Value) -> CanonicalToolSpec {
    CanonicalToolSpec {
        name: name.to_owned(),
        description: (!desc.is_empty()).then(|| desc.to_owned()),
        kind: CanonicalToolKind::Function {
            parameters_json: schema.to_string(),
        },
    }
}

#[test]
fn explained_slot_rewrites_match_the_forwarded_render() {
    use crate::canonical::CanonicalRole;

    let base = format!(
        "<developer_instructions>\nYou are Codex, a coding agent.\n{}\n</developer_instructions>",
        "Follow the harness tutorial. ".repeat(200)
    );
    let messages = vec![
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::Text(base.clone())],
        },
        CanonicalMessage {
            role: CanonicalRole::User,
            parts: vec![CanonicalPart::Text("hello".to_owned())],
        },
    ];
    let slots = vec![ProtocolDeveloperSlot {
        msg_index: 0,
        part_index: 0,
        kind: ProtocolDeveloperSlotKind::PrimaryBase,
    }];
    let explained = explain_developer_slot_rewrites(DetectedHarness::Codex, &slots, &messages);
    assert_eq!(explained.len(), 1);
    let rewrite = explained.first().expect("one rewrite");
    assert_eq!(
        (rewrite.msg_index, rewrite.part_index, rewrite.slot),
        (0, 0, "primary_base")
    );
    assert_eq!(rewrite.original, base);

    let mut rendered = messages.clone();
    apply_developer_slots_to_slice(DetectedHarness::Codex, &slots, 0, &mut rendered);
    let forwarded =
        rendered
            .first()
            .and_then(|msg| msg.parts.first())
            .and_then(|part| match part {
                CanonicalPart::Text(text) => Some(text.as_str()),
                _ => None,
            });
    assert_eq!(rewrite.rewritten.as_deref(), forwarded);
    assert!(
        explain_developer_slot_rewrites(DetectedHarness::Generic, &slots, &messages).is_empty()
    );
}

#[test]
fn strict_tool_detection_never_relies_on_prompt_and_ignores_generic_callers() {
    assert_eq!(detect_harness_by_tools(&[]), None);

    let generic = vec![
        fn_spec("get_weather", "Lookup forecast", json!({"type": "object"})),
        fn_spec("query_db", "Run SQL", json!({"type": "object"})),
    ];
    assert_eq!(detect_harness_by_tools(&generic), None);
    assert_eq!(
        detect_harness(ProtocolHint::AnthropicMessages, &generic),
        DetectedHarness::ClaudeCode
    );

    // Single generic `Read` or `bash` tool without companion harness signatures stays `None`.
    let single_read = vec![fn_spec("Read", "Read file", json!({"type": "object"}))];
    assert_eq!(detect_harness_by_tools(&single_read), None);
    let single_bash = vec![fn_spec("bash", "Run shell", json!({"type": "object"}))];
    assert_eq!(detect_harness_by_tools(&single_bash), None);

    // Read-only Claude Code Explore subagent (`Read` + `Glob` + `Grep`) is positively recognized.
    let claude_explore = vec![
        fn_spec("Read", "Read file", json!({"type": "object"})),
        fn_spec("Glob", "Find files", json!({"type": "object"})),
        fn_spec("Grep", "Search text", json!({"type": "object"})),
    ];
    assert_eq!(
        detect_harness_by_tools(&claude_explore),
        Some(DetectedHarness::ClaudeCode)
    );

    // Generic single-word tool names (`shell`, `execute`, `Bash`, `Agent`) NEVER match alone.
    for lone in [
        fn_spec("shell", "Run command", json!({"type": "object"})),
        fn_spec(
            "shell",
            "Run command",
            json!({"type": "object", "properties": {"command": {"type": "string"}}}),
        ),
        fn_spec(
            "shell",
            "Run command",
            json!({"type": "object", "properties": {"command": {"type": "array", "items": {"type": "string"}}}}),
        ),
        fn_spec("execute", "Execute query", json!({"type": "object"})),
        fn_spec("Bash", "Run bash", json!({"type": "object"})),
        fn_spec("Agent", "Delegate", json!({"type": "object"})),
    ] {
        assert_eq!(
            detect_harness_by_tools(std::slice::from_ref(&lone)),
            None,
            "lone generic tool `{}` must not trigger harness prompt rewriting",
            lone.name
        );
    }

    // Companion tuples disambiguate Codex array `shell` + `apply_patch` vs OpenCode string `shell` + `read` + `grep`.
    let codex_shell_pair = vec![
        fn_spec(
            "shell",
            "Run command",
            json!({"type": "object", "properties": {"command": {"type": "array", "items": {"type": "string"}}}}),
        ),
        fn_spec(
            "apply_patch",
            "Patch file",
            json!({"type": "object", "properties": {"patch": {"type": "string"}}}),
        ),
    ];
    assert_eq!(
        detect_harness_by_tools(&codex_shell_pair),
        Some(DetectedHarness::Codex)
    );
    let opencode_shell_tuple = vec![
        fn_spec(
            "shell",
            "Run command",
            json!({"type": "object", "properties": {"command": {"type": "string"}}}),
        ),
        fn_spec("read", "Read file", json!({"type": "object"})),
        fn_spec("grep", "Search text", json!({"type": "object"})),
    ];
    assert_eq!(
        detect_harness_by_tools(&opencode_shell_tuple),
        Some(DetectedHarness::OpenCode)
    );
}

#[test]
fn lowercase_third_party_harnesses_are_not_mistaken_for_opencode() {
    let props = |keys: &[&str]| {
        let properties: serde_json::Map<String, serde_json::Value> = keys
            .iter()
            .map(|key| ((*key).to_owned(), json!({"type": "string"})))
            .collect();
        json!({"type": "object", "properties": properties})
    };
    let tool = |name: &str, keys: &[&str]| fn_spec(name, "", props(keys));

    let bare = vec![
        fn_spec("read", "", json!({"type": "object"})),
        fn_spec("bash", "", json!({"type": "object"})),
        fn_spec("edit", "", json!({"type": "object"})),
        fn_spec("write", "", json!({"type": "object"})),
    ];
    assert_eq!(detect_harness_by_tools(&bare), None);

    let mut range_edit = bare.clone();
    range_edit.push(fn_spec(
        "edit",
        "",
        json!({"type":"object","properties":{"edits":{"type":"array","items":{
            "type":"object","properties":{"start":{"type":"integer"},"text":{"type":"string"}}
        }}}}),
    ));
    assert_eq!(detect_harness_by_tools(&range_edit), None);

    let generic_snake_case = vec![
        tool("read", &["file_path"]),
        tool("write", &["file_path", "content"]),
        tool("edit", &["file_path", "old_string", "new_string"]),
        tool("bash", &["command"]),
    ];
    assert_eq!(detect_harness_by_tools(&generic_snake_case), None);

    // pi (`@mariozechner/pi-coding-agent`): `path` plus `edits: [{ oldText, newText }]`.
    let pi = vec![
        tool("read", &["path", "offset", "limit"]),
        tool("bash", &["command", "timeout"]),
        fn_spec(
            "edit",
            "",
            json!({"type": "object", "properties": {
                "path": {"type": "string"},
                "edits": {"type": "array", "items": {"type": "object", "properties": {
                    "oldText": {"type": "string"}, "newText": {"type": "string"}
                }}}
            }}),
        ),
        tool("write", &["path", "content"]),
    ];
    assert_eq!(detect_harness_by_tools(&pi), Some(DetectedHarness::Pi));

    // dsh (`@deepseek-ai/dsh`): snake_case file tools, `skill`, `subagent`, and the alpha
    // build's `apply_patch` + `wait_agent` that would otherwise read as Codex companions.
    let mut dsh = vec![
        tool("read", &["file_path", "offset", "limit"]),
        tool("write", &["file_path", "content"]),
        tool("edit", &["file_path", "old_string", "new_string"]),
        tool("glob", &["pattern", "path"]),
        tool("grep", &["pattern", "path"]),
        tool("bash", &["command"]),
        tool("pwsh", &["command"]),
        tool("skill", &["name"]),
        tool("subagent", &["prompt"]),
        tool("todo_write", &["todos"]),
        tool("ask_user_question", &["questions"]),
        tool("web_search", &["query"]),
        tool("web_fetch", &["url"]),
        tool("job_list", &[]),
        tool("present", &["path"]),
    ];
    assert_eq!(detect_harness_by_tools(&dsh), Some(DetectedHarness::Dsh));
    dsh.extend([
        tool("apply_patch", &["input"]),
        tool("wait_agent", &["id"]),
        tool("read_image", &["file_path"]),
        tool("list_subagent_models", &[]),
    ]);
    assert_eq!(detect_harness_by_tools(&dsh), Some(DetectedHarness::Dsh));

    // OpenCode v1 (camelCase `filePath` / `oldString`) and v2 (`path` + `oldString` with a
    // string `shell`) stay recognized even without their strong companion tools.
    let opencode_v1 = vec![
        tool("bash", &["command", "workdir"]),
        tool("read", &["filePath", "offset", "limit"]),
        tool("write", &["filePath", "content"]),
        tool("edit", &["filePath", "oldString", "newString"]),
    ];
    assert_eq!(
        detect_harness_by_tools(&opencode_v1),
        Some(DetectedHarness::OpenCode)
    );
    let opencode_v2 = vec![
        tool("shell", &["command"]),
        tool("read", &["path"]),
        tool("edit", &["path", "oldString", "newString"]),
        tool("write", &["path", "content"]),
        tool("skill", &["name"]),
        tool("subagent", &["prompt"]),
    ];
    assert_eq!(
        detect_harness_by_tools(&opencode_v2),
        Some(DetectedHarness::OpenCode)
    );
}

#[test]
fn distills_version_changed_builtin_prompts_while_preserving_env_and_custom_rules() {
    // Simulate a hypothetical future Claude Code v99 whose prose changed completely
    // and embeds live runtime context tags plus `<permissions instructions>` and Plan `<collaboration_mode>`.
    let raw_v99_block = format!(
        "Welcome to NextGen CLI v99.\n{}\n<permissions instructions>\nsandbox_mode is read-only.\n</permissions instructions>\n<collaboration_mode>\n# Collaboration Mode: Plan\nEmit `<proposed_plan>` block.\n</collaboration_mode>\n<current_time_reminder>2026-11-28T02:05:00+08:00</current_time_reminder>\n<budget:token_budget>200000</budget:token_budget>\n<context_window>500000</context_window>\n<rollout_budget>100</rollout_budget>\n<timestamp>1795802700</timestamp>\n<env>\nWorking directory: /workspace/demo\nPlatform: darwin\n</env>\ngitStatus: On branch main\n<claude_background_info>Model marketing</claude_background_info>",
        "Verbose built-in tool manual paragraph.\n".repeat(120)
    );
    let segments = vec![
        "You are Claude Code, Anthropic's official CLI for Claude.".to_owned(),
        raw_v99_block,
        "Always respond in Simplified Chinese.".to_owned(),
    ];

    let distilled = distill_anthropic_system_prompt(DetectedHarness::ClaudeCode, &segments)
        .expect("distilled Claude Code prompt");
    assert!(!distilled.contains("Verbose built-in tool manual paragraph"));
    assert!(!distilled.contains("Model marketing"));
    assert!(distilled.contains(CLAUDE_CODE_DISTILLED_PROMPT));
    assert!(distilled.contains("sandbox_mode is read-only."));
    assert!(distilled.contains("<proposed_plan>"));
    assert!(
        distilled
            .contains("<current_time_reminder>2026-11-28T02:05:00+08:00</current_time_reminder>")
    );
    assert!(distilled.contains("<budget:token_budget>200000</budget:token_budget>"));
    assert!(distilled.contains("<context_window>500000</context_window>"));
    assert!(distilled.contains("<rollout_budget>100</rollout_budget>"));
    assert!(distilled.contains("<timestamp>1795802700</timestamp>"));
    assert!(distilled.contains("<env>\nWorking directory: /workspace/demo"));
    assert!(distilled.contains("gitStatus: On branch main"));
    assert!(distilled.contains("Always respond in Simplified Chinese."));
    assert!(distilled.len() < 1_800);

    // Idempotence check.
    assert_eq!(
        distill_harness_base_prompt(DetectedHarness::ClaudeCode, &distilled),
        distilled
    );
}

#[test]
fn preserves_short_specialized_subagent_role_prompts() {
    let subagent_role =
        "You are a Rust security auditor focusing on unsafe FFI boundaries and integer overflows.";
    let distilled = distill_anthropic_system_prompt(
        DetectedHarness::ClaudeCode,
        &[
            "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.".to_owned(),
            subagent_role.to_owned(),
        ],
    )
    .expect("distilled subagent");
    assert!(distilled.contains(CLAUDE_CODE_DISTILLED_PROMPT));
    assert!(distilled.contains(subagent_role));
    assert!(!distilled.contains("running within the Claude Agent SDK"));

    // Trailing `--append-system-prompt` or short primary prompts starting with `"You are Claude Code..."`
    // that carry custom rules must NEVER be discarded as boilerplate banners.
    let custom_trailing = vec![
        "You are Claude Code, Anthropic's official CLI for Claude.".to_owned(),
        format!("Built-in block.\n{}", "Boilerplate.\n".repeat(150)),
        "You are Claude Code. For this repository, respond only in French.".to_owned(),
    ];
    let distilled_trailing =
        distill_anthropic_system_prompt(DetectedHarness::ClaudeCode, &custom_trailing)
            .expect("distilled with identity-prefixed append");
    assert!(distilled_trailing.contains("For this repository, respond only in French."));
}

#[test]
fn compacts_codex_skills_collaboration_and_omp_xml_skills() {
    let codex_dev = format!(
        "<skills_instructions>\n## Skills\nLong intro\n### Skill roots\n- `r0` = `/Users/dev/.agents/skills`\n### Available skills\n- pdf: {} (file: r0/pdf/SKILL.md)\n</skills_instructions>\n<permissions instructions>\nsandbox_mode is danger-full-access. Do not pass sandbox_permissions.\n</permissions instructions>\n<collaboration_mode>\n# Collaboration Mode: Default\n{}\n</collaboration_mode>\n<apps_instructions>\nConnector prose\n</apps_instructions>",
        "Very verbose skill description ".repeat(40),
        "Verbose collaboration prose ".repeat(25)
    );
    let compacted = distill_harness_developer_item(DetectedHarness::Codex, &codex_dev)
        .expect("compacted developer item");
    assert!(compacted.contains("- `r0` = `/Users/dev/.agents/skills`"));
    assert!(compacted.contains("- pdf (file: r0/pdf/SKILL.md)"));
    assert!(!compacted.contains("Very verbose skill description"));
    assert!(compacted.contains("Do not pass sandbox_permissions."));
    assert!(compacted.contains("Collaboration Mode: Default."));
    assert!(!compacted.contains("Verbose collaboration prose"));
    assert!(!compacted.contains("<apps_instructions>"));

    // Plan mode `<collaboration_mode>` is preserved verbatim.
    let plan_dev = "<collaboration_mode>\n# Collaboration Mode: Plan\nEmit `<proposed_plan>` when ready.\n</collaboration_mode>";
    let kept_plan = distill_harness_developer_item(DetectedHarness::Codex, plan_dev)
        .expect("plan mode preserved");
    assert!(kept_plan.contains("<proposed_plan>"));

    // OMP `<skills>` compaction + internal `eval` prelude drop + `<project-context>` preservation.
    let omp_base = format!(
        "You are omp's trusted coding assistant.\n{}\n<skills>\n<skill><name>rust-audit</name><description>{}</description><path>/skills/rust-audit/SKILL.md</path></skill>\n</skills>",
        "OMP built-in engineering & tool manual.\n".repeat(150),
        "Long skill prose ".repeat(30)
    );
    let omp_distilled = distill_harness_base_prompt(DetectedHarness::Omp, &omp_base);
    assert!(omp_distilled.contains(OMP_DISTILLED_PROMPT));
    assert!(omp_distilled.contains("- rust-audit: /skills/rust-audit/SKILL.md"));
    assert!(!omp_distilled.contains("OMP built-in engineering & tool manual"));

    assert_eq!(
        distill_harness_developer_item(
            DetectedHarness::Omp,
            "Binary analysis lives in eval's `dsm` namespace; read `help://eval/dsm` before use."
        ),
        None
    );
    let omp_proj = "<project-context>\n<repo-rules>\nFollow AGENTS.md\n</repo-rules>\n</project-context>\n<critical>Repeat rules</critical>";
    let kept_proj =
        distill_harness_developer_item(DetectedHarness::Omp, omp_proj).expect("project context");
    assert!(kept_proj.contains("Follow AGENTS.md"));
    assert!(!kept_proj.contains("Repeat rules"));
}

#[test]
fn codex_tui_nested_backtick_collaboration_mode_and_cloud_plugin_skills_compact_cleanly() {
    let codex_tui_dev = "\
<skills_instructions>
## Skills
### Skill roots
- `r0` = `/Users/dev/.agents/skills`
- `r1` = `/Users/dev/.codex/skills/.system`
- `r2` = `/Users/dev/.codex/plugins/cache/openai-curated-remote/work-pets/0.1.6/skills`
- `r3` = `/Users/dev/.codex/plugins/cache/openai-bundled`
- `r4` = `/Users/dev/.codex/plugins/cache/openai-primary-runtime/spreadsheets/26.1123/skills`
### Available skills
- find-skills: Discover agent skills. (file: r0/find-skills/SKILL.md)
- skill-creator: Create or update a skill. (file: r1/skill-creator/SKILL.md)
- work-pets:pets: Manage animated pets in ChatGPT Work mode. (file: r2/pets/SKILL.md)
- visualize: Render interactive widgets. (file: r3/visualize/1.0.0/skills/visualize/SKILL.md)
- spreadsheets: Edit workbooks in ChatGPT runtime. (file: r4/spreadsheets/SKILL.md)
</skills_instructions>
<permissions instructions>
Approval policy is currently never.
</permissions instructions>
<collaboration_mode># Collaboration Mode: Default

Your active mode changes only when new developer instructions with a different `<collaboration_mode>...</collaboration_mode>` change it; user requests or tool descriptions do not change mode by themselves.

## request_user_input availability

Use the `request_user_input` tool only when it is listed in the available tools for this turn.
</collaboration_mode>
<apps_instructions>
Apps prose.
</apps_instructions>";

    let distilled = distill_harness_developer_item(DetectedHarness::Codex, codex_tui_dev)
        .expect("compacted codex developer item");
    assert!(distilled.contains("- `r0` = `/Users/dev/.agents/skills`"));
    assert!(distilled.contains("- `r1` = `/Users/dev/.codex/skills/.system`"));
    assert!(distilled.contains("- find-skills (file: r0/find-skills/SKILL.md)"));
    assert!(distilled.contains("- skill-creator (file: r1/skill-creator/SKILL.md)"));
    assert!(!distilled.contains("r2"));
    assert!(!distilled.contains("r3"));
    assert!(!distilled.contains("r4"));
    assert!(!distilled.contains("work-pets"));
    assert!(!distilled.contains("visualize"));
    assert!(!distilled.contains("spreadsheets"));
    assert!(!distilled.contains("request_user_input availability"));
    assert!(!distilled.contains("`<collaboration_mode>...</collaboration_mode>`"));
    assert_eq!(distilled.matches("</collaboration_mode>").count(), 1);
    assert!(!distilled.contains("<apps_instructions>"));
}

#[test]
fn unclosed_code_fence_inside_instructions_preserves_agents_md() {
    let user_env = "\
# AGENTS.md instructions for /workspace/demo

<INSTRUCTIONS>
# Project Rules
Example snippet with an unclosed fence:
```rust
fn demo() {}
</INSTRUCTIONS>
<environment_context>
  <cwd>/workspace/demo</cwd>
</environment_context>";

    let extracted = extract_all_tag_blocks(user_env, "<INSTRUCTIONS>", "</INSTRUCTIONS>");
    assert_eq!(extracted.len(), 1);
    assert!(extracted[0].contains("# Project Rules"));
    assert!(CODEX_DISTILLED_PROMPT.contains("concise 1-sentence progress commentary"));
    assert!(CODEX_DISTILLED_PROMPT.contains("update_plan"));
}

#[test]
fn distilled_prompts_stay_persona_neutral_upgrade_legacy_seeds_and_compact_codex_app_context() {
    for prompt in [
        CODEX_DISTILLED_PROMPT,
        CLAUDE_CODE_DISTILLED_PROMPT,
        OPENCODE_DISTILLED_PROMPT,
        OMP_DISTILLED_PROMPT,
    ] {
        assert!(
            !prompt.contains("You are "),
            "distilled prompt must remain persona-neutral: {prompt}"
        );
    }

    // Already-running `lg cxa` / `lg cx` sessions seeded with the prior v0.3.6 `< 1,500B`
    // `CODEX_DISTILLED_PROMPT` upgrade cleanly without duplicating rules.
    let legacy_codex = LEGACY_DISTILLED_PROMPTS[0];
    assert_eq!(
        distill_harness_base_prompt(DetectedHarness::Codex, legacy_codex),
        CODEX_DISTILLED_PROMPT
    );
    let legacy_with_append = format!("{legacy_codex}\n\nAlways reply in Chinese.");
    assert_eq!(
        distill_harness_base_prompt(DetectedHarness::Codex, &legacy_with_append),
        format!("{CODEX_DISTILLED_PROMPT}\n\nAlways reply in Chinese.")
    );

    let raw_app_ctx = "\
<app-context>
# Codex desktop context
- You are running inside the Codex (desktop) app, which allows some additional features not available in the CLI alone:

### Images/Visuals/Files
- Verbose media instructions...

### Pull request diff links
When referencing code from a GitHub PR, you can link directly to its diff in the app using:
[label](codex://review?pr=PR_URL&path=FILE_PATH&line=LINE&side=right)

### Workspace Dependencies
- Call `load_workspace_dependencies`.

### Automations
- Search `automation_update`.
- Use the team approval workflow for scheduled jobs.

### Thread Coordination
- Use `wait_threads` and `::created-thread{threadId=\"...\"}`.

### Inline Code Comments
- Example: ::code-comment{title=\"[P2]\" body=\"...\" file=\"/path/foo.rs\" start=1 end=2 priority=2}

### Inline Artifact Follow-Ups
- `- :codex-followup[phrase]{prompt=\"...\"}`

### Git
- Branch prefix: `feat/team-`. Follow user request if different.

### Future Widget Directive
- Keep `::custom-widget{id=\"1\"}` intact.
</app-context>";
    let compacted = distill_harness_developer_item(DetectedHarness::Codex, raw_app_ctx)
        .expect("compacted codex desktop app-context");
    assert!(!compacted.contains("You are running inside the Codex"));
    assert!(compacted.contains("codex://review?pr=PR_URL"));
    assert!(compacted.contains("::code-comment"));
    assert!(compacted.contains(":codex-followup"));
    assert!(compacted.contains("::created-thread"));
    assert!(compacted.contains("wait_threads"));
    assert!(compacted.contains("automation_update"));
    assert!(compacted.contains("team approval workflow"));
    assert!(compacted.contains("load_workspace_dependencies"));
    assert!(compacted.contains("- Branch prefix: `feat/team-`"));
    assert!(compacted.contains("### Future Widget Directive"));
    assert!(compacted.contains("::custom-widget"));

    // Non-Codex `<app-context>` blocks remain untouched.
    let custom_app_ctx = "<app-context>\nCustom host environment = staging\n</app-context>";
    assert_eq!(
        distill_harness_developer_item(DetectedHarness::Codex, custom_app_ctx).as_deref(),
        Some(custom_app_ctx)
    );
}

#[test]
fn distills_claude_code_2_1_env_opencode_available_skills_and_omp_markdown_skills() {
    // 1. Claude Code 2.1.x+ `role: "system"` `# Environment` item (`~14 KB` in live captures)
    let cc_env_item = format!(
        "# Environment\n\
             You have been invoked in the following environment:\n\
              - Primary working directory: /workspace/app\n\
              - Platform: darwin\n\
             \n\
             You are powered by the model gemini-4-carbon-high.\n\
             \n\
             The following deferred tools are now available via ToolSearch. Their schemas are NOT loaded:\n\
             CronCreate\n\
             WebFetch\n\
             WebSearch\n\
             \n\
             Available agent types for the Agent tool:\n\
             - Explore: Read-only search agent for broad fan-out searches. {} (Tools: All tools except Edit, Write)\n\
             \n\
             When you launch multiple agents for independent work, send them in a single message with multiple tool uses so they run concurrently.\n\
             \n\
             The following skills are available for use with the Skill tool:\n\
             \n\
             - claude-api: Reference for the Claude API / Anthropic SDK. {}\n\
             TRIGGER — read FIRST, before you answer, run grep -rE over the project.\n\
             SKIP only when another provider is named.\n\
             - ask: Usage\n\
             - review: Usage\n\
             \n\
             Use the team workspace for all captures.\n\
             Today's date is 2026-12-01.",
        "Extra agent prose sentence. ".repeat(25),
        "Extra skill prose sentence. ".repeat(40)
    );
    let cc_compacted = distill_harness_developer_item(DetectedHarness::ClaudeCode, &cc_env_item)
        .expect("compacted Claude Code 2.1 environment block");
    assert!(cc_compacted.contains("Primary working directory: /workspace/app"));
    assert!(!cc_compacted.contains("You are powered by the model"));
    assert!(cc_compacted.contains("CronCreate, WebFetch, WebSearch"));
    assert!(cc_compacted.contains("- Explore:"));
    assert!(cc_compacted.contains("(Tools: All tools except Edit, Write)"));
    assert!(!cc_compacted.contains("Extra agent prose sentence"));
    assert!(cc_compacted.contains("- claude-api: Reference for the Claude API / Anthropic SDK."));
    assert!(!cc_compacted.contains("TRIGGER — read FIRST"));
    assert!(!cc_compacted.contains("Extra skill prose sentence"));
    assert!(cc_compacted.contains("- Slash/stub skills: ask, review"));
    assert!(cc_compacted.contains("Today's date is 2026-12-01."));
    assert!(cc_compacted.contains("Use the team workspace for all captures."));
    assert!(cc_compacted.len() < 1_000);

    // 2. OpenCode 1.19+ `<available_skills>` extraction without leaking raw XML into `Instructions from:`
    let oc_raw = format!(
        "You are opencode, an interactive CLI agent specializing in software engineering tasks.\n{}\n\
             <env>\n  Working directory: /workspace/app\n</env>\n\
             Instructions from: /workspace/app/AGENTS.md\n\
             Keep code modular.\n\
             Skills provide specialized instructions and workflows for specific tasks.\n\
             Use the skill tool to load a skill when a task matches its description.\n\
             <available_skills>\n\
               <skill>\n\
                 <name>dataviz</name>\n\
                 <description>{}</description>\n\
                 <location>/skills/dataviz/SKILL.md</location>\n\
               </skill>\n\
             </available_skills>",
        "OpenCode boilerplate mandate.\n".repeat(90),
        "Long dataviz skill essay ".repeat(80)
    );
    let oc_distilled = distill_harness_base_prompt(DetectedHarness::OpenCode, &oc_raw);
    assert!(oc_distilled.contains(OPENCODE_DISTILLED_PROMPT));
    assert!(
        oc_distilled.contains("Instructions from: /workspace/app/AGENTS.md\nKeep code modular.")
    );
    assert!(oc_distilled.contains("<available_skills>"));
    assert!(oc_distilled.contains("- dataviz: /skills/dataviz/SKILL.md"));
    assert!(!oc_distilled.contains("Long dataviz skill essay"));
    assert_eq!(oc_distilled.matches("<available_skills>").count(), 1);

    // 3. Oh My Pi 19.2+ Markdown-bullet `<skills>` block (`> 1,200 B`, no `<skill>` XML tags)
    let mut omp_bullets = String::new();
    for idx in 1..=15 {
        omp_bullets.push_str(&format!(
                "- skill-{idx}: Build feature {idx} cleanly. {} (file: /skills/plan ({idx})/SKILL.md)\n",
                "Detailed paragraph about skill triggers and edge cases. ".repeat(6)
            ));
    }
    assert!(omp_bullets.len() > 2_500);
    let omp_raw = format!(
        "You are omp's trusted coding assistant.\n{}\n<skills>\n{omp_bullets}</skills>",
        "OMP manual line.\n".repeat(120)
    );
    let omp_distilled = distill_harness_base_prompt(DetectedHarness::Omp, &omp_raw);
    assert!(omp_distilled.contains("<skills>"));
    assert!(omp_distilled.contains("- skill-1: Build feature 1 cleanly."));
    assert!(
        omp_distilled
            .contains("- skill-15: Build feature 15 cleanly. (file: /skills/plan (15)/SKILL.md)")
    );
    assert!(!omp_distilled.contains("Detailed paragraph about skill triggers"));
}

#[test]
fn pi_and_dsh_distillation_preserves_workspace_and_plan_instructions() {
    // Pi prompt distillation preserves `<project_context>`, `<addendum>`, and `<cwd>`.
    let pi_raw = format!(
        "You are an expert coding assistant operating inside pi, a coding agent harness.\n\
             <tools>\n{}\n</tools>\n\
             <rules>\n{}\n</rules>\n\
             <addendum>\nAlways run targeted tests before answering.\n</addendum>\n\
             <project_context>\n<project_instructions path=\"/repo/AGENTS.md\">\nUse snake_case.\n</project_instructions>\n</project_context>\n\
             <cwd>/repo</cwd>",
        "Verbose tool manual line.\n".repeat(40),
        "Verbose rule line.\n".repeat(40),
    );
    let pi_distilled = distill_harness_base_prompt(DetectedHarness::Pi, &pi_raw);
    assert!(pi_distilled.contains(PI_DISTILLED_PROMPT));
    assert!(
        pi_distilled
            .contains("<addendum>\nAlways run targeted tests before answering.\n</addendum>")
    );
    assert!(pi_distilled.contains("<project_instructions path=\"/repo/AGENTS.md\">"));
    assert!(pi_distilled.contains("Use snake_case."));
    assert!(pi_distilled.contains("<cwd>/repo</cwd>"));
    assert!(!pi_distilled.contains("Verbose tool manual line."));

    // DSH prompt distillation preserves `<system-reminder>` and active Plan Mode (`exit_plan_mode`).
    let dsh_raw = format!(
        "You are an interactive coding agent.\n{}\n\
             You are in plan mode. Stay in plan mode until the user approves your plan through exit_plan_mode.\n\
             Explore read-only and never modify workspace files.\n\
             <system-reminder>\nProject CLAUDE.md: prefer small workspace crates.\n</system-reminder>",
        "Boilerplate DSH section.\n".repeat(60),
    );
    let dsh_distilled = distill_harness_base_prompt(DetectedHarness::Dsh, &dsh_raw);
    assert!(dsh_distilled.contains(DSH_DISTILLED_PROMPT));
    assert!(dsh_distilled.contains("Explore read-only and never modify workspace files."));
    assert!(dsh_distilled.contains("Project CLAUDE.md: prefer small workspace crates."));
    assert!(!dsh_distilled.contains("Boilerplate DSH section."));

    let ptc = format!(
        "{dsh_raw}\n\n## Writing code for run_code\nDeclare the tool SDK.\ndeclare const tools: ToolSdk;"
    );
    assert_eq!(distill_harness_base_prompt(DetectedHarness::Dsh, &ptc), ptc);
}

#[test]
fn dsh_ptc_fenced_sdk_and_pi_nested_skills_compact_cleanly() {
    let repeated_out = "{\n      id: string;\n      scheduleKind: \"cron\" | \"once\";\n      nextRunAt: string | null;\n      enabled: boolean;\n    }";
    let dsh_ptc = format!(
        "You are an AI agent powered by DeepSeek Harness.\n\n\
             You are a coding agent powered by the claude-opus-5-5 model.\n\n\
             {}\n\
             ## Writing code for run_code\n\
             {}\n\
             ```ts\n\
             type JsonValue = null | boolean | number | string | JsonValue[] | {{ [key: string]: JsonValue }}\n\n\
             interface ToolArgsMap {{\n\
               /** Verbose bash documentation {}\n               */\n\
               bash: {{\n\
                 /** 5-10 word summary */\n\
                 description: string;\n\
                 command: string;\n\
               }} & Record<string, JsonValue>;\n\
               /** Script-body hooks: agent(opts), parallel(items, fn), phase(title), log(msg), args. */\n\
               workflow: {{\n\
                 script: string;\n\
               }} & Record<string, JsonValue>;\n\
             }}\n\n\
             interface ToolOutputMap {{\n\
               schedule_create: {repeated_out};\n\
               schedule_edit: {repeated_out};\n\
               schedule_view: {repeated_out};\n\
             }}\n\n\
             type ToolName = keyof ToolOutputMap\n\
             declare const tools: {{ [K in ToolName]: (args: ToolArgsMap[K]) => Promise<ToolOutputMap[K]>; }}\n\
             ```\n\n\
             <system-reminder>\nKeep commits atomic.\n</system-reminder>",
        "Verbose DSH operational paragraph.\n".repeat(90),
        "More PTC prose.\n".repeat(40),
        "extra field prose ".repeat(60),
    );
    let distilled = distill_harness_base_prompt(DetectedHarness::Dsh, &dsh_ptc);
    assert!(distilled.starts_with(DSH_PTC_DISTILLED_PROMPT));
    assert!(distilled.contains("Script-body hooks:"));
    assert!(!distilled.contains("Record<string, JsonValue>"));
    assert!(!distilled.contains("Verbose DSH operational paragraph."));
    assert!(distilled.contains("type _T0 = {"));
    assert!(distilled.contains("schedule_create: _T0;"));
    assert!(distilled.contains("declare const tools:"));
    assert!(distilled.contains("<system-reminder>\nKeep commits atomic.\n</system-reminder>"));
    assert!(distilled.len() * 2 < dsh_ptc.len());

    // Anthropic multi-block system array starting with DSH identity banner also distills SDK.
    let anth = distill_anthropic_system_prompt(
        DetectedHarness::Dsh,
        &[
            "You are an AI agent powered by DeepSeek Harness.".to_owned(),
            dsh_ptc.clone(),
        ],
    )
    .expect("distilled anthropic dsh prompt");
    assert!(anth.starts_with(DSH_PTC_DISTILLED_PROMPT));

    // Pi `<skills>` wrapping `<available_skills>` emits skills once, factors `r0`, and compacts `<docs>`.
    let pi_raw = format!(
        "You are a coding assistant running inside pi, a coding agent harness. Help users inspect files, run commands, and modify code.\n{}\n\
             <docs>\nPi documentation:\n- Main documentation: /Users/dev/.pi/agent/node_modules/@earendil-works/pi-coding-agent/README.md\n{}\n</docs>\n\
             <skills>\nThe following skills provide specialized instructions:\n<available_skills>\n\
               <skill><name>agents</name><description>Long desc</description><location>/Users/dev/.agents/skills/agents/SKILL.md</location></skill>\n\
               <skill><name>music</name><description>Long desc</description><location>/Users/dev/.agents/skills/music/SKILL.md</location></skill>\n\
               <skill><name>dubbing</name><description>Long desc</description><location>/Users/dev/.agents/skills/dubbing/SKILL.md</location></skill>\n\
             </available_skills>\n</skills>",
        "Pi guideline line.\n".repeat(100),
        "- Extra doc bullet.\n".repeat(25),
    );
    let pi_out = distill_harness_base_prompt(DetectedHarness::Pi, &pi_raw);
    assert_eq!(pi_out.matches("- agents:").count(), 1);
    assert!(!pi_out.contains("<available_skills>"));
    assert!(pi_out.contains("- `r0` = `/Users/dev/.agents/skills`"));
    assert!(pi_out.contains("- agents: r0/agents/SKILL.md"));
    assert!(pi_out.contains("<docs>\nPi docs"));

    // Generic Python `run_code({ code, description })` without DSH/PTC evidence is NOT
    // misclassified as DeepSeek Harness (unknown harnesses keep their prompts).
    let generic_py_run_code = vec![CanonicalToolSpec {
            name: "run_code".to_owned(),
            description: Some("Execute a Python snippet inside an isolated sandbox.".to_owned()),
            kind: CanonicalToolKind::Function {
                parameters_json: r#"{"type":"object","properties":{"code":{"type":"string"},"description":{"type":"string"}},"required":["code","description"]}"#.to_owned(),
            },
        }];
    assert_eq!(detect_harness_by_tools(&generic_py_run_code), None);
}

#[test]
fn claude_desktop_6x_sdk_banner_and_code_tab_prompt_distill_cleanly() {
    let sdk_banner =
        "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK."
            .to_owned();
    let claude_code_base = format!(
        "You are an agent working with the user toward their goals.\n\n# Harness\n{}\n\n\
         # Memory\nYou have a persistent file-based memory at `/Users/dev/.claude/projects/-Users-dev-app/memory/`. This directory already exists — write to it directly with the Write tool.\n\n\
         Instructions from: /Users/dev/app/CLAUDE.md\nNote: persistent file-based memory at `/ignored/from/user/doc/`.",
        "- Built-in harness guideline line.\n".repeat(80),
    );
    let code_tab_segment = format!(
        "You are running inside the Claude desktop app (Code tab).\n\n\
         When referencing files in your responses, format them as markdown links so the user can click to open them. Examples: [foo.ts](src/utils/foo.ts).\n\n\
         ## Starting other sessions\n\n\
         Work that should not happen here goes to its own session — `mcp__ccd_session__start_session`, or `mcp__ccd_session__hand_off_to_session` for long continuations. {}\n\n\
         Follow-up paragraph on `hand_off_to_session` context transfer.\n\n\
         # Task list and wrap-up (this app)\n\
         The user follows your progress on a task list the app shows under your latest message. `mcp__ccd_turn__update_plan` is that list and `mcp__ccd_turn__wrap_up` ends tasks. {}\n\n\
         ### Wrap-up\n\nCall `mcp__ccd_turn__wrap_up` instead of TaskCreate/TaskUpdate.\n\n\
         Custom desktop directive: keep diffs under 200 lines.\n\n\
         <preview_tools>\nUse preview_* tools for verifying dev servers.\n\nKeep ports ephemeral.\n</preview_tools>",
        "Long session-splitting essay sentence. ".repeat(120),
        "Long task-list and wrap-up guidance sentence. ".repeat(80),
    );

    let raw_len = sdk_banner.len() + claude_code_base.len() + code_tab_segment.len();
    for segments in [
        vec![
            sdk_banner.clone(),
            claude_code_base.clone(),
            code_tab_segment.clone(),
        ],
        vec![
            sdk_banner,
            format!("{claude_code_base}\n\n{code_tab_segment}"),
        ],
    ] {
        let distilled = distill_anthropic_system_prompt(DetectedHarness::ClaudeCode, &segments)
            .expect("distill");
        assert!(distilled.starts_with(CLAUDE_CODE_DISTILLED_PROMPT));
        assert!(distilled.len() * 5 < raw_len);
        for forbidden in [
            "running within the Claude Agent SDK",
            "Built-in harness guideline line.",
            "Long session-splitting essay sentence.",
            "Follow-up paragraph on `hand_off_to_session`",
            "Long task-list and wrap-up guidance sentence.",
            "### Wrap-up",
            "mcp__ccd_view__show_pane",
            "Persistent project memory directory: `/ignored/from/user/doc/`.",
        ] {
            assert!(!distilled.contains(forbidden), "unexpected `{forbidden}`");
        }
        for expected in [
            "Persistent project memory directory: `/Users/dev/.claude/projects/-Users-dev-app/memory/`.",
            "Claude Desktop (Code tab) contract:",
            "mcp__ccd_session__start_session",
            "mcp__ccd_turn__update_plan",
            "Custom desktop directive: keep diffs under 200 lines.",
            "<preview_tools>\nUse preview_* tools for verifying dev servers.\n\nKeep ports ephemeral.\n</preview_tools>",
            "Instructions from: /Users/dev/app/CLAUDE.md",
        ] {
            assert!(distilled.contains(expected), "missing `{expected}`");
        }
        assert_eq!(
            distill_anthropic_system_prompt(
                DetectedHarness::ClaudeCode,
                std::slice::from_ref(&distilled)
            )
            .as_deref(),
            Some(distilled.as_str())
        );
    }
}
