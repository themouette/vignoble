use crate::{commands::ExecutionContext, names::pick_unused_cepage};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use git_core::worktree::{
    add_worktree_branch, add_worktree_detached, list_worktrees, lock_worktree,
};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;

#[derive(Args, Debug, Clone, Default)]
pub struct CreateArgs {
    /// Optional worktree short name (defaults to an unused French grape variety)
    pub name: Option<String>,

    /// Target parcelle (by full name, repo short name, host key for the current repository, name prefix, local path, or '[user@]host:path')
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,

    /// Check out (or create) a branch in the new worktree instead of detached HEAD
    #[arg(short = 'b', long = "branch")]
    pub branch: Option<String>,

    /// Base ref to create the worktree from (overrides config `base_ref`)
    #[arg(long = "base")]
    pub base: Option<String>,

    /// Immediately claim (lock) the created worktree
    #[arg(long = "claim")]
    pub claim: bool,

    /// Lock reason when claiming the worktree (implies --claim)
    #[arg(short = 'm', long = "reason")]
    pub reason: Option<String>,
}

pub fn create_worktree_in_context(
    ctx: &ExecutionContext,
    name: Option<&str>,
    branch: Option<&str>,
    base: Option<&str>,
) -> Result<(String, PathBuf)> {
    let worktrees = list_worktrees(&ctx.git)?;
    let existing_names: HashSet<String> = worktrees.into_iter().map(|wt| wt.short_name).collect();

    let wt_name = match name {
        Some(explicit) => {
            validate_worktree_name(explicit)?;
            if existing_names.contains(explicit) {
                bail!("Worktree '{}' already exists", explicit);
            }
            explicit.to_string()
        }
        None => pick_unused_cepage(&existing_names),
    };

    let target_path = ctx
        .config
        .resolve_worktree_path(&ctx.main_repo_root, &wt_name);
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let base_ref = ctx.config.resolve_base_ref(&ctx.git, base);

    if let Some(branch) = branch {
        let branch_exists = ctx.git.branch_exists(branch, None);
        add_worktree_branch(
            &ctx.git,
            &target_path,
            branch,
            !branch_exists,
            base_ref.as_deref(),
        )?;
    } else {
        add_worktree_detached(&ctx.git, &target_path, base_ref.as_deref())?;
    }

    Ok((wt_name, target_path))
}

pub fn execute(ctx: &ExecutionContext, args: &CreateArgs) -> Result<()> {
    let (wt_name, target_path) = create_worktree_in_context(
        ctx,
        args.name.as_deref(),
        args.branch.as_deref(),
        args.base.as_deref(),
    )?;

    let should_claim = args.claim || args.reason.is_some();
    if should_claim {
        let lock_reason = args
            .reason
            .as_deref()
            .or(args.branch.as_deref())
            .unwrap_or("claimed");
        lock_worktree(&ctx.git, &target_path, Some(lock_reason))?;
    }

    println!(
        "{}Created worktree {} at {}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&wt_name, "cyan"),
        target_path.display()
    );

    Ok(())
}

pub fn validate_worktree_name(name: &str) -> Result<()> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed != name {
        bail!(
            "Invalid worktree name '{}': must not be empty or have surrounding whitespace",
            name
        );
    }
    if name.starts_with('-') || name.starts_with('.') || name.contains("..") {
        bail!(
            "Invalid worktree name '{}': cannot start with '-' or '.' or contain '..'",
            name
        );
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!(
            "Invalid worktree name '{}': only ASCII letters, digits, '-', '_', and '.' are allowed",
            name
        );
    }
    Ok(())
}
