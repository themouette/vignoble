use super::{
    build_local_cep_context,
    claim::{claim_local_worktree, claim_remote_worktree, record_local_history, ClaimOptions},
    extract_remote_basename, open_or_emit_remote_session, parse_optional_parcelle_cep_target,
    quote_remote_target_dir, resolve_target_parcelle, run_remote_cep_background,
};
use anyhow::{bail, Result};
use cep::{
    commands::{create::validate_worktree_name, ensure_not_managed_saisonnier, ExecutionContext},
    names::pick_unused_cepage,
};
use clap::Args;
use cli_core::{
    config::PathExpandContext,
    ssh::{run_ssh_background, shell_quote, SshError},
    ui::{color_str, GREEN_TICK_SYMBOL},
};
use git_core::worktree::{
    add_worktree_branch, add_worktree_detached, list_worktrees, resolve_worktree_target,
};
use std::{collections::HashSet, env, fs, path::PathBuf};

#[derive(Args, Debug, Clone)]
pub struct VisitArgs {
    /// Target parcelle and optional cep in '<parcelle>[:<cep>]' format
    pub target: String,

    /// Claim the target cep (or an available pool worktree) before visiting
    #[arg(long = "claim")]
    pub claim: bool,

    /// Create a new worktree if the target cep does not exist or no pool worktree is free
    #[arg(short = 'c', long = "create")]
    pub create: bool,

    /// Check out (or create) a branch when claiming or creating a worktree
    #[arg(short = 'b', long = "branch")]
    pub branch: Option<String>,

    /// Base ref to branch from when claiming or creating a worktree
    #[arg(long = "base")]
    pub base: Option<String>,

    /// Reason recorded in the worktree lock when claiming
    #[arg(short = 'm', long = "reason")]
    pub reason: Option<String>,

    /// Re-claim an already claimed worktree when --claim is set
    #[arg(short = 'f', long = "force")]
    pub force: bool,

    /// Print only the resolved worktree path to stdout
    #[arg(long = "print-path")]
    pub print_path: bool,

    /// Do not change directory or open a remote session
    #[arg(long = "no-cd")]
    pub no_cd: bool,

    /// Emit shell `cd '<path>'` or `ssh -t ...` command for `eval "$(vignoble shell-init)"`
    #[arg(long = "shell-eval", hide = true)]
    pub shell_eval: bool,
}

fn resolve_local_visit_worktree(
    ctx: &ExecutionContext,
    parcelle_name: &str,
    cep_target: Option<&str>,
    args: &VisitArgs,
) -> Result<PathBuf> {
    let worktrees = list_worktrees(&ctx.git)?;
    let base_ref = ctx.config.resolve_base_ref(&ctx.git, args.base.as_deref());

    let dest_path = match cep_target {
        Some(target) => {
            if let Some(wt) = resolve_worktree_target(&ctx.git, &worktrees, target) {
                wt.path
            } else if target == "main" {
                worktrees
                    .iter()
                    .find(|wt| wt.is_main)
                    .map(|wt| wt.path.clone())
                    .unwrap_or_else(|| ctx.main_repo_root.clone())
            } else if args.create {
                validate_worktree_name(target)?;
                let new_path = ctx
                    .config
                    .resolve_worktree_path(&ctx.main_repo_root, target);
                if let Some(parent) = new_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                if let Some(branch) = &args.branch {
                    let exists = ctx.git.branch_exists(branch, None);
                    add_worktree_branch(&ctx.git, &new_path, branch, !exists, base_ref.as_deref())?;
                } else {
                    add_worktree_detached(&ctx.git, &new_path, base_ref.as_deref())?;
                }
                eprintln!(
                    "{}Created worktree {}:{} ({})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    color_str(parcelle_name, "cyan"),
                    color_str(target, "cyan"),
                    new_path.display()
                );
                new_path
            } else {
                bail!(
                    "No worktree matching '{}' in parcelle '{}'",
                    target,
                    parcelle_name
                );
            }
        }
        None => {
            if args.create {
                let existing_names: HashSet<String> =
                    worktrees.iter().map(|wt| wt.short_name.clone()).collect();
                let new_name = pick_unused_cepage(&existing_names);
                let new_path = ctx
                    .config
                    .resolve_worktree_path(&ctx.main_repo_root, &new_name);
                if let Some(parent) = new_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                if let Some(branch) = &args.branch {
                    let exists = ctx.git.branch_exists(branch, None);
                    add_worktree_branch(&ctx.git, &new_path, branch, !exists, base_ref.as_deref())?;
                } else {
                    add_worktree_detached(&ctx.git, &new_path, base_ref.as_deref())?;
                }
                eprintln!(
                    "{}Created worktree {}:{} ({})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    color_str(parcelle_name, "cyan"),
                    color_str(&new_name, "cyan"),
                    new_path.display()
                );
                new_path
            } else {
                worktrees
                    .iter()
                    .find(|wt| wt.is_main)
                    .map(|wt| wt.path.clone())
                    .unwrap_or_else(|| ctx.main_repo_root.clone())
            }
        }
    };

    Ok(dest_path.canonicalize().unwrap_or(dest_path))
}

fn resolve_remote_visit_worktree(
    host: &str,
    parcelle_name: &str,
    remote_repo_path: &str,
    cep_target: Option<&str>,
    args: &VisitArgs,
    debug: bool,
) -> Result<(String, String)> {
    let trimmed_repo = remote_repo_path.trim();
    if trimmed_repo.is_empty() {
        bail!("Parcelle '{}' has an empty remote path.", parcelle_name);
    }

    if args.create {
        let mut create_cmd = String::from("cep");
        if debug {
            create_cmd.push_str(" --debug");
        }
        create_cmd.push_str(" create");
        if let Some(branch) = &args.branch {
            create_cmd.push_str(" --branch ");
            create_cmd.push_str(&shell_quote(branch));
        }
        if let Some(base) = &args.base {
            create_cmd.push_str(" --base ");
            create_cmd.push_str(&shell_quote(base));
        }
        if let Some(cep) = cep_target {
            create_cmd.push(' ');
            create_cmd.push_str(&shell_quote(cep));
        }

        let script = match cep_target {
            Some(cep) => format!(
                "cd {repo} && (cep cd {cep} 2>/dev/null || ({create_cmd} >&2 && cep cd {cep}))",
                repo = quote_remote_target_dir(trimmed_repo),
                cep = shell_quote(cep),
            ),
            None => format!(
                "cd {repo} && {create_cmd}",
                repo = quote_remote_target_dir(trimmed_repo),
            ),
        };

        let output = run_ssh_background(host, Some(parcelle_name), &script, None)?;
        if !output.status.success() {
            let stderr = output.stderr_lossy();
            let stdout = output.stdout_lossy();
            let detail = if stderr.trim().is_empty() {
                stdout
            } else {
                stderr
            };
            return Err(SshError::CommandFailed {
                host: host.to_string(),
                exit_code: output.status.code(),
                stderr: detail,
            }
            .into());
        }

        let stdout_str = output.stdout_lossy();
        let last_line = stdout_str
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        let resolved_path = if let Some((_, after_at)) = last_line.rsplit_once(" at ") {
            after_at.trim().to_string()
        } else if !last_line.is_empty() {
            last_line.to_string()
        } else {
            match cep_target {
                Some(cep) => format!("{}/{}", trimmed_repo.trim_end_matches('/'), cep),
                None => trimmed_repo.to_string(),
            }
        };
        let cep_name =
            extract_remote_basename(&resolved_path, cep_target.unwrap_or("cep")).to_string();
        return Ok((cep_name, resolved_path));
    }

    match cep_target {
        Some(cep) => {
            let cep_args = vec!["cd".to_string(), cep.to_string()];
            let output =
                run_remote_cep_background(host, parcelle_name, trimmed_repo, &cep_args, debug)?;
            let stdout_str = output.stdout_lossy();
            let resolved_path = stdout_str
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("{}/{}", trimmed_repo.trim_end_matches('/'), cep));
            let cep_name = extract_remote_basename(&resolved_path, cep).to_string();
            Ok((cep_name, resolved_path))
        }
        None => {
            let repo_name = extract_remote_basename(trimmed_repo, parcelle_name).to_string();
            Ok((repo_name, trimmed_repo.to_string()))
        }
    }
}

pub fn execute(args: &VisitArgs, debug: bool) -> Result<()> {
    let should_claim = args.claim || args.reason.is_some();
    if should_claim {
        ensure_not_managed_saisonnier("claim")?;
    }

    let (parcelle_query, cep_opt) = parse_optional_parcelle_cep_target(&args.target, "visit")?;
    let cwd = env::current_dir()?;
    let expand_ctx = PathExpandContext::from_env()?;
    let (parcelle_name, parcelle_cfg) =
        resolve_target_parcelle(parcelle_query, &cwd, &expand_ctx, debug)?;

    let claim_opts = ClaimOptions {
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
        let (cep_name, remote_wt_path) = if should_claim {
            let (name, path) = claim_remote_worktree(
                host,
                &parcelle_name,
                &parcelle_cfg.path,
                &claim_opts,
                debug,
            )?;
            if !args.print_path {
                eprintln!(
                    "{}Claimed worktree {}:{} ({}:{})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    color_str(&parcelle_name, "cyan"),
                    color_str(&name, "cyan"),
                    host,
                    path
                );
            }
            (name, path)
        } else {
            resolve_remote_visit_worktree(
                host,
                &parcelle_name,
                &parcelle_cfg.path,
                cep_opt,
                args,
                debug,
            )?
        };

        if args.print_path {
            println!("{remote_wt_path}");
            return Ok(());
        }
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
    let dest_path = if should_claim {
        let (wt_name, wt_path) = claim_local_worktree(&ctx, &parcelle_name, &claim_opts)?;
        if !args.print_path {
            eprintln!(
                "{}Claimed worktree {}:{} ({})",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(&parcelle_name, "cyan"),
                color_str(&wt_name, "cyan"),
                wt_path.display()
            );
        }
        wt_path
    } else {
        resolve_local_visit_worktree(&ctx, &parcelle_name, cep_opt, args)?
    };

    if args.print_path {
        println!("{}", dest_path.display());
        return Ok(());
    }
    if args.no_cd {
        return Ok(());
    }

    record_local_history(&cwd, &ctx);

    if args.shell_eval {
        let escaped = dest_path.to_string_lossy().replace('\'', "'\\''");
        println!("cd '{escaped}'");
    } else {
        println!("{}", dest_path.display());
        eprintln!(
            "Hint: To change directories in your current shell, enable shell integration:\n  eval \"$(vignoble shell-init)\""
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::commands::{
        build_remote_ssh_eval_command, build_remote_tmux_attach_command, extract_remote_basename,
        parse_optional_parcelle_cep_target,
    };

    #[test]
    fn test_build_remote_tmux_attach_and_ssh_eval_commands() {
        assert_eq!(
            parse_optional_parcelle_cep_target("devbox/api:syrah", "visit").unwrap(),
            ("devbox/api", Some("syrah"))
        );
        assert_eq!(
            parse_optional_parcelle_cep_target("devbox/api", "visit").unwrap(),
            ("devbox/api", None)
        );
        assert!(parse_optional_parcelle_cep_target("", "visit").is_err());
        assert!(parse_optional_parcelle_cep_target("devbox/api:-bad", "visit").is_err());
        assert_eq!(
            extract_remote_basename("/srv/worktrees/api/syrah/", "api"),
            "syrah"
        );
        assert_eq!(extract_remote_basename("~", "devbox/api"), "api");

        let tmux_cmd = build_remote_tmux_attach_command("/srv/worktrees/api/syrah", "api", "syrah");
        assert!(tmux_cmd.contains("cd '/srv/worktrees/api/syrah'"));
        assert!(tmux_cmd.contains("new-session -A -s 'api/syrah' -c '/srv/worktrees/api/syrah'"));

        let ssh_eval = build_remote_ssh_eval_command("user@devbox", &tmux_cmd).unwrap();
        assert!(ssh_eval.starts_with("ssh -t -o 'ControlMaster=auto'"));
        assert!(ssh_eval.contains("'user@devbox'"));
        assert!(ssh_eval.contains("new-session -A -s"));
        assert!(ssh_eval.contains("api/syrah"));
    }
}
