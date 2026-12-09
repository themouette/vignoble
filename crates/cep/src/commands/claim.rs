use crate::commands::{
    create::create_worktree_in_context, ensure_not_managed_saisonnier, ExecutionContext,
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use git_core::{
    worktree::{
        checkout_branch_in_worktree, checkout_detached_in_worktree, describe_pool_unavailability,
        get_agent_marker, is_main_worktree_pooled, is_worktree_dirty, list_worktrees,
        lock_worktree, resolve_worktree_target, set_history_path, unlock_worktree,
    },
    WorktreeHead,
};
use std::path::PathBuf;

#[derive(Args, Debug, Clone, Default)]
pub struct ClaimArgs {
    /// Optional target worktree (by name, branch, path, or '<parcelle>[:<cep>]'); picks an unclaimed worktree when omitted
    pub target: Option<String>,

    /// Target parcelle (by full name, repo short name, host key for the current repository, name prefix, local path, or '[user@]host:path')
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,

    /// Check out (or create) a branch in the claimed worktree
    #[arg(short = 'b', long = "branch")]
    pub branch: Option<String>,

    /// Base ref to branch from when creating a new branch or claiming a detached worktree
    #[arg(long = "base")]
    pub base: Option<String>,

    /// Reason recorded in the worktree lock
    #[arg(short = 'm', long = "reason")]
    pub reason: Option<String>,

    /// Create a new worktree if no unclaimed worktree is available in the pool
    #[arg(short = 'c', long = "create")]
    pub create: bool,

    /// Re-claim an already claimed worktree
    #[arg(short = 'f', long = "force")]
    pub force: bool,

    /// Print only the claimed worktree path to stdout (for scripting/agents)
    #[arg(long = "print-path")]
    pub print_path: bool,

    /// Do not change directory into the claimed worktree (for shell integration)
    #[arg(long = "no-cd")]
    pub no_cd: bool,

    /// Emit shell `cd '<path>'` or `ssh -t ...` command for `eval "$(vignoble shell-init)"`
    #[arg(long = "shell-eval", hide = true)]
    pub shell_eval: bool,
}

#[derive(Debug, Clone)]
pub struct ClaimWorktreeSpec<'a> {
    pub target: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub base: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub create: bool,
    pub force: bool,
    pub parcelle_label: Option<&'a str>,
}

/// Claim or create a worktree in `ctx` and return `(short_name, path, pre_claim_worktrees)`.
pub fn claim_worktree_in_context(
    ctx: &ExecutionContext,
    spec: &ClaimWorktreeSpec<'_>,
) -> Result<(String, PathBuf, Vec<git_core::WorktreeInfo>)> {
    ensure_not_managed_saisonnier("claim")?;
    let worktrees = list_worktrees(&ctx.git)?;
    let base_ref = ctx.config.resolve_base_ref(&ctx.git, spec.base);

    let (wt_name, wt_path, was_detached): (String, PathBuf, bool) = match spec.target {
        Some(target) => {
            if let Some(wt) = resolve_worktree_target(&ctx.git, &worktrees, target) {
                if wt.is_main && target != "main" && target != wt.short_name {
                    if let Some(parcelle_name) = spec.parcelle_label {
                        bail!(
                            "Cannot claim the main repository worktree in parcelle '{}'",
                            parcelle_name
                        );
                    }
                    bail!("Cannot claim the main repository worktree");
                }
                if wt.locked.is_some() {
                    if !spec.force {
                        if let Some(parcelle_name) = spec.parcelle_label {
                            bail!(
                                "Worktree '{}:{}' is already claimed. Pass '--force' to override.",
                                parcelle_name,
                                wt.short_name
                            );
                        }
                        bail!(
                            "Worktree '{}' is already claimed. Pass '--force' to override.",
                            wt.short_name
                        );
                    }
                    unlock_worktree(&ctx.git, &wt.path)?;
                }
                if wt.is_main && !spec.force && is_worktree_dirty(&ctx.git, &wt.path)? {
                    if let Some(parcelle_name) = spec.parcelle_label {
                        bail!(
                            "Worktree '{}:{}' has uncommitted changes. Commit/stash them or pass '--force'.",
                            parcelle_name,
                            wt.short_name
                        );
                    }
                    bail!(
                        "Worktree '{}' has uncommitted changes. Commit/stash them or pass '--force'.",
                        wt.short_name
                    );
                }
                let detached = matches!(wt.head, WorktreeHead::Detached);
                (wt.short_name, wt.path, detached)
            } else if spec.create {
                let (wt_name, new_path) =
                    create_worktree_in_context(ctx, Some(target), None, spec.base)?;
                (wt_name, new_path, true)
            } else if let Some(parcelle_name) = spec.parcelle_label {
                bail!(
                    "No worktree matching '{}' in parcelle '{}'",
                    target,
                    parcelle_name
                );
            } else {
                bail!("No worktree matching '{}'", target);
            }
        }
        None => {
            let candidate = worktrees
                .iter()
                .filter(|wt| !wt.is_main && wt.locked.is_none())
                .find(|wt| matches!(wt.head, WorktreeHead::Detached))
                .or_else(|| {
                    worktrees
                        .iter()
                        .find(|wt| !wt.is_main && wt.locked.is_none())
                })
                .or_else(|| {
                    if !is_main_worktree_pooled(&ctx.git) {
                        return None;
                    }
                    worktrees
                        .iter()
                        .find(|wt| wt.is_main && wt.locked.is_none())
                        .filter(|wt| {
                            !is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(true)
                                && get_agent_marker(&ctx.git, &wt.short_name).is_none()
                        })
                });

            if let Some(wt) = candidate {
                let detached = matches!(wt.head, WorktreeHead::Detached);
                (wt.short_name.clone(), wt.path.clone(), detached)
            } else if spec.create {
                let (new_name, new_path) = create_worktree_in_context(ctx, None, None, spec.base)?;
                (new_name, new_path, true)
            } else {
                let main_pooled = is_main_worktree_pooled(&ctx.git);
                let detail = describe_pool_unavailability(&ctx.git, &worktrees)
                    .map(|r| format!(" ({})", r))
                    .unwrap_or_default();
                if let Some(parcelle_name) = spec.parcelle_label {
                    if main_pooled {
                        bail!(
                            "No unclaimed worktree available in parcelle '{}'{}. Pass '--create' or release a worktree with 'cep release'.",
                            parcelle_name,
                            detail
                        );
                    }
                    bail!(
                        "No unclaimed worktree available in parcelle '{}'{}. Pass '--create' or run 'cep main -P {} --enable'.",
                        parcelle_name,
                        detail,
                        parcelle_name
                    );
                } else if main_pooled {
                    bail!(
                        "No unclaimed worktree available in the pool{}. Run 'cep create', pass '--create', or release a worktree with 'cep release'.",
                        detail
                    );
                } else {
                    bail!(
                        "No unclaimed worktree available in the pool{}. Run 'cep create', pass '--create', or run 'cep main --enable'.",
                        detail
                    );
                }
            }
        }
    };

    let lock_reason = spec.reason.or(spec.branch).unwrap_or("claimed");
    lock_worktree(&ctx.git, &wt_path, Some(lock_reason))?;

    if let Some(branch) = spec.branch {
        let exists = ctx.git.branch_exists(branch, None);
        if let Err(err) =
            checkout_branch_in_worktree(&ctx.git, &wt_path, branch, !exists, base_ref.as_deref())
        {
            let _ = unlock_worktree(&ctx.git, &wt_path);
            return Err(err.into());
        }
    } else if was_detached {
        if let Some(base) = base_ref.as_deref() {
            if !is_worktree_dirty(&ctx.git, &wt_path).unwrap_or(true) {
                let _ = checkout_detached_in_worktree(&ctx.git, &wt_path, base);
            }
        }
    }

    Ok((wt_name, wt_path, worktrees))
}

pub fn execute(ctx: &ExecutionContext, args: &ClaimArgs) -> Result<()> {
    let spec = ClaimWorktreeSpec {
        target: args.target.as_deref(),
        branch: args.branch.as_deref(),
        base: args.base.as_deref(),
        reason: args.reason.as_deref(),
        create: args.create,
        force: args.force,
        parcelle_label: None,
    };
    let (wt_name, wt_path, worktrees) = claim_worktree_in_context(ctx, &spec)?;

    if args.print_path {
        println!("{}", wt_path.display());
    } else {
        eprintln!(
            "{}Claimed worktree {} ({})",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&wt_name, "cyan"),
            wt_path.display()
        );

        if args.shell_eval && !args.no_cd {
            if let Some(current_wt) = worktrees.iter().find(|wt| wt.is_current) {
                let _ = set_history_path(&ctx.git, &current_wt.path);
            } else if let Ok(current_root) = ctx.git.ensure_git_repository() {
                let _ = set_history_path(&ctx.git, &current_root);
            }

            let escaped = wt_path.to_string_lossy().replace('\'', "'\\''");
            println!("cd '{}'", escaped);
        }
    }

    Ok(())
}
