use super::*;

/// Distills a single raw `system` / `instructions` string for a positively identified `harness`,
/// preserving embedded workspace metadata (`<env>`, `<project-context>`, `Instructions from:`,
/// `gitStatus:`, compacted `<skills>`) and short custom role overrides.
#[must_use]
pub fn distill_harness_base_prompt(harness: DetectedHarness, raw_system: &str) -> String {
    let cleaned = strip_billing_noise(raw_system);
    let trimmed = cleaned.trim();
    if trimmed.starts_with(DSH_PTC_DISTILLED_PROMPT) {
        return trimmed.to_owned();
    }
    // DSH PTC provides the callable TypeScript SDK in the primary prompt: replace verbose prose
    // with `DSH_PTC_DISTILLED_PROMPT` while losslessly compacting `ToolArgsMap` / `ToolOutputMap`.
    if harness == DetectedHarness::Dsh
        && trimmed.contains("Writing code for run_code")
        && trimmed.contains("declare const tools")
    {
        return distill_dsh_ptc_prompt(trimmed);
    }
    let Some(base_prompt) = distilled_harness_system_prompt(harness) else {
        return trimmed.to_owned();
    };
    if trimmed.is_empty() {
        return base_prompt.to_owned();
    }
    // Idempotence: already distilled on an earlier pass.
    if trimmed.starts_with(base_prompt) {
        return trimmed.to_owned();
    }

    let normalized_short = strip_legacy_distilled_prefix(trimmed);
    if normalized_short.len() == trimmed.len() && trimmed.len() >= BUILTIN_BASE_PROMPT_MIN_BYTES {
        let mut sections = vec![base_prompt.to_owned()];
        append_extracted_structured_sections(&mut sections, normalized_short);
        return sections.join("\n\n");
    }

    let compacted_custom = compact_auxiliary_developer_tags(normalized_short);
    let custom_trimmed = compacted_custom.trim();
    if custom_trimmed.is_empty() || is_exact_identity_banner(custom_trimmed) {
        base_prompt.to_owned()
    } else {
        format!("{base_prompt}\n\n{custom_trimmed}")
    }
}

/// Distills an ordered list of Anthropic `system` blocks for a positively identified `harness`,
/// replacing the built-in CLI system prompt while retaining `<env>`, `Instructions from:`,
/// `gitStatus:`, and user `--append-system-prompt` segments.
#[must_use]
pub fn distill_anthropic_system_prompt(
    harness: DetectedHarness,
    raw_segments: &[String],
) -> Option<String> {
    if raw_segments.is_empty() {
        return None;
    }
    let Some(base_prompt) = distilled_harness_system_prompt(harness) else {
        let joined = raw_segments
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        return (!joined.is_empty()).then_some(joined);
    };

    let meaningful: Vec<&str> = raw_segments
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    let mut remaining = meaningful.as_slice();
    while let Some((&head, rest)) = remaining.split_first() {
        if is_exact_identity_banner(head) {
            remaining = rest;
        } else {
            break;
        }
    }

    let Some((&first, tail)) = remaining.split_first() else {
        return Some(base_prompt.to_owned());
    };

    let mut out_parts = vec![distill_harness_base_prompt(harness, first)];
    let primary_has_env = out_parts
        .first()
        .is_some_and(|p| p.contains("<env>") && p.contains("</env>"));

    for &seg in tail {
        let cleaned_seg = clean_trailing_system_segment(seg, primary_has_env);
        let seg_trimmed = cleaned_seg.trim();
        if !seg_trimmed.is_empty() {
            out_parts.push(seg_trimmed.to_owned());
        }
    }

    Some(out_parts.join("\n\n"))
}

/// Result of distilling one protocol developer slot's text.
enum SlotDistillation {
    /// The slot does not apply to this text (not a wrapped developer block); keep it verbatim.
    Keep,
    /// Forward this text instead.
    Replace(String),
    /// Forward nothing for this part.
    Drop,
}

/// Marks the base prompt as consumed by a slot lying before the rendered range.
fn note_slot_outside_range(kind: &ProtocolDeveloperSlotKind, consumed_base_slot: &mut bool) {
    match kind {
        ProtocolDeveloperSlotKind::PrimaryBase
        | ProtocolDeveloperSlotKind::AnthropicSystem { .. } => {
            *consumed_base_slot = true;
        }
        ProtocolDeveloperSlotKind::DeveloperItem {
            allow_standalone_base,
        } => {
            if *allow_standalone_base {
                *consumed_base_slot = true;
            }
        }
    }
}

/// Distills the text of one protocol developer slot; the single source of truth shared by
/// [`apply_developer_slots_to_slice`] and [`explain_developer_slot_rewrites`].
fn distill_slot_text(
    harness: DetectedHarness,
    kind: &ProtocolDeveloperSlotKind,
    text: &str,
    consumed_base_slot: &mut bool,
) -> SlotDistillation {
    let wrapped_or_drop = |body: &str| {
        wrap_developer_instructions_block(body)
            .map_or(SlotDistillation::Drop, SlotDistillation::Replace)
    };
    match kind {
        ProtocolDeveloperSlotKind::PrimaryBase => {
            *consumed_base_slot = true;
            let Some(inner) = unwrap_developer_instructions(text) else {
                return SlotDistillation::Keep;
            };
            wrapped_or_drop(&distill_harness_base_prompt(harness, inner))
        }
        ProtocolDeveloperSlotKind::AnthropicSystem {
            segments,
            json_schema_directive,
        } => {
            *consumed_base_slot = true;
            let mut distilled_parts = Vec::new();
            if let Some(distilled) = distill_anthropic_system_prompt(harness, segments) {
                distilled_parts.push(distilled);
            }
            if let Some(directive) = json_schema_directive {
                distilled_parts.push(directive.clone());
            }
            wrapped_or_drop(&distilled_parts.join("\n\n"))
        }
        ProtocolDeveloperSlotKind::DeveloperItem {
            allow_standalone_base,
        } => {
            let Some(inner) = unwrap_developer_instructions(text) else {
                return SlotDistillation::Keep;
            };
            if !*consumed_base_slot
                && *allow_standalone_base
                && looks_like_standalone_base_prompt(inner)
            {
                *consumed_base_slot = true;
                wrapped_or_drop(&distill_harness_base_prompt(harness, inner))
            } else {
                distill_harness_developer_item(harness, inner)
                    .map_or(SlotDistillation::Drop, |item| wrapped_or_drop(&item))
            }
        }
    }
}

/// Applies outbound prompt distillation strictly to protocol-originated developer/system slots in
/// `slice` (representing `messages[range_start..]`).
///
/// Conversational `user` and `assistant` parts are never listed in `slots`, so literal
/// `<developer_instructions>` text emitted by the assistant or user is preserved verbatim.
pub fn apply_developer_slots_to_slice(
    harness: DetectedHarness,
    slots: &[ProtocolDeveloperSlot],
    range_start: usize,
    slice: &mut Vec<CanonicalMessage>,
) {
    if distilled_harness_system_prompt(harness).is_none() || slots.is_empty() || slice.is_empty() {
        return;
    }

    let mut consumed_base_slot = false;
    let mut dropped_coords: BTreeSet<(usize, usize)> = BTreeSet::new();
    let mut touched_msgs: BTreeSet<usize> = BTreeSet::new();

    for slot in slots {
        let Some(rel_msg_idx) = slot.msg_index.checked_sub(range_start) else {
            note_slot_outside_range(&slot.kind, &mut consumed_base_slot);
            continue;
        };
        let Some(msg) = slice.get_mut(rel_msg_idx) else {
            continue;
        };
        let Some(CanonicalPart::Text(text)) = msg.parts.get_mut(slot.part_index) else {
            continue;
        };
        match distill_slot_text(harness, &slot.kind, text, &mut consumed_base_slot) {
            SlotDistillation::Keep => {}
            SlotDistillation::Replace(next) => *text = next,
            SlotDistillation::Drop => {
                dropped_coords.insert((rel_msg_idx, slot.part_index));
                touched_msgs.insert(rel_msg_idx);
            }
        }
    }

    if !dropped_coords.is_empty() {
        for &rel_msg_idx in &touched_msgs {
            if let Some(msg) = slice.get_mut(rel_msg_idx) {
                let mut part_idx = 0usize;
                msg.parts.retain(|_| {
                    let keep = !dropped_coords.contains(&(rel_msg_idx, part_idx));
                    part_idx = part_idx.saturating_add(1);
                    keep
                });
            }
        }
        let mut msg_idx = 0usize;
        slice.retain(|msg| {
            let drop_empty = touched_msgs.contains(&msg_idx) && msg.parts.is_empty();
            msg_idx = msg_idx.saturating_add(1);
            !drop_empty
        });
    }
}

/// One protocol developer slot whose forwarded text differs from what the harness sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeveloperSlotRewrite<'a> {
    pub msg_index: usize,
    pub part_index: usize,
    pub slot: &'static str,
    /// The harness's text as held in `messages`.
    pub original: &'a str,
    /// The forwarded text; `None` when the part was dropped.
    pub rewritten: Option<String>,
}

/// Stable wire label of a developer slot kind.
#[must_use]
pub const fn developer_slot_label(kind: &ProtocolDeveloperSlotKind) -> &'static str {
    match kind {
        ProtocolDeveloperSlotKind::PrimaryBase => "primary_base",
        ProtocolDeveloperSlotKind::AnthropicSystem { .. } => "anthropic_system",
        ProtocolDeveloperSlotKind::DeveloperItem { .. } => "developer_item",
    }
}

/// Lists, for the whole of `messages`, every developer slot that outbound distillation rewrites
/// or drops, using the exact per-slot logic of [`apply_developer_slots_to_slice`] (rendering from
/// any `range_start` distills each slot identically, so this also describes earlier turns).
#[must_use]
pub fn explain_developer_slot_rewrites<'a>(
    harness: DetectedHarness,
    slots: &[ProtocolDeveloperSlot],
    messages: &'a [CanonicalMessage],
) -> Vec<DeveloperSlotRewrite<'a>> {
    if distilled_harness_system_prompt(harness).is_none() {
        return Vec::new();
    }
    let mut consumed_base_slot = false;
    let mut out = Vec::new();
    for slot in slots {
        let Some(CanonicalPart::Text(text)) = messages
            .get(slot.msg_index)
            .and_then(|msg| msg.parts.get(slot.part_index))
        else {
            continue;
        };
        let rewritten = match distill_slot_text(harness, &slot.kind, text, &mut consumed_base_slot)
        {
            SlotDistillation::Keep => continue,
            SlotDistillation::Replace(next) if next == *text => continue,
            SlotDistillation::Replace(next) => Some(next),
            SlotDistillation::Drop => None,
        };
        out.push(DeveloperSlotRewrite {
            msg_index: slot.msg_index,
            part_index: slot.part_index,
            slot: developer_slot_label(&slot.kind),
            original: text,
            rewritten,
        });
    }
    out
}

/// Distills a single `role: "developer" | "system"` message item (outside the primary
/// `instructions` / `system` base slot) for `harness`, returning `None` when the item contains
/// only redundant harness-internal tool boilerplate.
#[must_use]
pub fn distill_harness_developer_item(harness: DetectedHarness, raw_inner: &str) -> Option<String> {
    let trimmed = raw_inner.trim();
    if trimmed.is_empty() {
        return None;
    }

    if harness == DetectedHarness::Omp && is_omp_internal_prelude_item(trimmed) {
        return None;
    }

    let mut processed = compact_auxiliary_developer_tags(trimmed);
    if harness == DetectedHarness::ClaudeCode {
        if let Some(compacted_code_tab) = compact_claude_desktop_code_tab_segment(&processed) {
            processed = compacted_code_tab;
        }
        processed = compact_claude_environment_block(&processed);
    }
    if harness == DetectedHarness::Omp && processed.contains("</project-context>") {
        processed = transform_tag_blocks(&processed, "<critical>", "</critical>", |_| None);
    }

    let final_trimmed = processed.trim();
    if final_trimmed.is_empty() {
        None
    } else {
        Some(final_trimmed.to_owned())
    }
}

fn unwrap_developer_instructions(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let inner = trimmed
        .strip_prefix("<developer_instructions>")?
        .strip_suffix("</developer_instructions>")?;
    Some(inner.trim())
}

pub(crate) fn is_claude_persona_banner(normalized: &str) -> bool {
    normalized.eq_ignore_ascii_case("You are Claude Code, Anthropic's official CLI for Claude")
        || normalized.eq_ignore_ascii_case(
            "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK",
        )
        || normalized.eq_ignore_ascii_case("You are a Claude agent, built on Anthropic's Claude Agent SDK")
        || normalized.eq_ignore_ascii_case("The assistant is Claude, created by Anthropic")
        || normalized.eq_ignore_ascii_case("You are Claude, created by Anthropic")
}

fn is_exact_identity_banner(text: &str) -> bool {
    let normalized = text.trim().trim_end_matches('.');
    normalized.eq_ignore_ascii_case("You are Claude Code")
        || is_claude_persona_banner(normalized)
        || normalized.eq_ignore_ascii_case("You are an agent working with the user toward their goals, using your own judgment along the way")
        || normalized.eq_ignore_ascii_case("You are a coding agent assisting the user via their CLI harness")
        || normalized.eq_ignore_ascii_case(
            "You are OpenCode, an interactive CLI tool that helps users with software engineering tasks",
        )
        || normalized.eq_ignore_ascii_case(
            "You are opencode, an interactive CLI agent specializing in software engineering tasks",
        )
        || normalized.eq_ignore_ascii_case("You are omp's trusted coding assistant")
        || normalized.eq_ignore_ascii_case(
            "You are a coding assistant running inside pi, a coding agent harness. Help users inspect files, run commands, and modify code",
        )
        || normalized.eq_ignore_ascii_case("You are an AI agent powered by DeepSeek Harness")
        || (normalized.starts_with("You are a coding agent powered by the ")
            && normalized.ends_with(" model"))
        || normalized.eq_ignore_ascii_case(
            "You are a coding agent running in the Codex CLI, a terminal-based coding assistant. Be precise, safe, and helpful",
        )
}

fn strip_legacy_distilled_prefix(trimmed: &str) -> &str {
    for &legacy in LEGACY_DISTILLED_PROMPTS {
        if let Some(rest) = trimmed.strip_prefix(legacy) {
            return rest.trim();
        }
    }
    trimmed
}

fn looks_like_standalone_base_prompt(inner: &str) -> bool {
    let inner_trimmed = inner.trim();
    if is_exact_identity_banner(inner_trimmed)
        || inner_trimmed.starts_with("You are omp's trusted coding assistant")
        || inner_trimmed.starts_with("You are opencode, an interactive CLI")
        || inner_trimmed.starts_with("You are OpenCode, an interactive CLI")
        || LEGACY_DISTILLED_PROMPTS
            .iter()
            .any(|legacy| inner_trimmed.starts_with(legacy))
        || [
            CODEX_DISTILLED_PROMPT,
            CLAUDE_CODE_DISTILLED_PROMPT,
            OPENCODE_DISTILLED_PROMPT,
            OMP_DISTILLED_PROMPT,
            PI_DISTILLED_PROMPT,
            DSH_DISTILLED_PROMPT,
            DSH_PTC_DISTILLED_PROMPT,
        ]
        .into_iter()
        .any(|distilled| inner_trimmed.starts_with(distilled))
    {
        return true;
    }
    if inner.len() < BUILTIN_BASE_PROMPT_MIN_BYTES {
        return false;
    }
    // Do not mistake Codex/Claude's structured `<app-context>` / `# Environment` /
    // `<skills_instructions>` / `<permissions instructions>` / `<project-context>` developer item
    // for a primary `instructions` slot when `instructions` was omitted.
    !inner_trimmed.starts_with("<app-context>")
        && !inner_trimmed.starts_with("You are running inside the Claude desktop app (Code tab).")
        && !inner_trimmed.starts_with("# Task list and wrap-up (this app)")
        && !inner_trimmed.starts_with("# Environment\n")
        && !inner_trimmed.starts_with("# Environment\r\n")
        && !inner_trimmed.starts_with("<skills_instructions>")
        && !inner_trimmed.starts_with("<available_skills>")
        && !inner_trimmed.starts_with("<permissions instructions>")
        && !inner_trimmed.starts_with("<collaboration_mode>")
        && !inner_trimmed.starts_with("<project-context>")
        && !inner_trimmed.starts_with("<project_context>")
        && !inner_trimmed.starts_with("<project_instructions")
        && !inner_trimmed.starts_with("<addendum>")
        && !inner_trimmed.starts_with("<cwd>")
        && !inner_trimmed.starts_with("<system-reminder>")
        && !inner_trimmed.starts_with("<INSTRUCTIONS>")
        && !inner_trimmed.starts_with("<env>")
        && !inner_trimmed.starts_with("<environment_context>")
}

fn is_omp_internal_prelude_item(trimmed: &str) -> bool {
    if trimmed.contains("<project-context>")
        || trimmed.contains("<repo-rules>")
        || trimmed.contains("<user-rules>")
        || trimmed.contains("<INSTRUCTIONS>")
        || trimmed.contains("<env>")
        || trimmed.contains("<environment_context>")
    {
        return false;
    }
    trimmed.contains("help://eval/")
        || trimmed.contains("eval `commit` namespace")
        || (trimmed.starts_with("# Browser user sessions") && trimmed.contains("Tern block"))
}

fn append_extracted_structured_sections(sections: &mut Vec<String>, raw: &str) {
    let mut outside_containers = transform_tag_blocks(
        raw,
        "<claude_background_info>",
        "</claude_background_info>",
        |_| None,
    );

    for (open_tag, close_tag) in [
        ("<env>", "</env>"),
        ("<environment_context>", "</environment_context>"),
        ("<project-context>", "</project-context>"),
        ("<project_context>", "</project_context>"),
        ("<addendum>", "</addendum>"),
        ("<cwd>", "</cwd>"),
        ("<system-reminder>", "</system-reminder>"),
        ("<INSTRUCTIONS>", "</INSTRUCTIONS>"),
        ("<permissions instructions>", "</permissions instructions>"),
        ("<preview_tools>", "</preview_tools>"),
    ] {
        for block in extract_all_tag_blocks(raw, open_tag, close_tag) {
            let trimmed_block = block.trim();
            if open_tag == "<system-reminder>" && trimmed_block.contains("<available_skills>") {
                sections.push(compact_system_reminder_skills_block(trimmed_block));
            } else {
                sections.push(trimmed_block.to_owned());
            }
        }
        outside_containers =
            transform_tag_blocks(&outside_containers, open_tag, close_tag, |_| None);
    }

    if !raw.contains("<project_context>") {
        for block in extract_all_tag_blocks(
            &outside_containers,
            "<project_instructions",
            "</project_instructions>",
        ) {
            sections.push(block.trim().to_owned());
        }
        outside_containers = transform_tag_blocks(
            &outside_containers,
            "<project_instructions",
            "</project_instructions>",
            |_| None,
        );
    }

    for app_inner in extract_all_tag_inners(raw, "<app-context>", "</app-context>") {
        if let Some(compacted) = compact_codex_app_context(app_inner) {
            sections.push(transform_tag_blocks(
                &compacted,
                "<skills_instructions>",
                "</skills_instructions>",
                compact_codex_skills_instructions,
            ));
        }
    }
    outside_containers = transform_tag_blocks(
        &outside_containers,
        "<app-context>",
        "</app-context>",
        |_| None,
    );

    for collab_inner in extract_all_tag_inners(raw, "<collaboration_mode>", "</collaboration_mode>")
    {
        sections.push(compact_collaboration_mode(collab_inner));
    }
    outside_containers = transform_tag_blocks(
        &outside_containers,
        "<collaboration_mode>",
        "</collaboration_mode>",
        |_| None,
    );

    if !raw.contains("<project-context>") {
        for (open_tag, close_tag) in [
            ("<repo-rules>", "</repo-rules>"),
            ("<user-rules>", "</user-rules>"),
        ] {
            for block in extract_all_tag_blocks(raw, open_tag, close_tag) {
                sections.push(block.trim().to_owned());
            }
            outside_containers =
                transform_tag_blocks(&outside_containers, open_tag, close_tag, |_| None);
        }
    }

    for skills_inner in extract_all_tag_inners(
        &outside_containers,
        "<skills_instructions>",
        "</skills_instructions>",
    ) {
        if let Some(compacted) = compact_codex_skills_instructions(skills_inner) {
            sections.push(compacted);
        }
    }
    outside_containers = transform_tag_blocks(
        &outside_containers,
        "<skills_instructions>",
        "</skills_instructions>",
        |_| None,
    );
    for docs_inner in extract_all_tag_inners(&outside_containers, "<docs>", "</docs>") {
        if let Some(compacted_docs) = compact_pi_docs_block(docs_inner) {
            sections.push(compacted_docs);
        }
    }
    outside_containers = transform_tag_blocks(&outside_containers, "<docs>", "</docs>", |_| None);

    for xml_skills_inner in extract_all_tag_inners(&outside_containers, "<skills>", "</skills>") {
        if let Some(compacted) = compact_xml_skills_block_with_tag(xml_skills_inner, "skills") {
            sections.push(compacted);
        }
    }
    outside_containers =
        transform_tag_blocks(&outside_containers, "<skills>", "</skills>", |_| None);

    for avail_skills_inner in extract_all_tag_inners(
        &outside_containers,
        "<available_skills>",
        "</available_skills>",
    ) {
        if let Some(compacted) =
            compact_xml_skills_block_with_tag(avail_skills_inner, "available_skills")
        {
            sections.push(compacted);
        }
    }
    outside_containers = transform_tag_blocks(
        &outside_containers,
        "<available_skills>",
        "</available_skills>",
        |_| None,
    );

    for &(open_tag, close_tag) in RUNTIME_CONTEXT_SIGNAL_TAGS {
        for block in extract_all_tag_blocks(&outside_containers, open_tag, close_tag) {
            let trimmed_block = block.trim();
            if !trimmed_block.is_empty() {
                sections.push(trimmed_block.to_owned());
            }
        }
        outside_containers =
            transform_tag_blocks(&outside_containers, open_tag, close_tag, |_| None);
    }

    let builtin_end = [
        outside_containers.find("\nInstructions from:"),
        outside_containers.find("\ngitStatus:"),
        outside_containers.find(
            "\nYou are in plan mode. Stay in plan mode until the user approves your plan through exit_plan_mode",
        ),
    ]
    .into_iter()
    .flatten()
    .min()
    .unwrap_or(outside_containers.len());
    let builtin_prose = outside_containers
        .get(..builtin_end)
        .unwrap_or(&outside_containers);

    if let Some(memory_dir) = extract_claude_memory_dir(builtin_prose) {
        sections.push(memory_dir);
    }
    let code_tab_start = if outside_containers
        .starts_with("You are running inside the Claude desktop app (Code tab).\n")
    {
        Some(0)
    } else {
        outside_containers
            .find("\nYou are running inside the Claude desktop app (Code tab).\n")
            .and_then(|i| i.checked_add(1))
    };
    if let Some(code_tab_idx) = code_tab_start
        && let Some(raw_tail) = outside_containers.get(code_tab_idx..)
    {
        let end_idx = [
            raw_tail.find("\nInstructions from:"),
            raw_tail.find("\ngitStatus:"),
            raw_tail.find(
                "\nYou are in plan mode. Stay in plan mode until the user approves your plan through exit_plan_mode",
            ),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(raw_tail.len());
        if let Some(bounded_tail) = raw_tail.get(..end_idx)
            && let Some(compacted) = compact_claude_desktop_code_tab_segment(bounded_tail)
        {
            sections.push(compacted);
        }
    }
    if let Some(inst_from) = extract_instructions_from_tail(raw) {
        sections.push(inst_from);
    }
    if let Some(plan_idx) = outside_containers
        .find("You are in plan mode. Stay in plan mode until the user approves your plan through exit_plan_mode")
        && let Some(tail) = outside_containers.get(plan_idx..)
    {
        let trimmed_plan = tail.trim();
        if !trimmed_plan.is_empty() {
            sections.push(trimmed_plan.to_owned());
        }
    }
    if let Some(git_status) = extract_bounded_git_status(raw) {
        sections.push(git_status);
    }
}

/// Fast pre-check for `<system-reminder>` blocks carrying an `<available_skills>` catalog inside
/// conversational `user` messages (used by DeepSeek Harness).
#[must_use]
pub fn slice_has_system_reminder_skills(slice: &[CanonicalMessage]) -> bool {
    slice.iter().any(|msg| {
        msg.role == crate::canonical::CanonicalRole::User
            && msg.parts.iter().any(|part| {
                matches!(part, CanonicalPart::Text(t)
                    if t.contains("<system-reminder>") && t.contains("<available_skills>"))
            })
    })
}

/// Compacts `<available_skills>` catalogs embedded inside `<system-reminder>` user parts on an
/// outbound copy of `slice`, leaving stored/hashed `CanonicalMessage` history untouched.
pub fn compact_system_reminder_skills_in_slice(slice: &mut [CanonicalMessage]) {
    for msg in slice {
        if msg.role != crate::canonical::CanonicalRole::User {
            continue;
        }
        for part in &mut msg.parts {
            if let CanonicalPart::Text(text) = part
                && text.contains("<system-reminder>")
                && text.contains("<available_skills>")
            {
                *text = transform_tag_blocks(
                    text,
                    "<system-reminder>",
                    "</system-reminder>",
                    |inner| {
                        let full_block = format!("<system-reminder>{inner}</system-reminder>");
                        Some(compact_system_reminder_skills_block(&full_block))
                    },
                );
            }
        }
    }
}

fn distill_dsh_ptc_prompt(trimmed: &str) -> String {
    let Some((fence_start, fence_end, ts_inner)) = extract_dsh_ptc_ts_fence(trimmed) else {
        return trimmed.to_owned();
    };
    let compacted_ts = compact_dsh_ptc_ts_sdk(ts_inner);
    let mut sections = vec![
        DSH_PTC_DISTILLED_PROMPT.to_owned(),
        format!("```ts\n{compacted_ts}\n```"),
    ];
    let outside_sdk = format!(
        "{}\n{}",
        trimmed.get(..fence_start).unwrap_or_default(),
        trimmed.get(fence_end..).unwrap_or_default()
    );
    append_extracted_structured_sections(&mut sections, &outside_sdk);
    sections.join("\n\n")
}
