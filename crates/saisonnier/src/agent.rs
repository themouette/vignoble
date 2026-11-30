use crate::{
    config::{CommandSpec, ProfileConfig},
    store::RunReceipt,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum BuiltInAgent {
    Pi,
    Claude,
}

impl BuiltInAgent {
    pub const ALL: &'static [BuiltInAgent] = &[Self::Pi, Self::Claude];

    pub fn slug(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Claude => "claude",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Pi => "Pi",
            Self::Claude => "Claude Code",
        }
    }

    pub fn from_slug(slug: &str) -> Option<Self> {
        match slug.trim().to_ascii_lowercase().as_str() {
            "pi" => Some(Self::Pi),
            "claude" => Some(Self::Claude),
            _ => None,
        }
    }

    pub fn default_profile(self) -> ProfileConfig {
        match self {
            Self::Pi => ProfileConfig {
                run: Some(CommandSpec::Shell(
                    r#"pi -p ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session "$SAISONNIER_SESSION_PATH" "$SAISONNIER_PROMPT""#.to_string(),
                )),
                interactive: Some(CommandSpec::Shell(
                    r#"pi ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session "$SAISONNIER_SESSION_PATH" ${SAISONNIER_PROMPT:+"$SAISONNIER_PROMPT"}"#.to_string(),
                )),
                resume: Some(CommandSpec::Shell(
                    r#"pi ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session "$SAISONNIER_SESSION_PATH""#.to_string(),
                )),
                model: None,
                env: BTreeMap::new(),
            },
            Self::Claude => ProfileConfig {
                run: Some(CommandSpec::Shell(
                    r#"claude -p ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session-id "$SAISONNIER_SESSION_ID" "$SAISONNIER_PROMPT""#.to_string(),
                )),
                interactive: Some(CommandSpec::Shell(
                    r#"claude ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session-id "$SAISONNIER_SESSION_ID" ${SAISONNIER_PROMPT:+"$SAISONNIER_PROMPT"}"#.to_string(),
                )),
                resume: Some(CommandSpec::Shell(
                    r#"claude ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --resume "$SAISONNIER_SESSION_ID""#.to_string(),
                )),
                model: None,
                env: BTreeMap::new(),
            },
        }
    }

    pub fn resolve_session_jsonl_path_in(
        self,
        receipt: &RunReceipt,
        claude_projects_dir: Option<&Path>,
    ) -> Option<PathBuf> {
        match self {
            Self::Pi => receipt
                .session_path
                .is_file()
                .then(|| receipt.session_path.clone()),
            Self::Claude => {
                if receipt.session_path.is_file() {
                    return Some(receipt.session_path.clone());
                }
                find_claude_session_file(&receipt.session_id, claude_projects_dir)
            }
        }
    }
}

pub fn default_claude_projects_dir() -> Option<PathBuf> {
    if let Some(config_dir) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(config_dir).join("projects"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .map(|home| home.join(".claude").join("projects"))
}

pub fn resolve_session_jsonl_path(receipt: &RunReceipt) -> Option<PathBuf> {
    resolve_session_jsonl_path_in(receipt, default_claude_projects_dir().as_deref())
}

pub fn resolve_session_jsonl_path_in(
    receipt: &RunReceipt,
    claude_projects_dir: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(agent) = BuiltInAgent::from_slug(&receipt.profile) {
        return agent.resolve_session_jsonl_path_in(receipt, claude_projects_dir);
    }
    if receipt.session_path.is_file() {
        return Some(receipt.session_path.clone());
    }
    find_claude_session_file(&receipt.session_id, claude_projects_dir)
}

fn find_claude_session_file(
    raw_session_id: &str,
    claude_projects_dir: Option<&Path>,
) -> Option<PathBuf> {
    let session_id = raw_session_id.trim();
    if session_id.is_empty()
        || !session_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let projects_dir = claude_projects_dir?;
    let file_name = format!("{}.jsonl", session_id);
    let entries = fs::read_dir(projects_dir).ok()?;
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let candidate = entry.path().join(&file_name);
        if candidate.is_file() {
            return Some(candidate);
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

pub fn format_session_jsonl(content: &str) -> String {
    let mut out = String::new();
    for line in content.lines() {
        out.push_str(&format_session_jsonl_line(line));
    }
    out
}

pub fn format_session_jsonl_line(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        return String::new();
    };
    format_session_event_value(&val)
}

fn format_session_event_value(val: &Value) -> String {
    if matches!(
        val.get("type").and_then(Value::as_str),
        Some("toolCall" | "tool_use" | "tool_call" | "function_call")
    ) {
        if let Some(formatted) = format_tool_call_block(val) {
            return format!("{}\n", formatted);
        }
        return String::new();
    }

    let msg = val.get("message").unwrap_or(val);
    let role = msg
        .get("role")
        .and_then(Value::as_str)
        .or_else(|| val.get("type").and_then(Value::as_str));
    if role != Some("assistant") {
        return String::new();
    }

    let mut out = String::new();
    match msg.get("content") {
        Some(Value::String(text)) => {
            append_assistant_text(&mut out, text);
        }
        Some(Value::Array(items)) => {
            for item in items {
                match item.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = item.get("text").and_then(Value::as_str) {
                            append_assistant_text(&mut out, text);
                        }
                    }
                    Some("toolCall" | "tool_use" | "tool_call" | "function_call") => {
                        if let Some(formatted) = format_tool_call_block(item) {
                            out.push_str(&formatted);
                            out.push('\n');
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
                out.push_str(&formatted);
                out.push('\n');
            }
        }
    }

    out
}

fn append_assistant_text(out: &mut String, text: &str) {
    let cleaned = text.trim_matches('\n').trim_end();
    if !cleaned.trim().is_empty() {
        out.push_str(cleaned);
        out.push('\n');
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
        .or_else(|| block.get("args"));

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
    fn test_builtin_agent_slug_roundtrip_and_default_profiles() {
        assert_eq!(BuiltInAgent::from_slug("pi"), Some(BuiltInAgent::Pi));
        assert_eq!(
            BuiltInAgent::from_slug("CLAUDE"),
            Some(BuiltInAgent::Claude)
        );
        assert_eq!(BuiltInAgent::from_slug("custom"), None);

        for &agent in BuiltInAgent::ALL {
            assert_eq!(BuiltInAgent::from_slug(agent.slug()), Some(agent));
            assert!(!agent.display_name().is_empty());
            let profile = agent.default_profile();
            assert!(profile.run.is_some());
            assert!(profile.interactive.is_some());
            assert!(profile.resume.is_some());
        }
    }
}
