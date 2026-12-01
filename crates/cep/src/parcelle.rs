use crate::{
    commands::{
        cd::{self, CdArgs},
        claim::{claim_worktree_in_context, ClaimArgs, ClaimWorktreeSpec},
        create::{self, validate_worktree_name, CreateArgs},
        detach::{self, DetachArgs},
        ensure_not_managed_saisonnier,
        list::{self, ListArgs},
        release::{self, ReleaseArgs},
        remove::{self, RemoveArgs},
        ExecutionContext,
    },
    config::EffectiveConfig,
    names::pick_unused_cepage,
};
use anyhow::{anyhow, bail, Result};
use cli_core::{
    config::PathExpandContext,
    error::CliError,
    parcelle::{
        derive_local_parcelle_name, load_registered_parcelles, parse_parcelle_cep_target,
        resolve_parcelle, validate_parcelle_token, ParcelleConfig,
    },
    ssh::{
        build_remote_tmux_attach_script, quote_remote_target_dir, run_ssh_background,
        run_ssh_interactive, shell_quote, SshCommandBuilder, SshError, SshMode, SshOutput,
    },
    tmux_socket_name,
    ui::{color_str, GREEN_TICK_SYMBOL},
};
use git_core::{
    worktree::{
        add_worktree_branch, add_worktree_detached, list_worktrees, resolve_worktree_target,
        set_history_path,
    },
    GitRunner,
};
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedParcelle {
    pub name: String,
    pub config: ParcelleConfig,
    pub planted: bool,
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

#[derive(Debug, Clone)]
pub struct VisitParcelleOptions<'a> {
    pub target: &'a str,
    pub claim: bool,
    pub create: bool,
    pub branch: Option<&'a str>,
    pub base: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub force: bool,
    pub print_path: bool,
    pub no_cd: bool,
    pub shell_eval: bool,
}

/// Return true when `raw` is `"-"`, has an explicit local path prefix, or exists on the local filesystem.
pub fn is_local_path_or_dash(
    raw: &str,
    cwd: &Path,
    expand_ctx: Option<&PathExpandContext>,
) -> bool {
    let trimmed = raw.trim();
    if matches!(trimmed, "-" | "." | ".." | "~")
        || trimmed.starts_with("./")
        || trimmed.starts_with("../")
        || trimmed.starts_with('/')
        || trimmed.starts_with("~/")
        || trimmed.starts_with(".\\")
        || trimmed.starts_with("..\\")
        || trimmed.starts_with("~\\")
    {
        return true;
    }

    let bytes = trimmed.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
    {
        return true;
    }

    if Path::new(trimmed).exists() || cwd.join(trimmed).exists() {
        return true;
    }

    if let Some(ctx) = expand_ctx {
        let expanded = ctx.expand_path(trimmed);
        if expanded.exists() || cwd.join(&expanded).exists() {
            return true;
        }
    }

    false
}

/// Return true when `raw` is a `<parcelle>[:<cep>]` specification rather than a bare name or local path.
pub fn is_parcelle_cep_target_spec(
    raw: &str,
    cwd: &Path,
    expand_ctx: Option<&PathExpandContext>,
) -> bool {
    let trimmed = raw.trim();
    trimmed.contains(':') && !is_local_path_or_dash(trimmed, cwd, expand_ctx)
}

/// Parse a `<parcelle>:<cep>` target where `<cep>` is required.
pub fn parse_required_parcelle_cep_target<'a>(
    target: &'a str,
    command_label: &str,
) -> Result<(&'a str, &'a str)> {
    let (parcelle_query, cep_opt) = parse_parcelle_cep_target(target);
    if parcelle_query.is_empty() {
        return Err(CliError::Parcelle(format!(
            "Invalid target '{target}' for '{command_label}': parcelle name cannot be empty. Expected '<parcelle>:<cep>'."
        ))
        .into());
    }
    let Some(cep) = cep_opt else {
        return Err(CliError::Parcelle(format!(
            "Invalid target '{target}' for '{command_label}': missing cep name. Expected '<parcelle>:<cep>' (for example 'web-ui:syrah')."
        ))
        .into());
    };
    validate_parcelle_token(cep, "cep target")?;
    Ok((parcelle_query, cep))
}

/// Parse a `<parcelle>[:<cep>]` target where `:<cep>` is optional.
pub fn parse_optional_parcelle_cep_target<'a>(
    target: &'a str,
    command_label: &str,
) -> Result<(&'a str, Option<&'a str>)> {
    let (parcelle_query, cep_opt) = parse_parcelle_cep_target(target);
    if parcelle_query.is_empty() {
        return Err(CliError::Parcelle(format!(
            "Invalid target '{target}' for '{command_label}': parcelle name cannot be empty."
        ))
        .into());
    }
    if let Some(cep) = cep_opt {
        validate_parcelle_token(cep, "cep target")?;
    }
    Ok((parcelle_query, cep_opt))
}

/// Resolve `-P / --parcelle` and optional `<parcelle>[:<cep>]` target syntax for a single-target `cep` subcommand.
pub fn resolve_command_parcelle_and_target(
    flag_parcelle: Option<&str>,
    raw_target: Option<&str>,
    cwd: &Path,
    expand_ctx: Option<&PathExpandContext>,
    command_name: &str,
    require_cep_when_parcelle: bool,
) -> Result<(Option<String>, Option<String>)> {
    let clean_flag = flag_parcelle.map(str::trim).filter(|s| !s.is_empty());
    let clean_target = raw_target.map(str::trim).filter(|s| !s.is_empty());

    if let Some(target) = clean_target {
        if is_parcelle_cep_target_spec(target, cwd, expand_ctx) {
            if let Some(p_flag) = clean_flag {
                return Err(CliError::Parcelle(format!(
                    "Cannot combine '--parcelle {p_flag}' with '<parcelle>:<cep>' target '{target}' in 'cep {command_name}'. Use either '-P {p_flag} <cep>' or '<parcelle>:<cep>'."
                ))
                .into());
            }
            let command_label = format!("cep {command_name}");
            if require_cep_when_parcelle {
                let (p_query, cep) = parse_required_parcelle_cep_target(target, &command_label)?;
                return Ok((Some(p_query.to_string()), Some(cep.to_string())));
            }
            let (p_query, cep_opt) = parse_optional_parcelle_cep_target(target, &command_label)?;
            return Ok((Some(p_query.to_string()), cep_opt.map(str::to_string)));
        }
    }

    if let Some(p_flag) = clean_flag {
        if require_cep_when_parcelle && clean_target.is_none() {
            return Err(CliError::Parcelle(format!(
                "Missing worktree target for 'cep {command_name}' on parcelle '{p_flag}'. Specify a cep name (for example 'cep {command_name} -P {p_flag} <cep>' or 'cep {command_name} {p_flag}:<cep>')."
            ))
            .into());
        }
        if let Some(cep) = clean_target {
            if cep != "-" {
                validate_parcelle_token(cep, "cep target")?;
            }
        }
        return Ok((Some(p_flag.to_string()), clean_target.map(str::to_string)));
    }

    Ok((None, clean_target.map(str::to_string)))
}

fn canonicalize_or_keep(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn normalize_registered_local_paths(
    parcelles: &BTreeMap<String, ParcelleConfig>,
    expand_ctx: &PathExpandContext,
) -> BTreeMap<String, ParcelleConfig> {
    parcelles
        .iter()
        .map(|(name, cfg)| {
            let mut normalized = cfg.clone();
            if normalized.is_local() {
                let expanded = expand_ctx.expand_path(normalized.path.trim());
                let canonical = canonicalize_or_keep(&expanded);
                normalized.path = canonical.to_string_lossy().into_owned();
            }
            (name.clone(), normalized)
        })
        .collect()
}

/// Resolve a parcelle query against registered parcelles and the implicit current repository.
pub fn resolve_target_parcelle(
    query: &str,
    cwd: &Path,
    expand_ctx: &PathExpandContext,
    debug: bool,
) -> Result<ResolvedParcelle> {
    let registered = load_registered_parcelles(expand_ctx)?;
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(resolve_parcelle(&registered, trimmed).unwrap_err().into());
    }

    let normalized_registered = normalize_registered_local_paths(&registered, expand_ctx);
    let cwd_main_root = GitRunner::new(cwd, debug)
        .main_repo_root()
        .ok()
        .map(|p| canonicalize_or_keep(&p));

    let planted_current_name = cwd_main_root.as_ref().and_then(|cur_root| {
        normalized_registered
            .iter()
            .find(|(_, cfg)| cfg.is_local() && Path::new(&cfg.path) == cur_root)
            .map(|(name, _)| name.clone())
    });

    if trimmed == "." {
        if let Some(ref cur_name) = planted_current_name {
            if let Some(cfg) = registered.get(cur_name) {
                return Ok(ResolvedParcelle {
                    name: cur_name.clone(),
                    config: cfg.clone(),
                    planted: true,
                });
            }
        }
        if let Some(cur_root) = cwd_main_root {
            let implicit_name = derive_local_parcelle_name(&cur_root, &normalized_registered)
                .unwrap_or_else(|_| {
                    cur_root
                        .file_name()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("current")
                        .to_string()
                });
            return Ok(ResolvedParcelle {
                name: implicit_name,
                config: ParcelleConfig::local(cur_root.to_string_lossy().into_owned()),
                planted: false,
            });
        }
        bail!(
            "Current directory '{}' is not inside a Git repository.",
            cwd.display()
        );
    }

    if !registered.contains_key(trimmed) && planted_current_name.is_none() {
        if let Some(ref cur_root) = cwd_main_root {
            let implicit_name = derive_local_parcelle_name(cur_root, &normalized_registered)
                .unwrap_or_else(|_| {
                    cur_root
                        .file_name()
                        .and_then(|s| s.to_str())
                        .filter(|s| !s.is_empty())
                        .unwrap_or("current")
                        .to_string()
                });
            if implicit_name == trimmed {
                return Ok(ResolvedParcelle {
                    name: implicit_name,
                    config: ParcelleConfig::local(cur_root.to_string_lossy().into_owned()),
                    planted: false,
                });
            }
        }
    }

    let (resolved_name, cfg) = resolve_parcelle(&registered, trimmed)?;
    Ok(ResolvedParcelle {
        name: resolved_name.to_string(),
        config: cfg.clone(),
        planted: true,
    })
}

/// Resolve `-P / --parcelle` or `<parcelle>:<cep>` targets for `cep remove`, ensuring all targets belong to one parcelle.
pub fn resolve_remove_parcelle_targets(
    flag_parcelle: Option<&str>,
    targets: &[String],
    cwd: &Path,
    expand_ctx: &PathExpandContext,
    debug: bool,
) -> Result<(Option<ResolvedParcelle>, Vec<String>)> {
    let clean_flag = flag_parcelle.map(str::trim).filter(|s| !s.is_empty());

    if let Some(p_flag) = clean_flag {
        for raw in targets {
            let trimmed = raw.trim();
            if is_parcelle_cep_target_spec(trimmed, cwd, Some(expand_ctx)) {
                return Err(CliError::Parcelle(format!(
                    "Cannot combine '--parcelle {p_flag}' with '<parcelle>:<cep>' target '{trimmed}' in 'cep remove'. Use either '-P {p_flag} <cep>' or '<parcelle>:<cep>'."
                ))
                .into());
            }
            validate_parcelle_token(trimmed, "cep target")?;
        }
        let resolved = resolve_target_parcelle(p_flag, cwd, expand_ctx, debug)?;
        return Ok((
            Some(resolved),
            targets.iter().map(|t| t.trim().to_string()).collect(),
        ));
    }

    let qualified_flags: Vec<bool> = targets
        .iter()
        .map(|t| is_parcelle_cep_target_spec(t.trim(), cwd, Some(expand_ctx)))
        .collect();

    if qualified_flags.iter().all(|&q| !q) {
        return Ok((None, targets.to_vec()));
    }

    if qualified_flags.iter().any(|&q| !q) {
        return Err(CliError::Parcelle(
            "Cannot mix '<parcelle>:<cep>' targets with unqualified targets in 'cep remove'. Qualify all targets or pass '-P <parcelle>'."
                .to_string(),
        )
        .into());
    }

    let mut resolved_parcelle: Option<ResolvedParcelle> = None;
    let mut cep_targets = Vec::with_capacity(targets.len());

    for raw in targets {
        let (p_query, cep) = parse_required_parcelle_cep_target(raw.trim(), "cep remove")?;
        let candidate = resolve_target_parcelle(p_query, cwd, expand_ctx, debug)?;
        if let Some(ref existing) = resolved_parcelle {
            if existing.name != candidate.name {
                return Err(CliError::Parcelle(format!(
                    "Cannot remove worktrees across multiple parcelles in a single command ('{}' and '{}').",
                    existing.name, candidate.name
                ))
                .into());
            }
        } else {
            resolved_parcelle = Some(candidate);
        }
        cep_targets.push(cep.to_string());
    }

    Ok((resolved_parcelle, cep_targets))
}

/// Build an isolated local `cep` execution context rooted at `parcelle_cfg.path`.
pub fn build_local_cep_context(
    parcelle_name: Option<&str>,
    parcelle_cfg: &ParcelleConfig,
    expand_ctx: &PathExpandContext,
    debug: bool,
) -> Result<ExecutionContext> {
    let local_path = expand_ctx.expand_path(parcelle_cfg.path.trim());
    let git = GitRunner::new(&local_path, debug);
    let main_repo_root = git.main_repo_root()?;
    let main_repo_root = main_repo_root.canonicalize().unwrap_or(main_repo_root);
    let config = EffectiveConfig::load_with_context(
        &main_repo_root,
        Some(&main_repo_root),
        parcelle_name,
        Some(expand_ctx),
    )?;
    Ok(ExecutionContext {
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

fn sanitize_session_component(raw: &str) -> String {
    raw.replace(['.', ':'], "_")
}

/// Build the single-shot remote `/bin/sh` script for `cep cd` or `vignoble visit`.
pub fn build_remote_cd_script(
    remote_repo_path: &str,
    parcelle_name: &str,
    cep_target: Option<&str>,
    debug: bool,
) -> Result<String> {
    let trimmed_repo = remote_repo_path.trim();
    if trimmed_repo.is_empty() {
        bail!("Parcelle '{}' has an empty remote path.", parcelle_name);
    }

    if cep_target == Some("-") {
        bail!(
            "Cannot use 'cep cd -' on remote parcelle '{}'.",
            parcelle_name
        );
    }

    let socket = tmux_socket_name();
    let repo_dir = quote_remote_target_dir(trimmed_repo);
    let repo_name =
        sanitize_session_component(extract_remote_basename(trimmed_repo, parcelle_name));

    match cep_target {
        None => {
            let session_expr = shell_quote(&format!("{repo_name}/{repo_name}"));
            let attach = build_remote_tmux_attach_script(&repo_dir, &session_expr, &socket);
            Ok(format!("cd -- {repo_dir} && {attach}"))
        }
        Some(cep) => {
            validate_parcelle_token(cep, "cep target")?;
            let debug_flag = if debug { " --debug" } else { "" };
            let quoted_cep = shell_quote(cep);
            let attach = build_remote_tmux_attach_script(
                "\"$target_dir\"",
                &format!("\"{repo_name}/$cep_name\""),
                &socket,
            );
            Ok(format!(
                "cd -- {repo_dir} && target_dir=$(cep{debug_flag} cd {quoted_cep} 2>/dev/null) || {{ cep{debug_flag} cd {quoted_cep} >/dev/null; exit 1; }}; cep_name=$(basename \"$target_dir\" | tr '.:' '__') && {attach}"
            ))
        }
    }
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

/// Build the single-shot remote `/bin/sh` script that claims a worktree and attaches to `tmux`.
pub fn build_remote_interactive_claim_script(
    remote_repo_path: &str,
    parcelle_name: &str,
    opts: &ClaimOptions<'_>,
    debug: bool,
) -> Result<String> {
    let trimmed_repo = remote_repo_path.trim();
    if trimmed_repo.is_empty() {
        bail!("Parcelle '{}' has an empty remote path.", parcelle_name);
    }

    let socket = tmux_socket_name();
    let repo_dir = quote_remote_target_dir(trimmed_repo);
    let repo_name =
        sanitize_session_component(extract_remote_basename(trimmed_repo, parcelle_name));
    let claim_args = build_remote_claim_args(opts);

    let mut claim_cmd = String::from("cep");
    if debug {
        claim_cmd.push_str(" --debug");
    }
    for arg in &claim_args {
        claim_cmd.push(' ');
        claim_cmd.push_str(&shell_quote(arg));
    }

    let attach = build_remote_tmux_attach_script(
        "\"$target_dir\"",
        &format!("\"{repo_name}/$cep_name\""),
        &socket,
    );
    Ok(format!(
        "cd -- {repo_dir} && target_dir=$({claim_cmd}) && cep_name=$(basename \"$target_dir\" | tr '.:' '__') && {attach}"
    ))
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

/// Emit `ssh -t ...` on stdout when `shell_eval` is true, or execute `run_ssh_interactive` directly.
pub fn open_or_emit_remote_script(
    host: &str,
    parcelle_name: &str,
    script: &str,
    shell_eval: bool,
) -> Result<()> {
    if shell_eval {
        let ssh_cmd = build_remote_ssh_eval_command(host, script)?;
        println!("{ssh_cmd}");
        return Ok(());
    }

    let status = run_ssh_interactive(host, script, None, true)?;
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

/// Claim a worktree on a remote parcelle non-interactively over SSH and return `(cep_short_name, remote_worktree_path)`.
pub fn claim_remote_worktree_non_interactive(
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

pub fn record_local_history(process_cwd: &Path, target_ctx: &ExecutionContext) {
    let cwd_git = GitRunner::new(process_cwd, false);
    if let Ok(current_root) = cwd_git.ensure_git_repository() {
        let _ = set_history_path(&target_ctx.git, &current_root);
    }
}

pub fn execute_parcelle_list(args: &ListArgs, cwd: &Path, debug: bool) -> Result<()> {
    let Some(ref p_query) = args.parcelle else {
        unreachable!("execute_parcelle_list requires a parcelle query");
    };
    let expand_ctx = PathExpandContext::from_env()?;
    let resolved = resolve_target_parcelle(p_query, cwd, &expand_ctx, debug)?;

    if let Some(host) = resolved
        .config
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        let cep_args = vec!["list".to_string()];
        let output = run_remote_cep_background(
            host,
            &resolved.name,
            &resolved.config.path,
            &cep_args,
            debug,
        )?;
        if !output.stderr.is_empty() {
            eprint!("{}", output.stderr_lossy());
        }
        print!("{}", output.stdout_lossy());
        return Ok(());
    }

    let ctx = build_local_cep_context(
        resolved.planted.then_some(resolved.name.as_str()),
        &resolved.config,
        &expand_ctx,
        debug,
    )?;
    list::execute(&ctx)
}

pub fn execute_parcelle_create(
    parcelle_query: &str,
    args: &CreateArgs,
    cwd: &Path,
    debug: bool,
) -> Result<()> {
    let expand_ctx = PathExpandContext::from_env()?;
    let resolved = resolve_target_parcelle(parcelle_query, cwd, &expand_ctx, debug)?;

    if let Some(host) = resolved
        .config
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        let mut cep_args = vec!["create".to_string()];
        if let Some(ref branch) = args.branch {
            cep_args.push("--branch".to_string());
            cep_args.push(branch.clone());
        }
        if let Some(ref base) = args.base {
            cep_args.push("--base".to_string());
            cep_args.push(base.clone());
        }
        if args.claim {
            cep_args.push("--claim".to_string());
        }
        if let Some(ref reason) = args.reason {
            cep_args.push("--reason".to_string());
            cep_args.push(reason.clone());
        }
        if let Some(ref name) = args.name {
            cep_args.push(name.clone());
        }
        let output = run_remote_cep_background(
            host,
            &resolved.name,
            &resolved.config.path,
            &cep_args,
            debug,
        )?;
        if !output.stderr.is_empty() {
            eprint!("{}", output.stderr_lossy());
        }
        print!("{}", output.stdout_lossy());
        return Ok(());
    }

    let ctx = build_local_cep_context(
        resolved.planted.then_some(resolved.name.as_str()),
        &resolved.config,
        &expand_ctx,
        debug,
    )?;
    create::execute(&ctx, args)
}

pub fn execute_parcelle_cd(
    parcelle_query: &str,
    cep_target: Option<&str>,
    shell_eval: bool,
    cwd: &Path,
    debug: bool,
) -> Result<()> {
    let expand_ctx = PathExpandContext::from_env()?;
    let resolved = resolve_target_parcelle(parcelle_query, cwd, &expand_ctx, debug)?;

    if let Some(host) = resolved
        .config
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        let script =
            build_remote_cd_script(&resolved.config.path, &resolved.name, cep_target, debug)?;
        return open_or_emit_remote_script(host, &resolved.name, &script, shell_eval);
    }

    let ctx = build_local_cep_context(
        resolved.planted.then_some(resolved.name.as_str()),
        &resolved.config,
        &expand_ctx,
        debug,
    )?;
    record_local_history(cwd, &ctx);
    cd::execute(
        &ctx,
        &CdArgs {
            target: cep_target.map(str::to_string),
            parcelle: None,
            shell_eval,
        },
    )
}

pub fn execute_parcelle_claim(
    parcelle_query: &str,
    cep_target: Option<&str>,
    args: &ClaimArgs,
    cwd: &Path,
    debug: bool,
) -> Result<()> {
    ensure_not_managed_saisonnier("claim")?;
    let expand_ctx = PathExpandContext::from_env()?;
    let resolved = resolve_target_parcelle(parcelle_query, cwd, &expand_ctx, debug)?;

    let opts = ClaimOptions {
        cep_target,
        branch: args.branch.as_deref(),
        base: args.base.as_deref(),
        reason: args.reason.as_deref(),
        create: args.create,
        force: args.force,
    };

    if let Some(host) = resolved
        .config
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        if args.print_path || args.no_cd {
            let (cep_name, remote_wt_path) = claim_remote_worktree_non_interactive(
                host,
                &resolved.name,
                &resolved.config.path,
                &opts,
                debug,
            )?;
            if args.print_path {
                println!("{remote_wt_path}");
            } else {
                eprintln!(
                    "{}Claimed worktree {}:{} ({}:{})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    color_str(&resolved.name, "cyan"),
                    color_str(&cep_name, "cyan"),
                    host,
                    remote_wt_path
                );
            }
            return Ok(());
        }

        let script = build_remote_interactive_claim_script(
            &resolved.config.path,
            &resolved.name,
            &opts,
            debug,
        )?;
        return open_or_emit_remote_script(host, &resolved.name, &script, args.shell_eval);
    }

    let ctx = build_local_cep_context(
        resolved.planted.then_some(resolved.name.as_str()),
        &resolved.config,
        &expand_ctx,
        debug,
    )?;
    let (wt_name, wt_path) = claim_local_worktree(&ctx, &resolved.name, &opts)?;

    if args.print_path {
        println!("{}", wt_path.display());
        return Ok(());
    }

    eprintln!(
        "{}Claimed worktree {}:{} ({})",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&resolved.name, "cyan"),
        color_str(&wt_name, "cyan"),
        wt_path.display()
    );

    if args.shell_eval && !args.no_cd {
        record_local_history(cwd, &ctx);
        let escaped = wt_path.to_string_lossy().replace('\'', "'\\''");
        println!("cd '{escaped}'");
    }

    Ok(())
}

pub fn execute_parcelle_detach(
    parcelle_query: &str,
    cep: &str,
    cwd: &Path,
    debug: bool,
) -> Result<()> {
    ensure_not_managed_saisonnier("detach")?;
    let expand_ctx = PathExpandContext::from_env()?;
    let resolved = resolve_target_parcelle(parcelle_query, cwd, &expand_ctx, debug)?;

    if let Some(host) = resolved
        .config
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        let cep_args = vec!["detach".to_string(), cep.to_string()];
        let output = run_remote_cep_background(
            host,
            &resolved.name,
            &resolved.config.path,
            &cep_args,
            debug,
        )?;
        if !output.stderr.is_empty() {
            eprint!("{}", output.stderr_lossy());
        }
        let stdout = output.stdout_lossy();
        if !stdout.trim().is_empty() {
            print!("{stdout}");
        } else {
            println!(
                "{}Detached HEAD in worktree {}",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(cep, "cyan")
            );
        }
        return Ok(());
    }

    let ctx = build_local_cep_context(
        resolved.planted.then_some(resolved.name.as_str()),
        &resolved.config,
        &expand_ctx,
        debug,
    )?;
    detach::execute(
        &ctx,
        &DetachArgs {
            target: Some(cep.to_string()),
            parcelle: None,
        },
    )
}

pub fn execute_parcelle_release(
    parcelle_query: &str,
    cep: &str,
    args: &ReleaseArgs,
    cwd: &Path,
    debug: bool,
) -> Result<()> {
    ensure_not_managed_saisonnier("release")?;
    let expand_ctx = PathExpandContext::from_env()?;
    let resolved = resolve_target_parcelle(parcelle_query, cwd, &expand_ctx, debug)?;

    if let Some(host) = resolved
        .config
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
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
        let output = run_remote_cep_background(
            host,
            &resolved.name,
            &resolved.config.path,
            &cep_args,
            debug,
        )?;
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

    let ctx = build_local_cep_context(
        resolved.planted.then_some(resolved.name.as_str()),
        &resolved.config,
        &expand_ctx,
        debug,
    )?;
    release::execute(
        &ctx,
        &ReleaseArgs {
            target: Some(cep.to_string()),
            parcelle: None,
            keep_branch: args.keep_branch,
            no_tick: args.no_tick,
            force: args.force,
        },
    )
}

pub fn execute_parcelle_remove(
    resolved: &ResolvedParcelle,
    cep_targets: Vec<String>,
    force: bool,
    expand_ctx: &PathExpandContext,
    debug: bool,
) -> Result<()> {
    if let Some(host) = resolved
        .config
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        let mut cep_args = vec!["remove".to_string()];
        if force {
            cep_args.push("--force".to_string());
        }
        cep_args.extend(cep_targets.iter().cloned());
        let output = run_remote_cep_background(
            host,
            &resolved.name,
            &resolved.config.path,
            &cep_args,
            debug,
        )?;
        if !output.stderr.is_empty() {
            eprint!("{}", output.stderr_lossy());
        }
        let stdout = output.stdout_lossy();
        if !stdout.trim().is_empty() {
            print!("{stdout}");
        } else {
            for cep in &cep_targets {
                println!(
                    "{}Removed worktree {}",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    color_str(cep, "cyan")
                );
            }
        }
        return Ok(());
    }

    let ctx = build_local_cep_context(
        resolved.planted.then_some(resolved.name.as_str()),
        &resolved.config,
        expand_ctx,
        debug,
    )?;
    remove::execute(
        &ctx,
        &RemoveArgs {
            targets: cep_targets,
            parcelle: None,
            force,
        },
    )
}

fn resolve_local_visit_worktree(
    ctx: &ExecutionContext,
    parcelle_name: &str,
    cep_target: Option<&str>,
    opts: &VisitParcelleOptions<'_>,
) -> Result<PathBuf> {
    let worktrees = list_worktrees(&ctx.git)?;
    let base_ref = ctx.config.resolve_base_ref(&ctx.git, opts.base);

    let dest_path = match cep_target {
        Some(target) => {
            if let Some(wt) = resolve_worktree_target(&ctx.git, &worktrees, target) {
                wt.path
            } else if target == "main" {
                worktrees
                    .iter()
                    .find(|wt| wt.is_main)
                    .map(|wt| wt.path.clone())
                    .ok_or_else(|| anyhow!("Unable to locate main worktree"))?
            } else if opts.create {
                validate_worktree_name(target)?;
                let new_path = ctx
                    .config
                    .resolve_worktree_path(&ctx.main_repo_root, target);
                if let Some(parent) = new_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                if let Some(branch) = opts.branch {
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
            if opts.create {
                let existing_names: HashSet<String> =
                    worktrees.iter().map(|wt| wt.short_name.clone()).collect();
                let new_name = pick_unused_cepage(&existing_names);
                let new_path = ctx
                    .config
                    .resolve_worktree_path(&ctx.main_repo_root, &new_name);
                if let Some(parent) = new_path.parent() {
                    fs::create_dir_all(parent)?;
                }
                if let Some(branch) = opts.branch {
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

fn build_remote_create_command(
    cep_target: Option<&str>,
    opts: &VisitParcelleOptions<'_>,
    debug: bool,
) -> String {
    let mut create_cmd = String::from("cep");
    if debug {
        create_cmd.push_str(" --debug");
    }
    create_cmd.push_str(" create");
    if let Some(branch) = opts.branch {
        create_cmd.push_str(" --branch ");
        create_cmd.push_str(&shell_quote(branch));
    }
    if let Some(base) = opts.base {
        create_cmd.push_str(" --base ");
        create_cmd.push_str(&shell_quote(base));
    }
    if let Some(cep) = cep_target {
        create_cmd.push(' ');
        create_cmd.push_str(&shell_quote(cep));
    }
    create_cmd
}

fn resolve_remote_visit_worktree_non_interactive(
    host: &str,
    parcelle_name: &str,
    remote_repo_path: &str,
    cep_target: Option<&str>,
    opts: &VisitParcelleOptions<'_>,
    debug: bool,
) -> Result<(String, String)> {
    let trimmed_repo = remote_repo_path.trim();
    if trimmed_repo.is_empty() {
        bail!("Parcelle '{}' has an empty remote path.", parcelle_name);
    }

    if opts.create {
        let create_cmd = build_remote_create_command(cep_target, opts, debug);
        let script = match cep_target {
            Some(cep) => format!(
                "cd {} && (cep cd {} 2>/dev/null || ({create_cmd} >&2 && cep cd {} 2>/dev/null))",
                quote_remote_target_dir(trimmed_repo),
                shell_quote(cep),
                shell_quote(cep),
            ),
            None => format!(
                "cd {} && {create_cmd}",
                quote_remote_target_dir(trimmed_repo),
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

fn build_remote_interactive_visit_script(
    remote_repo_path: &str,
    parcelle_name: &str,
    cep_target: Option<&str>,
    opts: &VisitParcelleOptions<'_>,
    debug: bool,
) -> Result<String> {
    if !opts.create {
        return build_remote_cd_script(remote_repo_path, parcelle_name, cep_target, debug);
    }

    let trimmed_repo = remote_repo_path.trim();
    if trimmed_repo.is_empty() {
        bail!("Parcelle '{}' has an empty remote path.", parcelle_name);
    }

    let socket = tmux_socket_name();
    let repo_dir = quote_remote_target_dir(trimmed_repo);
    let repo_name =
        sanitize_session_component(extract_remote_basename(trimmed_repo, parcelle_name));
    let create_cmd = build_remote_create_command(cep_target, opts, debug);
    let attach = build_remote_tmux_attach_script(
        "\"$target_dir\"",
        &format!("\"{repo_name}/$cep_name\""),
        &socket,
    );

    match cep_target {
        Some(cep) => {
            validate_parcelle_token(cep, "cep target")?;
            let quoted_cep = shell_quote(cep);
            Ok(format!(
                "cd -- {repo_dir} && target_dir=$(cep cd {quoted_cep} 2>/dev/null || ({create_cmd} >&2 && cep cd {quoted_cep} 2>/dev/null)) && cep_name=$(basename \"$target_dir\" | tr '.:' '__') && {attach}"
            ))
        }
        None => Ok(format!(
            "cd -- {repo_dir} && create_out=$({create_cmd}) && printf '%s\\n' \"$create_out\" >&2 && target_dir=$(printf '%s\\n' \"$create_out\" | sed -n 's/.* at //p' | tail -n 1) && cep_name=$(basename \"$target_dir\" | tr '.:' '__') && {attach}"
        )),
    }
}

/// Execute `vignoble visit` against a local or remote parcelle.
pub fn execute_visit(opts: &VisitParcelleOptions<'_>, debug: bool) -> Result<()> {
    let should_claim = opts.claim || opts.reason.is_some();
    if should_claim {
        ensure_not_managed_saisonnier("claim")?;
    }

    let (parcelle_query, cep_opt) =
        parse_optional_parcelle_cep_target(opts.target, "vignoble visit")?;
    let cwd = env::current_dir()?;

    if should_claim {
        let claim_args = ClaimArgs {
            target: cep_opt.map(str::to_string),
            parcelle: Some(parcelle_query.to_string()),
            branch: opts.branch.map(str::to_string),
            base: opts.base.map(str::to_string),
            reason: opts.reason.map(str::to_string),
            create: opts.create,
            force: opts.force,
            print_path: opts.print_path,
            no_cd: opts.no_cd,
            shell_eval: opts.shell_eval,
        };
        if !opts.shell_eval && !opts.print_path && !opts.no_cd {
            let expand_ctx = PathExpandContext::from_env()?;
            let resolved = resolve_target_parcelle(parcelle_query, &cwd, &expand_ctx, debug)?;
            if resolved.config.is_local() {
                let ctx = build_local_cep_context(
                    resolved.planted.then_some(resolved.name.as_str()),
                    &resolved.config,
                    &expand_ctx,
                    debug,
                )?;
                let claim_opts = ClaimOptions {
                    cep_target: cep_opt,
                    branch: opts.branch,
                    base: opts.base,
                    reason: opts.reason,
                    create: opts.create,
                    force: opts.force,
                };
                let (wt_name, wt_path) = claim_local_worktree(&ctx, &resolved.name, &claim_opts)?;
                eprintln!(
                    "{}Claimed worktree {}:{} ({})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    color_str(&resolved.name, "cyan"),
                    color_str(&wt_name, "cyan"),
                    wt_path.display()
                );
                record_local_history(&cwd, &ctx);
                println!("{}", wt_path.display());
                eprintln!(
                    "Hint: To change directories in your current shell, enable shell integration:\n  eval \"$(vignoble shell-init)\""
                );
                return Ok(());
            }
        }
        return execute_parcelle_claim(parcelle_query, cep_opt, &claim_args, &cwd, debug);
    }

    let expand_ctx = PathExpandContext::from_env()?;
    let resolved = resolve_target_parcelle(parcelle_query, &cwd, &expand_ctx, debug)?;

    if let Some(host) = resolved
        .config
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        if opts.print_path || opts.no_cd {
            let (_, remote_wt_path) = resolve_remote_visit_worktree_non_interactive(
                host,
                &resolved.name,
                &resolved.config.path,
                cep_opt,
                opts,
                debug,
            )?;
            if opts.print_path {
                println!("{remote_wt_path}");
            }
            return Ok(());
        }

        let script = build_remote_interactive_visit_script(
            &resolved.config.path,
            &resolved.name,
            cep_opt,
            opts,
            debug,
        )?;
        return open_or_emit_remote_script(host, &resolved.name, &script, opts.shell_eval);
    }

    let ctx = build_local_cep_context(
        resolved.planted.then_some(resolved.name.as_str()),
        &resolved.config,
        &expand_ctx,
        debug,
    )?;
    let dest_path = resolve_local_visit_worktree(&ctx, &resolved.name, cep_opt, opts)?;

    if opts.print_path {
        println!("{}", dest_path.display());
        return Ok(());
    }
    if opts.no_cd {
        return Ok(());
    }

    record_local_history(&cwd, &ctx);

    if opts.shell_eval {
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
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_target_disambiguation_rules() {
        let tmp = tempdir().unwrap();
        let cwd = tmp.path().join("cwd");
        let home = tmp.path().join("home");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(&home).unwrap();
        let ctx = PathExpandContext::for_home(&home);

        // Rule 1: "-", explicit local path prefixes, and existing local paths are never treated as <parcelle>:<cep>.
        assert!(is_local_path_or_dash("-", &cwd, Some(&ctx)));
        assert!(is_local_path_or_dash("./foo:bar", &cwd, Some(&ctx)));
        assert!(is_local_path_or_dash("../foo:bar", &cwd, Some(&ctx)));
        assert!(is_local_path_or_dash("/srv/foo:bar", &cwd, Some(&ctx)));
        assert!(is_local_path_or_dash("~/foo:bar", &cwd, Some(&ctx)));
        assert!(is_local_path_or_dash("C:\\foo:bar", &cwd, Some(&ctx)));

        let existing_colon_dir = cwd.join("existing:dir");
        fs::create_dir_all(&existing_colon_dir).unwrap();
        assert!(is_local_path_or_dash("existing:dir", &cwd, Some(&ctx)));
        assert!(!is_parcelle_cep_target_spec(
            "existing:dir",
            &cwd,
            Some(&ctx)
        ));

        // Rule 2: non-path target containing ':' is parsed as <parcelle>[:<cep>].
        assert!(is_parcelle_cep_target_spec(
            "web-ui:syrah",
            &cwd,
            Some(&ctx)
        ));
        assert!(is_parcelle_cep_target_spec(
            "devbox/web-ui:",
            &cwd,
            Some(&ctx)
        ));
        assert_eq!(
            resolve_command_parcelle_and_target(
                None,
                Some("devbox/web-ui:syrah"),
                &cwd,
                Some(&ctx),
                "cd",
                false
            )
            .unwrap(),
            (Some("devbox/web-ui".to_string()), Some("syrah".to_string()))
        );
        assert_eq!(
            resolve_command_parcelle_and_target(
                None,
                Some("web-ui:"),
                &cwd,
                Some(&ctx),
                "cd",
                false
            )
            .unwrap(),
            (Some("web-ui".to_string()), None)
        );

        // Rule 3: reject combining -P/--parcelle with <parcelle>:<cep>.
        let conflict = resolve_command_parcelle_and_target(
            Some("web-ui"),
            Some("devbox/api:syrah"),
            &cwd,
            Some(&ctx),
            "claim",
            false,
        )
        .unwrap_err();
        assert!(conflict
            .to_string()
            .contains("Cannot combine '--parcelle web-ui'"));

        // Rule 4: bare targets without ':' and without '-P' stay local (None parcelle).
        assert_eq!(
            resolve_command_parcelle_and_target(None, Some("syrah"), &cwd, Some(&ctx), "cd", false)
                .unwrap(),
            (None, Some("syrah".to_string()))
        );
        assert_eq!(
            resolve_command_parcelle_and_target(None, Some("-"), &cwd, Some(&ctx), "cd", false)
                .unwrap(),
            (None, Some("-".to_string()))
        );

        // Rule 5: detach and release require a <cep> name when targeting a parcelle.
        assert!(resolve_command_parcelle_and_target(
            Some("web-ui"),
            None,
            &cwd,
            Some(&ctx),
            "detach",
            true
        )
        .is_err());
        assert!(resolve_command_parcelle_and_target(
            None,
            Some("web-ui:"),
            &cwd,
            Some(&ctx),
            "release",
            true
        )
        .is_err());
    }

    #[test]
    fn test_build_remote_cd_and_claim_scripts_and_quoting() {
        let cd_main =
            build_remote_cd_script("~/projects/web.ui", "devbox/web.ui", None, false).unwrap();
        assert!(cd_main.contains("cd -- \"$HOME\"/'projects/web.ui'"));
        assert!(cd_main.contains("new-session -A -s 'web_ui/web_ui'"));

        let cd_dash_err =
            build_remote_cd_script("/srv/api", "devbox/api", Some("-"), false).unwrap_err();
        assert!(cd_dash_err
            .to_string()
            .contains("Cannot use 'cep cd -' on remote parcelle 'devbox/api'"));

        let opts = ClaimOptions {
            cep_target: Some("syrah"),
            branch: Some("feat/login"),
            base: Some("origin/main"),
            reason: Some("fix 'quotes' & $(echo pwned)"),
            create: true,
            force: false,
        };
        let claim_script =
            build_remote_interactive_claim_script("~/repos/api", "devbox/api", &opts, false)
                .unwrap();
        assert!(claim_script.contains("cd -- \"$HOME\"/'repos/api'"));
        assert!(claim_script.contains(
            "cep 'claim' '--print-path' '--create' '--branch' 'feat/login' '--base' 'origin/main' '--reason' 'fix '\\''quotes'\\'' & $(echo pwned)' 'syrah'"
        ));
        assert!(claim_script.contains("exec tmux -L 'vignoble' new-session -A -s"));
    }
}
