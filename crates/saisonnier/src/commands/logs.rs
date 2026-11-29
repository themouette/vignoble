use crate::{
    commands::{
        is_receipt_process_alive, reconcile_crashed_worktree, reconcile_running_receipts,
        ExecutionContext,
    },
    parcelle,
    store::{now_iso8601_utc, RunReceipt, RunStatus, VignobleStore},
};
use anyhow::{anyhow, Context, Result};
use clap::Args;
use cli_core::ui::render_markdown;
use git_core::worktree::list_worktrees;
use serde_json::Value;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

#[derive(Args, Debug, Clone)]
pub struct LogsArgs {
    /// Run ID (or prefix) whose log to view
    pub run_id: String,

    /// Follow log output as the saisonnier runs
    #[arg(short = 'f', long = "follow")]
    pub follow: bool,

    /// Show only the last N lines (shows entire log when omitted)
    #[arg(short = 'n', long = "lines")]
    pub lines: Option<usize>,

    /// Print raw log text without Markdown formatting
    #[arg(long = "raw")]
    pub raw: bool,

    /// Target remote parcelle configured under [parcelle.<name>]
    #[arg(long = "parcelle")]
    pub parcelle: Option<String>,
}

pub fn execute(ctx: &ExecutionContext, args: &LogsArgs) -> Result<()> {
    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["logs".to_string(), args.run_id.clone()];
        if args.follow {
            forwarded.push("--follow".to_string());
        }
        if let Some(n) = args.lines {
            forwarded.push("--lines".to_string());
            forwarded.push(n.to_string());
        }
        if args.raw {
            forwarded.push("--raw".to_string());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, args.follow);
    }

    {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;
    }

    let mut receipt = ctx
        .store
        .find_receipt(&args.run_id)?
        .ok_or_else(|| anyhow!("No run receipt found matching '{}'", args.run_id))?;
    let was_running = receipt.status == RunStatus::Running;
    ctx.store.mark_receipt_seen(&mut receipt);

    let mut stdout = io::stdout();
    stream_run_logs(
        &ctx.store,
        &receipt,
        args,
        &mut stdout,
        Duration::from_millis(150),
    )?;

    if args.follow && was_running {
        if let Ok(updated) = ctx.store.read_receipt(&receipt.run_id) {
            if updated.status == RunStatus::Crashed {
                if let Ok(_lock) = ctx.store.acquire_tick_lock() {
                    let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
                    reconcile_crashed_worktree(ctx, &worktrees, &updated);
                }
            }
        }
    }

    Ok(())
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
    if receipt.session_path.is_file() {
        return Some(receipt.session_path.clone());
    }
    let session_id = receipt.session_id.trim();
    if session_id.is_empty() || session_id.contains('/') || session_id.contains('\\') {
        return None;
    }
    let projects_dir = claude_projects_dir?;
    let file_name = format!("{}.jsonl", session_id);
    let entries = fs::read_dir(projects_dir).ok()?;
    for entry in entries.flatten() {
        let candidate = entry.path().join(&file_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn stream_run_logs<W: Write>(
    store: &VignobleStore,
    receipt: &RunReceipt,
    args: &LogsArgs,
    out: &mut W,
    poll_interval: Duration,
) -> Result<()> {
    stream_run_logs_with_claude_dir(
        store,
        receipt,
        args,
        out,
        poll_interval,
        default_claude_projects_dir().as_deref(),
    )
}

pub fn stream_run_logs_with_claude_dir<W: Write>(
    store: &VignobleStore,
    receipt: &RunReceipt,
    args: &LogsArgs,
    out: &mut W,
    poll_interval: Duration,
    claude_projects_dir: Option<&Path>,
) -> Result<()> {
    let log_content = if receipt.log_path.is_file() {
        fs::read_to_string(&receipt.log_path)
            .with_context(|| format!("Failed to read log file {}", receipt.log_path.display()))?
    } else {
        String::new()
    };
    let mut log_offset = log_content.len() as u64;

    let mut session_offset = 0u64;
    let mut session_line_buf = String::new();
    let allow_session = log_content.trim().is_empty() || receipt.status == RunStatus::Running;
    let mut resolved_session_path = if allow_session {
        resolve_session_jsonl_path_in(receipt, claude_projects_dir)
    } else {
        None
    };

    let session_initial = if let Some(ref session_path) = resolved_session_path {
        read_new_bytes(session_path, &mut session_offset, &mut session_line_buf);
        if args.follow && receipt.status == RunStatus::Running {
            drain_complete_session_lines(&mut session_line_buf)
        } else {
            drain_all_session_lines(&mut session_line_buf)
        }
    } else {
        String::new()
    };

    let (initial_content, mut using_session, mut emitted_from_session) =
        if !session_initial.is_empty() {
            (session_initial, true, true)
        } else if log_content.trim().is_empty() {
            (String::new(), false, false)
        } else {
            (log_content, false, false)
        };

    let to_print = match args.lines {
        Some(n) => tail_lines_with_newline(&initial_content, n),
        None => initial_content,
    };

    if !to_print.is_empty() {
        write_log_chunk_to(out, &to_print, args.raw)?;
    }

    if !args.follow {
        return Ok(());
    }

    let mut log_pending = String::new();
    let mut session_pending = String::new();

    loop {
        if allow_session {
            if resolved_session_path.is_none() {
                resolved_session_path = resolve_session_jsonl_path_in(receipt, claude_projects_dir);
            }
            if let Some(ref session_path) = resolved_session_path {
                read_new_bytes(session_path, &mut session_offset, &mut session_line_buf);
                let new_session = drain_complete_session_lines(&mut session_line_buf);
                if !new_session.is_empty() {
                    using_session = true;
                    emitted_from_session = true;
                    session_pending.push_str(&new_session);
                    flush_ready_markdown_to(out, &mut session_pending, args.raw, false)?;
                }
            }
        }

        if !using_session {
            read_new_bytes(&receipt.log_path, &mut log_offset, &mut log_pending);
            flush_ready_markdown_to(out, &mut log_pending, args.raw, false)?;
        }

        let mut current = store.read_receipt(&receipt.run_id)?;
        if current.status == RunStatus::Running && !is_receipt_process_alive(&current) {
            current = store.read_receipt(&receipt.run_id)?;
            if current.status == RunStatus::Running {
                current.status = RunStatus::Crashed;
                current.finished_at = Some(now_iso8601_utc());
                current.summary = Some(if !current.tmux_session.is_empty() {
                    "tmux session terminated unexpectedly".to_string()
                } else {
                    "inline worker process terminated unexpectedly".to_string()
                });
                store.write_receipt(&current)?;
            }
        }
        if current.status != RunStatus::Running {
            if allow_session {
                if resolved_session_path.is_none() {
                    resolved_session_path =
                        resolve_session_jsonl_path_in(receipt, claude_projects_dir);
                }
                if let Some(ref session_path) = resolved_session_path {
                    read_new_bytes(session_path, &mut session_offset, &mut session_line_buf);
                }
                let final_session = drain_all_session_lines(&mut session_line_buf);
                if !final_session.is_empty() {
                    emitted_from_session = true;
                    session_pending.push_str(&final_session);
                }
                flush_ready_markdown_to(out, &mut session_pending, args.raw, true)?;
            }

            // `pi -p` / `claude -p` flushes the final assistant message to `.log` on exit.
            // Skip `.log` when `.session.jsonl` already emitted session events.
            if !emitted_from_session {
                read_new_bytes(&receipt.log_path, &mut log_offset, &mut log_pending);
                flush_ready_markdown_to(out, &mut log_pending, args.raw, true)?;
            }

            store.mark_receipt_seen(&mut current);
            break;
        }

        thread::sleep(poll_interval);
    }

    Ok(())
}

pub fn read_effective_log_content(receipt: &RunReceipt) -> Result<String> {
    read_effective_log_content_in(receipt, default_claude_projects_dir().as_deref())
}

pub fn read_effective_log_content_in(
    receipt: &RunReceipt,
    claude_projects_dir: Option<&Path>,
) -> Result<String> {
    let log_content = if receipt.log_path.is_file() {
        fs::read_to_string(&receipt.log_path)
            .with_context(|| format!("Failed to read log file {}", receipt.log_path.display()))?
    } else {
        String::new()
    };

    if log_content.trim().is_empty() || receipt.status == RunStatus::Running {
        if let Some(session_path) = resolve_session_jsonl_path_in(receipt, claude_projects_dir) {
            if let Ok(session_raw) = fs::read_to_string(&session_path) {
                let formatted = format_session_jsonl(&session_raw);
                if !formatted.trim().is_empty() || log_content.trim().is_empty() {
                    return Ok(formatted);
                }
            }
        }
    }

    Ok(log_content)
}

pub fn read_inspect_log_tail(receipt: &RunReceipt, max_lines: usize) -> Option<String> {
    read_inspect_log_tail_in(receipt, max_lines, default_claude_projects_dir().as_deref())
}

pub fn read_inspect_log_tail_in(
    receipt: &RunReceipt,
    max_lines: usize,
    claude_projects_dir: Option<&Path>,
) -> Option<String> {
    if !receipt.log_path.is_file()
        && resolve_session_jsonl_path_in(receipt, claude_projects_dir).is_none()
    {
        return None;
    }
    let content = read_effective_log_content_in(receipt, claude_projects_dir).ok()?;
    Some(tail_lines(&content, max_lines))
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

fn drain_complete_session_lines(session_line_buf: &mut String) -> String {
    let Some(last_newline) = session_line_buf.rfind('\n') else {
        return String::new();
    };
    let complete: String = session_line_buf.drain(..=last_newline).collect();
    format_session_jsonl(&complete)
}

fn drain_all_session_lines(session_line_buf: &mut String) -> String {
    if session_line_buf.is_empty() {
        return String::new();
    }
    let remaining = std::mem::take(session_line_buf);
    format_session_jsonl(&remaining)
}

fn read_new_bytes(path: &Path, offset: &mut u64, pending: &mut String) {
    if let Ok(mut file) = File::open(path) {
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len > *offset && file.seek(SeekFrom::Start(*offset)).is_ok() {
            let mut buf = Vec::new();
            if file.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                *offset += buf.len() as u64;
                pending.push_str(&String::from_utf8_lossy(&buf));
            }
        }
    }
}

fn flush_ready_markdown_to<W: Write>(
    out: &mut W,
    pending: &mut String,
    raw: bool,
    force_all: bool,
) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    if raw || force_all {
        let chunk = std::mem::take(pending);
        return write_log_chunk_to(out, &chunk, raw);
    }
    let Some(last_newline) = pending.rfind('\n') else {
        return Ok(());
    };
    let complete_lines = &pending[..=last_newline];
    if has_unclosed_code_fence(complete_lines) {
        return Ok(());
    }
    let chunk: String = pending.drain(..=last_newline).collect();
    write_log_chunk_to(out, &chunk, false)
}

fn has_unclosed_code_fence(text: &str) -> bool {
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        }
    }
    in_fence
}

fn write_log_chunk_to<W: Write>(out: &mut W, chunk: &str, raw: bool) -> Result<()> {
    let output = if raw {
        chunk.to_string()
    } else {
        render_markdown(chunk)
    };
    out.write_all(output.as_bytes())?;
    out.flush()?;
    Ok(())
}

fn tail_lines(content: &str, max_lines: usize) -> String {
    if max_lines == 0 || content.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn tail_lines_with_newline(content: &str, max_lines: usize) -> String {
    let mut joined = tail_lines(content, max_lines);
    if content.ends_with('\n') && !joined.is_empty() {
        joined.push('\n');
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{generate_sortable_id, SCHEMA_VERSION};
    use std::path::PathBuf;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("saisonnier-logs-test-{}", generate_sortable_id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample_receipt(store: &VignobleStore, run_id: &str, status: RunStatus) -> RunReceipt {
        RunReceipt {
            schema_version: SCHEMA_VERSION,
            run_id: run_id.to_string(),
            task_id: format!("{}-task", run_id),
            cep: "syrah".to_string(),
            branch: format!("saisonnier/{}", run_id),
            base: Some("origin/main".to_string()),
            start_sha: "0000000000000000000000000000000000000000".to_string(),
            end_sha: None,
            profile: "pi".to_string(),
            model: None,
            prompt_file: store.prompt_path(run_id),
            log_path: store.log_path(run_id),
            session_path: store.session_path(run_id),
            session_id: "00000000-0000-4000-8000-000000000001".to_string(),
            tmux_session: String::new(),
            pid: Some(std::process::id()),
            started_at: "2026-11-29T00:00:00Z".to_string(),
            finished_at: None,
            exit_code: None,
            status,
            summary: None,
            seen: false,
        }
    }

    #[test]
    fn test_has_unclosed_code_fence_tracks_opening_and_closing_fences() {
        assert!(!has_unclosed_code_fence("plain text\nno fences\n"));
        assert!(has_unclosed_code_fence("intro\n```rust\nlet x = 1;\n"));
        assert!(!has_unclosed_code_fence(
            "intro\n```rust\nlet x = 1;\n```\noutro\n"
        ));
        assert!(has_unclosed_code_fence(
            "```\nfirst block\n```\n  ```sh\nsecond unclosed\n"
        ));
    }

    #[test]
    fn test_flush_ready_markdown_buffers_incomplete_lines_and_unclosed_fences() {
        let mut out = Vec::new();

        // Incomplete line without newline is kept buffered when not raw/forced.
        let mut pending = "partial line without newline".to_string();
        flush_ready_markdown_to(&mut out, &mut pending, false, false).unwrap();
        assert_eq!(pending, "partial line without newline");
        assert!(out.is_empty());

        // Complete lines inside an unclosed code fence stay buffered until fence closes.
        let mut fenced = "```rust\nfn main() {}\n".to_string();
        flush_ready_markdown_to(&mut out, &mut fenced, false, false).unwrap();
        assert_eq!(fenced, "```rust\nfn main() {}\n");
        assert!(out.is_empty());

        // Once the closing fence and newline arrive, complete lines flush and trailing partial stays.
        fenced.push_str("```\ntrailing partial");
        flush_ready_markdown_to(&mut out, &mut fenced, false, false).unwrap();
        assert_eq!(fenced, "trailing partial");

        // force_all flushes remaining partial content.
        flush_ready_markdown_to(&mut out, &mut fenced, false, true).unwrap();
        assert!(fenced.is_empty());

        // raw mode flushes immediately even without a trailing newline.
        let mut raw_buf = "raw partial".to_string();
        flush_ready_markdown_to(&mut out, &mut raw_buf, true, false).unwrap();
        assert!(raw_buf.is_empty());
    }

    #[test]
    fn test_format_session_jsonl_parses_assistant_text_and_tool_calls() {
        let jsonl = r#"
{"type":"session","version":3,"id":"s1","timestamp":"2026-11-29T00:00:00Z","cwd":"/repo"}
{"type":"model_change","provider":"ai","modelId":"sonnet"}
{"type":"message","message":{"role":"system","content":"system instructions"}}
{"type":"message","message":{"role":"user","content":[{"type":"text","text":"Fix the bug"}]}}
{"type":"message","message":{"role":"assistant","content":[{"type":"thinking","thinking":"internal thought"},{"type":"toolCall","id":"c1","name":"bash","arguments":{"command":"git status && cargo test","timeout":30}},{"type":"text","text":""}]}}
{"type":"custom","customType":"trace","data":{}}
{"type":"message","message":{"role":"toolResult","content":[{"type":"text","text":"test result: ok"}]}}
{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"c2","name":"read","arguments":{"limit":100,"offset":1,"path":"crates/saisonnier/src/commands/logs.rs"}},{"type":"toolCall","id":"c3","name":"edit","arguments":{"edits":[{"oldText":"a","newText":"b"}],"path":"crates/saisonnier/src/commands/logs.rs"}},{"type":"toolCall","id":"c4","name":"write","arguments":{"content":"full file body\nline 2","path":"crates/saisonnier/src/commands/inspect.rs"}}]}}
not valid json line
{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Updated `logs.rs` and `inspect.rs`.\nAll tests pass."}]}}
"#;

        let formatted = format_session_jsonl(jsonl);
        assert_eq!(
            formatted,
            concat!(
                "[bash] git status && cargo test\n",
                "[read] crates/saisonnier/src/commands/logs.rs\n",
                "[edit] crates/saisonnier/src/commands/logs.rs\n",
                "[write] crates/saisonnier/src/commands/inspect.rs\n",
                "Updated `logs.rs` and `inspect.rs`.\n",
                "All tests pass.\n",
            )
        );
    }

    #[test]
    fn test_format_session_jsonl_line_handles_diverse_tool_argument_shapes() {
        // Multiline bash command is collapsed onto a single line.
        let multiline_cmd = r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"echo one\n  echo two\n"}}]}}"#;
        assert_eq!(
            format_session_jsonl_line(multiline_cmd),
            "[bash] echo one echo two\n"
        );

        // `tool_use` with `input` and `filePath` is supported.
        let claude_tool = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"plan_reviewer_submit_plan","input":{"filePath":"/tmp/plan.md"}}]}}"#;
        assert_eq!(
            format_session_jsonl_line(claude_tool),
            "[plan_reviewer_submit_plan] /tmp/plan.md\n"
        );

        // Stringified JSON arguments and tool with no arguments.
        let string_args = r#"{"role":"assistant","content":[{"type":"toolCall","name":"web_search","arguments":"{\"query\":\"rust serde_json\"}"},{"type":"toolCall","name":"trajectory_status","arguments":{}}]}"#;
        assert_eq!(
            format_session_jsonl_line(string_args),
            "[web_search] rust serde_json\n[trajectory_status]\n"
        );
    }

    #[test]
    fn test_stream_run_logs_tails_lines_and_inspect_reads_live_session() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();

        let run_id = "20261129-010000-tail01";
        let receipt = sample_receipt(&store, run_id, RunStatus::Running);
        // Simulate `pi -p` in progress: `.log` is 0 bytes, `.session.jsonl` has multiple events.
        fs::write(&receipt.log_path, "").unwrap();
        fs::write(
            &receipt.session_path,
            concat!(
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"cargo check"}}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"read","arguments":{"path":"src/lib.rs"}}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"edit","arguments":{"path":"src/lib.rs","edits":[]}}]}}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Finished editing src/lib.rs"}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        store.write_receipt(&receipt).unwrap();

        // `--lines 2` returns only the last two lines of formatted session output.
        let args = LogsArgs {
            run_id: run_id.to_string(),
            follow: false,
            lines: Some(2),
            raw: true,
            parcelle: None,
        };
        let mut out = Vec::new();
        stream_run_logs(&store, &receipt, &args, &mut out, Duration::from_millis(10)).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "[edit] src/lib.rs\nFinished editing src/lib.rs\n"
        );

        // `read_inspect_log_tail` reads from `.session.jsonl` while `.log` is empty.
        let inspect_tail = read_inspect_log_tail(&receipt, 3).unwrap();
        assert_eq!(
            inspect_tail,
            "[read] src/lib.rs\n[edit] src/lib.rs\nFinished editing src/lib.rs"
        );

        // Once the run completes and `.log` is populated, `read_effective_log_content` uses `.log`.
        let mut completed = receipt.clone();
        completed.status = RunStatus::Completed;
        fs::write(&completed.log_path, "Final stdout summary\n").unwrap();
        assert_eq!(
            read_effective_log_content(&completed).unwrap(),
            "Final stdout summary\n"
        );
    }

    #[test]
    fn test_stream_run_logs_follow_streams_live_jsonl_without_duplicating_final_log() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();

        let run_id = "20261129-010001-follow";
        let receipt = sample_receipt(&store, run_id, RunStatus::Running);
        fs::write(&receipt.log_path, "").unwrap();
        fs::write(
            &receipt.session_path,
            concat!(
                r#"{"type":"session","version":3,"id":"s1"}"#,
                "\n",
                r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"read","arguments":{"path":"Cargo.toml"}}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        store.write_receipt(&receipt).unwrap();

        let store_for_thread = store.clone();
        let receipt_for_thread = receipt.clone();
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(30));
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(&receipt_for_thread.session_path)
                .unwrap();
            // Write first half of a JSONL line without newline to test partial-line buffering.
            write!(
                f,
                r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"toolCall","name":"bash""#
            )
            .unwrap();
            f.flush().unwrap();

            thread::sleep(Duration::from_millis(30));
            // Complete the JSONL line and append final assistant text message.
            writeln!(f, r#","arguments":{{"command":"cargo test"}}}}]}}}}"#).unwrap();
            writeln!(
                f,
                r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"All tests passed."}}]}}}}"#
            )
            .unwrap();
            f.flush().unwrap();

            // Simulate `pi -p` flushing the final assistant message to `.log` right before exit.
            fs::write(&receipt_for_thread.log_path, "All tests passed.\n").unwrap();

            let mut done = store_for_thread
                .read_receipt(&receipt_for_thread.run_id)
                .unwrap();
            done.status = RunStatus::Completed;
            done.finished_at = Some("2026-11-29T00:00:05Z".to_string());
            store_for_thread.write_receipt(&done).unwrap();
        });

        let args = LogsArgs {
            run_id: run_id.to_string(),
            follow: true,
            lines: None,
            raw: true,
            parcelle: None,
        };
        let mut out = Vec::new();
        stream_run_logs(&store, &receipt, &args, &mut out, Duration::from_millis(10)).unwrap();
        writer.join().unwrap();

        let output = String::from_utf8(out).unwrap();
        assert_eq!(
            output,
            concat!(
                "[read] Cargo.toml\n",
                "[bash] cargo test\n",
                "All tests passed.\n",
            )
        );
        assert!(store.read_receipt(run_id).unwrap().seen);
    }

    #[test]
    fn test_resolve_session_jsonl_path_prefers_receipt_session_path_and_falls_back_to_claude_projects(
    ) {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();

        let claude_projects = tmp.path().join("claude-projects");
        let slug_dir = claude_projects.join("-Users-test-Projects-repo-syrah");
        fs::create_dir_all(&slug_dir).unwrap();

        let mut receipt = sample_receipt(&store, "20261129-010002-claude01", RunStatus::Running);
        receipt.profile = "claude".to_string();

        // Neither session file exists yet.
        assert_eq!(
            resolve_session_jsonl_path_in(&receipt, Some(&claude_projects)),
            None
        );

        // Claude writes `<claude_projects>/<project-slug>/<session_id>.jsonl`.
        let claude_jsonl = slug_dir.join(format!("{}.jsonl", receipt.session_id));
        fs::write(&claude_jsonl, "{}\n").unwrap();
        assert_eq!(
            resolve_session_jsonl_path_in(&receipt, Some(&claude_projects)),
            Some(claude_jsonl.clone())
        );

        // Empty `session_id` does not match anything in `claude_projects`.
        let mut empty_sid = receipt.clone();
        empty_sid.session_id = "   ".to_string();
        assert_eq!(
            resolve_session_jsonl_path_in(&empty_sid, Some(&claude_projects)),
            None
        );

        // When `receipt.session_path` exists on disk, it takes precedence.
        fs::write(&receipt.session_path, "{}\n").unwrap();
        assert_eq!(
            resolve_session_jsonl_path_in(&receipt, Some(&claude_projects)),
            Some(receipt.session_path.clone())
        );
    }

    #[test]
    fn test_stream_run_logs_follow_resolves_late_claude_session_jsonl() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();

        let claude_projects = tmp.path().join("claude-projects");
        let slug_dir = claude_projects.join("-Users-test-Projects-repo-syrah");

        let run_id = "20261129-010003-claude-follow";
        let mut receipt = sample_receipt(&store, run_id, RunStatus::Running);
        receipt.profile = "claude".to_string();
        receipt.session_id = "00000000-0000-4000-8000-000000000099".to_string();
        fs::write(&receipt.log_path, "").unwrap();
        store.write_receipt(&receipt).unwrap();

        let claude_jsonl = slug_dir.join(format!("{}.jsonl", receipt.session_id));
        let claude_jsonl_for_thread = claude_jsonl.clone();
        let slug_dir_for_thread = slug_dir.clone();
        let store_for_thread = store.clone();
        let receipt_for_thread = receipt.clone();

        let writer = thread::spawn(move || {
            // Simulate Claude creating the project dir and `.jsonl` file after `logs -f` already started polling.
            thread::sleep(Duration::from_millis(30));
            fs::create_dir_all(&slug_dir_for_thread).unwrap();
            let mut f = fs::File::create(&claude_jsonl_for_thread).unwrap();
            writeln!(
                f,
                r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"tool_use","name":"Bash","input":{{"command":"cargo check"}}}}]}}}}"#
            )
            .unwrap();
            f.flush().unwrap();

            thread::sleep(Duration::from_millis(30));
            writeln!(
                f,
                r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"Claude check finished."}}]}}}}"#
            )
            .unwrap();
            f.flush().unwrap();

            fs::write(&receipt_for_thread.log_path, "Claude check finished.\n").unwrap();

            let mut done = store_for_thread
                .read_receipt(&receipt_for_thread.run_id)
                .unwrap();
            done.status = RunStatus::Completed;
            done.finished_at = Some("2026-11-29T00:00:06Z".to_string());
            store_for_thread.write_receipt(&done).unwrap();
        });

        let args = LogsArgs {
            run_id: run_id.to_string(),
            follow: true,
            lines: None,
            raw: true,
            parcelle: None,
        };
        let mut out = Vec::new();
        stream_run_logs_with_claude_dir(
            &store,
            &receipt,
            &args,
            &mut out,
            Duration::from_millis(10),
            Some(&claude_projects),
        )
        .unwrap();
        writer.join().unwrap();

        assert_eq!(
            String::from_utf8(out).unwrap(),
            "[Bash] cargo check\nClaude check finished.\n"
        );
        assert_eq!(
            read_inspect_log_tail_in(&receipt, 2, Some(&claude_projects)).unwrap(),
            "[Bash] cargo check\nClaude check finished."
        );
    }

    #[test]
    fn test_stream_run_logs_follow_reconciles_crashed_tmux_and_dead_pid() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();

        // 1. Crashed tmux session during `--follow` flushes remaining lines, marks receipt `Crashed`, and exits.
        let tmux_run_id = "20261129-010004-crashed-tmux";
        let mut tmux_receipt = sample_receipt(&store, tmux_run_id, RunStatus::Running);
        tmux_receipt.tmux_session = "nonexistent-saisonnier-logs-test-session/syrah".to_string();
        tmux_receipt.pid = None;
        fs::write(&tmux_receipt.log_path, "").unwrap();
        fs::write(
            &tmux_receipt.session_path,
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"cargo build"}}]}}
"#,
        )
        .unwrap();
        store.write_receipt(&tmux_receipt).unwrap();

        let args = LogsArgs {
            run_id: tmux_run_id.to_string(),
            follow: true,
            lines: None,
            raw: true,
            parcelle: None,
        };
        let mut out = Vec::new();
        stream_run_logs(
            &store,
            &tmux_receipt,
            &args,
            &mut out,
            Duration::from_millis(10),
        )
        .unwrap();

        assert_eq!(String::from_utf8(out).unwrap(), "[bash] cargo build\n");
        let reconciled_tmux = store.read_receipt(tmux_run_id).unwrap();
        assert_eq!(reconciled_tmux.status, RunStatus::Crashed);
        assert!(reconciled_tmux.finished_at.is_some());
        assert_eq!(
            reconciled_tmux.summary.as_deref(),
            Some("tmux session terminated unexpectedly")
        );
        assert!(reconciled_tmux.seen);

        // 2. Inline worker process terminating unexpectedly mid-follow reconciles to `Crashed` and exits.
        let mut child = std::process::Command::new("sleep")
            .arg("0.05")
            .spawn()
            .unwrap();
        let pid_run_id = "20261129-010005-crashed-pid";
        let mut pid_receipt = sample_receipt(&store, pid_run_id, RunStatus::Running);
        pid_receipt.tmux_session = String::new();
        pid_receipt.pid = Some(child.id());
        fs::write(&pid_receipt.log_path, "worker started\n").unwrap();
        store.write_receipt(&pid_receipt).unwrap();

        let waiter = thread::spawn(move || {
            let _ = child.wait();
        });

        let pid_args = LogsArgs {
            run_id: pid_run_id.to_string(),
            follow: true,
            lines: None,
            raw: true,
            parcelle: None,
        };
        let mut pid_out = Vec::new();
        stream_run_logs(
            &store,
            &pid_receipt,
            &pid_args,
            &mut pid_out,
            Duration::from_millis(10),
        )
        .unwrap();
        waiter.join().unwrap();

        assert_eq!(String::from_utf8(pid_out).unwrap(), "worker started\n");
        let reconciled_pid = store.read_receipt(pid_run_id).unwrap();
        assert_eq!(reconciled_pid.status, RunStatus::Crashed);
        assert!(reconciled_pid.finished_at.is_some());
        assert_eq!(
            reconciled_pid.summary.as_deref(),
            Some("inline worker process terminated unexpectedly")
        );
        assert!(reconciled_pid.seen);
    }
}
