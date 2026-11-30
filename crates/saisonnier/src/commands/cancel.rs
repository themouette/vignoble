use crate::{
    commands::{
        is_worktree_owned_by_run, reconcile_running_receipts, resolve_target,
        tick::{self, TickArgs},
        ExecutionContext, ResolvedTarget,
    },
    parcelle,
    store::{
        matches_label_filters, now_iso8601_utc, parse_label_filters, LabelFilter, QueuedTask,
        RunReceipt, RunStatus,
    },
    tmux,
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use git_core::worktree::{
    clear_agent_marker, detach_worktree_head, is_worktree_dirty, list_worktrees, set_agent_marker,
    unlock_worktree,
};

#[derive(Args, Debug, Clone, Default)]
pub struct CancelArgs {
    /// Target cep(s), branch(es), queued task ID(s), or run ID(s) to cancel
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Match queued tasks and active runs by label filter (e.g. key:value, key, -key, -key:value)
    #[arg(
        short = 'l',
        long = "label",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub label: Vec<String>,

    /// Release the cep back to the pool if cancelling a clean running saisonnier
    #[arg(long = "release")]
    pub release: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

struct CancelTargets {
    tasks: Vec<QueuedTask>,
    runs: Vec<RunReceipt>,
}

pub fn execute(ctx: &ExecutionContext, args: &CancelArgs) -> Result<()> {
    if args.targets.is_empty() && args.label.is_empty() {
        bail!(
            "No target specified. Provide at least one target (<cep>, <branch>, <task-id>, or <run-id>) or '--label <FILTER>'."
        );
    }
    let label_filters = parse_label_filters(&args.label)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["cancel".to_string()];
        if args.release {
            forwarded.push("--release".to_string());
        }
        for filter in &args.label {
            forwarded.push("--label".to_string());
            forwarded.push(filter.clone());
        }
        if !args.targets.is_empty() {
            forwarded.push("--".to_string());
            forwarded.extend(args.targets.iter().cloned());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    let _lock = ctx.store.acquire_tick_lock()?;
    reconcile_running_receipts(ctx)?;

    let matched = resolve_matching_targets(ctx, &args.targets, &label_filters)?;

    for task in matched.tasks {
        ctx.store.remove_task(&task.task_id)?;
        println!(
            "{}Removed queued task {}",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&task.task_id, "cyan")
        );
    }

    let mut released_any_cep = false;
    for mut receipt in matched.runs {
        receipt.status = RunStatus::Cancelled;
        receipt.finished_at = Some(now_iso8601_utc());
        receipt.summary = Some("cancelled by user".to_string());
        ctx.store.write_receipt(&receipt)?;

        if !receipt.tmux_session.is_empty() {
            if tmux::is_session_alive(&receipt.tmux_session) {
                let _ = tmux::kill_session(&receipt.tmux_session);
            }
        } else if let Some(pid) = receipt.pid {
            if pid != std::process::id() {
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

        let mut released_cep: Option<String> = None;
        if let Ok(worktrees) = list_worktrees(&ctx.git) {
            if let Some(wt) = worktrees
                .iter()
                .find(|w| {
                    w.short_name == receipt.cep && is_worktree_owned_by_run(w, &receipt.run_id)
                })
                .or_else(|| {
                    worktrees
                        .iter()
                        .find(|w| is_worktree_owned_by_run(w, &receipt.run_id))
                })
            {
                let dirty = is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(true);
                if args.release && !dirty {
                    detach_worktree_head(&ctx.git, &wt.path)?;
                    if wt.locked.is_some() {
                        unlock_worktree(&ctx.git, &wt.path)?;
                    }
                    clear_agent_marker(&ctx.git, &wt.short_name)?;
                    released_cep = Some(wt.short_name.clone());
                } else {
                    set_agent_marker(&ctx.git, &wt.short_name, "⚠️")?;
                }
            }
        }

        if let Some(ref cep_name) = released_cep {
            released_any_cep = true;
            println!(
                "{}Cancelled run {} and released worktree {}",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(&receipt.run_id, "cyan"),
                color_str(cep_name, "green")
            );
        } else {
            println!(
                "{}Cancelled run {} (worktree {} preserved with ⚠️)",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(&receipt.run_id, "cyan"),
                color_str(&receipt.cep, "yellow")
            );
        }
    }

    drop(_lock);

    if released_any_cep {
        let _ = tick::execute(ctx, &TickArgs::default());
    }

    Ok(())
}

fn resolve_matching_targets(
    ctx: &ExecutionContext,
    targets: &[String],
    label_filters: &[LabelFilter],
) -> Result<CancelTargets> {
    let all_tasks = ctx.store.list_tasks()?;

    if targets.is_empty() {
        let tasks: Vec<QueuedTask> = all_tasks
            .into_iter()
            .filter(|t| matches_label_filters(&t.labels, label_filters))
            .collect();
        let runs: Vec<RunReceipt> = ctx
            .store
            .list_receipts()?
            .into_iter()
            .filter(|r| {
                r.status == RunStatus::Running && matches_label_filters(&r.labels, label_filters)
            })
            .collect();

        if tasks.is_empty() && runs.is_empty() {
            bail!("No queued tasks or running saisonniers found matching label filter");
        }
        return Ok(CancelTargets { tasks, runs });
    }

    let mut tasks = Vec::new();
    let mut runs = Vec::new();

    for target in targets {
        match resolve_target(ctx, target)? {
            Some(ResolvedTarget::Queued(task)) => {
                if !label_filters.is_empty() && !matches_label_filters(&task.labels, label_filters)
                {
                    continue;
                }
                if !tasks
                    .iter()
                    .any(|existing: &QueuedTask| existing.task_id == task.task_id)
                {
                    tasks.push(*task);
                }
            }
            Some(ResolvedTarget::Run(receipt)) => {
                if receipt.status == RunStatus::Running {
                    if !label_filters.is_empty()
                        && !matches_label_filters(&receipt.labels, label_filters)
                    {
                        continue;
                    }
                    if !runs
                        .iter()
                        .any(|existing: &RunReceipt| existing.run_id == receipt.run_id)
                    {
                        runs.push(*receipt);
                    }
                } else {
                    let branch_tasks: Vec<&QueuedTask> = all_tasks
                        .iter()
                        .filter(|t| t.branch.as_deref() == Some(target.as_str()))
                        .collect();
                    if !branch_tasks.is_empty() {
                        for task in branch_tasks {
                            if !label_filters.is_empty()
                                && !matches_label_filters(&task.labels, label_filters)
                            {
                                continue;
                            }
                            if !tasks
                                .iter()
                                .any(|existing: &QueuedTask| existing.task_id == task.task_id)
                            {
                                tasks.push(task.clone());
                            }
                        }
                    } else {
                        bail!(
                            "Run '{}' is not running (status: {})",
                            receipt.run_id,
                            receipt.status.as_str()
                        );
                    }
                }
            }
            None => {
                let branch_tasks: Vec<&QueuedTask> = all_tasks
                    .iter()
                    .filter(|t| t.branch.as_deref() == Some(target.as_str()))
                    .collect();
                if !branch_tasks.is_empty() {
                    for task in branch_tasks {
                        if !label_filters.is_empty()
                            && !matches_label_filters(&task.labels, label_filters)
                        {
                            continue;
                        }
                        if !tasks
                            .iter()
                            .any(|existing: &QueuedTask| existing.task_id == task.task_id)
                        {
                            tasks.push(task.clone());
                        }
                    }
                } else {
                    bail!(
                        "No queued task or running saisonnier found matching '{}'",
                        target
                    );
                }
            }
        }
    }

    if tasks.is_empty() && runs.is_empty() {
        bail!("No queued tasks or running saisonniers found matching targets and label filter");
    }

    Ok(CancelTargets { tasks, runs })
}
