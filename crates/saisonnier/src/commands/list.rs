use crate::{
    commands::{reconcile_running_receipts, ExecutionContext},
    parcelle,
    store::{
        format_duration, format_labels_display, matches_label_filters, now_unix_secs,
        parse_iso8601_utc_secs, parse_label_filters, QueuedTask, RunReceipt, RunStatus,
    },
    tmux,
};
use anyhow::Result;
use clap::Args;
use cli_core::ui::{color_str, RUN_UNREAD_SYMBOL};
use git_core::worktree::list_agent_markers;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Args, Debug, Clone, Default)]
pub struct ListArgs {
    /// Output machine-readable JSON
    #[arg(long = "json")]
    pub json: bool,

    /// Maximum number of recent runs to display
    #[arg(short = 'n', long = "limit", default_value_t = 20)]
    pub limit: usize,

    /// Show all recent runs (ignores --limit)
    #[arg(short = 'a', long = "all")]
    pub all: bool,

    /// Filter tasks and runs by label (e.g. key:value, key, -key, -key:value)
    #[arg(
        short = 'l',
        long = "label",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub label: Vec<String>,

    /// Show only queued tasks that are currently on hold
    #[arg(long = "held", conflicts_with = "ready")]
    pub held: bool,

    /// Show only queued tasks that are ready to run (not on hold)
    #[arg(long = "ready", conflicts_with = "held")]
    pub ready: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ActiveRunView {
    #[serde(flatten)]
    pub receipt: RunReceipt,
    pub marker: Option<String>,
    pub elapsed_secs: Option<u64>,
    pub attached: bool,
}

#[derive(Debug, Serialize)]
pub struct StatusReport {
    pub queued: Vec<QueuedTask>,
    pub active: Vec<ActiveRunView>,
    pub recent: Vec<RunReceipt>,
}

pub fn execute(ctx: &ExecutionContext, args: &ListArgs) -> Result<()> {
    let label_filters = parse_label_filters(&args.label)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["list".to_string()];
        if args.json {
            forwarded.push("--json".to_string());
        }
        if args.all {
            forwarded.push("--all".to_string());
        } else {
            forwarded.push("--limit".to_string());
            forwarded.push(args.limit.to_string());
        }
        for filter in &args.label {
            forwarded.push("--label".to_string());
            forwarded.push(filter.clone());
        }
        if args.held {
            forwarded.push("--held".to_string());
        }
        if args.ready {
            forwarded.push("--ready".to_string());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;
    }

    let mut queued = ctx.store.list_tasks()?;
    if args.held {
        queued.retain(|task| task.hold);
    } else if args.ready {
        queued.retain(|task| !task.hold);
    }
    if !label_filters.is_empty() {
        queued.retain(|task| matches_label_filters(&task.labels, &label_filters));
    }
    let receipts = ctx.store.list_receipts()?;
    let markers = list_agent_markers(&ctx.git);
    let session_attachments = if receipts
        .iter()
        .any(|r| r.status == RunStatus::Running && !r.tmux_session.is_empty())
    {
        tmux::list_session_attachments()
    } else {
        std::collections::HashMap::new()
    };
    let now = now_unix_secs();

    let mut active = Vec::new();
    let mut recent = Vec::new();
    for receipt in receipts {
        if !label_filters.is_empty() && !matches_label_filters(&receipt.labels, &label_filters) {
            continue;
        }
        if receipt.status == RunStatus::Running {
            let marker = markers.get(&receipt.cep).cloned();
            let elapsed_secs =
                parse_iso8601_utc_secs(&receipt.started_at).map(|start| now.saturating_sub(start));
            let attached = !receipt.tmux_session.is_empty()
                && session_attachments
                    .get(&receipt.tmux_session)
                    .copied()
                    .unwrap_or(false);
            active.push(ActiveRunView {
                receipt,
                marker,
                elapsed_secs,
                attached,
            });
        } else {
            recent.push(receipt);
        }
    }

    if !args.all && recent.len() > args.limit {
        recent.truncate(args.limit);
    }

    if args.json {
        let report = StatusReport {
            queued,
            active,
            recent,
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    sort_active_runs_by_attention(&mut active);

    if queued.is_empty() && active.is_empty() && recent.is_empty() {
        println!("No queued tasks, active saisonniers, or past runs.");
        return Ok(());
    }

    let mut printed_section = false;

    if !active.is_empty() {
        println!("{}", color_str("Active saisonniers:", "bold"));
        for item in &active {
            let r = &item.receipt;
            let marker = item.marker.as_deref().unwrap_or("🤖");
            let elapsed = item
                .elapsed_secs
                .map(format_duration)
                .unwrap_or_else(|| "-".to_string());
            let profile_label = match r.model.as_deref() {
                Some(model) => format!("{}:{}", r.profile, model),
                None => r.profile.clone(),
            };
            let labels_suffix = format_labels_suffix(&r.labels);
            let attachment_label = if item.attached {
                color_str("👀 attached", "cyan")
            } else {
                color_str("detached", "grey")
            };
            println!(
                "  {} {}  {}  {}  [{}]{}  {}  {}",
                marker,
                color_str(&r.run_id, "cyan"),
                color_str(&r.cep, "green"),
                r.branch,
                profile_label,
                labels_suffix,
                attachment_label,
                color_str(&elapsed, "grey"),
            );
        }
        printed_section = true;
    }

    if !queued.is_empty() {
        if printed_section {
            println!();
        }
        println!("{}", color_str("Queued tasks:", "bold"));
        for task in &queued {
            let branch = task.branch.as_deref().unwrap_or("(auto)");
            let effective_profile = task
                .profile
                .as_deref()
                .or(ctx.config.default_profile.as_deref());
            let profile = effective_profile.unwrap_or("(unset)");
            let resolved_model = effective_profile
                .and_then(|p| ctx.config.resolve_model(p, task.model.as_deref(), None))
                .or_else(|| {
                    task.model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                });
            let profile_label = match resolved_model.as_deref() {
                Some(model) => format!("{}:{}", profile, model),
                None => profile.to_string(),
            };
            let badge = if task.hold {
                color_str("⏸", "yellow")
            } else {
                "•".to_string()
            };
            let hold_suffix = if task.hold {
                format!("  {}", color_str("(on hold)", "yellow"))
            } else {
                String::new()
            };
            let labels_suffix = format_labels_suffix(&task.labels);
            let preview_source = task
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or(&task.prompt);
            let preview = prompt_preview(preview_source, 60);
            println!(
                "  {} {}  {}  [{}]{}{}  {}",
                badge,
                color_str(&task.task_id, "cyan"),
                color_str(branch, "yellow"),
                profile_label,
                hold_suffix,
                labels_suffix,
                color_str(&preview, "grey"),
            );
        }
        printed_section = true;
    }

    if !recent.is_empty() {
        if printed_section {
            println!();
        }
        println!("{}", color_str("Recent runs:", "bold"));
        for r in &recent {
            let unread = if !r.seen {
                format!("{} ", RUN_UNREAD_SYMBOL)
            } else {
                "  ".to_string()
            };
            let badge = color_str(r.status.badge(), r.status.color());
            let status_label = color_str(&format!("{:<10}", r.status.as_str()), r.status.color());
            let commit_state = format_commit_state(r);
            let labels_suffix = format_labels_suffix(&r.labels);
            let duration = format_run_duration(r);
            println!(
                "  {}{} {}  {}  {}  {}  ({}){}  {}",
                unread,
                badge,
                color_str(&r.run_id, "cyan"),
                status_label,
                color_str(&r.cep, "green"),
                r.branch,
                commit_state,
                labels_suffix,
                color_str(&duration, "grey"),
            );
        }
    }

    Ok(())
}

fn format_labels_suffix(labels: &BTreeMap<String, String>) -> String {
    if labels.is_empty() {
        String::new()
    } else {
        format!(
            "  [{}]",
            color_str(&format_labels_display(labels), "magenta")
        )
    }
}

fn prompt_preview(prompt: &str, max_chars: usize) -> String {
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut out: String = first_line.chars().take(max_chars).collect();
    if first_line.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

fn format_commit_state(receipt: &RunReceipt) -> String {
    let start_short = short_sha(&receipt.start_sha);
    match receipt.end_sha.as_deref() {
        Some(end) if end != receipt.start_sha => {
            format!("{}..{}", start_short, short_sha(end))
        }
        Some(_) => "no commits".to_string(),
        None => "no end sha".to_string(),
    }
}

fn short_sha(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

fn marker_attention_priority(marker: Option<&str>) -> u8 {
    match marker.unwrap_or("🤖") {
        "❓" => 0,
        "💬" => 1,
        "🤖" => 2,
        _ => 3,
    }
}

fn sort_active_runs_by_attention(active: &mut [ActiveRunView]) {
    active.sort_by(|a, b| {
        marker_attention_priority(a.marker.as_deref())
            .cmp(&marker_attention_priority(b.marker.as_deref()))
            .then_with(|| b.receipt.run_id.cmp(&a.receipt.run_id))
    });
}

fn format_run_duration(receipt: &RunReceipt) -> String {
    let start = parse_iso8601_utc_secs(&receipt.started_at);
    let end = receipt
        .finished_at
        .as_deref()
        .and_then(parse_iso8601_utc_secs);
    match (start, end) {
        (Some(s), Some(e)) => format_duration(e.saturating_sub(s)),
        _ => "-".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SCHEMA_VERSION;
    use std::path::PathBuf;

    fn sample_active_view(run_id: &str, cep: &str, marker: Option<&str>) -> ActiveRunView {
        ActiveRunView {
            receipt: RunReceipt {
                schema_version: SCHEMA_VERSION,
                run_id: run_id.to_string(),
                task_id: format!("{}-task", run_id),
                title: None,
                cep: cep.to_string(),
                branch: format!("feat/{}", cep),
                base: Some("origin/main".to_string()),
                start_sha: "0000000000000000000000000000000000000000".to_string(),
                end_sha: None,
                profile: "pi".to_string(),
                model: None,
                prompt_file: PathBuf::from("/tmp/prompt.md"),
                log_path: PathBuf::from("/tmp/run.log"),
                session_path: PathBuf::from("/tmp/session.jsonl"),
                session_id: "00000000-0000-4000-8000-000000000001".to_string(),
                tmux_session: format!("saisonnier-{}", run_id),
                pid: None,
                started_at: "2026-11-30T00:00:00Z".to_string(),
                finished_at: None,
                exit_code: None,
                status: RunStatus::Running,
                summary: None,
                seen: false,
                labels: Default::default(),
                interactive: true,
                continue_from: None,
            },
            marker: marker.map(str::to_string),
            elapsed_secs: Some(10),
            attached: false,
        }
    }

    #[test]
    fn test_sort_active_runs_orders_blocked_then_waiting_then_working_with_newest_first() {
        let mut active = vec![
            sample_active_view("20261130-010000-work1", "syrah", Some("🤖")),
            sample_active_view("20261130-020000-wait1", "merlot", Some("💬")),
            sample_active_view("20261130-030000-work2", "pinot", None),
            sample_active_view("20261130-040000-block1", "gamay", Some("❓")),
            sample_active_view("20261130-050000-wait2", "chenin", Some("💬")),
        ];

        sort_active_runs_by_attention(&mut active);

        let ordered_ids: Vec<&str> = active.iter().map(|v| v.receipt.run_id.as_str()).collect();
        assert_eq!(
            ordered_ids,
            vec![
                "20261130-040000-block1",
                "20261130-050000-wait2",
                "20261130-020000-wait1",
                "20261130-030000-work2",
                "20261130-010000-work1",
            ]
        );
    }
}
