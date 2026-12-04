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
use cli_core::ui::{color_str, AGENT_WAITING_SYMBOL, AGENT_WARNING_SYMBOL, GREEN_TICK_SYMBOL};
use git_core::worktree::{
    clear_agent_marker, clear_pause_request, detach_worktree_head_with_retry, get_agent_marker,
    list_worktrees, set_agent_marker, set_pause_request, snapshot_and_clean_worktree,
    unlock_worktree, worktree_head_sha,
};
use serde_json::Value;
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

fn extract_tool_input_object(block: &Value) -> Option<Value> {
    let args_val = block
        .get("input")
        .or_else(|| block.get("arguments"))
        .or_else(|| block.get("args"))
        .or_else(|| {
            block.get("state").and_then(|s| {
                s.get("input")
                    .or_else(|| s.get("arguments"))
                    .or_else(|| s.get("args"))
            })
        })?;
    match args_val {
        Value::Object(_) => Some(args_val.clone()),
        Value::String(raw) => serde_json::from_str::<Value>(raw)
            .ok()
            .filter(Value::is_object),
        _ => None,
    }
}

fn inspect_tool_block_background_delta(block: &Value) -> isize {
    let name = block
        .get("name")
        .or_else(|| block.get("tool"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if matches!(name, "KillShell" | "TaskStop") {
        return -1;
    }
    if name == "Monitor" {
        return 1;
    }
    if let Some(input_obj) = extract_tool_input_object(block) {
        if input_obj.get("run_in_background").and_then(Value::as_bool) == Some(true) {
            return 1;
        }
    }
    0
}

fn apply_background_delta(in_flight: &mut usize, delta: isize) {
    if delta > 0 {
        *in_flight = in_flight.saturating_add(delta as usize);
    } else if delta < 0 {
        *in_flight = in_flight.saturating_sub((-delta) as usize);
    }
}

fn has_in_flight_background_tool_calls(session_raw: &str) -> bool {
    let mut in_flight: usize = 0;

    for line in session_raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let notifications = trimmed.matches("<task-notification>").count();
        if notifications > 0 {
            in_flight = in_flight.saturating_sub(notifications);
        }
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let event_type = val.get("type").and_then(Value::as_str);
        if matches!(
            event_type,
            Some("tool_use" | "toolCall" | "tool_call" | "function_call" | "tool")
        ) {
            apply_background_delta(&mut in_flight, inspect_tool_block_background_delta(&val));
        }
        if let Some(item) = val.get("item") {
            apply_background_delta(&mut in_flight, inspect_tool_block_background_delta(item));
        }
        if let Some(part) = val.get("part") {
            apply_background_delta(&mut in_flight, inspect_tool_block_background_delta(part));
        }

        let msg = val.get("message").unwrap_or(&val);
        if let Some(Value::Array(items)) = msg.get("content") {
            for item in items {
                if matches!(
                    item.get("type").and_then(Value::as_str),
                    Some("tool_use" | "toolCall" | "tool_call" | "function_call" | "tool")
                ) {
                    apply_background_delta(
                        &mut in_flight,
                        inspect_tool_block_background_delta(item),
                    );
                }
            }
        }
        if let Some(Value::Array(tool_calls)) = msg.get("tool_calls") {
            for tc in tool_calls {
                let target = tc.get("function").unwrap_or(tc);
                apply_background_delta(&mut in_flight, inspect_tool_block_background_delta(target));
            }
        }
    }

    in_flight > 0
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
    let Some(marker) = get_agent_marker(&ctx.git, &receipt.cep) else {
        return false;
    };
    if marker.trim() != AGENT_WAITING_SYMBOL {
        return false;
    }
    if let Some(session_path) = crate::agent::resolve_session_jsonl_path(&ctx.config, receipt) {
        if let Ok(raw) = fs::read_to_string(&session_path) {
            if has_in_flight_background_tool_calls(&raw) {
                return false;
            }
        }
    }
    true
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
        let effective_model = crate::agent::resolve_effective_receipt_model(&ctx.config, &receipt);
        let fallback_task = QueuedTask {
            schema_version: SCHEMA_VERSION,
            task_id: generate_sortable_id(),
            created_at: now_iso8601_utc(),
            title: receipt.title.clone(),
            prompt,
            branch: Some(receipt.branch.clone()),
            base: receipt.base.clone(),
            profile: Some(receipt.profile.clone()),
            model: effective_model,
            continue_from: Some(receipt.run_id.clone()),
            labels: receipt.labels.clone(),
            hold: true,
            interactive: receipt.interactive,
            paused_stash_sha: receipt.paused_stash_sha.clone(),
            paused_from_run: Some(receipt.run_id.clone()),
            last_error: None,
        };
        ctx.store.write_task(&fallback_task)?;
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
            if let Some(effective_model) =
                crate::agent::extract_last_session_model_from_jsonl(&raw, receipt.model.as_deref())
            {
                receipt.model = Some(effective_model.clone());
                if let Some(turn) = receipt.active_turn_mut() {
                    turn.model = Some(effective_model);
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
                    let finished_at = now_iso8601_utc();
                    let err_summary = Some(format!(
                        "Failed to release worktree '{}' while pausing: {}",
                        wt.short_name, err
                    ));
                    receipt.pause_requested = false;
                    receipt.pid = None;
                    receipt.paused_stash_sha = paused_stash_sha;
                    receipt.end_sha = end_sha.or(receipt.end_sha);
                    receipt.finished_at = Some(finished_at.clone());
                    receipt.status = RunStatus::Dirty;
                    receipt.summary = err_summary.clone();
                    receipt.finalize_active_turn(
                        RunStatus::Dirty,
                        receipt.end_sha.clone(),
                        Some(finished_at),
                        None,
                        err_summary,
                    );
                    let _ = ctx.store.write_receipt(&receipt);
                    return Err(err.into());
                }
                let _ = clear_agent_marker(&ctx.git, &wt.short_name);
                let _ = clear_pause_request(&ctx.git, &wt.short_name);
            }
            Err(err) => {
                let _ = clear_pause_request(&ctx.git, &wt.short_name);
                let _ = set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL);
                let finished_at = now_iso8601_utc();
                let err_summary = Some(format!(
                    "Failed to snapshot worktree '{}' while pausing: {}",
                    wt.short_name, err
                ));
                receipt.pause_requested = false;
                receipt.pid = None;
                receipt.end_sha = worktree_head_sha(&ctx.git, &wt.path)
                    .ok()
                    .or(receipt.end_sha);
                receipt.finished_at = Some(finished_at.clone());
                receipt.status = RunStatus::Dirty;
                receipt.summary = err_summary.clone();
                receipt.finalize_active_turn(
                    RunStatus::Dirty,
                    receipt.end_sha.clone(),
                    Some(finished_at),
                    None,
                    err_summary,
                );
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

    let finished_at = now_iso8601_utc();
    let resolved_end_sha = end_sha.or(receipt.end_sha.clone());
    receipt.finalize_active_turn(
        RunStatus::Paused,
        resolved_end_sha.clone(),
        Some(finished_at.clone()),
        None,
        summary.clone(),
    );
    receipt.status = RunStatus::Paused;
    receipt.pause_requested = false;
    receipt.pid = None;
    receipt.paused_stash_sha = paused_stash_sha;
    receipt.end_sha = resolved_end_sha;
    receipt.finished_at = Some(finished_at);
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
    let mut finalize_errors = Vec::new();
    {
        let _lock = ctx.store.acquire_tick_lock()?;
        for receipt in &running_receipts {
            match finalize_paused_run(ctx, &receipt.run_id) {
                Ok((paused_receipt, held_task)) => {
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
                Err(err) => {
                    eprintln!(
                        "Warning: failed to finalize paused run '{}': {}",
                        receipt.run_id, err
                    );
                    finalize_errors.push(format!("{}: {}", receipt.run_id, err));
                }
            }
        }
    }

    if released_any_cep && !args.no_tick {
        let _ = tick::execute(ctx, &TickArgs::default());
    }

    if !finalize_errors.is_empty() {
        bail!(
            "Failed to finalize {} held run(s): {}",
            finalize_errors.len(),
            finalize_errors.join("; ")
        );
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

    #[test]
    fn test_has_reached_cooperative_checkpoint_rejects_blocked_marker_and_in_flight_background_tools(
    ) {
        use cli_core::ui::{AGENT_BLOCKED_SYMBOL, AGENT_WORKING_SYMBOL};

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let git = git_core::GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();

        let store =
            crate::store::VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();

        let run_id = "20261202-0010-coop";
        let session_path = store.session_path(run_id);
        let mut receipt =
            RunReceipt::sample_for_test(run_id, "syrah", "feat/coop", RunStatus::Running);
        receipt.pid = Some(std::process::id());
        receipt.session_path = session_path.clone();
        store.write_receipt(&receipt).unwrap();

        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: crate::config::EffectiveConfig::default(),
        };

        // Working (`🤖`) and Blocked (`❓`) markers are not cooperative checkpoints.
        set_agent_marker(&git, "syrah", AGENT_WORKING_SYMBOL).unwrap();
        assert!(!has_reached_cooperative_checkpoint(&ctx, &receipt));

        set_agent_marker(&git, "syrah", AGENT_BLOCKED_SYMBOL).unwrap();
        assert!(!has_reached_cooperative_checkpoint(&ctx, &receipt));

        // Waiting (`💬`) without background tasks is a cooperative checkpoint.
        set_agent_marker(&git, "syrah", AGENT_WAITING_SYMBOL).unwrap();
        assert!(has_reached_cooperative_checkpoint(&ctx, &receipt));

        // In-flight `run_in_background == true` blocks the checkpoint until `<task-notification>`.
        fs::write(
            &session_path,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"sleep 10","run_in_background":true}}]}}"#,
        )
        .unwrap();
        assert!(!has_reached_cooperative_checkpoint(&ctx, &receipt));

        fs::write(
            &session_path,
            concat!(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"sleep 10","run_in_background":true}}]}}"#,
                "\n",
                r#"{"type":"user","message":{"role":"user","content":"<task-notification><status>completed</status></task-notification>"}}"#,
                "\n",
            ),
        )
        .unwrap();
        assert!(has_reached_cooperative_checkpoint(&ctx, &receipt));

        // In-flight `Monitor` tool call blocks the checkpoint until `TaskStop` or `KillShell`.
        fs::write(
            &session_path,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"Monitor","input":{"command":"tail -f app.log"}}]}}"#,
        )
        .unwrap();
        assert!(!has_reached_cooperative_checkpoint(&ctx, &receipt));

        fs::write(
            &session_path,
            concat!(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"Monitor","input":{"command":"tail -f app.log"}}]}}"#,
                "\n",
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t3","name":"TaskStop","input":{"task_id":"t2"}}]}}"#,
                "\n",
            ),
        )
        .unwrap();
        assert!(has_reached_cooperative_checkpoint(&ctx, &receipt));
    }

    #[test]
    fn test_finalize_paused_run_persists_fallback_task_when_missing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let git = git_core::GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();

        let store =
            crate::store::VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();

        let run_id = "20261202-0020-paused";
        let prompt_path = store.write_prompt(run_id, "Resume paused work").unwrap();
        let mut receipt =
            RunReceipt::sample_for_test(run_id, "syrah", "feat/paused", RunStatus::Paused);
        receipt.prompt_file = prompt_path;
        receipt.paused_stash_sha = Some("deadbeef".to_string());
        store.write_receipt(&receipt).unwrap();

        let ctx = ExecutionContext {
            git,
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: crate::config::EffectiveConfig::default(),
        };

        assert!(store.list_tasks().unwrap().is_empty());
        let (_paused_receipt, fallback_task) = finalize_paused_run(&ctx, run_id).unwrap();
        let persisted = store.find_task(&fallback_task.task_id).unwrap();
        assert!(
            persisted.is_some(),
            "fallback_task must be written to queue/"
        );
        let persisted = persisted.unwrap();
        assert!(persisted.hold);
        assert_eq!(persisted.paused_from_run.as_deref(), Some(run_id));
        assert_eq!(persisted.continue_from.as_deref(), Some(run_id));
        assert_eq!(persisted.paused_stash_sha.as_deref(), Some("deadbeef"));
    }

    #[test]
    fn test_execute_hold_multi_target_finalizes_remaining_targets_when_one_fails() {
        use git_core::worktree::{add_worktree_branch, lock_worktree};
        use std::path::PathBuf;

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let git = git_core::GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        git.git(&["add", "README.md"]).unwrap();
        git.git(&["commit", "-m", "initial"]).unwrap();

        let syrah_wt = tmp.path().join("syrah");
        let merlot_wt = tmp.path().join("merlot");
        add_worktree_branch(&git, &syrah_wt, "feat/syrah", true, Some("main")).unwrap();
        add_worktree_branch(&git, &merlot_wt, "feat/merlot", true, Some("main")).unwrap();

        let run1_id = "20261202-0030-run1";
        let run2_id = "20261202-0031-run2";
        lock_worktree(
            &git,
            &syrah_wt,
            Some(&format!("saisonnier:{} (feat/syrah)", run1_id)),
        )
        .unwrap();
        lock_worktree(
            &git,
            &merlot_wt,
            Some(&format!("saisonnier:{} (feat/merlot)", run2_id)),
        )
        .unwrap();

        // Simulate an active rebase in `syrah` so snapshotting `run1` fails, while `merlot` is dirty but cleanable.
        let syrah_git_dir = PathBuf::from(
            git.git(&["-C", syrah_wt.to_str().unwrap(), "rev-parse", "--git-dir"])
                .unwrap(),
        );
        fs::create_dir_all(syrah_git_dir.join("rebase-merge")).unwrap();
        fs::write(syrah_wt.join("README.md"), "rebasing\n").unwrap();
        fs::write(merlot_wt.join("README.md"), "merlot progress\n").unwrap();

        let store =
            crate::store::VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();

        let mut r1 =
            RunReceipt::sample_for_test(run1_id, "syrah", "feat/syrah", RunStatus::Running);
        r1.prompt_file = store.write_prompt(run1_id, "Task 1").unwrap();
        r1.pid = Some(std::process::id());
        store.write_receipt(&r1).unwrap();

        let mut r2 =
            RunReceipt::sample_for_test(run2_id, "merlot", "feat/merlot", RunStatus::Running);
        r2.prompt_file = store.write_prompt(run2_id, "Task 2").unwrap();
        r2.pid = Some(std::process::id());
        store.write_receipt(&r2).unwrap();

        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: crate::config::EffectiveConfig::default(),
        };

        let err = execute_hold(
            &ctx,
            &HoldArgs {
                targets: vec![run1_id.to_string(), run2_id.to_string()],
                now: true,
                no_tick: true,
                ..HoldArgs::default()
            },
        )
        .unwrap_err()
        .to_string();

        assert!(err.contains(run1_id));
        let updated_r1 = store.read_receipt(run1_id).unwrap();
        assert_eq!(updated_r1.status, RunStatus::Dirty);

        let updated_r2 = store.read_receipt(run2_id).unwrap();
        assert_eq!(
            updated_r2.status,
            RunStatus::Paused,
            "second target must still be finalized when first target fails"
        );
        assert!(updated_r2.paused_stash_sha.is_some());
        let tasks = store.list_tasks().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].paused_from_run.as_deref(), Some(run2_id));
    }
}
