use crate::{
    commands::{
        logs, reconcile_running_receipts, resolve_target, ExecutionContext, ResolvedTarget,
    },
    parcelle,
    store::{format_labels_display, short_sha_len, QueuedTask, RunReceipt},
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, render_markdown};
use serde::Serialize;
use std::fs;

#[derive(Args, Debug, Clone)]
pub struct InspectArgs {
    /// Target cep, branch, run ID, or queued task ID to inspect
    pub id: String,

    /// Number of trailing log lines to display
    #[arg(short = 'n', long = "lines", default_value_t = 50)]
    pub lines: usize,

    /// Output machine-readable JSON
    #[arg(long = "json")]
    pub json: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum InspectOutput {
    Run {
        receipt: Box<RunReceipt>,
        prompt: Option<String>,
        log_tail: Option<String>,
    },
    Queued {
        task: Box<QueuedTask>,
    },
}

pub fn execute(ctx: &ExecutionContext, args: &InspectArgs) -> Result<()> {
    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec![
            "inspect".to_string(),
            args.id.clone(),
            "--lines".to_string(),
            args.lines.to_string(),
        ];
        if args.json {
            forwarded.push("--json".to_string());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    let resolved = {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;
        resolve_target(ctx, &args.id)?
    };

    match resolved {
        Some(ResolvedTarget::Run(mut receipt)) => {
            let was_unseen = receipt.status != crate::store::RunStatus::Running && !receipt.seen;
            ctx.store.mark_receipt_seen(&mut receipt);
            let prompt = fs::read_to_string(&receipt.prompt_file).ok();
            let log_tail = logs::read_inspect_log_tail(&ctx.config, &receipt, args.lines);

            if args.json {
                let output = InspectOutput::Run {
                    receipt,
                    prompt,
                    log_tail,
                };
                println!("{}", serde_json::to_string_pretty(&output)?);
                return Ok(());
            }

            let badge = color_str(receipt.status.badge(), receipt.status.color());
            let status_str = color_str(receipt.status.as_str(), receipt.status.color());
            let unread_suffix = if was_unseen {
                format!(" {}", cli_core::ui::RUN_UNREAD_SYMBOL)
            } else {
                String::new()
            };
            println!(
                "{} {} ({}){}",
                badge,
                color_str(&receipt.run_id, "bold"),
                status_str,
                unread_suffix
            );
            println!("  Task ID:     {}", receipt.task_id);
            if let Some(ref title) = receipt.title {
                println!("  Title:       {}", title);
            }
            if let Some(ref parent_id) = receipt.continue_from {
                println!("  Continued:   {}", parent_id);
            }
            println!("  Cep:         {}", color_str(&receipt.cep, "cyan"));
            println!("  Branch:      {}", receipt.branch);
            if let Some(ref base) = receipt.base {
                println!("  Base:        {}", base);
            }
            let commit_range = match receipt.end_sha.as_deref() {
                Some(end) => format!(
                    "{}..{}",
                    short_sha_len(&receipt.start_sha, 12),
                    short_sha_len(end, 12)
                ),
                None => format!("{}..(in progress)", short_sha_len(&receipt.start_sha, 12)),
            };
            println!("  Commits:     {}", commit_range);
            println!("  Profile:     {}", receipt.profile);
            if let Some(ref model) = receipt.model {
                println!("  Model:       {}", model);
            }
            if !receipt.labels.is_empty() {
                println!("  Labels:      {}", format_labels_display(&receipt.labels));
            }
            if !receipt.pr_urls.is_empty() {
                println!("  PRs:         {}", receipt.pr_urls.join(", "));
            }
            println!("  Started:     {}", receipt.started_at);
            if let Some(ref finished) = receipt.finished_at {
                println!("  Finished:    {}", finished);
            }
            if let Some(code) = receipt.exit_code {
                println!("  Exit code:   {}", code);
            }
            if let Some(ref summary) = receipt.summary {
                println!("{}", format_inspect_summary(summary));
            }
            println!("  Log:         {}", receipt.log_path.display());
            let display_session_path = logs::resolve_session_jsonl_path(&ctx.config, &receipt)
                .unwrap_or_else(|| receipt.session_path.clone());
            println!(
                "  Session:     {} ({})",
                display_session_path.display(),
                receipt.session_id
            );

            if let Some(ref text) = prompt {
                println!("\n{}", color_str("Prompt:", "bold"));
                println!("{}", render_markdown(text.trim_end()));
            }

            if let Some(ref tail) = log_tail {
                println!(
                    "\n{}",
                    color_str(&format!("Log tail (last {} lines):", args.lines), "bold")
                );
                if tail.trim().is_empty() {
                    println!("  (empty)");
                } else {
                    println!("{}", render_markdown(tail));
                }
            }

            return Ok(());
        }
        Some(ResolvedTarget::Queued(task)) => {
            if args.json {
                let output = InspectOutput::Queued { task };
                println!("{}", serde_json::to_string_pretty(&output)?);
                return Ok(());
            }

            let badge = if task.hold {
                color_str("⏸", "yellow")
            } else {
                "•".to_string()
            };
            let status_label = if task.hold {
                "queued (on hold)"
            } else {
                "queued"
            };
            println!(
                "{} {} ({})",
                badge,
                color_str(&task.task_id, "bold"),
                color_str(status_label, "yellow")
            );
            println!("  Status:      {}", status_label);
            if let Some(ref title) = task.title {
                println!("  Title:       {}", title);
            }
            println!("  Hold:        {}", task.hold);
            println!("  Created:     {}", task.created_at);
            if let Some(ref parent_id) = task.continue_from {
                println!("  Continued:   {}", parent_id);
            }
            println!(
                "  Branch:      {}",
                task.branch.as_deref().unwrap_or("(auto)")
            );
            if let Some(ref base) = task.base {
                println!("  Base:        {}", base);
            }
            let effective_profile = task
                .profile
                .as_deref()
                .or(ctx.config.default_profile.as_deref());
            let profile_name = effective_profile.unwrap_or("(unset)");
            println!("  Profile:     {}", profile_name);
            let resolved_model = effective_profile
                .and_then(|p| ctx.config.resolve_model(p, task.model.as_deref(), None))
                .or_else(|| {
                    task.model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                });
            if let Some(model) = resolved_model {
                println!("  Model:       {}", model);
            }
            if !task.labels.is_empty() {
                println!("  Labels:      {}", format_labels_display(&task.labels));
            }
            println!("\n{}", color_str("Prompt:", "bold"));
            println!("{}", render_markdown(task.prompt.trim_end()));
            return Ok(());
        }
        None => {}
    }

    bail!("No run or queued task found matching '{}'", args.id)
}

fn format_inspect_summary(summary: &str) -> String {
    let mut lines = summary.lines();
    let Some(first) = lines.next() else {
        return "  Summary:     ".to_string();
    };
    let mut out = format!("  Summary:     {}", first);
    for line in lines {
        if line.trim().is_empty() {
            out.push('\n');
        } else {
            out.push_str("\n               ");
            out.push_str(line);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_inspect_summary_indents_multiline_summary() {
        assert_eq!(format_inspect_summary(""), "  Summary:     ");
        assert_eq!(
            format_inspect_summary("Single line"),
            "  Summary:     Single line"
        );
        assert_eq!(
            format_inspect_summary("Header:\n- Point 1\n\n- Point 2"),
            "  Summary:     Header:\n               - Point 1\n\n               - Point 2"
        );
    }
}
