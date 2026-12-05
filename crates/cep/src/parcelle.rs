use crate::commands::{
    cd::{self, CdArgs},
    claim::{claim_worktree_in_context, ClaimArgs, ClaimWorktreeSpec},
    create::{self, CreateArgs},
    detach::{self, DetachArgs},
    ensure_not_managed_saisonnier,
    list::{self, ListArgs},
    main_wt::{self, MainArgs},
    release::{self, ReleaseArgs},
    remove::{self, RemoveArgs},
    ExecutionContext,
};
use anyhow::{anyhow, bail, Result};
use cli_core::{
    config::PathExpandContext,
    error::CliError,
    parcelle::{
        derive_local_parcelle_name, find_local_parcelle_name, load_registered_parcelles,
        normalize_registered_local_paths, parse_parcelle_cep_target, resolve_parcelle,
        resolve_parcelle_in_repo, validate_parcelle_token, ParcelleConfig,
    },
    repo_url::resolve_origin_repo_key,
    ssh::{
        build_remote_tmux_attach_script, is_interrupt_exit_status, quote_remote_target_dir,
        run_ssh_background, run_ssh_interactive, shell_quote, SshCommandBuilder, SshError, SshMode,
        SshOutput,
    },
    tmux_socket_name,
    ui::{color_str, GREEN_TICK_SYMBOL},
};
use git_core::{worktree::set_history_path, GitRunner};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedParcelle {
    pub name: String,
    pub config: ParcelleConfig,
    pub planted: bool,
    pub is_current: bool,
}

impl ResolvedParcelle {
    pub fn remote_host(&self) -> Option<&str> {
        self.config
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
    }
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

fn derive_implicit_current_name(
    canonical_root: &Path,
    normalized_registered: &BTreeMap<String, ParcelleConfig>,
) -> String {
    derive_local_parcelle_name(canonical_root, normalized_registered).unwrap_or_else(|_| {
        canonical_root
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("current")
            .to_string()
    })
}

/// Resolve the ordered list of parcelles to inspect from the current directory and registry.
pub fn discover_target_parcelles(
    cwd: &Path,
    expand_ctx: &PathExpandContext,
    registered: &BTreeMap<String, ParcelleConfig>,
    filter: Option<&str>,
    debug: bool,
) -> Result<Vec<ResolvedParcelle>> {
    let normalized_registered = normalize_registered_local_paths(registered, expand_ctx);
    let git = GitRunner::new(cwd, debug);
    let cwd_main_root = git.main_repo_root().ok().map(|p| canonicalize_or_keep(&p));

    let planted_current_name = cwd_main_root
        .as_ref()
        .and_then(|cur_root| find_local_parcelle_name(&normalized_registered, cur_root));

    let implicit_current = match (&cwd_main_root, &planted_current_name) {
        (Some(cur_root), None) => Some(ResolvedParcelle {
            name: derive_implicit_current_name(cur_root, &normalized_registered),
            config: ParcelleConfig::local(cur_root.to_string_lossy().into_owned()),
            planted: false,
            is_current: true,
        }),
        _ => None,
    };

    if let Some(raw_filter) = filter.map(str::trim).filter(|f| !f.is_empty()) {
        if raw_filter == "." {
            if let Some(ref cur_name) = planted_current_name {
                if let Some(cfg) = normalized_registered.get(cur_name) {
                    return Ok(vec![ResolvedParcelle {
                        name: cur_name.clone(),
                        config: cfg.clone(),
                        planted: true,
                        is_current: true,
                    }]);
                }
            }
            if let Some(implicit) = implicit_current {
                return Ok(vec![implicit]);
            }
            bail!(
                "Current directory '{}' is not inside a Git repository.",
                cwd.display()
            );
        }

        if !normalized_registered.contains_key(raw_filter) {
            if let Some(implicit) = implicit_current {
                if implicit.name == raw_filter {
                    return Ok(vec![implicit]);
                }
            }
        }

        let cwd_repo = match (&planted_current_name, &cwd_main_root) {
            (Some(cur_name), _) => normalized_registered
                .get(cur_name)
                .map(ParcelleConfig::repo_key),
            (None, Some(cur_root)) => Some(resolve_origin_repo_key(&git, cur_root)),
            (None, None) => None,
        };
        let resolution = resolve_parcelle_in_repo(
            &normalized_registered,
            raw_filter,
            Some(cwd),
            Some(expand_ctx),
            cwd_repo.as_ref(),
        )?;
        if let Some(ref warning) = resolution.warning {
            eprintln!("{warning}");
        }
        let is_current = planted_current_name.as_deref() == Some(resolution.name);
        return Ok(vec![ResolvedParcelle {
            name: resolution.name.to_string(),
            config: resolution.config.clone(),
            planted: true,
            is_current,
        }]);
    }

    let mut targets = Vec::new();
    if let Some(implicit) = implicit_current {
        targets.push(implicit);
    } else if let Some(ref cur_name) = planted_current_name {
        if let Some(cfg) = normalized_registered.get(cur_name) {
            targets.push(ResolvedParcelle {
                name: cur_name.clone(),
                config: cfg.clone(),
                planted: true,
                is_current: true,
            });
        }
    }

    for (name, cfg) in &normalized_registered {
        if planted_current_name.as_deref() == Some(name.as_str()) {
            continue;
        }
        targets.push(ResolvedParcelle {
            name: name.clone(),
            config: cfg.clone(),
            planted: true,
            is_current: false,
        });
    }

    Ok(targets)
}

/// Resolve a single parcelle query against registered parcelles and the implicit current repository.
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
    discover_target_parcelles(cwd, expand_ctx, &registered, Some(trimmed), debug)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("No parcelle matching '{trimmed}'"))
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
    let mut seen_queries = std::collections::BTreeSet::new();
    let mut cep_targets = Vec::with_capacity(targets.len());

    for raw in targets {
        let (p_query, cep) = parse_required_parcelle_cep_target(raw.trim(), "cep remove")?;
        if seen_queries.insert(p_query) {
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
    ExecutionContext::load_with_context(&local_path, parcelle_name, Some(expand_ctx), debug)
}

/// Format a remote `cd <remote_repo_path> && cep ...` command string.
pub fn build_remote_cep_command(
    remote_repo_path: &str,
    cep_args: &[String],
    debug: bool,
    force_color: bool,
) -> String {
    let color_prefix = if force_color { "CLICOLOR_FORCE=1 " } else { "" };
    let mut cmd = format!(
        "cd {} && {}cep",
        quote_remote_target_dir(remote_repo_path),
        color_prefix
    );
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
    run_remote_cep_background_with_color(
        host,
        parcelle_name,
        remote_repo_path,
        cep_args,
        debug,
        false,
    )
}

/// Run a non-interactive `cep` command on a remote parcelle over SSH with optional color forcing.
pub fn run_remote_cep_background_with_color(
    host: &str,
    parcelle_name: &str,
    remote_repo_path: &str,
    cep_args: &[String],
    debug: bool,
    force_color: bool,
) -> Result<SshOutput> {
    let trimmed_path = remote_repo_path.trim();
    if trimmed_path.is_empty() {
        return Err(CliError::Parcelle(format!(
            "Parcelle '{parcelle_name}' has an empty remote path."
        ))
        .into());
    }

    let remote_cmd = build_remote_cep_command(trimmed_path, cep_args, debug, force_color);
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

pub fn sanitize_session_component(raw: &str) -> String {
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
    if !status.success() && !is_interrupt_exit_status(&status) {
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

fn dispatch_resolved_parcelle<F>(
    resolved: &ResolvedParcelle,
    expand_ctx: &PathExpandContext,
    debug: bool,
    remote_args: Vec<String>,
    remote_empty_stdout_fallback: Option<String>,
    local_fn: F,
) -> Result<()>
where
    F: FnOnce(&ExecutionContext) -> Result<()>,
{
    if let Some(host) = resolved.remote_host() {
        let output = run_remote_cep_background_with_color(
            host,
            &resolved.name,
            &resolved.config.path,
            &remote_args,
            debug,
            console::colors_enabled(),
        )?;
        if !output.stderr.is_empty() {
            eprint!("{}", output.stderr_lossy());
        }
        let stdout = output.stdout_lossy();
        if !stdout.trim().is_empty() {
            print!("{stdout}");
        } else if let Some(fallback) = remote_empty_stdout_fallback {
            print!("{fallback}");
        }
        return Ok(());
    }

    let ctx = build_local_cep_context(
        resolved.planted.then_some(resolved.name.as_str()),
        &resolved.config,
        expand_ctx,
        debug,
    )?;
    local_fn(&ctx)
}

fn dispatch_parcelle_cep<F>(
    parcelle_query: &str,
    cwd: &Path,
    debug: bool,
    remote_args: Vec<String>,
    remote_empty_stdout_fallback: Option<String>,
    local_fn: F,
) -> Result<()>
where
    F: FnOnce(&ExecutionContext) -> Result<()>,
{
    let expand_ctx = PathExpandContext::from_env()?;
    let resolved = resolve_target_parcelle(parcelle_query, cwd, &expand_ctx, debug)?;
    dispatch_resolved_parcelle(
        &resolved,
        &expand_ctx,
        debug,
        remote_args,
        remote_empty_stdout_fallback,
        local_fn,
    )
}

pub fn execute_parcelle_list(args: &ListArgs, cwd: &Path, debug: bool) -> Result<()> {
    let Some(ref p_query) = args.parcelle else {
        unreachable!("execute_parcelle_list requires a parcelle query");
    };
    dispatch_parcelle_cep(
        p_query,
        cwd,
        debug,
        vec!["list".to_string()],
        None,
        list::execute,
    )
}

pub fn execute_parcelle_main(args: &MainArgs, cwd: &Path, debug: bool) -> Result<()> {
    if args.enable || args.disable {
        ensure_not_managed_saisonnier("main")?;
    }
    let Some(ref p_query) = args.parcelle else {
        unreachable!("execute_parcelle_main requires a parcelle query");
    };
    let mut cep_args = vec!["main".to_string()];
    let fallback = if args.enable {
        cep_args.push("--enable".to_string());
        Some(format!(
            "{}Enabled main worktree pool fallback (cep.use-main-worktree = true)\n",
            color_str(GREEN_TICK_SYMBOL, "green")
        ))
    } else if args.disable {
        cep_args.push("--disable".to_string());
        Some(format!(
            "{}Disabled main worktree pool fallback (cep.use-main-worktree = false)\n",
            color_str(GREEN_TICK_SYMBOL, "green")
        ))
    } else {
        None
    };
    dispatch_parcelle_cep(p_query, cwd, debug, cep_args, fallback, |ctx| {
        main_wt::execute(
            ctx,
            &MainArgs {
                parcelle: None,
                enable: args.enable,
                disable: args.disable,
            },
        )
    })
}

pub fn execute_parcelle_create(
    parcelle_query: &str,
    args: &CreateArgs,
    cwd: &Path,
    debug: bool,
) -> Result<()> {
    let mut cep_args = vec!["create".to_string()];
    if let Some(ref branch) = args.branch {
        cep_args.extend(["--branch".to_string(), branch.clone()]);
    }
    if let Some(ref base) = args.base {
        cep_args.extend(["--base".to_string(), base.clone()]);
    }
    if args.claim {
        cep_args.push("--claim".to_string());
    }
    if let Some(ref reason) = args.reason {
        cep_args.extend(["--reason".to_string(), reason.clone()]);
    }
    if let Some(ref name) = args.name {
        cep_args.push(name.clone());
    }
    dispatch_parcelle_cep(parcelle_query, cwd, debug, cep_args, None, |ctx| {
        create::execute(ctx, args)
    })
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

    if let Some(host) = resolved.remote_host() {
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

    if let Some(host) = resolved.remote_host() {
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
    let fallback = format!(
        "{}Detached HEAD in worktree {}\n",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(cep, "cyan")
    );
    dispatch_parcelle_cep(
        parcelle_query,
        cwd,
        debug,
        vec!["detach".to_string(), cep.to_string()],
        Some(fallback),
        |ctx| {
            detach::execute(
                ctx,
                &DetachArgs {
                    target: Some(cep.to_string()),
                    parcelle: None,
                },
            )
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
    let fallback = format!(
        "{}Released worktree {}\n",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(cep, "cyan")
    );
    dispatch_parcelle_cep(
        parcelle_query,
        cwd,
        debug,
        cep_args,
        Some(fallback),
        |ctx| {
            release::execute(
                ctx,
                &ReleaseArgs {
                    target: Some(cep.to_string()),
                    parcelle: None,
                    keep_branch: args.keep_branch,
                    no_tick: args.no_tick,
                    force: args.force,
                },
            )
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
    let mut cep_args = vec!["remove".to_string()];
    if force {
        cep_args.push("--force".to_string());
    }
    cep_args.extend(cep_targets.iter().cloned());
    let mut fallback = String::new();
    for cep in &cep_targets {
        fallback.push_str(&format!(
            "{}Removed worktree {}\n",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(cep, "cyan")
        ));
    }
    dispatch_resolved_parcelle(
        resolved,
        expand_ctx,
        debug,
        cep_args,
        Some(fallback),
        |ctx| {
            remove::execute(
                ctx,
                &RemoveArgs {
                    targets: cep_targets,
                    parcelle: None,
                    force,
                },
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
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

        // Rule 6: host-key resolution from an unplanted repository uses local origin without invoking SSH,
        // and single-parcelle host mismatch warnings print to stderr rather than stdout.
        if std::env::var_os("VIGNOBLE_CEP_MISMATCH_STDERR_CHILD").is_some() {
            let cli = <crate::Cli as clap::Parser>::try_parse_from([
                "cep",
                "cd",
                "--shell-eval",
                "-P",
                "singlebox",
            ])
            .unwrap();
            crate::run(cli).unwrap();
            return;
        }

        let unplanted_repo = tmp.path().join("unplanted-web-ui");
        fs::create_dir_all(&unplanted_repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&unplanted_repo)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {:?} failed", args);
        };
        run_git(&["init", "-b", "main"]);
        run_git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/DataDog/web-ui.git",
        ]);

        let bin_dir = tmp.path().join("fake-bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let ssh_marker = tmp.path().join("ssh-invoked.marker");
        let fake_ssh = bin_dir.join("ssh");
        fs::write(
            &fake_ssh,
            format!(
                "#!/bin/sh\necho \"ssh invoked: $*\" > \"{}\"\nexit 99\n",
                ssh_marker.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_ssh, perms).unwrap();
        }

        let mut registered = BTreeMap::new();
        registered.insert(
            "devbox/api".to_string(),
            ParcelleConfig {
                host: Some("user@devbox".to_string()),
                path: "/srv/api".to_string(),
                repo: Some("github.com/DataDog/api".to_string()),
                host_alias: None,
            },
        );
        registered.insert(
            "devbox/web-ui".to_string(),
            ParcelleConfig {
                host: Some("user@devbox".to_string()),
                path: "/srv/web-ui".to_string(),
                repo: Some("github.com/DataDog/web-ui".to_string()),
                host_alias: None,
            },
        );
        registered.insert(
            "singlebox/api".to_string(),
            ParcelleConfig {
                host: Some("user@singlebox".to_string()),
                path: "/srv/api".to_string(),
                repo: Some("github.com/DataDog/api".to_string()),
                host_alias: None,
            },
        );

        let discovered =
            discover_target_parcelles(&unplanted_repo, &ctx, &registered, Some("devbox"), false)
                .unwrap();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].name, "devbox/web-ui");
        assert!(!ssh_marker.exists(), "resolution must never invoke ssh");

        let parcelles_path = cli_core::parcelle::default_parcelles_toml_path(&ctx);
        for (name, p_cfg) in &registered {
            cli_core::parcelle::upsert_parcelle_in_toml_file(&parcelles_path, name, p_cfg).unwrap();
        }

        let path_with_fake_ssh = format!(
            "{}:{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let child_out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "parcelle::tests::test_target_disambiguation_rules",
                "--nocapture",
            ])
            .current_dir(&unplanted_repo)
            .env("HOME", &home)
            .env_remove("XDG_CONFIG_HOME")
            .env("PATH", &path_with_fake_ssh)
            .env("VIGNOBLE_CEP_MISMATCH_STDERR_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            child_out.status.success(),
            "child test failed: stderr={}",
            String::from_utf8_lossy(&child_out.stderr)
        );
        let child_stdout = String::from_utf8_lossy(&child_out.stdout);
        let child_stderr = String::from_utf8_lossy(&child_out.stderr);
        assert!(
            child_stderr.contains(
                "warning: singlebox/api is github.com/DataDog/api, not the current repository github.com/DataDog/web-ui"
            ),
            "expected mismatch warning on stderr, got stderr:\n{child_stderr}"
        );
        assert!(
            !child_stdout.contains("warning:"),
            "mismatch warning must not appear on stdout:\n{child_stdout}"
        );
        assert!(
            child_stdout.contains("ssh -t "),
            "expected shell-eval ssh command on stdout:\n{child_stdout}"
        );
        assert!(
            !ssh_marker.exists(),
            "shell-eval resolution must not invoke ssh"
        );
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

        let cep_cmd_plain =
            build_remote_cep_command("~/repos/api", &["list".to_string()], false, false);
        assert_eq!(cep_cmd_plain, "cd \"$HOME\"/'repos/api' && cep 'list'");

        let cep_cmd_color = build_remote_cep_command(
            "/srv/my api",
            &["detach".to_string(), "syrah".to_string()],
            true,
            true,
        );
        assert_eq!(
            cep_cmd_color,
            "cd '/srv/my api' && CLICOLOR_FORCE=1 cep --debug 'detach' 'syrah'"
        );
    }
}
