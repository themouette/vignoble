use super::{
    build_local_cep_context, extract_remote_basename, open_or_emit_remote_session,
    parse_optional_parcelle_cep_target, resolve_target_parcelle, run_remote_cep_background,
};
use anyhow::Result;
use cep::commands::{
    claim::{claim_worktree_in_context, ClaimWorktreeSpec},
    ensure_not_managed_saisonnier, ExecutionContext,
};
use clap::Args;
use cli_core::{
    config::PathExpandContext,
    ui::{color_str, GREEN_TICK_SYMBOL},
};
use git_core::{worktree::set_history_path, GitRunner};
use std::{
    env,
    path::{Path, PathBuf},
};

#[derive(Args, Debug, Clone)]
pub struct ClaimArgs {
    /// Target parcelle and optional cep in '<parcelle>[:<cep>]' format
    pub target: String,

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

    /// Do not change directory or open a remote session after claiming
    #[arg(long = "no-cd")]
    pub no_cd: bool,

    /// Emit shell `cd '<path>'` or `ssh -t ...` command for `eval "$(vignoble shell-init)"`
    #[arg(long = "shell-eval", hide = true)]
    pub shell_eval: bool,
}

#[derive(Debug, Clone)]
pub struct ClaimOptions<'a> {
    pub cep_target: Option<&'a str>,
    pub branch: Option<&'a str>,
    pub base: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub create: bool,
    pub force: bool,
}

/// Claim a worktree in a local parcelle and return `(cep_short_name, canonical_worktree_path)`.
pub fn claim_local_worktree(
    ctx: &ExecutionContext,
    parcelle_name: &str,
    opts: &ClaimOptions<'_>,
) -> Result<(String, PathBuf)> {
    let spec = ClaimWorktreeSpec {
        target: opts.cep_target,
        branch: opts.branch,
        base: opts.base,
        reason: opts.reason,
        create: opts.create,
        force: opts.force,
        parcelle_label: Some(parcelle_name),
    };
    let (wt_name, wt_path, _) = claim_worktree_in_context(ctx, &spec)?;
    let canonical_wt = wt_path.canonicalize().unwrap_or(wt_path);
    Ok((wt_name, canonical_wt))
}

/// Build the `cep claim --print-path ...` arguments for a remote parcelle.
pub fn build_remote_claim_args(opts: &ClaimOptions<'_>) -> Vec<String> {
    let mut cep_args = vec!["claim".to_string(), "--print-path".to_string()];
    if opts.create {
        cep_args.push("--create".to_string());
    }
    if opts.force {
        cep_args.push("--force".to_string());
    }
    if let Some(branch) = opts.branch {
        cep_args.push("--branch".to_string());
        cep_args.push(branch.to_string());
    }
    if let Some(base) = opts.base {
        cep_args.push("--base".to_string());
        cep_args.push(base.to_string());
    }
    if let Some(reason) = opts.reason {
        cep_args.push("--reason".to_string());
        cep_args.push(reason.to_string());
    }
    if let Some(cep) = opts.cep_target {
        cep_args.push(cep.to_string());
    }
    cep_args
}

/// Claim a worktree on a remote parcelle over SSH and return `(cep_short_name, remote_worktree_path)`.
pub fn claim_remote_worktree(
    host: &str,
    parcelle_name: &str,
    remote_repo_path: &str,
    opts: &ClaimOptions<'_>,
    debug: bool,
) -> Result<(String, String)> {
    ensure_not_managed_saisonnier("claim")?;
    let cep_args = build_remote_claim_args(opts);
    let output =
        run_remote_cep_background(host, parcelle_name, remote_repo_path, &cep_args, debug)?;

    let stdout_str = output.stdout_lossy();
    let reported_path = stdout_str
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty());

    let remote_wt_path = match reported_path {
        Some(p) => p.to_string(),
        None => match opts.cep_target {
            Some(cep) => format!("{}/{}", remote_repo_path.trim().trim_end_matches('/'), cep),
            None => remote_repo_path.trim().to_string(),
        },
    };
    let cep_name =
        extract_remote_basename(&remote_wt_path, opts.cep_target.unwrap_or("cep")).to_string();
    Ok((cep_name, remote_wt_path))
}

pub(crate) fn record_local_history(process_cwd: &Path, target_ctx: &ExecutionContext) {
    let cwd_git = GitRunner::new(process_cwd, false);
    if let Ok(current_root) = cwd_git.ensure_git_repository() {
        let _ = set_history_path(&target_ctx.git, &current_root);
    }
}

pub fn execute(args: &ClaimArgs, debug: bool) -> Result<()> {
    ensure_not_managed_saisonnier("claim")?;
    let (parcelle_query, cep_opt) = parse_optional_parcelle_cep_target(&args.target, "claim")?;
    let cwd = env::current_dir()?;
    let expand_ctx = PathExpandContext::from_env()?;
    let (parcelle_name, parcelle_cfg) =
        resolve_target_parcelle(parcelle_query, &cwd, &expand_ctx, debug)?;

    let opts = ClaimOptions {
        cep_target: cep_opt,
        branch: args.branch.as_deref(),
        base: args.base.as_deref(),
        reason: args.reason.as_deref(),
        create: args.create,
        force: args.force,
    };

    if let Some(host) = parcelle_cfg
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        let (cep_name, remote_wt_path) =
            claim_remote_worktree(host, &parcelle_name, &parcelle_cfg.path, &opts, debug)?;

        if args.print_path {
            println!("{remote_wt_path}");
            return Ok(());
        }

        eprintln!(
            "{}Claimed worktree {}:{} ({}:{})",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&parcelle_name, "cyan"),
            color_str(&cep_name, "cyan"),
            host,
            remote_wt_path
        );

        if args.no_cd {
            return Ok(());
        }

        return open_or_emit_remote_session(
            host,
            &parcelle_name,
            &parcelle_cfg.path,
            &remote_wt_path,
            &cep_name,
            args.shell_eval,
        );
    }

    let ctx = build_local_cep_context(&parcelle_cfg, &expand_ctx, debug)?;
    let (wt_name, wt_path) = claim_local_worktree(&ctx, &parcelle_name, &opts)?;

    if args.print_path {
        println!("{}", wt_path.display());
        return Ok(());
    }

    eprintln!(
        "{}Claimed worktree {}:{} ({})",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&parcelle_name, "cyan"),
        color_str(&wt_name, "cyan"),
        wt_path.display()
    );

    if args.no_cd {
        return Ok(());
    }

    record_local_history(&cwd, &ctx);

    if args.shell_eval {
        let escaped = wt_path.to_string_lossy().replace('\'', "'\\''");
        println!("cd '{escaped}'");
    } else {
        println!("{}", wt_path.display());
        eprintln!(
            "Hint: To change directories in your current shell, enable shell integration:\n  eval \"$(vignoble shell-init)\""
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::build_remote_cep_command;

    #[test]
    fn test_build_remote_claim_args_and_command() {
        let opts = ClaimOptions {
            cep_target: Some("syrah"),
            branch: Some("feat/login"),
            base: Some("origin/main"),
            reason: Some("working on login"),
            create: true,
            force: false,
        };
        let args = build_remote_claim_args(&opts);
        assert_eq!(
            args,
            vec![
                "claim",
                "--print-path",
                "--create",
                "--branch",
                "feat/login",
                "--base",
                "origin/main",
                "--reason",
                "working on login",
                "syrah",
            ]
        );
        let cmd = build_remote_cep_command("/srv/web-ui", &args, false);
        assert_eq!(
            cmd,
            "cd '/srv/web-ui' && cep 'claim' '--print-path' '--create' '--branch' 'feat/login' '--base' 'origin/main' '--reason' 'working on login' 'syrah'"
        );
    }
}
