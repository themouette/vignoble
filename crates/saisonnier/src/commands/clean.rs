use crate::{
    commands::{
        is_receipt_process_alive, is_worktree_owned_by_run, reconcile_running_receipts,
        resolve_filtered_targets,
        tick::{self, TickArgs},
        ExecutionContext, TargetScope,
    },
    parcelle,
    store::{matches_label_filters, parse_label_filters, RunReceipt},
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use git_core::worktree::{
    clear_agent_marker, detach_worktree_head, is_worktree_dirty, list_worktrees, unlock_worktree,
};

#[derive(Args, Debug, Clone, Default)]
pub struct CleanArgs {
    /// Specific finished run IDs (or prefixes) to remove
    pub ids: Vec<String>,

    /// Remove all completed and no_changes runs (default when no IDs are specified)
    #[arg(long = "completed")]
    pub completed: bool,

    /// Remove all finished runs (including failed, dirty, crashed, and cancelled)
    #[arg(short = 'a', long = "all")]
    pub all: bool,

    /// Force release of a held worktree even if it has uncommitted changes
    #[arg(long = "force")]
    pub force: bool,

    /// Filter finished runs by label (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(
        short = 'f',
        long = "filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

pub fn execute(ctx: &ExecutionContext, args: &CleanArgs) -> Result<()> {
    let label_filters = parse_label_filters(&args.filter)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["clean".to_string()];
        if args.completed {
            forwarded.push("--completed".to_string());
        }
        if args.all {
            forwarded.push("--all".to_string());
        }
        if args.force {
            forwarded.push("--force".to_string());
        }
        for filter in &args.filter {
            forwarded.push("--filter".to_string());
            forwarded.push(filter.clone());
        }
        if !args.ids.is_empty() {
            forwarded.push("--".to_string());
            forwarded.extend(args.ids.iter().cloned());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    let reconciled = {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?
    };

    let targets: Vec<RunReceipt> = resolve_filtered_targets(
        ctx,
        TargetScope::FinishedRuns {
            include_all_statuses: args.all,
        },
        &args.ids,
        &label_filters,
    )?
    .runs
    .into_iter()
    .filter(|r| args.force || !is_receipt_process_alive(r))
    .collect();
    if targets.is_empty() {
        if !label_filters.is_empty() {
            let matching_queued = ctx
                .store
                .list_tasks()?
                .iter()
                .filter(|t| matches_label_filters(&t.labels, &label_filters))
                .count();
            if matching_queued > 0 {
                let filter_args = args
                    .filter
                    .iter()
                    .map(|f| format!("-f {}", f))
                    .collect::<Vec<_>>()
                    .join(" ");
                println!(
                    "No matching finished runs to clean ({} queued task(s) match. Remove them with 'saisonnier cancel {}').",
                    matching_queued, filter_args
                );
                if reconciled > 0 {
                    let _ = tick::execute(ctx, &TickArgs::default());
                }
                return Ok(());
            }
        }
        println!("No matching finished runs to clean.");
        if reconciled > 0 {
            let _ = tick::execute(ctx, &TickArgs::default());
        }
        return Ok(());
    }

    let mut released_any_cep = false;
    for receipt in targets {
        if try_release_owned_cep(ctx, &receipt, args.force)? {
            released_any_cep = true;
        }
        ctx.store.remove_receipt(&receipt.run_id)?;
        println!(
            "{}Removed run {} ({})",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&receipt.run_id, "cyan"),
            receipt.status.as_str()
        );
    }

    if released_any_cep || reconciled > 0 {
        let _ = tick::execute(ctx, &TickArgs::default());
    }

    Ok(())
}

fn try_release_owned_cep(
    ctx: &ExecutionContext,
    receipt: &RunReceipt,
    force: bool,
) -> Result<bool> {
    let worktrees = list_worktrees(&ctx.git)?;
    let Some(wt) = worktrees
        .iter()
        .find(|w| w.short_name == receipt.cep && is_worktree_owned_by_run(w, &receipt.run_id))
        .or_else(|| {
            worktrees
                .iter()
                .find(|w| is_worktree_owned_by_run(w, &receipt.run_id))
        })
    else {
        return Ok(false);
    };

    if !force && is_worktree_dirty(&ctx.git, &wt.path)? {
        bail!(
            "Worktree '{}' held by run '{}' has uncommitted changes. Commit/stash them or pass '--force'.",
            wt.short_name,
            receipt.run_id
        );
    }

    detach_worktree_head(&ctx.git, &wt.path)?;
    if wt.locked.is_some() {
        unlock_worktree(&ctx.git, &wt.path)?;
    }
    let _ = clear_agent_marker(&ctx.git, &wt.short_name);

    println!(
        "{}Released worktree {}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&wt.short_name, "cyan")
    );
    Ok(true)
}
