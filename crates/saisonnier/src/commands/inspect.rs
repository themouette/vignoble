use crate::{
    commands::{
        is_same_session_continuation, logs, reconcile_running_receipts, resolve_target, tick,
        ExecutionContext, ResolvedTarget,
    },
    config::EffectiveConfig,
    parcelle,
    store::{
        first_line_preview, format_labels_display, now_unix_secs, short_sha, short_sha_len,
        QueuedTask, RunReceipt, RunTurn,
    },
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, render_markdown};
use git_core::worktree::list_worktrees;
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
        turns: Vec<RunTurn>,
        pending_tasks: Vec<QueuedTask>,
        prompt: Option<String>,
        log_tail: Option<String>,
    },
    Queued {
        task: Box<QueuedTask>,
        #[serde(skip_serializing_if = "Option::is_none")]
        blocked_reason: Option<String>,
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
            receipt.ensure_initial_turn_recorded();
            ctx.store.mark_receipt_seen(&mut receipt);
            let turns = receipt.effective_turns();
            let pending_tasks: Vec<QueuedTask> = ctx
                .store
                .list_tasks()?
                .into_iter()
                .filter(|t| is_same_session_continuation(t, &receipt))
                .collect();
            let prompt = fs::read_to_string(&receipt.prompt_file).ok();
            let log_tail = logs::read_inspect_log_tail(&ctx.config, &receipt, args.lines);

            if args.json {
                let output = InspectOutput::Run {
                    receipt,
                    turns,
                    pending_tasks,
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

            println!("{}", format_run_turns_section(&turns, now_unix_secs()));

            if !pending_tasks.is_empty() {
                println!("{}", format_pending_followups_section(&pending_tasks));
            }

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
            let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
            let blocked_reason = tick::describe_task_branch_collision(ctx, &task, &worktrees);
            if args.json {
                let output = InspectOutput::Queued {
                    task,
                    blocked_reason,
                };
                println!("{}", serde_json::to_string_pretty(&output)?);
                return Ok(());
            }

            let pool_unavailability = if !task.hold
                && task
                    .last_error
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                && blocked_reason.is_none()
            {
                git_core::worktree::describe_pool_unavailability(&ctx.git, &worktrees)
            } else {
                None
            };

            println!(
                "{}",
                format_queued_task_inspect_with_details(
                    &task,
                    &ctx.config,
                    blocked_reason.as_deref(),
                    pool_unavailability.as_deref(),
                )
            );
            return Ok(());
        }
        None => {}
    }

    bail!("No run or queued task found matching '{}'", args.id)
}

#[cfg(test)]
fn format_queued_task_inspect(task: &QueuedTask, config: &EffectiveConfig) -> String {
    format_queued_task_inspect_with_blocked(task, config, None)
}

#[cfg(test)]
fn format_queued_task_inspect_with_blocked(
    task: &QueuedTask,
    config: &EffectiveConfig,
    blocked_reason: Option<&str>,
) -> String {
    format_queued_task_inspect_with_details(task, config, blocked_reason, None)
}

fn format_queued_task_inspect_with_details(
    task: &QueuedTask,
    config: &EffectiveConfig,
    blocked_reason: Option<&str>,
    pool_unavailability: Option<&str>,
) -> String {
    let mut lines = Vec::new();
    let last_error = task
        .last_error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let badge = if last_error.is_some() {
        color_str("⚠ [needs fix]", "orange")
    } else if task.hold {
        color_str("⏸", "yellow")
    } else {
        "•".to_string()
    };
    let status_label = if task.hold {
        "queued (on hold)"
    } else {
        "queued"
    };
    lines.push(format!(
        "{} {} ({})",
        badge,
        color_str(&task.task_id, "bold"),
        color_str(status_label, "yellow")
    ));
    let status_value = match last_error {
        Some(_) => format!("{}  {}", status_label, color_str("⚠ [needs fix]", "orange")),
        None => status_label.to_string(),
    };
    lines.push(format!("  Status:      {}", status_value));
    if let Some(ref title) = task.title {
        lines.push(format!("  Title:       {}", title));
    }
    lines.push(format!("  Hold:        {}", task.hold));
    if let Some(err) = last_error {
        lines.push(format!("  Last error:  {}", color_str(err, "red")));
    } else if !task.hold {
        if let Some(reason) = blocked_reason.map(str::trim).filter(|s| !s.is_empty()) {
            lines.push(format!("  Blocked:     {}", color_str(reason, "orange")));
        } else if let Some(pool_reason) =
            pool_unavailability.map(str::trim).filter(|s| !s.is_empty())
        {
            lines.push(format!(
                "  Pool:        {}",
                color_str(&format!("waiting ({})", pool_reason), "grey")
            ));
        }
    }
    lines.push(format!("  Created:     {}", task.created_at));
    if let Some(ref parent_id) = task.continue_from {
        lines.push(format!("  Continued:   {}", parent_id));
    }
    lines.push(format!(
        "  Branch:      {}",
        task.branch.as_deref().unwrap_or("(auto)")
    ));
    if let Some(ref base) = task.base {
        lines.push(format!("  Base:        {}", base));
    }
    let effective_profile = task
        .profile
        .as_deref()
        .or(config.default_profile.as_deref());
    let profile_name = effective_profile.unwrap_or("(unset)");
    lines.push(format!("  Profile:     {}", profile_name));
    let resolved_model = effective_profile
        .and_then(|p| config.resolve_model(p, task.model.as_deref(), None))
        .or_else(|| {
            task.model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        });
    if let Some(model) = resolved_model {
        lines.push(format!("  Model:       {}", model));
    }
    if !task.labels.is_empty() {
        lines.push(format!(
            "  Labels:      {}",
            format_labels_display(&task.labels)
        ));
    }
    lines.push(format!("\n{}", color_str("Prompt:", "bold")));
    lines.push(render_markdown(task.prompt.trim_end()));
    lines.join("\n")
}

fn format_turn_location(turn: &RunTurn) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(host) = turn
        .host_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("host:{}", host));
    }
    if let Some(repo) = turn
        .repo_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("repo:{}", repo));
    }
    if let Some(parcelle) = turn
        .parcelle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("parcelle:{}", parcelle));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn format_run_turns_section(turns: &[RunTurn], now_unix_secs: u64) -> String {
    let mut lines = vec![format!(
        "\n{}",
        color_str(&format!("Turns ({}):", turns.len()), "bold")
    )];
    for (idx, turn) in turns.iter().enumerate() {
        let badge = color_str(turn.status.badge(), turn.status.color());
        let status_str = color_str(turn.status.as_str(), turn.status.color());
        let commit_range = match turn.end_sha.as_deref() {
            Some(end) => format!("{}..{}", short_sha(&turn.start_sha), short_sha(end)),
            None => format!("{}..(in progress)", short_sha(&turn.start_sha)),
        };
        let duration = color_str(&turn.duration_label(now_unix_secs), "grey");
        let location = format_turn_location(turn)
            .map(|loc| format!("  {}", color_str(&format!("[{}]", loc), "grey")))
            .unwrap_or_default();
        let prompt_preview = fs::read_to_string(&turn.prompt_file)
            .ok()
            .map(|text| first_line_preview(&text, 60))
            .filter(|p| !p.is_empty())
            .map(|p| format!("  \"{}\"", p))
            .unwrap_or_default();
        lines.push(format!(
            "  #{} {} {}  [{}]  {}  {}  ({})  {}{}{}",
            idx + 1,
            badge,
            color_str(&turn.turn_id, "cyan"),
            turn.kind.as_str(),
            status_str,
            color_str(&turn.cep, "green"),
            commit_range,
            duration,
            location,
            prompt_preview
        ));
    }
    lines.join("\n")
}

fn format_pending_followups_section(pending_tasks: &[QueuedTask]) -> String {
    if pending_tasks.is_empty() {
        return String::new();
    }
    let mut lines = vec![format!("\n{}", color_str("Pending follow-up:", "bold"))];
    for task in pending_tasks {
        let last_error = task
            .last_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let badge = if last_error.is_some() {
            color_str("⚠ [needs fix]", "orange")
        } else if task.hold {
            color_str("⏸", "yellow")
        } else {
            "•".to_string()
        };
        let status_label = if task.hold {
            color_str("queued (on hold)", "yellow")
        } else {
            "queued".to_string()
        };
        let preview_source = task
            .title
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or(&task.prompt);
        let preview = first_line_preview(preview_source, 60);
        lines.push(format!(
            "  {} {}  {}  \"{}\"",
            badge,
            color_str(&task.task_id, "cyan"),
            status_label,
            preview
        ));
        if let Some(err) = last_error {
            lines.push(format!("    {}", color_str(&format!("↳ {}", err), "red")));
        }
    }
    lines.join("\n")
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

    #[test]
    fn test_format_queued_task_inspect_includes_needs_fix_and_last_error_only_when_present() {
        let config = EffectiveConfig::default();

        let mut held_task = QueuedTask::sample_for_test("20261202-0001-held", "Fix bug");
        held_task.hold = true;
        let held_rendered = format_queued_task_inspect(&held_task, &config);
        assert!(held_rendered.contains("Status:      queued (on hold)"));
        assert!(held_rendered.contains("Hold:        true"));
        assert!(!held_rendered.contains("⚠ [needs fix]"));
        assert!(!held_rendered.contains("Last error:"));
        let held_json = serde_json::to_value(InspectOutput::Queued {
            task: Box::new(held_task.clone()),
            blocked_reason: None,
        })
        .unwrap();
        assert!(held_json["task"].get("last_error").is_none());
        assert!(held_json.get("blocked_reason").is_none());

        let mut whitespace_task = held_task.clone();
        whitespace_task.last_error = Some("   ".to_string());
        let whitespace_rendered = format_queued_task_inspect(&whitespace_task, &config);
        assert!(!whitespace_rendered.contains("⚠ [needs fix]"));
        assert!(!whitespace_rendered.contains("Last error:"));

        let mut error_task = held_task;
        error_task.last_error =
            Some("Unknown profile 'bogus'. Configure [saisonnier.profiles.bogus].".to_string());
        let error_rendered = format_queued_task_inspect(&error_task, &config);
        assert!(error_rendered.contains("Status:      queued (on hold)"));
        assert!(error_rendered.contains("⚠ [needs fix]"));
        assert!(error_rendered.contains("Last error:"));
        assert!(error_rendered
            .contains("Unknown profile 'bogus'. Configure [saisonnier.profiles.bogus]."));
        let error_json = serde_json::to_value(InspectOutput::Queued {
            task: Box::new(error_task),
            blocked_reason: None,
        })
        .unwrap();
        assert_eq!(
            error_json["task"]["last_error"],
            "Unknown profile 'bogus'. Configure [saisonnier.profiles.bogus]."
        );

        let mut ready_task = QueuedTask::sample_for_test("20261202-0000-ready", "Ready task");
        ready_task.branch = Some("main".to_string());
        let blocked_reason =
            "branch 'main' is checked out in worktree 'my-repo' (main worktree)".to_string();
        let blocked_rendered = format_queued_task_inspect_with_blocked(
            &ready_task,
            &config,
            Some(blocked_reason.as_str()),
        );
        let blocked_plain = console::strip_ansi_codes(&blocked_rendered);
        assert!(blocked_plain.contains(
            "  Blocked:     branch 'main' is checked out in worktree 'my-repo' (main worktree)"
        ));
        let blocked_json = serde_json::to_value(InspectOutput::Queued {
            task: Box::new(ready_task),
            blocked_reason: Some(blocked_reason.clone()),
        })
        .unwrap();
        assert_eq!(blocked_json["blocked_reason"], blocked_reason);
        let tmp = tempfile::TempDir::new().unwrap();
        let p1 = tmp.path().join("turn1.prompt.md");
        let p2 = tmp.path().join("turn2.prompt.md");
        fs::write(&p1, "Implement initial feature\nMore details").unwrap();
        fs::write(&p2, "Address code review feedback").unwrap();

        let mut receipt = RunReceipt::sample_for_test(
            "20261204-0100-run1",
            "syrah",
            "feat/inspect-turns",
            crate::store::RunStatus::Completed,
        );
        receipt.prompt_file = p1.clone();
        receipt.end_sha = Some("2222222222222222222222222222222222222222".to_string());
        receipt.started_at = "1970-01-01T00:00:00Z".to_string();
        receipt.finished_at = Some("1970-01-01T00:00:15Z".to_string());
        receipt.ensure_initial_turn_recorded();
        receipt.turns.push(RunTurn {
            turn_id: "20261204-0101-turn2".to_string(),
            task_id: "20261204-0101-task2".to_string(),
            kind: crate::store::TurnKind::Send,
            cep: "merlot".to_string(),
            parcelle: None,
            host_key: None,
            repo_key: None,
            model: Some("opus".to_string()),
            prompt_file: p2,
            log_path: tmp.path().join("turn2.log"),
            start_sha: "2222222222222222222222222222222222222222".to_string(),
            end_sha: Some("3333333333333333333333333333333333333333".to_string()),
            started_at: "1970-01-01T00:00:20Z".to_string(),
            finished_at: Some("1970-01-01T00:01:05Z".to_string()),
            exit_code: Some(0),
            status: crate::store::RunStatus::Completed,
            summary: Some("Updated tests".to_string()),
        });

        let turns = receipt.effective_turns();
        let turns_rendered = format_run_turns_section(&turns, 100);
        let turns_plain = console::strip_ansi_codes(&turns_rendered);
        assert!(turns_plain.contains("Turns (2):"));
        assert!(turns_plain.contains("#1"));
        assert!(turns_plain.contains("20261204-0100-run1"));
        assert!(turns_plain.contains("[run]"));
        assert!(turns_plain.contains("1111111..2222222"));
        assert!(turns_plain.contains("15s  \"Implement initial feature\""));
        assert!(turns_plain.contains("#2"));
        assert!(turns_plain.contains("20261204-0101-turn2"));
        assert!(turns_plain.contains("[send]"));
        assert!(turns_plain.contains("merlot"));
        assert!(turns_plain.contains("2222222..3333333"));
        assert!(turns_plain.contains("45s  \"Address code review feedback\""));
        assert!(!turns_plain.contains("host:"));
        assert!(!turns_plain.contains("repo:"));
        assert!(!turns_plain.contains("parcelle:"));

        receipt.turns[0].host_key = Some("local".to_string());
        receipt.turns[0].repo_key = Some("github.com/owner/web-ui".to_string());
        receipt.turns[1].parcelle = Some("devbox/web-ui".to_string());
        receipt.turns[1].host_key = Some("devbox".to_string());
        receipt.turns[1].repo_key = Some("github.com/owner/web-ui".to_string());
        let turns = receipt.effective_turns();
        let located_rendered = format_run_turns_section(&turns, 100);
        let located_plain = console::strip_ansi_codes(&located_rendered);
        assert!(located_plain
            .contains("[host:local repo:github.com/owner/web-ui]  \"Implement initial feature\""));
        assert!(located_plain.contains(
            "[host:devbox repo:github.com/owner/web-ui parcelle:devbox/web-ui]  \"Address code review feedback\""
        ));

        let mut pending = QueuedTask::sample_for_test("20261204-0102-next", "Final polish prompt");
        pending.continue_from = Some(receipt.run_id.clone());
        pending.hold = true;
        pending.last_error = Some("CEP pool full".to_string());
        let pending_rendered = format_pending_followups_section(std::slice::from_ref(&pending));
        assert!(pending_rendered.contains("Pending follow-up:"));
        assert!(pending_rendered.contains("20261204-0102-next"));
        assert!(pending_rendered.contains("⚠ [needs fix]"));
        assert!(pending_rendered.contains("queued (on hold)"));
        assert!(pending_rendered.contains("\"Final polish prompt\""));
        assert!(pending_rendered.contains("↳ CEP pool full"));

        let run_json = serde_json::to_value(InspectOutput::Run {
            receipt: Box::new(receipt),
            turns,
            pending_tasks: vec![pending],
            prompt: Some("Address code review feedback".to_string()),
            log_tail: Some("tail".to_string()),
        })
        .unwrap();
        assert_eq!(run_json["kind"], "run");
        assert_eq!(run_json["turns"].as_array().unwrap().len(), 2);
        assert!(run_json["turns"][0].get("parcelle").is_none());
        assert_eq!(run_json["turns"][0]["host_key"], "local");
        assert_eq!(run_json["turns"][0]["repo_key"], "github.com/owner/web-ui");
        assert_eq!(run_json["turns"][1]["parcelle"], "devbox/web-ui");
        assert_eq!(run_json["turns"][1]["host_key"], "devbox");
        assert_eq!(run_json["turns"][1]["repo_key"], "github.com/owner/web-ui");
        assert_eq!(run_json["pending_tasks"].as_array().unwrap().len(), 1);
        assert_eq!(
            run_json["pending_tasks"][0]["task_id"],
            "20261204-0102-next"
        );
    }
}
