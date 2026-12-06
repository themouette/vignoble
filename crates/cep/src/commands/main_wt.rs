use crate::commands::{ensure_not_managed_saisonnier, ExecutionContext};
use anyhow::Result;
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use git_core::worktree::{is_main_worktree_pooled, set_use_main_worktree_config};

#[derive(Args, Debug, Clone, Default)]
pub struct MainArgs {
    /// Target parcelle (by full name, repo short name, host key for the current repository, name prefix, local path, or '[user@]host:path'; defaults to the current repository)
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,

    /// Allow claiming the main worktree when no pooled linked cep is free
    #[arg(long, conflicts_with = "disable")]
    pub enable: bool,

    /// Do not claim the main worktree from the pool
    #[arg(long, conflicts_with = "enable")]
    pub disable: bool,
}

pub fn execute(ctx: &ExecutionContext, args: &MainArgs) -> Result<()> {
    if args.enable {
        ensure_not_managed_saisonnier("main")?;
        set_use_main_worktree_config(&ctx.git, true)?;
        println!(
            "{}Enabled main worktree pool fallback (cep.use-main-worktree = true)",
            color_str(GREEN_TICK_SYMBOL, "green")
        );
    } else if args.disable {
        ensure_not_managed_saisonnier("main")?;
        set_use_main_worktree_config(&ctx.git, false)?;
        println!(
            "{}Disabled main worktree pool fallback (cep.use-main-worktree = false)",
            color_str(GREEN_TICK_SYMBOL, "green")
        );
    } else {
        let enabled = is_main_worktree_pooled(&ctx.git);
        if enabled {
            println!(
                "Main worktree pool fallback is enabled (cep.use-main-worktree = true). Run 'cep main --disable' to disable."
            );
        } else {
            println!(
                "Main worktree pool fallback is disabled (cep.use-main-worktree = false). Run 'cep main --enable' to enable."
            );
        }
    }
    Ok(())
}
