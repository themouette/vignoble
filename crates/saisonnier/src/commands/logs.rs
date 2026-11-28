use crate::{commands::ExecutionContext, parcelle, store::RunStatus};
use anyhow::{anyhow, Context, Result};
use clap::Args;
use cli_core::ui::render_markdown;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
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

    let mut receipt = ctx
        .store
        .find_receipt(&args.run_id)?
        .ok_or_else(|| anyhow!("No run receipt found matching '{}'", args.run_id))?;
    ctx.store.mark_receipt_seen(&mut receipt);

    let initial_content = if receipt.log_path.is_file() {
        fs::read_to_string(&receipt.log_path)
            .with_context(|| format!("Failed to read log file {}", receipt.log_path.display()))?
    } else {
        String::new()
    };

    let mut offset = initial_content.len() as u64;
    let to_print = match args.lines {
        Some(n) => tail_lines_with_newline(&initial_content, n),
        None => initial_content,
    };

    if !to_print.is_empty() {
        write_log_chunk(&to_print, args.raw)?;
    }

    if !args.follow {
        return Ok(());
    }

    let mut pending = String::new();

    loop {
        read_new_bytes(&receipt.log_path, &mut offset, &mut pending);
        flush_ready_markdown(&mut pending, args.raw, false)?;

        let mut current = ctx.store.read_receipt(&receipt.run_id)?;
        if current.status != RunStatus::Running {
            read_new_bytes(&receipt.log_path, &mut offset, &mut pending);
            flush_ready_markdown(&mut pending, args.raw, true)?;
            ctx.store.mark_receipt_seen(&mut current);
            break;
        }

        thread::sleep(Duration::from_millis(150));
    }

    Ok(())
}

fn read_new_bytes(path: &std::path::Path, offset: &mut u64, pending: &mut String) {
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

fn flush_ready_markdown(pending: &mut String, raw: bool, force_all: bool) -> Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    if raw || force_all {
        let chunk = std::mem::take(pending);
        return write_log_chunk(&chunk, raw);
    }
    let Some(last_newline) = pending.rfind('\n') else {
        return Ok(());
    };
    let complete_lines = &pending[..=last_newline];
    if has_unclosed_code_fence(complete_lines) {
        return Ok(());
    }
    let chunk: String = pending.drain(..=last_newline).collect();
    write_log_chunk(&chunk, false)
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

fn write_log_chunk(chunk: &str, raw: bool) -> Result<()> {
    let output = if raw {
        chunk.to_string()
    } else {
        render_markdown(chunk)
    };
    let mut stdout = io::stdout();
    stdout.write_all(output.as_bytes())?;
    stdout.flush()?;
    Ok(())
}

fn tail_lines_with_newline(content: &str, max_lines: usize) -> String {
    if max_lines == 0 || content.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let mut joined = lines[start..].join("\n");
    if content.ends_with('\n') && !joined.is_empty() {
        joined.push('\n');
    }
    joined
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // Incomplete line without newline is kept buffered when not raw/forced.
        let mut pending = "partial line without newline".to_string();
        flush_ready_markdown(&mut pending, false, false).unwrap();
        assert_eq!(pending, "partial line without newline");

        // Complete lines inside an unclosed code fence stay buffered until fence closes.
        let mut fenced = "```rust\nfn main() {}\n".to_string();
        flush_ready_markdown(&mut fenced, false, false).unwrap();
        assert_eq!(fenced, "```rust\nfn main() {}\n");

        // Once the closing fence and newline arrive, complete lines flush and trailing partial stays.
        fenced.push_str("```\ntrailing partial");
        flush_ready_markdown(&mut fenced, false, false).unwrap();
        assert_eq!(fenced, "trailing partial");

        // force_all flushes remaining partial content.
        flush_ready_markdown(&mut fenced, false, true).unwrap();
        assert!(fenced.is_empty());

        // raw mode flushes immediately even without a trailing newline.
        let mut raw_buf = "raw partial".to_string();
        flush_ready_markdown(&mut raw_buf, true, false).unwrap();
        assert!(raw_buf.is_empty());
    }
}
