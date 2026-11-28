use crate::commands::{
    clean::{collect_reference_branches, maybe_delete_remote_branch},
    ExecutionContext,
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, prompt_yes_no, GREEN_TICK_SYMBOL};
use std::{collections::HashSet, io::IsTerminal};

#[derive(Args, Debug, Clone)]
pub struct RemoveArgs {
    /// Target local branch names to remove
    #[arg(value_name = "BRANCH", required = true, num_args = 1..)]
    pub branches: Vec<String>,
}

pub fn execute(ctx: &ExecutionContext, args: &RemoveArgs) -> Result<()> {
    let reference_branches = collect_reference_branches(ctx);
    let current_branch = ctx.git.current_branch().unwrap_or(None);

    let mut seen = HashSet::new();
    let mut targets = Vec::new();

    for branch in &args.branches {
        if !ctx.git.branch_exists(branch, None) {
            bail!("No local branch matching '{}'", branch);
        }

        if reference_branches.contains(branch.as_str()) {
            bail!("Cannot remove stage reference branch '{}'", branch);
        }

        if current_branch.as_deref() == Some(branch.as_str()) {
            bail!("Unable to delete current branch '{}'", branch);
        }

        if let Some(wt) = ctx.worktrees_by_branch.get(branch) {
            bail!(
                "Unable to delete branch '{}' (checked out in worktree {})",
                branch,
                wt.path.display()
            );
        }

        if seen.insert(branch.clone()) {
            targets.push(branch.clone());
        }
    }

    let green_tick = color_str(GREEN_TICK_SYMBOL, "green");

    for branch in &targets {
        let bold_branch = color_str(branch, "bold");

        match ctx.git.delete_local_branch(branch, false) {
            Ok(()) => {
                println!("  {}{} has been deleted", green_tick, bold_branch);
            }
            Err(err) => {
                if ctx.force {
                    ctx.git.delete_local_branch(branch, true)?;
                    println!("  {}{} has been force-deleted", green_tick, bold_branch);
                } else if std::io::stdin().is_terminal() {
                    println!("  {}{}", color_str("Error: ", "orange"), err);
                    let confirm_force = prompt_yes_no(&color_str(
                        &format!("  Do you want to force delete {}?", branch),
                        "red",
                    ))?;
                    if confirm_force {
                        ctx.git.delete_local_branch(branch, true)?;
                        println!("  {}{} has been force-deleted", green_tick, bold_branch);
                    } else {
                        bail!("Branch '{}' was not deleted", branch);
                    }
                } else {
                    bail!(
                        "Branch '{}' is not fully merged. Pass '--force' to remove it.",
                        branch
                    );
                }
            }
        }

        if std::io::stdin().is_terminal() {
            maybe_delete_remote_branch(ctx, branch)?;
        }
    }

    Ok(())
}
