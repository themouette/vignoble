use crate::{
    commands::{
        exec, is_worktree_owned_by_run, reconcile_running_receipts, resolve_default_resume_target,
        resolve_run_target, ExecutionContext,
    },
    parcelle,
    store::RunStatus,
    tmux,
};
use anyhow::{anyhow, bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use git_core::{
    worktree::{checkout_branch_in_worktree, list_worktrees, lock_worktree, unlock_worktree},
    WorktreeHead, WorktreeInfo,
};

#[derive(Args, Debug, Clone)]
pub struct ResumeArgs {
    /// Target cep, branch, or run ID to resume or attach to (auto-selects when omitted)
    pub run_id: Option<String>,

    /// Override model when resuming the session
    #[arg(short = 'm', long = "model")]
    pub model: Option<String>,

    /// Open or attach to a tmux session (default when tmux is available)
    #[arg(long = "tmux")]
    pub tmux: bool,

    /// Run interactively in the current terminal instead of opening a tmux session
    #[arg(long = "inline")]
    pub inline: bool,

    /// Allow claiming another free cep if the run's original cep is unavailable
    #[arg(long = "any-cep")]
    pub any_cep: bool,

    /// Target remote parcelle configured under [parcelle.<name>]
    #[arg(long = "parcelle")]
    pub parcelle: Option<String>,
}

pub fn execute(ctx: &ExecutionContext, args: &ResumeArgs) -> Result<()> {
    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["resume".to_string()];
        if let Some(ref run_id) = args.run_id {
            forwarded.push(run_id.clone());
        }
        if let Some(ref model) = args.model {
            forwarded.push("--model".to_string());
            forwarded.push(model.clone());
        }
        if args.tmux {
            forwarded.push("--tmux".to_string());
        }
        if args.inline {
            forwarded.push("--inline".to_string());
        }
        if args.any_cep {
            forwarded.push("--any-cep".to_string());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, true);
    }

    let force_inline = args.inline || (!args.tmux && ExecutionContext::should_run_inline(false));
    let use_tmux = !force_inline && tmux::is_tmux_available();
    let (receipt, prev_receipt, cep, attach_session, was_already_owned) = {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;

        let mut receipt = match args.run_id.as_deref() {
            Some(target) => resolve_run_target(ctx, target)?,
            None => resolve_default_resume_target(ctx)?,
        };
        if receipt.status == RunStatus::Running {
            if !receipt.tmux_session.is_empty() && tmux::is_session_alive(&receipt.tmux_session) {
                if !receipt.seen {
                    receipt.seen = true;
                    ctx.store.write_receipt(&receipt)?;
                }
                let session = receipt.tmux_session.clone();
                (receipt, None, None, Some(session), false)
            } else {
                bail!(
                    "Run '{}' is still running. Follow logs with 'saisonnier logs -f {}' or stop it with 'saisonnier cancel {}'.",
                    receipt.run_id,
                    receipt.run_id,
                    receipt.run_id
                );
            }
        } else {
            let profile = ctx.config.profiles.get(&receipt.profile).ok_or_else(|| {
                anyhow!(
                    "Profile '{}' not found in configuration for run '{}'",
                    receipt.profile,
                    receipt.run_id
                )
            })?;
            if profile.resume.is_none() {
                bail!(
                    "Profile '{}' does not define a 'resume' command.",
                    receipt.profile
                );
            }

            let worktrees = list_worktrees(&ctx.git)?;
            let was_already_owned = worktrees
                .iter()
                .any(|wt| !wt.is_main && is_worktree_owned_by_run(wt, &receipt.run_id));
            let cep = select_or_claim_cep_for_resume(
                ctx,
                &worktrees,
                &receipt.run_id,
                &receipt.cep,
                &receipt.branch,
                args.any_cep,
            )?;

            let prev_receipt = receipt.clone();
            receipt.cep = cep.short_name.clone();
            receipt.seen = true;
            receipt.status = RunStatus::Running;
            receipt.finished_at = None;
            receipt.exit_code = None;
            if use_tmux {
                receipt.tmux_session = tmux::run_session_name(&receipt.run_id);
                receipt.pid = None;
            } else {
                receipt.tmux_session = String::new();
                receipt.pid = Some(std::process::id());
            }
            ctx.store.write_receipt(&receipt)?;
            (
                receipt,
                Some(prev_receipt),
                Some(cep),
                None,
                was_already_owned,
            )
        }
    };

    if let Some(session) = attach_session {
        eprintln!(
            "{}Attaching to running session {} in worktree {} ({})",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&receipt.run_id, "cyan"),
            color_str(&receipt.cep, "green"),
            session
        );
        tmux::configure_session(&session, &receipt.cep, &receipt.branch);
        return tmux::attach_and_print_detach_notice(&session, &receipt.cep);
    }

    let cep = cep.expect("cep must be selected when resuming a finished run");

    eprintln!(
        "{}Resuming run {} in worktree {} (branch {})",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&receipt.run_id, "cyan"),
        color_str(&cep.short_name, "green"),
        receipt.branch
    );

    if use_tmux {
        let exe_path = std::env::current_exe()?;
        let shell_cmd = tmux::build_resume_exec_shell_command(
            &exe_path,
            &receipt.run_id,
            args.model.as_deref(),
        );
        if let Err(err) =
            tmux::spawn_or_reuse_detached_session(&receipt.tmux_session, &cep.path, &shell_cmd)
        {
            if let Some(ref prev) = prev_receipt {
                rollback_failed_resume_spawn(ctx, prev, &cep, was_already_owned);
            }
            return Err(err);
        }
        tmux::attach_and_print_detach_notice(&receipt.tmux_session, &receipt.cep)?;
        return Ok(());
    }

    exec::execute(
        ctx,
        &exec::ExecArgs {
            run_id: receipt.run_id,
            inline: false,
            resume: true,
            interactive: false,
            model: args.model.clone(),
        },
    )
}

pub fn rollback_failed_resume_spawn(
    ctx: &ExecutionContext,
    prev_receipt: &crate::store::RunReceipt,
    cep: &WorktreeInfo,
    was_already_owned: bool,
) {
    if let Ok(latest) = ctx.store.read_receipt(&prev_receipt.run_id) {
        if latest.status == RunStatus::Running {
            let _ = ctx.store.write_receipt(prev_receipt);
        }
    }
    if !was_already_owned {
        if matches!(cep.head, WorktreeHead::Detached) {
            let _ = git_core::worktree::detach_worktree_head(&ctx.git, &cep.path);
        }
        let _ = unlock_worktree(&ctx.git, &cep.path);
    }
}

pub fn select_or_claim_cep_for_resume(
    ctx: &ExecutionContext,
    worktrees: &[WorktreeInfo],
    run_id: &str,
    original_cep: &str,
    branch: &str,
    any_cep: bool,
) -> Result<WorktreeInfo> {
    if let Some(orig) = worktrees
        .iter()
        .find(|wt| !wt.is_main && wt.short_name == original_cep)
    {
        if is_worktree_owned_by_run(orig, run_id) {
            if orig.branch_name() != Some(branch) {
                checkout_branch_in_worktree(&ctx.git, &orig.path, branch, false, None)?;
            }
            return Ok(orig.clone());
        }

        if orig.locked.is_none() {
            let reason = format!("saisonnier:resume:{} ({})", run_id, branch);
            lock_worktree(&ctx.git, &orig.path, Some(&reason))?;
            if orig.branch_name() != Some(branch) {
                if let Err(err) =
                    checkout_branch_in_worktree(&ctx.git, &orig.path, branch, false, None)
                {
                    let _ = unlock_worktree(&ctx.git, &orig.path);
                    return Err(err.into());
                }
            }
            return Ok(orig.clone());
        }

        if !any_cep {
            let lock_reason = orig.locked.as_deref().unwrap_or("locked");
            bail!(
                "Worktree '{}' for run '{}' is currently claimed ({}). Wait for it to finish, release it with 'cep release {}', or pass '--any-cep' to resume in another worktree.",
                original_cep,
                run_id,
                lock_reason,
                original_cep
            );
        }
    } else if !any_cep {
        bail!(
            "Worktree '{}' for run '{}' no longer exists. Recreate it with 'cep create {}' or pass '--any-cep' to resume in another worktree.",
            original_cep,
            run_id,
            original_cep
        );
    }

    if let Some(holder) = worktrees.iter().find(|wt| wt.branch_name() == Some(branch)) {
        if holder.is_main {
            bail!(
                "Branch '{}' is currently checked out in the main repository worktree.",
                branch
            );
        }
        if is_worktree_owned_by_run(holder, run_id) {
            return Ok(holder.clone());
        }
        if holder.locked.is_some() {
            bail!(
                "Branch '{}' is already checked out in claimed worktree '{}'.",
                branch,
                holder.short_name
            );
        }
        let reason = format!("saisonnier:resume:{} ({})", run_id, branch);
        lock_worktree(&ctx.git, &holder.path, Some(&reason))?;
        return Ok(holder.clone());
    }

    let candidate = worktrees
        .iter()
        .filter(|wt| !wt.is_main && wt.locked.is_none())
        .find(|wt| matches!(wt.head, WorktreeHead::Detached))
        .or_else(|| {
            worktrees
                .iter()
                .find(|wt| !wt.is_main && wt.locked.is_none())
        })
        .ok_or_else(|| {
            anyhow!(
                "No unclaimed worktree available in the pool to resume run '{}'. Release a cep or run 'cep create'.",
                run_id
            )
        })?;

    let reason = format!("saisonnier:resume:{} ({})", run_id, branch);
    lock_worktree(&ctx.git, &candidate.path, Some(&reason))?;

    if let Err(err) = checkout_branch_in_worktree(&ctx.git, &candidate.path, branch, false, None) {
        let _ = unlock_worktree(&ctx.git, &candidate.path);
        return Err(err.into());
    }

    Ok(candidate.clone())
}
