use crate::parcelle::refresh::{
    try_refresh_repo_keys_with_ssh, RefreshSummary, DEFAULT_REFRESH_TIMEOUT,
};
use anyhow::{bail, Result};
use clap::{builder::ArgPredicate, Args};
use cli_core::{
    config::PathExpandContext,
    error::CliError,
    parcelle::{
        cwd_repo_key, derive_local_parcelle_name, derive_remote_parcelle_name,
        has_explicit_local_prefix, load_registered_parcelles, normalize_registered_local_paths,
        resolve_parcelle_in_repo, upsert_parcelle_in_toml_file, validate_parcelle_name,
        validate_parcelle_token, validate_ssh_host, writable_parcelles_toml_path, ParcelleConfig,
        VIGNOBLE_APP_NAME,
    },
    repo_url::normalize_repo_url,
    ssh::{
        quote_remote_target_dir, run_ssh_background, run_ssh_background_with_builder, shell_quote,
        SshCommandBuilder, SshError, SshMode,
    },
    ui::{color_str, prompt_yes_no, GREEN_TICK_SYMBOL},
};
use git_core::{
    worktree::{get_use_main_worktree_config, set_use_main_worktree_config},
    GitRunner,
};
use std::{
    collections::BTreeMap,
    env, fs,
    io::IsTerminal,
    path::{Path, PathBuf},
    time::Duration,
};

pub const REMOTE_BOOTSTRAP_COMMAND: &str =
    "curl -fsSL https://raw.githubusercontent.com/themouette/vignoble/main/install.sh | bash && vignoble plugin install all";

#[derive(Args, Debug, Clone, Default)]
#[command(group(
    clap::ArgGroup::new("refresh_target")
        .args(["target", "all"])
        .multiple(false)
))]
pub struct PlantArgs {
    /// Local repository path or remote SSH target ('[user@]host:path') to register (defaults to '.'), or parcelle name with --refresh
    #[arg(
        value_name = "TARGET",
        default_value = ".",
        default_value_if("refresh", ArgPredicate::IsPresent, None)
    )]
    pub target: Option<String>,

    /// Custom parcelle name (defaults to '<repo>', '<parent>/<repo>', or '<short-host>/<repo>')
    #[arg(long, short = 'n')]
    pub name: Option<String>,

    /// Push local ~/.config/vignoble/repos/<repo>.toml to the remote host
    #[arg(long)]
    pub sync_config: bool,

    /// Automatically confirm interactive prompts (remote tool bootstrap and --sync-config overwrite)
    #[arg(long, short = 'y')]
    pub yes: bool,

    /// Allow claiming the main worktree when no pooled cep is free (sets cep.use-main-worktree=true)
    #[arg(long = "use-main", conflicts_with = "no_use_main")]
    pub use_main: bool,

    /// Do not claim the main worktree from the pool (sets cep.use-main-worktree=false)
    #[arg(long = "no-use-main", conflicts_with = "use_main")]
    pub no_use_main: bool,

    /// Re-read 'origin' to fill missing repository keys for <TARGET> or --all
    #[arg(
        long,
        requires = "refresh_target",
        conflicts_with_all = ["name", "sync_config", "use_main", "no_use_main"]
    )]
    pub refresh: bool,

    /// Refresh repository keys across all registered parcelles (requires --refresh)
    #[arg(long, requires = "refresh", conflicts_with = "target")]
    pub all: bool,

    /// Overwrite existing repository keys when refreshing (requires --refresh)
    #[arg(long, requires = "refresh")]
    pub force: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlantTarget {
    Local(PathBuf),
    Remote { host: String, path: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProbeResult {
    pub repo_root: String,
    pub has_vignoble: bool,
    pub has_tmux: bool,
    pub use_main_worktree: Option<bool>,
    pub origin_url: Option<String>,
}

/// Parse a `vignoble plant` target into a local filesystem path or a remote `host:path` specification.
pub fn parse_plant_target(
    raw: &str,
    cwd: &Path,
    expand_ctx: &PathExpandContext,
) -> Result<PlantTarget> {
    let trimmed = raw.trim();
    validate_parcelle_token(trimmed, "parcelle target")?;

    let expanded = expand_ctx.expand_path(trimmed);
    let local_candidate = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(&expanded)
    };

    if has_explicit_local_prefix(trimmed) || !trimmed.contains(':') || local_candidate.exists() {
        return Ok(PlantTarget::Local(local_candidate));
    }

    let Some((host_part, remote_path)) = trimmed.split_once(':') else {
        return Ok(PlantTarget::Local(local_candidate));
    };

    if !host_part.contains('@') && (host_part.contains('/') || host_part.contains('\\')) {
        return Ok(PlantTarget::Local(local_candidate));
    }

    validate_ssh_host(host_part)?;
    let remote_trimmed = remote_path.trim();
    if remote_trimmed.is_empty() {
        return Err(CliError::Parcelle(format!(
            "Invalid remote target '{trimmed}': remote repository path after ':' cannot be empty."
        ))
        .into());
    }
    validate_parcelle_token(remote_trimmed, "remote repository path")?;

    Ok(PlantTarget::Remote {
        host: host_part.to_string(),
        path: remote_trimmed.to_string(),
    })
}

/// Build the remote `/bin/sh` script that resolves the main Git repository root and checks remote tools.
pub fn build_remote_probe_script(remote_path: &str) -> String {
    let target_expr = quote_remote_target_dir(remote_path);
    format!(
        "target_dir={target_expr}\n\
         if [ ! -e \"$target_dir\" ]; then\n\
           echo \"Remote path '$target_dir' does not exist.\" >&2\n\
           exit 10\n\
         fi\n\
         if [ ! -d \"$target_dir\" ]; then\n\
           echo \"Remote path '$target_dir' is not a directory.\" >&2\n\
           exit 11\n\
         fi\n\
         if ! cd \"$target_dir\" 2>/dev/null; then\n\
           echo \"Cannot access remote directory '$target_dir'.\" >&2\n\
           exit 11\n\
         fi\n\
         toplevel=$(git rev-parse --show-toplevel 2>/dev/null) || {{\n\
           echo \"Remote path '$target_dir' is not a Git repository.\" >&2\n\
           exit 12\n\
         }}\n\
         common_dir=$(git rev-parse --git-common-dir 2>/dev/null) || {{\n\
           echo \"Remote path '$target_dir' is not a Git repository.\" >&2\n\
           exit 12\n\
         }}\n\
         common_abs=$(cd \"$common_dir\" 2>/dev/null && pwd -P) || {{\n\
           echo \"Failed to resolve Git common directory '$common_dir'.\" >&2\n\
           exit 12\n\
         }}\n\
         if [ \"$(basename \"$common_abs\")\" = \".git\" ]; then\n\
           repo_root=$(cd \"$common_abs/..\" && pwd -P)\n\
         else\n\
           repo_root=$(cd \"$toplevel\" && pwd -P)\n\
         fi\n\
         has_vignoble=0\n\
         if command -v vignoble >/dev/null 2>&1; then\n\
           has_vignoble=1\n\
         fi\n\
         has_tmux=0\n\
         if command -v tmux >/dev/null 2>&1; then\n\
           has_tmux=1\n\
         fi\n\
         use_main=$(git -C \"$repo_root\" config --bool --get cep.use-main-worktree 2>/dev/null || echo unset)\n\
         origin_url=$(git -C \"$repo_root\" remote get-url origin 2>/dev/null || true)\n\
         printf 'REPO_ROOT=%s\\nHAS_VIGNOBLE=%s\\nHAS_TMUX=%s\\nUSE_MAIN=%s\\nORIGIN_URL=%s\\n' \"$repo_root\" \"$has_vignoble\" \"$has_tmux\" \"$use_main\" \"$origin_url\""
    )
}

fn parse_remote_probe_output(
    stdout: &str,
    host: &str,
    remote_path: &str,
) -> Result<RemoteProbeResult> {
    let mut repo_root: Option<String> = None;
    let mut has_vignoble = false;
    let mut has_tmux = false;
    let mut use_main_worktree = None;
    let mut origin_url: Option<String> = None;

    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("REPO_ROOT=") {
            let root = val.trim();
            if !root.is_empty() {
                repo_root = Some(root.to_string());
            }
        } else if let Some(val) = trimmed.strip_prefix("HAS_VIGNOBLE=") {
            has_vignoble = val.trim() == "1";
        } else if let Some(val) = trimmed.strip_prefix("HAS_TMUX=") {
            has_tmux = val.trim() == "1";
        } else if let Some(val) = trimmed.strip_prefix("USE_MAIN=") {
            use_main_worktree = match val.trim() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            };
        } else if let Some(val) = trimmed.strip_prefix("ORIGIN_URL=") {
            let url = val.trim();
            if !url.is_empty() {
                origin_url = Some(url.to_string());
            }
        }
    }

    let Some(repo_root) = repo_root else {
        return Err(CliError::Parcelle(format!(
            "Failed to resolve remote Git repository root for '{host}:{remote_path}'."
        ))
        .into());
    };
    validate_parcelle_token(&repo_root, "remote repository path")?;

    Ok(RemoteProbeResult {
        repo_root,
        has_vignoble,
        has_tmux,
        use_main_worktree,
        origin_url,
    })
}

fn probe_remote_repo_with_ssh(
    host: &str,
    remote_path: &str,
    parcelle_hint: Option<&str>,
    ssh_program: Option<&Path>,
) -> Result<RemoteProbeResult> {
    let script = build_remote_probe_script(remote_path);
    let mut builder = SshCommandBuilder::new(host, &script).mode(SshMode::Background);
    if let Some(prog) = ssh_program {
        builder = builder.ssh_program(prog);
    }
    let output = run_ssh_background_with_builder(&builder, parcelle_hint, None)?;
    if !output.status.success() {
        let stderr = output.stderr_lossy().trim().to_string();
        if matches!(output.status.code(), Some(10..=12)) && !stderr.is_empty() {
            return Err(CliError::Parcelle(format!("On '{host}': {stderr}")).into());
        }
        return Err(SshError::CommandFailed {
            host: host.to_string(),
            exit_code: output.status.code(),
            stderr,
        }
        .into());
    }
    parse_remote_probe_output(&output.stdout_lossy(), host, remote_path)
}

fn extract_remote_repo_basename(canonical_remote_root: &str) -> Result<&str> {
    let trimmed = canonical_remote_root.trim().trim_end_matches('/');
    let repo = trimmed.rsplit('/').next().unwrap_or("");
    if repo.is_empty() || repo == "~" || repo == "." || repo == ".." {
        return Err(CliError::Parcelle(format!(
            "Cannot derive repository name from remote path '{canonical_remote_root}'."
        ))
        .into());
    }
    validate_parcelle_token(repo, "repository name")?;
    validate_parcelle_name(repo)?;
    Ok(repo)
}

fn locate_local_repo_config_path(expand_ctx: &PathExpandContext, repo: &str) -> Result<PathBuf> {
    let file_name = format!("{repo}.toml");
    if let Some(xdg) = expand_ctx
        .env_overrides
        .get("XDG_CONFIG_HOME")
        .map(String::as_str)
        .filter(|v| !v.is_empty())
        .map(|v| expand_ctx.expand_path(v))
    {
        let xdg_path = xdg.join(VIGNOBLE_APP_NAME).join("repos").join(&file_name);
        if xdg_path.is_file() {
            return Ok(xdg_path);
        }
    }

    let primary = expand_ctx
        .home_dir
        .join(".config")
        .join(VIGNOBLE_APP_NAME)
        .join("repos")
        .join(&file_name);
    if primary.is_file() {
        return Ok(primary);
    }

    Err(CliError::Parcelle(format!(
        "Local repository configuration file '~/.config/vignoble/repos/{file_name}' does not exist."
    ))
    .into())
}

/// Build the remote `/bin/sh` script that reads `$HOME/.config/vignoble/repos/<repo>.toml` when present.
pub fn build_remote_read_repo_config_script(repo: &str) -> String {
    let quoted_file = shell_quote(&format!("{repo}.toml"));
    format!(
        "remote_file=\"$HOME/.config/vignoble/repos/\"{quoted_file}\n\
         if [ -f \"$remote_file\" ]; then\n\
           printf 'EXISTS\\n'\n\
           cat \"$remote_file\"\n\
         else\n\
           printf 'MISSING\\n'\n\
         fi"
    )
}

/// Build the remote `/bin/sh` script that writes `$HOME/.config/vignoble/repos/<repo>.toml` atomically from stdin.
pub fn build_remote_write_repo_config_script(repo: &str) -> String {
    let quoted_tmp_prefix = shell_quote(&format!(".{repo}.toml.tmp."));
    let quoted_file = shell_quote(&format!("{repo}.toml"));
    format!(
        "mkdir -p \"$HOME/.config/vignoble/repos\" && tmp=\"$HOME/.config/vignoble/repos/\"{quoted_tmp_prefix}\"$$\" && cat > \"$tmp\" && mv \"$tmp\" \"$HOME/.config/vignoble/repos/\"{quoted_file}"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

/// Render a unified diff between `old_text` and `new_text` with the given file header labels.
pub fn render_unified_diff(
    old_label: &str,
    new_label: &str,
    old_text: &str,
    new_text: &str,
) -> String {
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();
    let m = old_lines.len();
    let n = new_lines.len();

    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            if old_lines[i] == new_lines[j] {
                dp[i][j] = dp[i + 1][j + 1] + 1;
            } else {
                dp[i][j] = dp[i + 1][j].max(dp[i][j + 1]);
            }
        }
    }

    let mut ops = Vec::with_capacity(m + n);
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        if old_lines[i] == new_lines[j] {
            ops.push(DiffOp::Equal(old_lines[i]));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push(DiffOp::Delete(old_lines[i]));
            i += 1;
        } else {
            ops.push(DiffOp::Insert(new_lines[j]));
            j += 1;
        }
    }
    while i < m {
        ops.push(DiffOp::Delete(old_lines[i]));
        i += 1;
    }
    while j < n {
        ops.push(DiffOp::Insert(new_lines[j]));
        j += 1;
    }

    if ops.iter().all(|op| matches!(op, DiffOp::Equal(_))) && old_text != new_text {
        ops.clear();
        for line in &old_lines {
            ops.push(DiffOp::Delete(line));
        }
        for line in &new_lines {
            ops.push(DiffOp::Insert(line));
        }
    }

    let old_start = if m == 0 { 0 } else { 1 };
    let new_start = if n == 0 { 0 } else { 1 };
    let mut out =
        format!("--- {old_label}\n+++ {new_label}\n@@ -{old_start},{m} +{new_start},{n} @@\n");
    for op in ops {
        match op {
            DiffOp::Equal(line) => {
                out.push(' ');
                out.push_str(line);
                out.push('\n');
            }
            DiffOp::Delete(line) => {
                out.push('-');
                out.push_str(line);
                out.push('\n');
            }
            DiffOp::Insert(line) => {
                out.push('+');
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

fn check_and_bootstrap_remote_tools(
    args: &PlantArgs,
    host: &str,
    parcelle_name: &str,
    probe: &RemoteProbeResult,
) -> Result<()> {
    if !probe.has_tmux {
        eprintln!(
            "Warning: 'tmux' was not found on '{host}'. Install tmux on '{host}' to use interactive remote sessions."
        );
    }

    if !probe.has_vignoble {
        let confirmed = if args.yes {
            true
        } else {
            prompt_yes_no(&format!(
                "'vignoble' is not installed on '{host}'. Install vignoble via install.sh and run 'vignoble plugin install all' on '{host}' now?"
            ))?
        };

        if confirmed {
            let output =
                run_ssh_background(host, Some(parcelle_name), REMOTE_BOOTSTRAP_COMMAND, None)?;
            if !output.status.success() {
                let stderr = output.stderr_lossy().trim().to_string();
                return Err(CliError::Parcelle(format!(
                    "Failed to install vignoble on '{host}'{}: {}",
                    output
                        .status
                        .code()
                        .map(|c| format!(" (exit code {c})"))
                        .unwrap_or_default(),
                    if stderr.is_empty() {
                        "remote bootstrap command failed"
                    } else {
                        &stderr
                    }
                ))
                .into());
            }
            println!(
                "{}Installed vignoble and agent plugins on {}",
                color_str(GREEN_TICK_SYMBOL, "green"),
                host
            );
        }
    }

    Ok(())
}

fn sync_repo_config_to_remote(
    args: &PlantArgs,
    host: &str,
    parcelle_name: &str,
    repo: &str,
    local_bytes: &[u8],
) -> Result<()> {
    let read_script = build_remote_read_repo_config_script(repo);
    let read_out = run_ssh_background(host, Some(parcelle_name), &read_script, None)?;
    if !read_out.status.success() {
        return Err(SshError::CommandFailed {
            host: host.to_string(),
            exit_code: read_out.status.code(),
            stderr: read_out.stderr_lossy(),
        }
        .into());
    }

    let remote_existing: Option<&[u8]> =
        if let Some(rest) = read_out.stdout.strip_prefix(b"EXISTS\n") {
            Some(rest)
        } else if read_out.stdout.starts_with(b"MISSING") {
            None
        } else {
            return Err(CliError::Parcelle(format!(
            "Unexpected response while inspecting ~/.config/vignoble/repos/{repo}.toml on '{host}'."
        ))
            .into());
        };

    if let Some(remote_bytes) = remote_existing {
        if remote_bytes == local_bytes {
            println!(
                "{}Remote ~/.config/vignoble/repos/{repo}.toml on {host} is already up to date",
                color_str(GREEN_TICK_SYMBOL, "green")
            );
            return Ok(());
        }

        let remote_text = String::from_utf8_lossy(remote_bytes);
        let local_text = String::from_utf8_lossy(local_bytes);
        let diff = render_unified_diff(
            &format!("{host}:~/.config/vignoble/repos/{repo}.toml"),
            &format!("local:~/.config/vignoble/repos/{repo}.toml"),
            &remote_text,
            &local_text,
        );
        print!("{diff}");

        let confirmed = if args.yes {
            true
        } else {
            prompt_yes_no(&format!(
                "Remote ~/.config/vignoble/repos/{repo}.toml on '{host}' differs. Overwrite it?"
            ))?
        };
        if !confirmed {
            return Err(CliError::Parcelle(format!(
                "Aborted overwriting ~/.config/vignoble/repos/{repo}.toml on '{host}'."
            ))
            .into());
        }
    }

    let write_script = build_remote_write_repo_config_script(repo);
    let write_out =
        run_ssh_background(host, Some(parcelle_name), &write_script, Some(local_bytes))?;
    if !write_out.status.success() {
        return Err(SshError::CommandFailed {
            host: host.to_string(),
            exit_code: write_out.status.code(),
            stderr: write_out.stderr_lossy(),
        }
        .into());
    }

    println!(
        "{}Synced ~/.config/vignoble/repos/{repo}.toml to {}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        host
    );

    Ok(())
}

fn resolve_desired_use_main_worktree(
    args: &PlantArgs,
    current: Option<bool>,
) -> Result<Option<bool>> {
    if args.use_main {
        return Ok(Some(true));
    }
    if args.no_use_main {
        return Ok(Some(false));
    }
    if current.is_none()
        && !args.yes
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
    {
        let answer = prompt_yes_no("Allow claiming the main worktree when no pooled cep is free?")?;
        return Ok(Some(answer));
    }
    Ok(None)
}

fn print_use_main_hint(parcelle_name: &str, enabled: bool) {
    if enabled {
        println!(
            "{}Main worktree pool fallback enabled (change anytime with 'cep main -P {} --disable')",
            color_str(GREEN_TICK_SYMBOL, "green"),
            parcelle_name
        );
    } else {
        println!(
            "{}Main worktree pool fallback disabled (change anytime with 'cep main -P {} --enable')",
            color_str(GREEN_TICK_SYMBOL, "green"),
            parcelle_name
        );
    }
}

fn execute_local(
    args: &PlantArgs,
    local_path: &Path,
    expand_ctx: &PathExpandContext,
    debug: bool,
) -> Result<()> {
    if args.sync_config {
        return Err(CliError::Parcelle(
            "--sync-config is only supported when planting a remote SSH parcelle.".to_string(),
        )
        .into());
    }

    if !local_path.exists() {
        bail!("Path '{}' does not exist.", local_path.display());
    }
    if !local_path.is_dir() {
        bail!("Path '{}' is not a directory.", local_path.display());
    }

    let git = GitRunner::new(local_path, debug);
    let main_root = git.main_repo_root()?;
    let repo_root = main_root.canonicalize().unwrap_or(main_root);

    let registered = load_registered_parcelles(expand_ctx)?;
    let normalized_registered = normalize_registered_local_paths(&registered, expand_ctx);

    let name = match &args.name {
        Some(raw_name) => {
            let trimmed = raw_name.trim();
            validate_parcelle_name(trimmed)?;
            trimmed.to_string()
        }
        None => derive_local_parcelle_name(&repo_root, &normalized_registered)?,
    };

    let desired_use_main =
        resolve_desired_use_main_worktree(args, get_use_main_worktree_config(&git))?;
    if let Some(enabled) = desired_use_main {
        set_use_main_worktree_config(&git, enabled)?;
    }

    let has_existing_repo = registered
        .get(&name)
        .and_then(|c| c.repo.as_deref())
        .is_some_and(|r| !r.trim().is_empty());
    let repo = if has_existing_repo {
        None
    } else {
        git.git(&["remote", "get-url", "origin"])
            .ok()
            .and_then(|url| normalize_repo_url(&url))
            .map(|k| k.0)
    };

    let parcelles_path = writable_parcelles_toml_path(expand_ctx);
    let mut cfg = ParcelleConfig::local(repo_root.to_string_lossy().into_owned());
    cfg.repo = repo;
    upsert_parcelle_in_toml_file(&parcelles_path, &name, &cfg)?;

    println!(
        "{}Planted parcelle {} at {}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&name, "cyan"),
        repo_root.display()
    );
    if let Some(enabled) = desired_use_main {
        print_use_main_hint(&name, enabled);
    }

    Ok(())
}

fn execute_remote_with_ssh(
    args: &PlantArgs,
    host: &str,
    remote_path: &str,
    expand_ctx: &PathExpandContext,
    ssh_program: Option<&Path>,
) -> Result<()> {
    let custom_name = match &args.name {
        Some(raw_name) => {
            let trimmed = raw_name.trim();
            validate_parcelle_name(trimmed)?;
            Some(trimmed.to_string())
        }
        None => None,
    };

    let probe = probe_remote_repo_with_ssh(host, remote_path, custom_name.as_deref(), ssh_program)?;
    let canonical_remote_root = probe.repo_root.clone();

    let name = match custom_name {
        Some(custom) => custom,
        None => derive_remote_parcelle_name(host, &canonical_remote_root)?,
    };

    let registered = load_registered_parcelles(expand_ctx)?;
    if let Some(existing) = registered.get(&name) {
        let is_same =
            existing.host.as_deref() == Some(host) && existing.path == canonical_remote_root;
        if !is_same {
            return Err(CliError::Parcelle(format!(
                "Parcelle name '{name}' is already in use. Pass '--name <name>' to choose a unique parcelle name."
            ))
            .into());
        }
    }

    let local_sync_payload = if args.sync_config {
        let repo = extract_remote_repo_basename(&canonical_remote_root)?.to_string();
        let local_cfg_path = locate_local_repo_config_path(expand_ctx, &repo)?;
        let bytes = fs::read(&local_cfg_path).map_err(|e| CliError::ConfigLoad {
            path: local_cfg_path.display().to_string(),
            error: e.to_string(),
        })?;
        Some((repo, bytes))
    } else {
        None
    };

    check_and_bootstrap_remote_tools(args, host, &name, &probe)?;

    if let Some((repo, local_bytes)) = local_sync_payload {
        sync_repo_config_to_remote(args, host, &name, &repo, &local_bytes)?;
    }

    let desired_use_main = resolve_desired_use_main_worktree(args, probe.use_main_worktree)?;
    if let Some(enabled) = desired_use_main {
        let val = if enabled { "true" } else { "false" };
        let set_cmd = format!(
            "git -C {} config cep.use-main-worktree {}",
            shell_quote(&canonical_remote_root),
            val
        );
        let mut builder = SshCommandBuilder::new(host, &set_cmd).mode(SshMode::Background);
        if let Some(prog) = ssh_program {
            builder = builder.ssh_program(prog);
        }
        let set_out = run_ssh_background_with_builder(&builder, Some(&name), None)?;
        if !set_out.status.success() {
            return Err(SshError::CommandFailed {
                host: host.to_string(),
                exit_code: set_out.status.code(),
                stderr: set_out.stderr_lossy(),
            }
            .into());
        }
    }

    let has_existing_repo = registered
        .get(&name)
        .and_then(|c| c.repo.as_deref())
        .is_some_and(|r| !r.trim().is_empty());
    let repo = if has_existing_repo {
        None
    } else {
        probe
            .origin_url
            .as_deref()
            .and_then(normalize_repo_url)
            .map(|k| k.0)
    };

    let parcelles_path = writable_parcelles_toml_path(expand_ctx);
    let mut cfg = ParcelleConfig::remote(host.to_string(), canonical_remote_root.clone());
    cfg.repo = repo;
    upsert_parcelle_in_toml_file(&parcelles_path, &name, &cfg)?;

    println!(
        "{}Planted parcelle {} at {}:{}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&name, "cyan"),
        host,
        canonical_remote_root
    );
    if let Some(enabled) = desired_use_main {
        print_use_main_hint(&name, enabled);
    }

    Ok(())
}

fn execute_remote(
    args: &PlantArgs,
    host: &str,
    remote_path: &str,
    expand_ctx: &PathExpandContext,
) -> Result<()> {
    execute_remote_with_ssh(args, host, remote_path, expand_ctx, None)
}

/// Refresh repository keys for `--all` or a single `<parcelle>` target.
pub fn execute_refresh_with_ssh(
    args: &PlantArgs,
    cwd: &Path,
    expand_ctx: &PathExpandContext,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
    timeout: Duration,
) -> Result<RefreshSummary> {
    let registered = load_registered_parcelles(expand_ctx)?;
    if args.all {
        if registered.is_empty() {
            let summary = RefreshSummary::default();
            println!("{}", summary.render());
            return Ok(summary);
        }
        let summary = try_refresh_repo_keys_with_ssh(
            &registered,
            args.force,
            timeout,
            expand_ctx,
            ssh_program,
            control_dir,
        )?;
        println!("{}", summary.render());
        return Ok(summary);
    }

    let Some(raw_target) = args
        .target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(CliError::Parcelle(
            "Pass a parcelle name or '--all' with 'vignoble plant --refresh'.".to_string(),
        )
        .into());
    };

    let cwd_repo = cwd_repo_key(&registered, cwd, Some(expand_ctx), false);
    let resolution = resolve_parcelle_in_repo(
        &registered,
        raw_target,
        Some(cwd),
        Some(expand_ctx),
        cwd_repo.as_ref(),
    )?;
    if let Some(ref warning) = resolution.warning {
        eprintln!("{warning}");
    }
    let (resolved_name, cfg) = (resolution.name, resolution.config);
    let mut single_target = BTreeMap::new();
    single_target.insert(resolved_name.to_string(), cfg.clone());

    let summary = try_refresh_repo_keys_with_ssh(
        &single_target,
        args.force,
        timeout,
        expand_ctx,
        ssh_program,
        control_dir,
    )?;
    println!("{}", summary.render());

    if !summary.unreachable.is_empty() {
        return Err(CliError::Parcelle(format!(
            "Failed to refresh repository key for parcelle '{resolved_name}': parcelle is unreachable."
        ))
        .into());
    }

    Ok(summary)
}

pub fn execute(args: &PlantArgs, debug: bool) -> Result<()> {
    let cwd = env::current_dir()?;
    let expand_ctx = PathExpandContext::from_env()?;
    if args.refresh {
        let _ =
            execute_refresh_with_ssh(args, &cwd, &expand_ctx, None, None, DEFAULT_REFRESH_TIMEOUT)?;
        return Ok(());
    }

    let raw_target = args.target.as_deref().unwrap_or(".");
    let target = parse_plant_target(raw_target, &cwd, &expand_ctx)?;

    match target {
        PlantTarget::Local(local_path) => execute_local(args, &local_path, &expand_ctx, debug),
        PlantTarget::Remote { host, path } => execute_remote(args, &host, &path, &expand_ctx),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_parse_plant_target_distinguishes_local_paths_from_remote_specs() {
        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        let cwd = tmp.path().join("cwd");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&cwd).unwrap();
        let ctx = PathExpandContext::for_home(&home);

        assert_eq!(
            parse_plant_target(".", &cwd, &ctx).unwrap(),
            PlantTarget::Local(cwd.join("."))
        );
        assert_eq!(
            parse_plant_target("./foo:bar", &cwd, &ctx).unwrap(),
            PlantTarget::Local(cwd.join("./foo:bar"))
        );
        assert_eq!(
            parse_plant_target("../foo:bar", &cwd, &ctx).unwrap(),
            PlantTarget::Local(cwd.join("../foo:bar"))
        );
        assert_eq!(
            parse_plant_target("/srv/repos/foo:bar", &cwd, &ctx).unwrap(),
            PlantTarget::Local(PathBuf::from("/srv/repos/foo:bar"))
        );
        assert_eq!(
            parse_plant_target("~/work/web-ui", &cwd, &ctx).unwrap(),
            PlantTarget::Local(home.join("work/web-ui"))
        );

        let colon_dir = cwd.join("local:repo");
        fs::create_dir_all(&colon_dir).unwrap();
        assert_eq!(
            parse_plant_target("local:repo", &cwd, &ctx).unwrap(),
            PlantTarget::Local(colon_dir)
        );

        assert_eq!(
            parse_plant_target("devbox:repos/web-ui", &cwd, &ctx).unwrap(),
            PlantTarget::Remote {
                host: "devbox".to_string(),
                path: "repos/web-ui".to_string(),
            }
        );
        assert_eq!(
            parse_plant_target("user@devbox.corp:repos/web-ui", &cwd, &ctx).unwrap(),
            PlantTarget::Remote {
                host: "user@devbox.corp".to_string(),
                path: "repos/web-ui".to_string(),
            }
        );
        assert_eq!(
            parse_plant_target("user@devbox.example.com:~/projects/web-ui", &cwd, &ctx).unwrap(),
            PlantTarget::Remote {
                host: "user@devbox.example.com".to_string(),
                path: "~/projects/web-ui".to_string(),
            }
        );

        assert!(parse_plant_target("-oProxyCommand=evil:path", &cwd, &ctx).is_err());
        assert!(parse_plant_target("user@devbox:-badpath", &cwd, &ctx).is_err());
        assert!(parse_plant_target("user@devbox:", &cwd, &ctx).is_err());
    }

    #[test]
    fn test_quote_remote_target_dir_and_parse_probe_output() {
        assert_eq!(quote_remote_target_dir("~"), "\"$HOME\"");
        assert_eq!(
            quote_remote_target_dir("~/projects/web-ui"),
            "\"$HOME\"/'projects/web-ui'"
        );
        assert_eq!(
            quote_remote_target_dir("/srv/repos/web ui"),
            "'/srv/repos/web ui'"
        );

        let script = build_remote_probe_script("~/projects/web-ui");
        assert!(script.contains(
            "origin_url=$(git -C \"$repo_root\" remote get-url origin 2>/dev/null || true)"
        ));
        assert!(script.contains("ORIGIN_URL=%s"));

        let parsed = parse_remote_probe_output(
            "REPO_ROOT=/home/user/projects/web-ui\nHAS_VIGNOBLE=1\nHAS_TMUX=0\nUSE_MAIN=unset\nORIGIN_URL=\n",
            "user@devbox",
            "~/projects/web-ui",
        )
        .unwrap();
        assert_eq!(
            parsed,
            RemoteProbeResult {
                repo_root: "/home/user/projects/web-ui".to_string(),
                has_vignoble: true,
                has_tmux: false,
                use_main_worktree: None,
                origin_url: None,
            }
        );

        let parsed_true = parse_remote_probe_output(
            "REPO_ROOT=/home/user/projects/web-ui\nHAS_VIGNOBLE=1\nHAS_TMUX=1\nUSE_MAIN=true\nORIGIN_URL=git@github.com:owner/web-ui.git\n",
            "user@devbox",
            "~/projects/web-ui",
        )
        .unwrap();
        assert_eq!(parsed_true.use_main_worktree, Some(true));
        assert_eq!(
            parsed_true.origin_url.as_deref(),
            Some("git@github.com:owner/web-ui.git")
        );

        let parsed_false = parse_remote_probe_output(
            "REPO_ROOT=/home/user/projects/web-ui\nHAS_VIGNOBLE=1\nHAS_TMUX=1\nUSE_MAIN=false\nORIGIN_URL=   \n",
            "user@devbox",
            "~/projects/web-ui",
        )
        .unwrap();
        assert_eq!(parsed_false.use_main_worktree, Some(false));
        assert_eq!(parsed_false.origin_url, None);

        assert!(parse_remote_probe_output(
            "HAS_VIGNOBLE=1\nHAS_TMUX=1\n",
            "user@devbox",
            "~/projects/web-ui"
        )
        .is_err());
    }

    #[test]
    fn test_plant_records_origin_repo_key_and_preserves_existing_repo_across_local_and_remote() {
        use cli_core::parcelle::{default_parcelles_toml_path, load_parcelles_from_toml_file};
        use std::process::Command;

        let tmp = tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let ctx = PathExpandContext::for_home(&home);
        let parcelles_path = default_parcelles_toml_path(&ctx);

        let init_repo = |dir: &Path, origin: Option<&str>| {
            fs::create_dir_all(dir).unwrap();
            let run = |args: &[&str]| {
                let out = Command::new("git")
                    .args(args)
                    .current_dir(dir)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .output()
                    .unwrap();
                assert!(out.status.success(), "git {:?} failed", args);
            };
            run(&["init", "-b", "main"]);
            if let Some(url) = origin {
                run(&["remote", "add", "origin", url]);
            }
        };

        let default_plant_args = |target: &str| PlantArgs {
            target: Some(target.to_string()),
            name: None,
            sync_config: false,
            yes: true,
            use_main: false,
            no_use_main: false,
            refresh: false,
            all: false,
            force: false,
        };

        // 1. Local repo without `origin` and with local-path `origin`: `repo` is absent.
        let no_origin_repo = tmp.path().join("no-origin");
        init_repo(&no_origin_repo, None);
        execute_local(
            &default_plant_args(no_origin_repo.to_str().unwrap()),
            &no_origin_repo,
            &ctx,
            false,
        )
        .unwrap();

        let local_origin_repo = tmp.path().join("local-origin");
        init_repo(&local_origin_repo, Some("/srv/git/local-origin.git"));
        execute_local(
            &default_plant_args(local_origin_repo.to_str().unwrap()),
            &local_origin_repo,
            &ctx,
            false,
        )
        .unwrap();

        let loaded = load_parcelles_from_toml_file(&parcelles_path, &ctx).unwrap();
        assert_eq!(loaded.get("no-origin").unwrap().repo, None);
        assert_eq!(loaded.get("local-origin").unwrap().repo, None);

        // 2. Local repo with GitHub `origin`: `repo` is normalized and stored.
        let github_repo = tmp.path().join("web-ui");
        init_repo(&github_repo, Some("git@GitHub.com:Owner/web-ui.git"));
        execute_local(
            &default_plant_args(github_repo.to_str().unwrap()),
            &github_repo,
            &ctx,
            false,
        )
        .unwrap();

        let loaded = load_parcelles_from_toml_file(&parcelles_path, &ctx).unwrap();
        assert_eq!(
            loaded.get("web-ui").unwrap().repo.as_deref(),
            Some("github.com/Owner/web-ui")
        );

        // Re-planting `web-ui` after changing its `origin` URL keeps the existing `repo`.
        let set_origin = Command::new("git")
            .args([
                "remote",
                "set-url",
                "origin",
                "https://github.com/other/fork.git",
            ])
            .current_dir(&github_repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(set_origin.status.success());

        execute_local(
            &default_plant_args(github_repo.to_str().unwrap()),
            &github_repo,
            &ctx,
            false,
        )
        .unwrap();
        let loaded = load_parcelles_from_toml_file(&parcelles_path, &ctx).unwrap();
        assert_eq!(
            loaded.get("web-ui").unwrap().repo.as_deref(),
            Some("github.com/Owner/web-ui")
        );

        // 3. Hand-written `repo` in `config.toml` is preserved and not shadowed in `parcelles.toml` on local re-plant.
        let static_local = tmp.path().join("static-local");
        init_repo(&static_local, Some("https://github.com/probed/origin.git"));
        let canonical_static_local = static_local.canonicalize().unwrap();
        let cfg_dir = home.join(".config/vignoble");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(
            cfg_dir.join("config.toml"),
            format!(
                "[parcelle.\"static-local\"]\npath = {:?}\nrepo = \"github.com/handwritten/static-local\"\n\n\
                 [parcelle.\"devbox/static-remote\"]\nhost = \"user@devbox\"\npath = \"/srv/static-remote\"\nrepo = \"github.com/handwritten/static-remote\"\n",
                canonical_static_local.to_string_lossy()
            ),
        )
        .unwrap();

        execute_local(
            &default_plant_args(static_local.to_str().unwrap()),
            &static_local,
            &ctx,
            false,
        )
        .unwrap();
        let parcelles_only = load_parcelles_from_toml_file(&parcelles_path, &ctx).unwrap();
        assert_eq!(
            parcelles_only.get("static-local").unwrap().repo,
            None,
            "parcelles.toml must not shadow config.toml repo"
        );
        let merged = load_registered_parcelles(&ctx).unwrap();
        assert_eq!(
            merged.get("static-local").unwrap().repo.as_deref(),
            Some("github.com/handwritten/static-local")
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let ssh_log = tmp.path().join("ssh.log");
            let fake_ssh = tmp.path().join("fake-ssh");
            let origin_env_file = tmp.path().join("remote-origin.txt");
            let root_env_file = tmp.path().join("remote-root.txt");

            fs::write(
                &fake_ssh,
                format!(
                    "#!/bin/sh\n\
                     printf 'call\\n' >> \"{log}\"\n\
                     root=$(cat \"{root}\")\n\
                     origin=$(cat \"{origin}\")\n\
                     printf 'REPO_ROOT=%s\\nHAS_VIGNOBLE=1\\nHAS_TMUX=1\\nUSE_MAIN=true\\nORIGIN_URL=%s\\n' \"$root\" \"$origin\"\n",
                    log = ssh_log.display(),
                    root = root_env_file.display(),
                    origin = origin_env_file.display(),
                ),
            )
            .unwrap();
            let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_ssh, perms).unwrap();

            // Remote plant with a GitHub `origin` issues exactly 1 SSH call and records `repo`.
            fs::write(&root_env_file, "/srv/api").unwrap();
            fs::write(&origin_env_file, "ssh://git@github.com:22/owner/api.git").unwrap();
            execute_remote_with_ssh(
                &default_plant_args("user@devbox:/srv/api"),
                "user@devbox",
                "/srv/api",
                &ctx,
                Some(&fake_ssh),
            )
            .unwrap();

            let ssh_calls = fs::read_to_string(&ssh_log).unwrap();
            assert_eq!(ssh_calls.lines().count(), 1, "expected exactly 1 SSH call");
            let parcelles_only = load_parcelles_from_toml_file(&parcelles_path, &ctx).unwrap();
            assert_eq!(
                parcelles_only.get("devbox/api").unwrap().repo.as_deref(),
                Some("github.com/owner/api")
            );

            // Re-planting `devbox/api` with a different remote `origin` keeps the recorded `repo`.
            fs::write(&origin_env_file, "https://github.com/other/api-fork.git").unwrap();
            execute_remote_with_ssh(
                &default_plant_args("user@devbox:/srv/api"),
                "user@devbox",
                "/srv/api",
                &ctx,
                Some(&fake_ssh),
            )
            .unwrap();
            let parcelles_only = load_parcelles_from_toml_file(&parcelles_path, &ctx).unwrap();
            assert_eq!(
                parcelles_only.get("devbox/api").unwrap().repo.as_deref(),
                Some("github.com/owner/api")
            );

            // Remote plant without `origin` leaves `repo` unset.
            fs::write(&root_env_file, "/srv/no-origin").unwrap();
            fs::write(&origin_env_file, "").unwrap();
            execute_remote_with_ssh(
                &default_plant_args("user@devbox:/srv/no-origin"),
                "user@devbox",
                "/srv/no-origin",
                &ctx,
                Some(&fake_ssh),
            )
            .unwrap();
            let parcelles_only = load_parcelles_from_toml_file(&parcelles_path, &ctx).unwrap();
            assert_eq!(parcelles_only.get("devbox/no-origin").unwrap().repo, None);

            // Remote re-plant when `config.toml` already defines `repo` does not shadow it in `parcelles.toml`.
            fs::write(&root_env_file, "/srv/static-remote").unwrap();
            fs::write(&origin_env_file, "https://github.com/probed/remote.git").unwrap();
            execute_remote_with_ssh(
                &default_plant_args("user@devbox:/srv/static-remote"),
                "user@devbox",
                "/srv/static-remote",
                &ctx,
                Some(&fake_ssh),
            )
            .unwrap();
            let parcelles_only = load_parcelles_from_toml_file(&parcelles_path, &ctx).unwrap();
            assert_eq!(
                parcelles_only.get("devbox/static-remote").unwrap().repo,
                None
            );
            let merged = load_registered_parcelles(&ctx).unwrap();
            assert_eq!(
                merged.get("devbox/static-remote").unwrap().repo.as_deref(),
                Some("github.com/handwritten/static-remote")
            );

            // 4. `plant --refresh`: single-target vs `--all` exit behavior and `--force` overwrite.
            let refresh_ssh = tmp.path().join("refresh-ssh");
            fs::write(
                &refresh_ssh,
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                   *'/srv/api'*)\n\
                     printf 'https://github.com/refreshed/api.git\\n'\n\
                     exit 0\n\
                     ;;\n\
                   *'/srv/no-origin'*)\n\
                     exit 0\n\
                     ;;\n\
                   *'/srv/down'*)\n\
                     echo 'ssh: connect to host devbox port 22: Connection refused' >&2\n\
                     exit 255\n\
                     ;;\n\
                 esac\n\
                 exit 1\n",
            )
            .unwrap();
            let mut rperms = fs::metadata(&refresh_ssh).unwrap().permissions();
            rperms.set_mode(0o755);
            fs::set_permissions(&refresh_ssh, rperms).unwrap();

            upsert_parcelle_in_toml_file(
                &parcelles_path,
                "devbox/down",
                &ParcelleConfig::remote("user@devbox", "/srv/down"),
            )
            .unwrap();

            let refresh_args = |target: Option<&str>, all: bool, force: bool| PlantArgs {
                target: target.map(str::to_string),
                name: None,
                sync_config: false,
                yes: true,
                use_main: false,
                no_use_main: false,
                refresh: true,
                all,
                force,
            };

            // Unknown parcelle returns Err.
            assert!(execute_refresh_with_ssh(
                &refresh_args(Some("unknown/parcelle"), false, false),
                tmp.path(),
                &ctx,
                Some(&refresh_ssh),
                Some(tmp.path()),
                Duration::from_secs(2),
            )
            .is_err());

            // Explicit target against failing SSH (`devbox/down`) returns Err.
            let down_err = execute_refresh_with_ssh(
                &refresh_args(Some("devbox/down"), false, false),
                tmp.path(),
                &ctx,
                Some(&refresh_ssh),
                Some(tmp.path()),
                Duration::from_secs(2),
            )
            .unwrap_err();
            assert!(down_err.to_string().contains("devbox/down"));

            // `--refresh --all` with the same failing SSH returns Ok and reports `devbox/down` in `unreachable`.
            let all_summary = execute_refresh_with_ssh(
                &refresh_args(None, true, false),
                tmp.path(),
                &ctx,
                Some(&refresh_ssh),
                Some(tmp.path()),
                Duration::from_secs(2),
            )
            .unwrap();
            assert_eq!(all_summary.unreachable, vec!["devbox/down".to_string()]);

            // Single-target `already_set` and `no_origin` both return Ok.
            let already_summary = execute_refresh_with_ssh(
                &refresh_args(Some("devbox/api"), false, false),
                tmp.path(),
                &ctx,
                Some(&refresh_ssh),
                Some(tmp.path()),
                Duration::from_secs(2),
            )
            .unwrap();
            assert_eq!(already_summary.already_set, 1);

            let no_origin_summary = execute_refresh_with_ssh(
                &refresh_args(Some("devbox/no-origin"), false, false),
                tmp.path(),
                &ctx,
                Some(&refresh_ssh),
                Some(tmp.path()),
                Duration::from_secs(2),
            )
            .unwrap();
            assert_eq!(no_origin_summary.no_origin, 1);

            // Single-target `--force` overwrites `devbox/api` and returns Ok.
            let force_summary = execute_refresh_with_ssh(
                &refresh_args(Some("devbox/api"), false, true),
                tmp.path(),
                &ctx,
                Some(&refresh_ssh),
                Some(tmp.path()),
                Duration::from_secs(2),
            )
            .unwrap();
            assert_eq!(force_summary.filled, 1);
            let after_force = load_parcelles_from_toml_file(&parcelles_path, &ctx).unwrap();
            assert_eq!(
                after_force.get("devbox/api").unwrap().repo.as_deref(),
                Some("github.com/refreshed/api")
            );
        }
    }

    #[test]
    fn test_render_unified_diff_and_locate_local_repo_config() {
        let diff = render_unified_diff(
            "user@devbox:~/.config/vignoble/repos/web-ui.toml",
            "local:~/.config/vignoble/repos/web-ui.toml",
            "[saisonnier]\ndefault_model = \"sonnet\"\n",
            "[saisonnier]\ndefault_model = \"opus\"\n",
        );
        assert!(diff.contains("--- user@devbox:~/.config/vignoble/repos/web-ui.toml\n"));
        assert!(diff.contains("+++ local:~/.config/vignoble/repos/web-ui.toml\n"));
        assert!(diff.contains("-default_model = \"sonnet\"\n"));
        assert!(diff.contains("+default_model = \"opus\"\n"));

        let tmp = tempdir().unwrap();
        let ctx = PathExpandContext::for_home(tmp.path());
        assert!(locate_local_repo_config_path(&ctx, "web-ui").is_err());

        let repo_cfg = tmp.path().join(".config/vignoble/repos/web-ui.toml");
        fs::create_dir_all(repo_cfg.parent().unwrap()).unwrap();
        fs::write(&repo_cfg, "[saisonnier]\n").unwrap();
        assert_eq!(
            locate_local_repo_config_path(&ctx, "web-ui").unwrap(),
            repo_cfg
        );

        let xdg_dir = tmp.path().join("custom-xdg");
        let xdg_cfg = xdg_dir.join("vignoble/repos/web-ui.toml");
        fs::create_dir_all(xdg_cfg.parent().unwrap()).unwrap();
        fs::write(&xdg_cfg, "[saisonnier]\ndefault_model = \"opus\"\n").unwrap();
        let ctx_with_xdg = ctx.with_env("XDG_CONFIG_HOME", xdg_dir.to_string_lossy().into_owned());
        assert_eq!(
            locate_local_repo_config_path(&ctx_with_xdg, "web-ui").unwrap(),
            xdg_cfg
        );
    }
}
