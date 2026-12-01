use super::{
    build_local_cep_context, parse_required_parcelle_cep_target, resolve_target_parcelle,
    run_remote_cep_background,
};
use anyhow::Result;
use cep::commands::{
    ensure_not_managed_saisonnier,
    release::{self as cep_release, ReleaseArgs as CepReleaseArgs},
};
use clap::Args;
use cli_core::{
    config::PathExpandContext,
    ui::{color_str, GREEN_TICK_SYMBOL},
};
use std::env;

#[derive(Args, Debug, Clone)]
pub struct ReleaseArgs {
    /// Target worktree in '<parcelle>:<cep>' format (e.g. 'web-ui:syrah' or 'devbox/web-ui:syrah')
    pub target: String,

    /// Keep the currently checked-out branch instead of detaching HEAD
    #[arg(long = "keep-branch")]
    pub keep_branch: bool,

    /// Do not run 'saisonnier tick' after releasing the worktree
    #[arg(long = "no-tick")]
    pub no_tick: bool,

    /// Release even if the worktree has uncommitted changes or an active saisonnier marker
    #[arg(short = 'f', long = "force")]
    pub force: bool,
}

pub fn build_remote_release_args(args: &ReleaseArgs, cep: &str) -> Vec<String> {
    let mut cep_args = vec!["release".to_string()];
    if args.keep_branch {
        cep_args.push("--keep-branch".to_string());
    }
    if args.no_tick {
        cep_args.push("--no-tick".to_string());
    }
    if args.force {
        cep_args.push("--force".to_string());
    }
    cep_args.push(cep.to_string());
    cep_args
}

pub fn execute(args: &ReleaseArgs, debug: bool) -> Result<()> {
    ensure_not_managed_saisonnier("release")?;
    let (parcelle_query, cep) = parse_required_parcelle_cep_target(&args.target, "release")?;
    let cwd = env::current_dir()?;
    let expand_ctx = PathExpandContext::from_env()?;
    let (parcelle_name, parcelle_cfg) =
        resolve_target_parcelle(parcelle_query, &cwd, &expand_ctx, debug)?;

    if let Some(host) = parcelle_cfg
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        let cep_args = build_remote_release_args(args, cep);
        let output =
            run_remote_cep_background(host, &parcelle_name, &parcelle_cfg.path, &cep_args, debug)?;
        if !output.stderr.is_empty() {
            eprint!("{}", output.stderr_lossy());
        }
        let stdout = output.stdout_lossy();
        if !stdout.trim().is_empty() {
            print!("{stdout}");
        } else {
            println!(
                "{}Released worktree {}",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(cep, "cyan")
            );
        }
        return Ok(());
    }

    let ctx = build_local_cep_context(&parcelle_cfg, &expand_ctx, debug)?;
    cep_release::execute(
        &ctx,
        &CepReleaseArgs {
            target: Some(cep.to_string()),
            parcelle: None,
            keep_branch: args.keep_branch,
            no_tick: args.no_tick,
            force: args.force,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::build_remote_cep_command;

    #[test]
    fn test_build_remote_release_args_and_command() {
        let args = ReleaseArgs {
            target: "devbox/web-ui:syrah".to_string(),
            keep_branch: false,
            no_tick: true,
            force: false,
        };
        let cep_args = build_remote_release_args(&args, "syrah");
        assert_eq!(cep_args, vec!["release", "--no-tick", "syrah"]);

        let cmd = build_remote_cep_command("/srv/web-ui", &cep_args, false);
        assert_eq!(cmd, "cd '/srv/web-ui' && cep 'release' '--no-tick' 'syrah'");
    }
}
