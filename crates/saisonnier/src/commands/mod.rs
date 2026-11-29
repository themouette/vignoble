pub mod cancel;
pub mod clean;
pub mod edit;
pub mod enqueue;
pub mod exec;
pub mod hold;
pub mod inspect;
pub mod label;
pub mod list;
pub mod logs;
pub mod resume;
pub mod tick;

use crate::{
    config::EffectiveConfig,
    store::{now_iso8601_utc, RunStatus, VignobleStore},
    tmux,
};
use anyhow::Result;
use git_core::{
    worktree::{
        clear_agent_marker, detach_worktree_head, is_worktree_dirty, list_worktrees,
        set_agent_marker, unlock_worktree, worktree_head_sha,
    },
    GitRunner,
};
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub struct ExecutionContext {
    pub git: GitRunner,
    pub main_repo_root: PathBuf,
    pub repo_name: String,
    pub store: VignobleStore,
    pub config: EffectiveConfig,
}

impl ExecutionContext {
    pub fn should_run_inline(cli_inline: bool) -> bool {
        if cli_inline {
            return true;
        }
        std::env::var("SAISONNIER_RUNNER")
            .map(|v| v.eq_ignore_ascii_case("inline"))
            .unwrap_or(false)
    }
}

/// Reconcile `running` receipts whose worker process exited and update `end_sha` from
/// `refs/heads/<branch>` when a held worktree is released.
pub fn reconcile_running_receipts(ctx: &ExecutionContext) -> Result<usize> {
    let mut reconciled = 0;
    let worktrees = list_worktrees(&ctx.git).unwrap_or_default();

    for mut receipt in ctx.store.list_receipts()? {
        if receipt.status != RunStatus::Running {
            if reconcile_released_receipt_branch(ctx, &worktrees, &mut receipt)? {
                reconciled += 1;
            }
            continue;
        }

        let alive = is_receipt_process_alive(&receipt);

        if !alive {
            receipt.status = RunStatus::Crashed;
            receipt.finished_at = Some(now_iso8601_utc());
            receipt.summary = Some(if !receipt.tmux_session.is_empty() {
                "tmux session terminated unexpectedly".to_string()
            } else {
                "inline worker process terminated unexpectedly".to_string()
            });
            ctx.store.write_receipt(&receipt)?;
            reconcile_crashed_worktree(ctx, &worktrees, &receipt);
            reconciled += 1;
        }
    }
    Ok(reconciled)
}

pub fn is_receipt_process_alive(receipt: &crate::store::RunReceipt) -> bool {
    if !receipt.tmux_session.is_empty() {
        tmux::is_session_alive(&receipt.tmux_session)
    } else if let Some(pid) = receipt.pid {
        pid == std::process::id() || is_pid_alive(pid)
    } else {
        false
    }
}

pub(crate) fn reconcile_crashed_worktree(
    ctx: &ExecutionContext,
    worktrees: &[git_core::WorktreeInfo],
    receipt: &crate::store::RunReceipt,
) {
    let owned_prefix = format!("saisonnier:{}", receipt.run_id);
    if let Some(wt) = worktrees.iter().find(|w| w.short_name == receipt.cep) {
        let is_owned = wt
            .locked
            .as_deref()
            .map(|r| r.starts_with(&owned_prefix))
            .unwrap_or(false);
        let clean = !is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(true);
        let head_unchanged = worktree_head_sha(&ctx.git, &wt.path).ok().as_deref()
            == Some(receipt.start_sha.as_str());

        if is_owned && clean && head_unchanged {
            let _ = detach_worktree_head(&ctx.git, &wt.path);
            let _ = unlock_worktree(&ctx.git, &wt.path);
            let _ = clear_agent_marker(&ctx.git, &receipt.cep);
        } else {
            let _ = set_agent_marker(&ctx.git, &receipt.cep, "⚠️");
        }
    } else {
        let _ = set_agent_marker(&ctx.git, &receipt.cep, "⚠️");
    }
}

fn reconcile_released_receipt_branch(
    ctx: &ExecutionContext,
    worktrees: &[git_core::WorktreeInfo],
    receipt: &mut crate::store::RunReceipt,
) -> Result<bool> {
    let owned_prefix = format!("saisonnier:{}", receipt.run_id);
    let resume_prefix = format!("saisonnier:resume:{}", receipt.run_id);
    let still_locked_by_run = worktrees.iter().any(|w| {
        w.locked
            .as_deref()
            .map(|r| r.starts_with(&owned_prefix) || r.starts_with(&resume_prefix))
            .unwrap_or(false)
    });
    if still_locked_by_run {
        return Ok(false);
    }

    let branch_ref = format!("refs/heads/{}", receipt.branch);
    let Ok(branch_sha) = ctx
        .git
        .git(&["rev-parse", "--verify", "--quiet", &branch_ref])
    else {
        return Ok(false);
    };

    let mut changed = false;
    if receipt.end_sha.as_deref() != Some(branch_sha.as_str()) {
        receipt.end_sha = Some(branch_sha.clone());
        changed = true;
    }

    if matches!(receipt.status, RunStatus::Dirty | RunStatus::NoChanges)
        && branch_sha != receipt.start_sha
    {
        receipt.status = RunStatus::Completed;
        changed = true;
    } else if receipt.status == RunStatus::Dirty && branch_sha == receipt.start_sha {
        receipt.status = RunStatus::NoChanges;
        changed = true;
    }

    if changed {
        ctx.store.write_receipt(receipt)?;
    }
    Ok(changed)
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}
