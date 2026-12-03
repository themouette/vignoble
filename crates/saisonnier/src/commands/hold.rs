use crate::{
    commands::{
        find_worktree_owned_by_run, is_receipt_process_alive, reconcile_running_receipts,
        resolve_filtered_targets,
        tick::{self, TickArgs},
        ExecutionContext, TargetScope,
    },
    parcelle,
    store::{
        generate_sortable_id, now_iso8601_utc, parse_label_filters, QueuedTask, RunReceipt,
        RunStatus, SCHEMA_VERSION,
    },
    tmux,
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{
    color_str, AGENT_BLOCKED_SYMBOL, AGENT_WAITING_SYMBOL, AGENT_WARNING_SYMBOL, GREEN_TICK_SYMBOL,
};
use git_core::worktree::{
    clear_agent_marker, clear_pause_request, detach_worktree_head_with_retry, get_agent_marker,
    list_worktrees, set_agent_marker, set_pause_request, snapshot_and_clean_worktree,
    unlock_worktree, worktree_head_sha,
};
use std::fs;
use std::time::{Duration, Instant};

#[derive(Args, Debug, Clone)]
pub struct HoldArgs {
    /// Target cep(s), branch(es), queued task ID(s), or active run ID(s) to put on hold
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Match queued tasks and active runs by label filter (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(
        short = 'f',
        long = "filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

    /// Interrupt active workers immediately instead of waiting for a cooperative checkpoint
    #[arg(long = "now", visible_alias = "immediate")]
    pub now: bool,

    /// Maximum seconds to wait for a cooperative checkpoint before interrupting
    #[arg(long = "timeout", default_value_t = 30)]
    pub timeout: u64,

    /// Do not trigger `saisonnier tick` after releasing a paused worker's cep
    #[arg(long = "no-tick")]
    pub no_tick: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

impl Default for HoldArgs {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            filter: Vec::new(),
            now: false,
            timeout: 30,
            no_tick: false,
            parcelle: None,
        }
    }
}

#[derive(Args, Debug, Clone, Default)]
pub struct UnholdArgs {
    /// Queued task ID(s), paused run ID(s), or target branch name(s) to unhold
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Match queued tasks by label filter (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(
        short = 'f',
        long = "filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

    /// Release hold without immediately running tick
    #[arg(long = "no-tick")]
    pub no_tick: bool,

    /// Execute claimed tasks inline instead of spawning detached tmux sessions
    #[arg(long = "inline")]
    pub inline: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

pub(crate) fn has_reached_cooperative_checkpoint(
    ctx: &ExecutionContext,
    receipt: &RunReceipt,
) -> bool {
    if !is_receipt_process_alive(receipt) {
        return true;
    }
    if let Ok(latest) = ctx.store.read_receipt(&receipt.run_id) {
        if latest.status != RunStatus::Running {
            return true;
        }
    }
    if let Some(marker) = get_agent_marker(&ctx.git, &receipt.cep) {
        let trimmed = marker.trim();
        if trimmed == AGENT_WAITING_SYMBOL || trimmed == AGENT_BLOCKED_SYMBOL {
            return true;
        }
    }
    false
}

fn terminate_running_worker(receipt: &RunReceipt) {
    if !receipt.tmux_session.is_empty() {
        if tmux::is_session_alive(&receipt.tmux_session) {
            let log_is_empty = fs::read_to_string(&receipt.log_path)
                .map(|s| s.trim().is_empty())
                .unwrap_or(true);
            if receipt.interactive || log_is_empty {
                if let Some(captured) = tmux::capture_pane_scrollback(&receipt.tmux_session) {
                    if !captured.trim().is_empty() {
                        if let Some(parent) = receipt.log_path.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        let _ = fs::write(&receipt.log_path, captured);
                    }
                }
            }
            let _ = tmux::kill_session(&receipt.tmux_session);
        }
    } else if let Some(pid) = receipt.pid {
        if pid != std::process::id() && cli_core::is_pid_alive(pid) {
            #[cfg(unix)]
            {
                let _ = std::process::Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }
}

/// Snapshot the worktree, release the cep lock, and enqueue a held continuation task.
/// Callers must hold `tick.lock`.
pub fn finalize_paused_run(
    ctx: &ExecutionContext,
    run_id: &str,
) -> Result<(RunReceipt, QueuedTask)> {
    let mut receipt = ctx.store.read_receipt(run_id)?;
    let existing_task = ctx.store.list_tasks()?.into_iter().find(|t| {
        t.paused_from_run.as_deref() == Some(run_id)
            || (t.hold && t.continue_from.as_deref() == Some(run_id))
    });

    if receipt.status == RunStatus::Paused {
        if let Some(task) = existing_task {
            return Ok((receipt, task));
        }
        let prompt = fs::read_to_string(&receipt.prompt_file).unwrap_or_default();
        let fallback_task = QueuedTask {
            schema_version: SCHEMA_VERSION,
            task_id: generate_sortable_id(),
            created_at: now_iso8601_utc(),
            title: receipt.title.clone(),
            prompt,
            branch: Some(receipt.branch.clone()),
            base: receipt.base.clone(),
            profile: Some(receipt.profile.clone()),
            model: receipt.model.clone(),
            continue_from: Some(receipt.run_id.clone()),
            labels: receipt.labels.clone(),
            hold: true,
            interactive: receipt.interactive,
            paused_stash_sha: receipt.paused_stash_sha.clone(),
            paused_from_run: Some(receipt.run_id.clone()),
            last_error: None,
        };
        return Ok((receipt, fallback_task));
    }

    let mut session_raw = None;
    if let Some(resolved_session_path) =
        crate::agent::resolve_session_jsonl_path(&ctx.config, &receipt)
    {
        if let Ok(raw) = fs::read_to_string(&resolved_session_path) {
            if let Some(minted_id) = crate::agent::extract_session_id_from_jsonl(&raw) {
                if !minted_id.trim().is_empty() {
                    receipt.session_id = minted_id;
                }
            }
            session_raw = Some(raw);
        }
        if resolved_session_path != receipt.session_path
            && resolved_session_path.is_file()
            && !receipt.session_path.is_file()
        {
            if let Some(parent_dir) = receipt.session_path.parent() {
                let _ = fs::create_dir_all(parent_dir);
            }
            let _ = fs::copy(&resolved_session_path, &receipt.session_path);
        }
    }

    let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
    let mut paused_stash_sha = receipt.paused_stash_sha.clone();
    let mut end_sha = None;

    if let Some(wt) = find_worktree_owned_by_run(&worktrees, &receipt) {
        match snapshot_and_clean_worktree(&ctx.git, &wt.path, &receipt.run_id) {
            Ok(stash_sha) => {
                if stash_sha.is_some() {
                    paused_stash_sha = stash_sha;
                }
                end_sha = worktree_head_sha(&ctx.git, &wt.path).ok();
                if let Err(err) = detach_worktree_head_with_retry(&ctx.git, &wt.path)
                    .and_then(|()| unlock_worktree(&ctx.git, &wt.path))
                {
                    let _ = clear_pause_request(&ctx.git, &wt.short_name);
                    let _ = set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL);
                    receipt.pause_requested = false;
                    receipt.pid = None;
                    receipt.paused_stash_sha = paused_stash_sha;
                    receipt.end_sha = end_sha.or(receipt.end_sha);
                    receipt.finished_at = Some(now_iso8601_utc());
                    receipt.status = RunStatus::Dirty;
                    receipt.summary = Some(format!(
                        "Failed to release worktree '{}' while pausing: {}",
                        wt.short_name, err
                    ));
                    let _ = ctx.store.write_receipt(&receipt);
                    return Err(err.into());
                }
                let _ = clear_agent_marker(&ctx.git, &wt.short_name);
                let _ = clear_pause_request(&ctx.git, &wt.short_name);
            }
            Err(err) => {
                let _ = clear_pause_request(&ctx.git, &wt.short_name);
                let _ = set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL);
                receipt.pause_requested = false;
                receipt.pid = None;
                receipt.end_sha = worktree_head_sha(&ctx.git, &wt.path)
                    .ok()
                    .or(receipt.end_sha);
                receipt.finished_at = Some(now_iso8601_utc());
                receipt.status = RunStatus::Dirty;
                receipt.summary = Some(format!(
                    "Failed to snapshot worktree '{}' while pausing: {}",
                    wt.short_name, err
                ));
                let _ = ctx.store.write_receipt(&receipt);
                return Err(err.into());
            }
        }
    } else {
        let _ = clear_pause_request(&ctx.git, &receipt.cep);
    }

    let prompt = fs::read_to_string(&receipt.prompt_file).unwrap_or_default();
    let task = match existing_task {
        Some(mut existing) => {
            if existing.paused_stash_sha.is_none() && paused_stash_sha.is_some() {
                existing.paused_stash_sha = paused_stash_sha.clone();
                ctx.store.write_task(&existing)?;
            }
            existing
        }
        None => {
            let task = QueuedTask {
                schema_version: SCHEMA_VERSION,
                task_id: generate_sortable_id(),
                created_at: now_iso8601_utc(),
                title: receipt.title.clone(),
                prompt,
                branch: Some(receipt.branch.clone()),
                base: receipt.base.clone(),
                profile: Some(receipt.profile.clone()),
                model: receipt.model.clone(),
                continue_from: Some(receipt.run_id.clone()),
                labels: receipt.labels.clone(),
                hold: true,
                interactive: receipt.interactive,
                paused_stash_sha: paused_stash_sha.clone(),
                paused_from_run: Some(receipt.run_id.clone()),
                last_error: None,
            };
            ctx.store.write_task(&task)?;
            task
        }
    };

    let summary = session_raw
        .as_deref()
        .and_then(crate::agent::extract_trailing_assistant_summary_from_session_jsonl)
        .or_else(|| crate::commands::exec::extract_log_summary(&receipt.log_path))
        .or_else(|| {
            session_raw
                .as_deref()
                .and_then(crate::agent::extract_summary_from_session_jsonl)
        })
        .or_else(|| receipt.summary.take())
        .or_else(|| Some("paused by user".to_string()));

    receipt.status = RunStatus::Paused;
    receipt.pause_requested = false;
    receipt.pid = None;
    receipt.paused_stash_sha = paused_stash_sha;
    receipt.end_sha = end_sha.or(receipt.end_sha);
    receipt.finished_at = Some(now_iso8601_utc());
    receipt.summary = summary;
    crate::agent::sync_receipt_pr_urls(&ctx.config, &ctx.git, &mut receipt);
    ctx.store.write_receipt(&receipt)?;

    Ok((receipt, task))
}

pub fn execute_hold(ctx: &ExecutionContext, args: &HoldArgs) -> Result<()> {
    if args.targets.is_empty() && args.filter.is_empty() {
        bail!(
            "No target specified. Provide at least one target (<cep>, <branch>, <task-id>, or <run-id>) or '--filter <FILTER>'."
        );
    }
    let label_filters = parse_label_filters(&args.filter)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["hold".to_string()];
        if args.now {
            forwarded.push("--now".to_string());
        }
        if args.timeout != 30 {
            forwarded.push("--timeout".to_string());
            forwarded.push(args.timeout.to_string());
        }
        if args.no_tick {
            forwarded.push("--no-tick".to_string());
        }
        for filter in &args.filter {
            forwarded.push("--filter".to_string());
            forwarded.push(filter.clone());
        }
        if !args.targets.is_empty() {
            forwarded.push("--".to_string());
            forwarded.extend(args.targets.iter().cloned());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    let running_receipts = {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;
        let matched = resolve_filtered_targets(
            ctx,
            TargetScope::QueuedAndRunning,
            &args.targets,
            &label_filters,
        )?;

        for mut task in matched.tasks {
            task.hold = true;
            ctx.store.write_task(&task)?;
            let branch = task.branch.as_deref().unwrap_or("(auto)");
            println!(
                "{} Held task {} ({})",
                color_str("⏸", "yellow"),
                color_str(&task.task_id, "cyan"),
                color_str(branch, "yellow")
            );
        }

        let mut running = Vec::with_capacity(matched.runs.len());
        for mut receipt in matched.runs {
            receipt.pause_requested = true;
            ctx.store.write_receipt(&receipt)?;
            let _ = set_pause_request(&ctx.git, &receipt.cep, &receipt.run_id);
            running.push(receipt);
        }
        running
    };

    if running_receipts.is_empty() {
        return Ok(());
    }

    if !args.now {
        let deadline = Instant::now() + Duration::from_secs(args.timeout);
        while Instant::now() < deadline {
            if running_receipts
                .iter()
                .all(|r| has_reached_cooperative_checkpoint(ctx, r))
            {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(Duration::from_millis(100).min(remaining));
        }
    }

    for receipt in &running_receipts {
        let still_running = ctx
            .store
            .read_receipt(&receipt.run_id)
            .map(|r| r.status == RunStatus::Running && is_receipt_process_alive(&r))
            .unwrap_or_else(|_| is_receipt_process_alive(receipt));
        if still_running {
            terminate_running_worker(receipt);
        }
    }

    let kill_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < kill_deadline
        && running_receipts.iter().any(|r| {
            ctx.store
                .read_receipt(&r.run_id)
                .map(|latest| {
                    latest.status == RunStatus::Running && is_receipt_process_alive(&latest)
                })
                .unwrap_or_else(|_| is_receipt_process_alive(r))
        })
    {
        std::thread::sleep(Duration::from_millis(50));
    }

    let mut released_any_cep = false;
    {
        let _lock = ctx.store.acquire_tick_lock()?;
        for receipt in &running_receipts {
            let (paused_receipt, held_task) = finalize_paused_run(ctx, &receipt.run_id)?;
            released_any_cep = true;
            println!(
                "{} Paused run {} in worktree {} -> held task {} ({})",
                color_str("⏸", "yellow"),
                color_str(&paused_receipt.run_id, "cyan"),
                color_str(&paused_receipt.cep, "green"),
                color_str(&held_task.task_id, "cyan"),
                color_str(&paused_receipt.branch, "yellow")
            );
        }
    }

    if released_any_cep && !args.no_tick {
        let _ = tick::execute(ctx, &TickArgs::default());
    }

    Ok(())
}

pub fn execute_unhold(ctx: &ExecutionContext, args: &UnholdArgs) -> Result<()> {
    if args.targets.is_empty() && args.filter.is_empty() {
        bail!(
            "No target specified. Provide at least one queued task ID/branch or '--filter <FILTER>'."
        );
    }
    let label_filters = parse_label_filters(&args.filter)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["unhold".to_string()];
        for filter in &args.filter {
            forwarded.push("--filter".to_string());
            forwarded.push(filter.clone());
        }
        if args.no_tick {
            forwarded.push("--no-tick".to_string());
        }
        if args.inline {
            forwarded.push("--inline".to_string());
        }
        if !args.targets.is_empty() {
            forwarded.push("--".to_string());
            forwarded.extend(args.targets.iter().cloned());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    {
        let _lock = ctx.store.acquire_tick_lock()?;
        let matched =
            resolve_filtered_targets(ctx, TargetScope::QueuedOnly, &args.targets, &label_filters)?;

        for mut task in matched.tasks {
            task.hold = false;
            task.last_error = None;
            ctx.store.write_task(&task)?;
            let branch = task.branch.as_deref().unwrap_or("(auto)");
            println!(
                "{}Unheld task {} ({})",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(&task.task_id, "cyan"),
                color_str(branch, "yellow")
            );
        }
    }

    if !args.no_tick {
        tick::execute(
            ctx,
            &TickArgs {
                model: None,
                parcelle: None,
                inline: args.inline,
            },
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_execute_unhold_clears_hold_and_last_error() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let git = git_core::GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();

        let store =
            crate::store::VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();

        let mut task = QueuedTask::sample_for_test("20261202-0001-held", "Fix issue");
        task.hold = true;
        task.last_error = Some("Unknown profile 'bogus'".to_string());
        store.write_task(&task).unwrap();

        let ctx = ExecutionContext {
            git,
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: crate::config::EffectiveConfig::default(),
        };

        execute_unhold(
            &ctx,
            &UnholdArgs {
                targets: vec![task.task_id.clone()],
                no_tick: true,
                ..UnholdArgs::default()
            },
        )
        .unwrap();

        let updated = store.find_task(&task.task_id).unwrap().unwrap();
        assert!(!updated.hold);
        assert_eq!(updated.last_error, None);
    }
}
