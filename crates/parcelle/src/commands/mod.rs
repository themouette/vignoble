pub mod claim;
pub mod detach;
pub mod list;
pub mod plant;
pub mod release;
pub mod uproot;
pub mod visit;

use anyhow::{bail, Result};
use cep::{
    commands::ExecutionContext as CepExecutionContext, config::EffectiveConfig as CepConfig,
};
use cli_core::{
    config::PathExpandContext,
    error::CliError,
    parcelle::{
        load_registered_parcelles, parse_parcelle_cep_target, resolve_parcelle,
        validate_parcelle_token, ParcelleConfig,
    },
    ssh::{
        run_ssh_background, run_ssh_interactive, shell_quote, SshCommandBuilder, SshError, SshMode,
        SshOutput,
    },
};
use git_core::GitRunner;
use std::path::Path;

/// Quote a remote directory path while allowing leading `~` or `~/` to expand to `$HOME` on the remote host.
pub fn quote_remote_target_dir(remote_path: &str) -> String {
    if remote_path == "~" {
        "\"$HOME\"".to_string()
    } else if let Some(rest) = remote_path.strip_prefix("~/") {
        format!("\"$HOME\"/{}", shell_quote(rest))
    } else {
        shell_quote(remote_path)
    }
}

/// Parse a `<parcelle>:<cep>` target where `<cep>` is required.
pub fn parse_required_parcelle_cep_target<'a>(
    target: &'a str,
    command_name: &str,
) -> Result<(&'a str, &'a str)> {
    let (parcelle_query, cep_opt) = parse_parcelle_cep_target(target);
    if parcelle_query.is_empty() {
        return Err(CliError::Parcelle(format!(
            "Invalid target '{target}' for 'parcelle {command_name}': parcelle name cannot be empty. Expected '<parcelle>:<cep>'."
        ))
        .into());
    }
    let Some(cep) = cep_opt else {
        return Err(CliError::Parcelle(format!(
            "Invalid target '{target}' for 'parcelle {command_name}': missing cep name. Expected '<parcelle>:<cep>' (for example 'web-ui:syrah')."
        ))
        .into());
    };
    validate_parcelle_token(cep, "cep target")?;
    Ok((parcelle_query, cep))
}

/// Parse a `<parcelle>[:<cep>]` target where `:<cep>` is optional.
pub fn parse_optional_parcelle_cep_target<'a>(
    target: &'a str,
    command_name: &str,
) -> Result<(&'a str, Option<&'a str>)> {
    let (parcelle_query, cep_opt) = parse_parcelle_cep_target(target);
    if parcelle_query.is_empty() {
        return Err(CliError::Parcelle(format!(
            "Invalid target '{target}' for 'parcelle {command_name}': parcelle name cannot be empty."
        ))
        .into());
    }
    if let Some(cep) = cep_opt {
        validate_parcelle_token(cep, "cep target")?;
    }
    Ok((parcelle_query, cep_opt))
}

/// Resolve a parcelle query against registered parcelles and the implicit current repository.
pub fn resolve_target_parcelle(
    query: &str,
    cwd: &Path,
    expand_ctx: &PathExpandContext,
    debug: bool,
) -> Result<(String, ParcelleConfig)> {
    let registered = load_registered_parcelles(expand_ctx)?;
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(resolve_parcelle(&registered, trimmed).unwrap_err().into());
    }
    let mut discovered = list::discover_target_parcelles(cwd, &registered, Some(trimmed), debug)?;
    if let Some(target) = discovered.pop() {
        return Ok((target.name, target.config));
    }
    Err(resolve_parcelle(&registered, trimmed).unwrap_err().into())
}

/// Build an isolated local `cep` execution context rooted at `parcelle_cfg.path`.
pub fn build_local_cep_context(
    parcelle_cfg: &ParcelleConfig,
    expand_ctx: &PathExpandContext,
    debug: bool,
) -> Result<CepExecutionContext> {
    let local_path = expand_ctx.expand_path(parcelle_cfg.path.trim());
    let git = GitRunner::new(&local_path, debug);
    let main_repo_root = git.main_repo_root()?;
    let main_repo_root = main_repo_root.canonicalize().unwrap_or(main_repo_root);
    let config = CepConfig::load(&main_repo_root, Some(&main_repo_root))?;
    Ok(CepExecutionContext {
        git,
        main_repo_root,
        config,
    })
}

/// Format a remote `cd <remote_repo_path> && cep ...` command string.
pub fn build_remote_cep_command(
    remote_repo_path: &str,
    cep_args: &[String],
    debug: bool,
) -> String {
    let mut cmd = format!("cd {} && cep", quote_remote_target_dir(remote_repo_path));
    if debug {
        cmd.push_str(" --debug");
    }
    for arg in cep_args {
        cmd.push(' ');
        cmd.push_str(&shell_quote(arg));
    }
    cmd
}

/// Run a non-interactive `cep` command on a remote parcelle over SSH.
pub fn run_remote_cep_background(
    host: &str,
    parcelle_name: &str,
    remote_repo_path: &str,
    cep_args: &[String],
    debug: bool,
) -> Result<SshOutput> {
    let trimmed_path = remote_repo_path.trim();
    if trimmed_path.is_empty() {
        return Err(CliError::Parcelle(format!(
            "Parcelle '{parcelle_name}' has an empty remote path."
        ))
        .into());
    }

    let remote_cmd = build_remote_cep_command(trimmed_path, cep_args, debug);
    let output = run_ssh_background(host, Some(parcelle_name), &remote_cmd, None)?;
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

    Ok(output)
}

/// Extract the final path component from a remote POSIX path, falling back to `fallback`.
pub fn extract_remote_basename<'a>(remote_path: &'a str, fallback: &'a str) -> &'a str {
    let trimmed = remote_path.trim().trim_end_matches('/');
    let base = trimmed.rsplit('/').next().unwrap_or("");
    if base.is_empty() || base == "~" || base == "." || base == ".." {
        fallback.rsplit('/').next().unwrap_or(fallback)
    } else {
        base
    }
}

/// Build the remote shell command that attaches to or creates a `tmux` session in `remote_wt_path`.
pub fn build_remote_tmux_attach_command(
    remote_wt_path: &str,
    repo_name: &str,
    cep_name: &str,
) -> String {
    let socket = saisonnier::tmux::socket_name();
    let session = saisonnier::tmux::session_name(repo_name, cep_name);
    let quoted_dir = quote_remote_target_dir(remote_wt_path);
    format!(
        "cd {dir} && tmux -L {socket} new-session -A -s {session} -c {dir}",
        dir = quoted_dir,
        socket = shell_quote(&socket),
        session = shell_quote(&session),
    )
}

/// Build the `ssh -t ...` command line emitted on stdout when `--shell-eval` is active.
pub fn build_remote_ssh_eval_command(host: &str, remote_cmd: &str) -> Result<String> {
    let args = SshCommandBuilder::new(host, remote_cmd)
        .mode(SshMode::Interactive { allocate_tty: true })
        .build_args()?;
    let formatted_args: Vec<String> = args
        .iter()
        .map(|arg| {
            if arg == "-t" || arg == "-o" {
                arg.clone()
            } else {
                shell_quote(arg)
            }
        })
        .collect();
    Ok(format!("ssh {}", formatted_args.join(" ")))
}

/// Either emit the `ssh -t` command for `eval` (`--shell-eval`) or spawn interactive `ssh -t` directly.
pub fn open_or_emit_remote_session(
    host: &str,
    parcelle_name: &str,
    remote_repo_path: &str,
    remote_wt_path: &str,
    cep_name: &str,
    shell_eval: bool,
) -> Result<()> {
    let repo_name = extract_remote_basename(remote_repo_path, parcelle_name);
    let tmux_cmd = build_remote_tmux_attach_command(remote_wt_path, repo_name, cep_name);
    if shell_eval {
        let ssh_cmd = build_remote_ssh_eval_command(host, &tmux_cmd)?;
        println!("{ssh_cmd}");
        return Ok(());
    }

    let status = run_ssh_interactive(host, &tmux_cmd, None, true)?;
    if !status.success() {
        bail!(
            "Remote session on parcelle '{}' ({}) exited with {}",
            parcelle_name,
            host,
            status
        );
    }
    Ok(())
}
