use crate::{
    commands::{
        tick::{self, TickArgs},
        ExecutionContext,
    },
    parcelle,
    store::{now_iso8601_utc, RunStatus},
    tmux,
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use git_core::worktree::{
    clear_agent_marker, detach_worktree_head, is_worktree_dirty, list_worktrees, set_agent_marker,
    unlock_worktree,
};

#[derive(Args, Debug, Clone)]
pub struct CancelArgs {
    /// Queued task ID or running saisonnier run ID to cancel
    pub id: String,

    /// Release the cep back to the pool if cancelling a clean running saisonnier
    #[arg(long = "release")]
    pub release: bool,

    /// Target remote parcelle configured under [parcelle.<name>]
    #[arg(long = "parcelle")]
    pub parcelle: Option<String>,
}

pub fn execute(ctx: &ExecutionContext, args: &CancelArgs) -> Result<()> {
    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["cancel".to_string(), args.id.clone()];
        if args.release {
            forwarded.push("--release".to_string());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    if let Some(task) = ctx.store.find_task(&args.id)? {
        ctx.store.remove_task(&task.task_id)?;
        println!(
            "{}Removed queued task {}",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&task.task_id, "cyan")
        );
        return Ok(());
    }

    if let Some(mut receipt) = ctx.store.find_receipt(&args.id)? {
        if receipt.status != RunStatus::Running {
            bail!(
                "Run '{}' is not running (status: {})",
                receipt.run_id,
                receipt.status.as_str()
            );
        }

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
            let owned_prefix = format!("saisonnier:{}", receipt.run_id);
            let resume_prefix = format!("saisonnier:resume:{}", receipt.run_id);
            let is_owned_by_run = |w: &git_core::WorktreeInfo| {
                w.locked
                    .as_deref()
                    .map(|reason| {
                        reason.starts_with(&owned_prefix) || reason.starts_with(&resume_prefix)
                    })
                    .unwrap_or(false)
            };

            if let Some(wt) = worktrees
                .iter()
                .find(|w| w.short_name == receipt.cep && is_owned_by_run(w))
                .or_else(|| worktrees.iter().find(|w| is_owned_by_run(w)))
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
            println!(
                "{}Cancelled run {} and released worktree {}",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(&receipt.run_id, "cyan"),
                color_str(cep_name, "green")
            );
            let _ = tick::execute(ctx, &TickArgs::default());
        } else {
            println!(
                "{}Cancelled run {} (worktree {} preserved with ⚠️)",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(&receipt.run_id, "cyan"),
                color_str(&receipt.cep, "yellow")
            );
        }
        return Ok(());
    }

    bail!(
        "No queued task or running saisonnier found matching '{}'",
        args.id
    )
}
