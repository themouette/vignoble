use crate::commands::ExecutionContext;
use anyhow::{anyhow, bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use git_core::worktree::{
    list_worktrees, remove_worktree, resolve_worktree_target, unlock_worktree, WorktreeInfo,
};
use std::collections::HashSet;

#[derive(Args, Debug, Clone, Default)]
pub struct RemoveArgs {
    /// Target worktree names, branches, paths, or '<parcelle>:<cep>' specs
    #[arg(value_name = "TARGET", required = true, num_args = 1..)]
    pub targets: Vec<String>,

    /// Target parcelle (by full name, repo short name, host key for the current repository, name prefix, local path, or '[user@]host:path')
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,

    /// Force removal of claimed or dirty worktrees
    #[arg(short = 'f', long = "force")]
    pub force: bool,
}

pub fn execute(ctx: &ExecutionContext, args: &RemoveArgs) -> Result<()> {
    let worktrees = list_worktrees(&ctx.git)?;
    let mut seen_paths = HashSet::new();
    let mut to_remove: Vec<WorktreeInfo> = Vec::new();

    for target in &args.targets {
        let wt = resolve_worktree_target(&ctx.git, &worktrees, target)
            .ok_or_else(|| anyhow!("No worktree matching '{}'", target))?;

        if wt.is_main {
            bail!("Cannot remove the main repository worktree");
        }

        if wt.is_current {
            bail!(
                "Cannot remove the currently active worktree '{}'",
                wt.short_name
            );
        }

        if wt.locked.is_some() && !args.force {
            bail!(
                "Worktree '{}' is claimed. Run 'cep release {}' first or pass '--force'.",
                wt.short_name,
                wt.short_name
            );
        }

        if seen_paths.insert(wt.path.clone()) {
            to_remove.push(wt);
        }
    }

    for wt in to_remove {
        if wt.locked.is_some() {
            unlock_worktree(&ctx.git, &wt.path)?;
        }

        remove_worktree(&ctx.git, &wt.path, args.force)?;

        println!(
            "{}Removed worktree {}",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&wt.short_name, "cyan")
        );
    }

    Ok(())
}
