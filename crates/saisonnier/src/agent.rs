use crate::{
    config::{CommandSpec, EffectiveConfig},
    store::RunReceipt,
};
use cli_core::config::PathExpandContext;
use serde_json::Value;
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub fn is_safe_session_id(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn profile_redirects_stdout_to_session(config: &EffectiveConfig, profile_name: &str) -> bool {
    let Some(CommandSpec::Shell(script)) = config
        .profiles
        .get(profile_name)
        .and_then(|p| p.run.as_ref())
    else {
        return false;
    };
    script.contains('>')
        && (script.contains("SAISONNIER_SESSION_PATH") || script.contains("{session_path}"))
}

pub fn resolve_session_jsonl_path(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
) -> Option<PathBuf> {
    if receipt.session_path.is_file() {
        return Some(receipt.session_path.clone());
    }
    let expand_ctx = PathExpandContext::from_env().ok()?;
    resolve_session_jsonl_path_with_context(config, receipt, &expand_ctx)
}

pub fn resolve_session_jsonl_path_with_context(
    config: &EffectiveConfig,
    receipt: &RunReceipt,
    expand_ctx: &PathExpandContext,
) -> Option<PathBuf> {
    if receipt.session_path.is_file() {
        return Some(receipt.session_path.clone());
    }
    let pattern = config
        .profiles
        .get(&receipt.profile)
        .and_then(|p| p.session_file.as_deref())?;
    resolve_session_pattern(pattern, receipt, expand_ctx)
}

pub fn resolve_session_pattern(
    pattern: &str,
    receipt: &RunReceipt,
    expand_ctx: &PathExpandContext,
) -> Option<PathBuf> {
    let trimmed_pattern = pattern.trim();
    if trimmed_pattern.is_empty() {
        return None;
    }

    if trimmed_pattern.contains("{session_id}") && !is_safe_session_id(&receipt.session_id) {
        return None;
    }

    let substituted = trimmed_pattern
        .replace("{session_path}", &receipt.session_path.to_string_lossy())
        .replace("{session_id}", receipt.session_id.trim())
        .replace("{run_id}", receipt.run_id.trim());
    let expanded = expand_ctx.expand_str(&substituted);

    // Reject recursive `**` globs.
    if expanded.contains("**") {
        return None;
    }

    if !expanded.contains('*') {
        let candidate = PathBuf::from(&expanded);
        return candidate.is_file().then_some(candidate);
    }

    resolve_single_segment_glob(Path::new(&expanded))
}

fn resolve_single_segment_glob(path: &Path) -> Option<PathBuf> {
    let components: Vec<Component<'_>> = path.components().collect();
    let mut wildcard_idx = None;
    let mut wildcard_pattern = String::new();

    for (idx, comp) in components.iter().enumerate() {
        let s = comp.as_os_str().to_str()?;
        if s.contains('*') {
            if wildcard_idx.is_some() {
                // Only single-segment `*` globs are permitted.
                return None;
            }
            if !matches!(comp, Component::Normal(_)) {
                return None;
            }
            wildcard_idx = Some(idx);
            wildcard_pattern = s.to_string();
        }
    }

    let idx = wildcard_idx?;
    let mut parent_dir = PathBuf::new();
    for comp in &components[..idx] {
        parent_dir.push(comp.as_os_str());
    }
    if parent_dir.as_os_str().is_empty() {
        parent_dir.push(".");
    }

    let mut suffix_rel = PathBuf::new();
    for comp in &components[idx + 1..] {
        suffix_rel.push(comp.as_os_str());
    }

    let mut entries: Vec<_> = fs::read_dir(&parent_dir).ok()?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !wildcard_segment_matches(&wildcard_pattern, name_str) {
            continue;
        }
        let entry_path = entry.path();
        if suffix_rel.as_os_str().is_empty() {
            if entry_path.is_file() {
                return Some(entry_path);
            }
        } else if entry_path.is_dir() {
            let candidate = entry_path.join(&suffix_rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

fn wildcard_segment_matches(pattern: &str, text: &str) -> bool {
    if pattern == "*" {
        return !text.is_empty();
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }

    let mut remainder = text;
    if let Some(first) = parts.first() {
        if !first.is_empty() {
            let Some(rest) = remainder.strip_prefix(first) else {
                return false;
            };
            remainder = rest;
        }
    }
    if let Some(last) = parts.last() {
        if !last.is_empty() {
            let Some(rest) = remainder.strip_suffix(last) else {
                return false;
            };
            remainder = rest;
        }
    }
    for middle in &parts[1..parts.len() - 1] {
        if middle.is_empty() {
            continue;
        }
        let Some(pos) = remainder.find(middle) else {
            return false;
        };
        remainder = &remainder[pos + middle.len()..];
    }
    true
}

pub fn extract_session_id_from_jsonl(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let event_type = val.get("type").and_then(Value::as_str);
        let candidate = val
            .get("thread_id")
            .and_then(Value::as_str)
            .filter(|_| event_type.is_none() || event_type == Some("thread.started"))
            .or_else(|| val.get("sessionID").and_then(Value::as_str))
            .or_else(|| {
                val.get("part")
                    .and_then(|p| p.get("sessionID"))
                    .and_then(Value::as_str)
            });
        if let Some(id) = candidate {
            if is_safe_session_id(id) {
                return Some(id.trim().to_string());
            }
        }
    }
    None
}

const PRIORITY_ARG_KEYS: &[&str] = &[
    "command",
    "cmd",
    "path",
    "file_path",
    "filePath",
    "query",
    "pattern",
    "search",
    "url",
    "task",
    "prompt",
    "workflow",
    "tool",
    "server",
    "agent",
    "action",
    "id",
    "run_id",
    "session_id",
    "name",
    "title",
    "message",
];

const IGNORED_FALLBACK_KEYS: &[&str] = &[
    "content",
    "edits",
    "oldText",
    "newText",
    "old_string",
    "new_string",
    "patch",
    "diff",
    "timeout",
    "offset",
    "limit",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionChunk {
    Boundary,
    ToolCall(String),
    AssistantText(String),
}

pub fn format_session_jsonl(content: &str) -> String {
    let mut out = String::new();
    let mut seen_codex_items = HashSet::new();
    for line in content.lines() {
        out.push_str(&format_session_jsonl_line_dedup(
            line,
            Some(&mut seen_codex_items),
        ));
    }
    out
}

pub fn format_session_jsonl_line(line: &str) -> String {
    format_session_jsonl_line_dedup(line, None)
}

fn collect_session_jsonl_chunks(content: &str) -> Vec<SessionChunk> {
    let mut chunks = Vec::new();
    let mut seen_codex_items = HashSet::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        collect_session_event_chunks(&val, Some(&mut seen_codex_items), &mut chunks);
    }
    chunks
}

fn extract_trailing_assistant_summary_from_chunks(chunks: &[SessionChunk]) -> Option<String> {
    let last_non_text_idx = chunks
        .iter()
        .rposition(|c| matches!(c, SessionChunk::Boundary | SessionChunk::ToolCall(_)));
    let trailing_slice = match last_non_text_idx {
        Some(idx) => &chunks[idx + 1..],
        None => chunks,
    };

    let trailing_texts: Vec<&str> = trailing_slice
        .iter()
        .filter_map(|c| match c {
            SessionChunk::AssistantText(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();

    if trailing_texts.is_empty() {
        return None;
    }

    let joined = trailing_texts.join("\n");
    let trimmed = joined.trim();
    (!trimmed.is_empty()).then(|| crate::commands::exec::truncate_summary(trimmed))
}

pub fn extract_trailing_assistant_summary_from_session_jsonl(content: &str) -> Option<String> {
    let chunks = collect_session_jsonl_chunks(content);
    extract_trailing_assistant_summary_from_chunks(&chunks)
}

pub fn extract_summary_from_session_jsonl(content: &str) -> Option<String> {
    let chunks = collect_session_jsonl_chunks(content);
    if let Some(summary) = extract_trailing_assistant_summary_from_chunks(&chunks) {
        return Some(summary);
    }

    chunks.iter().rev().find_map(|c| match c {
        SessionChunk::AssistantText(text) | SessionChunk::ToolCall(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| crate::commands::exec::truncate_summary(trimmed))
        }
        SessionChunk::Boundary => None,
    })
}

fn format_session_jsonl_line_dedup(
    line: &str,
    seen_codex_items: Option<&mut HashSet<String>>,
) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return String::new();
    };
    format_session_event_value(&val, seen_codex_items)
}

fn format_session_event_value(
    val: &Value,
    seen_codex_items: Option<&mut HashSet<String>>,
) -> String {
    let mut chunks = Vec::new();
    collect_session_event_chunks(val, seen_codex_items, &mut chunks);
    let mut out = String::new();
    for chunk in chunks {
        match chunk {
            SessionChunk::ToolCall(line) | SessionChunk::AssistantText(line) => {
                out.push_str(&line);
                out.push('\n');
            }
            SessionChunk::Boundary => {}
        }
    }
    out
}

fn collect_session_event_chunks(
    val: &Value,
    seen_codex_items: Option<&mut HashSet<String>>,
    out: &mut Vec<SessionChunk>,
) {
    let event_type = val.get("type").and_then(Value::as_str);

    if matches!(event_type, Some("turn.started" | "step_start")) {
        out.push(SessionChunk::Boundary);
        return;
    }

    // Codex JSONL events: `{"type":"item.completed"|"item.started","item":{...}}`
    if matches!(event_type, Some("item.completed" | "item.started")) {
        if let Some(item) = val.get("item") {
            if let Some(chunk) = parse_codex_item_chunk(item) {
                if let Some(seen) = seen_codex_items {
                    if let Some(id) = item
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                        let key = format!("{}:{}", item_type, id);
                        if !seen.insert(key) {
                            return;
                        }
                    }
                }
                out.push(chunk);
            }
        }
        return;
    }

    // OpenCode JSONL events with `part` or top-level `type == "text"`
    if let Some(part) = val.get("part") {
        let part_type = part.get("type").and_then(Value::as_str);
        if event_type == Some("text") || part_type == Some("text") {
            if let Some(text) = part
                .get("text")
                .or_else(|| val.get("text"))
                .and_then(Value::as_str)
            {
                push_assistant_text_chunk(out, text);
            }
            return;
        }
        if matches!(
            event_type,
            Some("tool_use" | "tool" | "toolCall" | "tool_call" | "function_call")
        ) || matches!(
            part_type,
            Some("tool" | "tool_use" | "toolCall" | "tool_call" | "function_call")
        ) {
            if let Some(formatted) =
                format_tool_call_block(part).or_else(|| format_tool_call_block(val))
            {
                out.push(SessionChunk::ToolCall(formatted));
            }
            return;
        }
    } else if event_type == Some("text") && val.get("message").is_none() {
        if let Some(text) = val.get("text").and_then(Value::as_str) {
            push_assistant_text_chunk(out, text);
        }
        return;
    }

    if matches!(
        event_type,
        Some("toolCall" | "tool_use" | "tool" | "tool_call" | "function_call")
    ) {
        if let Some(formatted) = format_tool_call_block(val) {
            out.push(SessionChunk::ToolCall(formatted));
        }
        return;
    }

    let msg = val.get("message").unwrap_or(val);
    let role = msg.get("role").and_then(Value::as_str).or(event_type);
    if role == Some("user") {
        out.push(SessionChunk::Boundary);
        return;
    }
    if role != Some("assistant") {
        return;
    }

    match msg.get("content") {
        Some(Value::String(text)) => {
            push_assistant_text_chunk(out, text);
        }
        Some(Value::Array(items)) => {
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            push_assistant_text_chunk(out, text);
                        }
                    }
                    Some("toolCall" | "tool_use" | "tool" | "tool_call" | "function_call") => {
                        if let Some(formatted) = format_tool_call_block(item) {
                            out.push(SessionChunk::ToolCall(formatted));
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }

    if let Some(tool_calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for tc in tool_calls {
            let target = tc.get("function").unwrap_or(tc);
            if let Some(formatted) = format_tool_call_block(target) {
                out.push(SessionChunk::ToolCall(formatted));
            }
        }
    }
}

fn parse_codex_item_chunk(item: &Value) -> Option<SessionChunk> {
    match item.get("type").and_then(Value::as_str) {
        Some("agent_message") => {
            let text = item.get("text").and_then(Value::as_str)?;
            let cleaned = clean_assistant_text(text)?;
            Some(SessionChunk::AssistantText(cleaned))
        }
        Some("command_execution") => {
            let cmd_summary = match item.get("command") {
                Some(Value::String(s)) => summarize_arg_str(s),
                Some(Value::Array(arr)) => {
                    let joined = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ");
                    summarize_arg_str(&joined)
                }
                _ => None,
            };
            let line = match cmd_summary {
                Some(cmd) if !cmd.is_empty() => format!("[bash] {}", cmd),
                _ => "[bash]".to_string(),
            };
            Some(SessionChunk::ToolCall(line))
        }
        Some("mcp_tool_call" | "tool_call" | "tool_use" | "function_call") => {
            format_tool_call_block(item).map(SessionChunk::ToolCall)
        }
        _ => None,
    }
}

fn clean_assistant_text(text: &str) -> Option<String> {
    let cleaned = text.trim_matches('\n').trim_end();
    (!cleaned.trim().is_empty()).then(|| cleaned.to_string())
}

fn push_assistant_text_chunk(out: &mut Vec<SessionChunk>, text: &str) {
    if let Some(cleaned) = clean_assistant_text(text) {
        out.push(SessionChunk::AssistantText(cleaned));
    }
}

fn format_tool_call_block(block: &Value) -> Option<String> {
    let name = block
        .get("name")
        .or_else(|| block.get("tool"))
        .and_then(Value::as_str)?
        .trim();
    if name.is_empty() {
        return None;
    }

    let args_val = block
        .get("arguments")
        .or_else(|| block.get("input"))
        .or_else(|| block.get("args"))
        .or_else(|| {
            block.get("state").and_then(|s| {
                s.get("input")
                    .or_else(|| s.get("arguments"))
                    .or_else(|| s.get("args"))
            })
        });

    match extract_tool_key_arg(args_val) {
        Some(arg) if !arg.is_empty() => Some(format!("[{}] {}", name, arg)),
        _ => Some(format!("[{}]", name)),
    }
}

fn extract_tool_key_arg(args_val: Option<&Value>) -> Option<String> {
    let val = args_val?;
    match val {
        Value::String(s) => {
            if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                if parsed.is_object() {
                    return extract_tool_key_arg(Some(&parsed));
                }
            }
            summarize_arg_str(s)
        }
        Value::Object(map) => {
            for key in PRIORITY_ARG_KEYS {
                if let Some(v) = map.get(*key) {
                    if let Some(s) = value_to_arg_summary(v) {
                        return Some(s);
                    }
                }
            }
            for (k, v) in map {
                if !IGNORED_FALLBACK_KEYS.contains(&k.as_str()) {
                    if let Some(s) = value_to_arg_summary(v) {
                        return Some(s);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn value_to_arg_summary(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => summarize_arg_str(s),
        _ => None,
    }
}

fn summarize_arg_str(s: &str) -> Option<String> {
    let joined = s
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        return None;
    }
    const MAX_ARG_CHARS: usize = 200;
    let mut out: String = joined.chars().take(MAX_ARG_CHARS).collect();
    if joined.chars().count() > MAX_ARG_CHARS {
        out.push_str("...");
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_session_id_from_jsonl_supports_codex_and_opencode_and_rejects_traversal() {
        let codex_jsonl = concat!(
            r#"{"type":"thread.started","thread_id":"019c1234-5678-7000-8000-abcdef123456"}"#,
            "\n",
            r#"{"type":"turn.started"}"#,
            "\n"
        );
        assert_eq!(
            extract_session_id_from_jsonl(codex_jsonl).as_deref(),
            Some("019c1234-5678-7000-8000-abcdef123456")
        );

        let opencode_jsonl = concat!(
            r#"{"type":"step_start","sessionID":"ses_abc123_XYZ"}"#,
            "\n",
            r#"{"type":"text","sessionID":"ses_abc123_XYZ","part":{"type":"text","text":"done"}}"#,
            "\n"
        );
        assert_eq!(
            extract_session_id_from_jsonl(opencode_jsonl).as_deref(),
            Some("ses_abc123_XYZ")
        );

        let unsafe_jsonl = r#"{"type":"thread.started","thread_id":"../evil/path"}"#;
        assert_eq!(extract_session_id_from_jsonl(unsafe_jsonl), None);

        let non_start_thread_jsonl = r#"{"type":"item.completed","thread_id":"child_thread_99"}"#;
        assert_eq!(extract_session_id_from_jsonl(non_start_thread_jsonl), None);
    }

    #[test]
    fn test_format_session_jsonl_supports_codex_and_opencode_events() {
        let codex_jsonl = concat!(
            r#"{"type":"thread.started","thread_id":"019c0000-0000-7000-8000-000000000001"}"#,
            "\n",
            r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"cargo test --workspace","status":"in_progress"}}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"cargo test --workspace","exit_code":0,"status":"completed"}}"#,
            "\n",
            r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"Codex finished running tests."}}"#,
            "\n",
        );
        assert_eq!(
            format_session_jsonl(codex_jsonl),
            "[bash] cargo test --workspace\nCodex finished running tests.\n"
        );

        let opencode_jsonl = concat!(
            r#"{"type":"step_start","sessionID":"ses_01"}"#,
            "\n",
            r#"{"type":"tool_use","sessionID":"ses_01","part":{"type":"tool","tool":"bash","state":{"status":"completed","input":{"command":"git status"}}}}"#,
            "\n",
            r#"{"type":"tool_use","sessionID":"ses_01","part":{"type":"tool","tool":"read","input":{"filePath":"crates/saisonnier/src/agent.rs"}}}"#,
            "\n",
            r#"{"type":"text","sessionID":"ses_01","part":{"type":"text","text":"OpenCode completed inspection."}}"#,
            "\n",
        );
        assert_eq!(
            format_session_jsonl(opencode_jsonl),
            concat!(
                "[bash] git status\n",
                "[read] crates/saisonnier/src/agent.rs\n",
                "OpenCode completed inspection.\n",
            )
        );
    }

    #[test]
    fn test_builtin_profiles_session_file_and_transcript_formatting_parity() {
        use crate::config::BUILTIN_PROFILE_SLUGS;
        use crate::store::{RunStatus, SCHEMA_VERSION};
        use std::collections::BTreeMap;

        struct AgentSessionParityCase<'a> {
            slug: &'a str,
            sample_jsonl: &'a str,
            expected_formatted: &'a str,
            expected_summary: &'a str,
            expected_extracted_session_id: Option<&'a str>,
        }

        let cases = [
            AgentSessionParityCase {
                slug: "claude",
                sample_jsonl: concat!(
                    r#"{"type":"user","message":{"role":"user","content":"Run tests"}}"#,
                    "\n",
                    r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"bash","input":{"command":"cargo test --workspace"}},{"type":"text","text":"Claude Code finished parity check."}]}}"#,
                    "\n",
                ),
                expected_formatted:
                    "[bash] cargo test --workspace\nClaude Code finished parity check.\n",
                expected_summary: "Claude Code finished parity check.",
                expected_extracted_session_id: None,
            },
            AgentSessionParityCase {
                slug: "codex",
                sample_jsonl: concat!(
                    r#"{"type":"thread.started","thread_id":"019c0000-0000-7000-8000-000000000099"}"#,
                    "\n",
                    r#"{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"cargo test --workspace","status":"in_progress"}}"#,
                    "\n",
                    r#"{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"cargo test --workspace","exit_code":0,"status":"completed"}}"#,
                    "\n",
                    r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"Codex finished parity check."}}"#,
                    "\n",
                ),
                expected_formatted: "[bash] cargo test --workspace\nCodex finished parity check.\n",
                expected_summary: "Codex finished parity check.",
                expected_extracted_session_id: Some("019c0000-0000-7000-8000-000000000099"),
            },
            AgentSessionParityCase {
                slug: "opencode",
                sample_jsonl: concat!(
                    r#"{"type":"step_start","sessionID":"ses_parity_0001"}"#,
                    "\n",
                    r#"{"type":"tool_use","sessionID":"ses_parity_0001","part":{"type":"tool","tool":"bash","state":{"status":"completed","input":{"command":"cargo test --workspace"}}}}"#,
                    "\n",
                    r#"{"type":"text","sessionID":"ses_parity_0001","part":{"type":"text","text":"OpenCode finished parity check."}}"#,
                    "\n",
                ),
                expected_formatted:
                    "[bash] cargo test --workspace\nOpenCode finished parity check.\n",
                expected_summary: "OpenCode finished parity check.",
                expected_extracted_session_id: Some("ses_parity_0001"),
            },
            AgentSessionParityCase {
                slug: "pi",
                sample_jsonl: concat!(
                    r#"{"type":"session","id":"00000000-0000-4000-8000-000000000001"}"#,
                    "\n",
                    r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"cargo test --workspace"}},{"type":"text","text":"Pi finished parity check."}]}}"#,
                    "\n",
                ),
                expected_formatted: "[bash] cargo test --workspace\nPi finished parity check.\n",
                expected_summary: "Pi finished parity check.",
                expected_extracted_session_id: None,
            },
            AgentSessionParityCase {
                slug: "vibe",
                sample_jsonl: concat!(
                    r#"{"role":"user","content":"Run tests"}"#,
                    "\n",
                    r#"{"role":"assistant","content":"","tool_calls":[{"id":"call_1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"cargo test --workspace\"}"}}]}"#,
                    "\n",
                    r#"{"role":"assistant","content":"Mistral Vibe finished parity check."}"#,
                    "\n",
                ),
                expected_formatted:
                    "[bash] cargo test --workspace\nMistral Vibe finished parity check.\n",
                expected_summary: "Mistral Vibe finished parity check.",
                expected_extracted_session_id: None,
            },
        ];

        let cfg = EffectiveConfig::default();
        let case_slugs: Vec<&str> = cases.iter().map(|c| c.slug).collect();
        let builtin_slugs: Vec<&str> = cfg.profiles.keys().map(String::as_str).collect();
        assert_eq!(case_slugs, BUILTIN_PROFILE_SLUGS);
        assert_eq!(case_slugs, builtin_slugs);

        for case in &cases {
            let tmp = tempfile::tempdir().unwrap();
            let expand_ctx = PathExpandContext::for_home(tmp.path());
            let run_id = format!("20261130-0001-{}", case.slug);
            let session_id = format!("session_{}_0001", case.slug);
            let session_path = tmp
                .path()
                .join(".git")
                .join("vignoble")
                .join("runs")
                .join(format!("{}.session.jsonl", run_id));

            let receipt = RunReceipt {
                schema_version: SCHEMA_VERSION,
                run_id: run_id.clone(),
                task_id: format!("{}-task", run_id),
                title: None,
                cep: "syrah".to_string(),
                branch: format!("saisonnier/{}", run_id),
                base: Some("origin/main".to_string()),
                start_sha: "1111111".to_string(),
                end_sha: None,
                profile: case.slug.to_string(),
                model: None,
                prompt_file: tmp.path().join("prompt.md"),
                log_path: tmp.path().join("output.log"),
                session_path: session_path.clone(),
                session_id: session_id.clone(),
                tmux_session: String::new(),
                pid: None,
                started_at: "2026-11-30T00:00:00Z".to_string(),
                finished_at: None,
                exit_code: None,
                status: RunStatus::Running,
                summary: None,
                seen: false,
                labels: BTreeMap::new(),
                interactive: false,
                continue_from: None,
            };

            assert!(
                resolve_session_jsonl_path_with_context(&cfg, &receipt, &expand_ctx).is_none(),
                "{} resolved session file before transcript existed",
                case.slug
            );

            let pattern = cfg.profiles[case.slug]
                .session_file
                .as_deref()
                .expect("built-in profile must have session_file");
            let expected_path = if pattern == "{session_path}" {
                session_path.clone()
            } else {
                let rel = pattern
                    .replace("${CLAUDE_CONFIG_DIR:-~/.claude}", ".claude")
                    .replace('*', "project-hash")
                    .replace("{session_id}", &session_id);
                tmp.path().join(rel)
            };

            fs::create_dir_all(expected_path.parent().unwrap()).unwrap();
            fs::write(&expected_path, case.sample_jsonl).unwrap();

            let resolved = resolve_session_jsonl_path_with_context(&cfg, &receipt, &expand_ctx)
                .unwrap_or_else(|| panic!("{} failed to resolve session_file", case.slug));
            assert_eq!(resolved, expected_path, "{} resolved wrong path", case.slug);

            let raw_transcript = fs::read_to_string(&resolved).unwrap();
            assert_eq!(
                format_session_jsonl(&raw_transcript),
                case.expected_formatted,
                "{} formatted session JSONL mismatch",
                case.slug
            );
            assert_eq!(
                extract_summary_from_session_jsonl(&raw_transcript).as_deref(),
                Some(case.expected_summary),
                "{} extracted summary mismatch",
                case.slug
            );
            assert_eq!(
                extract_session_id_from_jsonl(&raw_transcript).as_deref(),
                case.expected_extracted_session_id,
                "{} extracted session_id mismatch",
                case.slug
            );
        }
    }

    #[test]
    fn test_extract_summary_from_session_jsonl_preserves_multiline_final_assistant_message() {
        let pi_jsonl = concat!(
            r#"{"type":"session","id":"00000000-0000-4000-8000-000000000001"}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Initial plan:\n1. Inspect\n2. Edit"},{"type":"toolCall","name":"bash","arguments":{"command":"cargo test"}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Completed work:\n- Added foldable summary card\n- Preserved multi-line worker summary\n\nAll tests pass."}]}}"#,
            "\n",
        );
        assert_eq!(
            extract_summary_from_session_jsonl(pi_jsonl).as_deref(),
            Some(
                "Completed work:\n- Added foldable summary card\n- Preserved multi-line worker summary\n\nAll tests pass."
            )
        );

        let multi_chunk_jsonl = concat!(
            r#"{"type":"step_start","sessionID":"ses_1"}"#,
            "\n",
            r#"{"type":"tool_use","sessionID":"ses_1","part":{"type":"tool","tool":"read","state":{"input":{"path":"README.md"}}}}"#,
            "\n",
            r#"{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"Summary paragraph 1"}}"#,
            "\n",
            r#"{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"- Bullet A\n- Bullet B"}}"#,
            "\n",
        );
        assert_eq!(
            extract_summary_from_session_jsonl(multi_chunk_jsonl).as_deref(),
            Some("Summary paragraph 1\n- Bullet A\n- Bullet B")
        );

        let multi_turn_jsonl = concat!(
            r#"{"type":"user","message":{"role":"user","content":"First prompt"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"First turn summary"}]}}"#,
            "\n",
            r#"{"type":"user","message":{"role":"user","content":"Second prompt"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Second turn line 1\nSecond turn line 2"}]}}"#,
            "\n",
        );
        assert_eq!(
            extract_summary_from_session_jsonl(multi_turn_jsonl).as_deref(),
            Some("Second turn line 1\nSecond turn line 2")
        );

        let tool_only_jsonl = concat!(
            r#"{"type":"user","message":{"role":"user","content":"Run cargo check"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"bash","input":{"command":"cargo check"}}]}}"#,
            "\n",
        );
        assert_eq!(
            extract_trailing_assistant_summary_from_session_jsonl(tool_only_jsonl),
            None
        );
        assert_eq!(
            extract_summary_from_session_jsonl(tool_only_jsonl).as_deref(),
            Some("[bash] cargo check")
        );

        let trailing_boundary_jsonl = concat!(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Earlier assistant message"}]}}"#,
            "\n",
            r#"{"type":"turn.started"}"#,
            "\n",
        );
        assert_eq!(
            extract_trailing_assistant_summary_from_session_jsonl(trailing_boundary_jsonl),
            None
        );
        assert_eq!(
            extract_summary_from_session_jsonl(trailing_boundary_jsonl).as_deref(),
            Some("Earlier assistant message")
        );
    }
}
