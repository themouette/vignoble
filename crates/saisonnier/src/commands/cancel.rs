use crate::{
    commands::{
        find_worktree_owned_by_run, reconcile_running_receipts, resolve_filtered_targets,
        tick::{self, TickArgs},
        try_release_run_worktree, ExecutionContext, TargetScope,
    },
    parcelle,
    store::{now_iso8601_utc, parse_label_filters, RunStatus},
    tmux,
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, AGENT_WARNING_SYMBOL, GREEN_TICK_SYMBOL};
use git_core::worktree::{delete_paused_worktree_ref, list_worktrees, set_agent_marker};

#[derive(Args, Debug, Clone, Default)]
pub struct CancelArgs {
    /// Target cep(s), branch(es), queued task ID(s), or run ID(s) to cancel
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

    /// Release the cep back to the pool if cancelling a clean running saisonnier
    #[arg(long = "release")]
    pub release: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

pub fn execute(ctx: &ExecutionContext, args: &CancelArgs) -> Result<()> {
    if args.targets.is_empty() && args.filter.is_empty() {
        bail!(
            "No target specified. Provide at least one target (<cep>, <branch>, <task-id>, or <run-id>) or '--filter <FILTER>'."
        );
    }
    let label_filters = parse_label_filters(&args.filter)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["cancel".to_string()];
        if args.release {
            forwarded.push("--release".to_string());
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

    let _lock = ctx.store.acquire_tick_lock()?;
    reconcile_running_receipts(ctx)?;

    let matched = resolve_filtered_targets(
        ctx,
        TargetScope::QueuedAndRunning,
        &args.targets,
        &label_filters,
    )?;

    for task in matched.tasks {
        ctx.store.remove_task(&task.task_id)?;
        if let Some(parent_id) = task
            .paused_from_run
            .as_deref()
            .or(task.continue_from.as_deref())
        {
            let still_referenced = ctx.store.list_tasks().unwrap_or_default().iter().any(|t| {
                t.paused_from_run.as_deref() == Some(parent_id)
                    || t.continue_from.as_deref() == Some(parent_id)
            });
            if !still_referenced {
                delete_paused_worktree_ref(&ctx.git, parent_id);
                if let Ok(mut parent) = ctx.store.read_receipt(parent_id) {
                    if parent.paused_stash_sha.take().is_some() {
                        let _ = ctx.store.write_receipt(&parent);
                    }
                }
            }
        }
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

        let released_cep = if args.release {
            try_release_run_worktree(ctx, &receipt, false)
                .ok()
                .flatten()
        } else {
            None
        };
        if released_cep.is_none() {
            if let Ok(worktrees) = list_worktrees(&ctx.git) {
                if let Some(wt) = find_worktree_owned_by_run(&worktrees, &receipt) {
                    set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL)?;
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
                "{}Cancelled run {} (worktree {} preserved with {})",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(&receipt.run_id, "cyan"),
                color_str(&receipt.cep, "yellow"),
                AGENT_WARNING_SYMBOL
            );
        }
    }

    drop(_lock);

    if released_any_cep {
        let _ = tick::execute(ctx, &TickArgs::default());
    }

    Ok(())
}
