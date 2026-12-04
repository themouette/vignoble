use anyhow::{anyhow, bail, Result};
use cep::{
    commands::{
        claim::ClaimArgs, create::create_worktree_in_context, ensure_not_managed_saisonnier,
        ExecutionContext,
    },
    parcelle::{
        build_local_cep_context, build_remote_cd_script, execute_parcelle_cd,
        execute_parcelle_claim, extract_remote_basename, open_or_emit_remote_script,
        parse_optional_parcelle_cep_target, record_local_history, resolve_target_parcelle,
        run_remote_cep_background, sanitize_session_component,
    },
};
use clap::Args;
use cli_core::{
    config::PathExpandContext,
    parcelle::validate_parcelle_token,
    ssh::{
        build_remote_tmux_attach_script, quote_remote_target_dir, run_ssh_background, shell_quote,
        SshError,
    },
    tmux_socket_name,
    ui::{color_str, GREEN_TICK_SYMBOL},
};
use git_core::worktree::{list_worktrees, resolve_worktree_target};
use std::{env, path::PathBuf};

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

fn resolve_local_worktree(
    ctx: &ExecutionContext,
    parcelle_name: &str,
    cep_target: Option<&str>,
    args: &VisitArgs,
) -> Result<PathBuf> {
    let worktrees = list_worktrees(&ctx.git)?;
    if let Some(target) = cep_target {
        if let Some(wt) = resolve_worktree_target(&ctx.git, &worktrees, target) {
            return Ok(wt.path.canonicalize().unwrap_or(wt.path));
        }
        if target == "main" {
            let main_path = worktrees
                .into_iter()
                .find(|wt| wt.is_main)
                .map(|wt| wt.path)
                .ok_or_else(|| anyhow!("Unable to locate main worktree"))?;
            return Ok(main_path.canonicalize().unwrap_or(main_path));
        }
        if !args.create {
            bail!("No worktree matching '{target}' in parcelle '{parcelle_name}'");
        }
    } else if !args.create {
        let main_path = worktrees
            .into_iter()
            .find(|wt| wt.is_main)
            .map(|wt| wt.path)
            .unwrap_or_else(|| ctx.main_repo_root.clone());
        return Ok(main_path.canonicalize().unwrap_or(main_path));
    }

    let (wt_name, path) = create_worktree_in_context(
        ctx,
        cep_target,
        args.branch.as_deref(),
        args.base.as_deref(),
    )?;
    eprintln!(
        "{}Created worktree {}:{} ({})",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(parcelle_name, "cyan"),
        color_str(&wt_name, "cyan"),
        path.display()
    );
    Ok(path.canonicalize().unwrap_or(path))
}

fn build_remote_create_cmd(cep_target: Option<&str>, args: &VisitArgs, debug: bool) -> String {
    let mut cmd = format!("cep{} create", if debug { " --debug" } else { "" });
    if let Some(ref b) = args.branch {
        cmd.push_str(&format!(" --branch {}", shell_quote(b)));
    }
    if let Some(ref base) = args.base {
        cmd.push_str(&format!(" --base {}", shell_quote(base)));
    }
    if let Some(cep) = cep_target {
        cmd.push_str(&format!(" {}", shell_quote(cep)));
    }
    cmd
}

pub fn execute(args: &VisitArgs, debug: bool) -> Result<()> {
    let should_claim = args.claim || args.reason.is_some();
    if should_claim {
        ensure_not_managed_saisonnier("claim")?;
    }

    let (parcelle_query, cep_opt) =
        parse_optional_parcelle_cep_target(&args.target, "vignoble visit")?;
    let cwd = env::current_dir()?;

    if should_claim {
        let claim_args = ClaimArgs {
            target: cep_opt.map(str::to_string),
            parcelle: Some(parcelle_query.to_string()),
            branch: args.branch.clone(),
            base: args.base.clone(),
            reason: args.reason.clone(),
            create: args.create,
            force: args.force,
            print_path: args.print_path,
            no_cd: args.no_cd,
            shell_eval: args.shell_eval,
        };
        return execute_parcelle_claim(parcelle_query, cep_opt, &claim_args, &cwd, debug);
    }

    if !args.create && !args.print_path && !args.no_cd {
        return execute_parcelle_cd(parcelle_query, cep_opt, args.shell_eval, &cwd, debug);
    }

    let expand_ctx = PathExpandContext::from_env()?;
    let resolved = resolve_target_parcelle(parcelle_query, &cwd, &expand_ctx, debug)?;

    if let Some(host) = resolved.remote_host() {
        let trimmed_repo = resolved.config.path.trim();
        if trimmed_repo.is_empty() {
            bail!("Parcelle '{}' has an empty remote path.", resolved.name);
        }

        if args.print_path || args.no_cd {
            let remote_wt_path = if args.create {
                let create_cmd = build_remote_create_cmd(cep_opt, args, debug);
                let repo_dir = quote_remote_target_dir(trimmed_repo);
                let script = match cep_opt {
                    Some(cep) => format!(
                        "cd {repo_dir} && (cep cd {q} 2>/dev/null || ({create_cmd} >&2 && cep cd {q} 2>/dev/null))",
                        q = shell_quote(cep)
                    ),
                    None => format!("cd {repo_dir} && {create_cmd}"),
                };
                let out = run_ssh_background(host, Some(&resolved.name), &script, None)?;
                if !out.status.success() {
                    let detail = if out.stderr_lossy().trim().is_empty() {
                        out.stdout_lossy()
                    } else {
                        out.stderr_lossy()
                    };
                    return Err(SshError::CommandFailed {
                        host: host.to_string(),
                        exit_code: out.status.code(),
                        stderr: detail,
                    }
                    .into());
                }
                let stdout_str = out.stdout_lossy();
                let last = stdout_str
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("");
                last.rsplit_once(" at ")
                    .map(|(_, p)| p.trim())
                    .filter(|p| !p.is_empty())
                    .or(Some(last).filter(|l| !l.is_empty()))
                    .map(str::to_string)
                    .unwrap_or_else(|| trimmed_repo.to_string())
            } else if let Some(cep) = cep_opt {
                let out = run_remote_cep_background(
                    host,
                    &resolved.name,
                    trimmed_repo,
                    &["cd".to_string(), cep.to_string()],
                    debug,
                )?;
                out.stdout_lossy()
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or(trimmed_repo)
                    .to_string()
            } else {
                trimmed_repo.to_string()
            };
            if args.print_path {
                println!("{remote_wt_path}");
            }
            return Ok(());
        }

        let script = if !args.create {
            build_remote_cd_script(trimmed_repo, &resolved.name, cep_opt, debug)?
        } else {
            let repo_dir = quote_remote_target_dir(trimmed_repo);
            let repo_name =
                sanitize_session_component(extract_remote_basename(trimmed_repo, &resolved.name));
            let create_cmd = build_remote_create_cmd(cep_opt, args, debug);
            let attach = build_remote_tmux_attach_script(
                "\"$target_dir\"",
                &format!("\"{repo_name}/$cep_name\""),
                &tmux_socket_name(),
            );
            match cep_opt {
                Some(cep) => {
                    validate_parcelle_token(cep, "cep target")?;
                    let q = shell_quote(cep);
                    format!(
                        "cd -- {repo_dir} && target_dir=$(cep cd {q} 2>/dev/null || ({create_cmd} >&2 && cep cd {q} 2>/dev/null)) && cep_name=$(basename \"$target_dir\" | tr '.:' '__') && {attach}"
                    )
                }
                None => format!(
                    "cd -- {repo_dir} && create_out=$({create_cmd}) && printf '%s\\n' \"$create_out\" >&2 && target_dir=$(printf '%s\\n' \"$create_out\" | sed -n 's/.* at //p' | tail -n 1) && cep_name=$(basename \"$target_dir\" | tr '.:' '__') && {attach}"
                ),
            }
        };
        return open_or_emit_remote_script(host, &resolved.name, &script, args.shell_eval);
    }

    let ctx = build_local_cep_context(
        resolved.planted.then_some(resolved.name.as_str()),
        &resolved.config,
        &expand_ctx,
        debug,
    )?;
    let dest_path = resolve_local_worktree(&ctx, &resolved.name, cep_opt, args)?;
    if args.print_path {
        println!("{}", dest_path.display());
        return Ok(());
    }
    if args.no_cd {
        return Ok(());
    }
    record_local_history(&cwd, &ctx);
    if args.shell_eval {
        println!(
            "cd '{}'",
            dest_path.to_string_lossy().replace('\'', "'\\''")
        );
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
    use cep::parcelle::{
        build_remote_cd_script, build_remote_ssh_eval_command, extract_remote_basename,
        parse_optional_parcelle_cep_target,
    };

    #[test]
    fn test_build_remote_tmux_attach_and_ssh_eval_commands() {
        assert_eq!(
            parse_optional_parcelle_cep_target("devbox/api:syrah", "vignoble visit").unwrap(),
            ("devbox/api", Some("syrah"))
        );
        assert_eq!(
            parse_optional_parcelle_cep_target("devbox/api", "vignoble visit").unwrap(),
            ("devbox/api", None)
        );
        assert!(parse_optional_parcelle_cep_target("", "vignoble visit").is_err());
        assert!(parse_optional_parcelle_cep_target("devbox/api:-bad", "vignoble visit").is_err());
        assert_eq!(
            extract_remote_basename("/srv/worktrees/api/syrah/", "api"),
            "syrah"
        );
        assert_eq!(extract_remote_basename("~", "devbox/api"), "api");

        let tmux_cmd =
            build_remote_cd_script("/srv/worktrees/api", "devbox/api", Some("syrah"), false)
                .unwrap();
        assert!(tmux_cmd.contains("cd -- '/srv/worktrees/api'"));
        assert!(tmux_cmd.contains("cep cd 'syrah'"));
        assert!(tmux_cmd.contains("new-session -A -s \"api/$cep_name\" -c \"$target_dir\""));
        assert!(tmux_cmd.contains("set-option -g @continuum-restore off"));
        assert!(tmux_cmd.contains("set-option -g @resurrect-dir /dev/null"));

        let ssh_eval = build_remote_ssh_eval_command("user@devbox", &tmux_cmd).unwrap();
        assert!(ssh_eval.starts_with("ssh -t -o 'ControlMaster=auto'"));
        assert!(ssh_eval.contains("'user@devbox'"));
        assert!(ssh_eval.contains("new-session -A -s"));
        assert!(ssh_eval.contains("set-option -g @continuum-restore off"));
        assert!(ssh_eval.contains("api/"));
    }
}
