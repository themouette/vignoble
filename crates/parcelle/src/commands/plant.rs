use anyhow::{bail, Result};
use clap::Args;
use cli_core::{
    config::PathExpandContext,
    error::CliError,
    parcelle::{
        default_parcelles_toml_path, derive_local_parcelle_name, derive_remote_parcelle_name,
        discover_parcelles_toml_paths, load_registered_parcelles, upsert_parcelle_in_toml_file,
        validate_parcelle_name, validate_parcelle_token, validate_ssh_host, ParcelleConfig,
    },
    ssh::{run_ssh_background, shell_quote, SshError},
    ui::{color_str, GREEN_TICK_SYMBOL},
};
use git_core::GitRunner;
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
};

#[derive(Args, Debug, Clone)]
pub struct PlantArgs {
    /// Local repository path or remote SSH target ('[user@]host:path') to register (defaults to '.')
    #[arg(default_value = ".")]
    pub target: String,

    /// Custom parcelle name (defaults to '<repo>', '<parent>/<repo>', or '<short-host>/<repo>')
    #[arg(long, short = 'n')]
    pub name: Option<String>,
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
}

fn has_explicit_local_prefix(raw: &str) -> bool {
    if matches!(raw, "." | ".." | "~")
        || raw.starts_with("./")
        || raw.starts_with("../")
        || raw.starts_with('/')
        || raw.starts_with("~/")
        || raw.starts_with(".\\")
        || raw.starts_with("..\\")
        || raw.starts_with("~\\")
    {
        return true;
    }

    let bytes = raw.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

/// Parse a `parcelle plant` target into a local filesystem path or a remote `host:path` specification.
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

fn target_parcelles_toml_path(expand_ctx: &PathExpandContext) -> PathBuf {
    discover_parcelles_toml_paths(expand_ctx)
        .into_iter()
        .last()
        .unwrap_or_else(|| default_parcelles_toml_path(expand_ctx))
}

fn normalize_registered_local_paths(
    parcelles: BTreeMap<String, ParcelleConfig>,
) -> BTreeMap<String, ParcelleConfig> {
    parcelles
        .into_iter()
        .map(|(name, mut cfg)| {
            if cfg.is_local() {
                let p = Path::new(&cfg.path);
                if let Ok(canonical) = p.canonicalize() {
                    cfg.path = canonical.to_string_lossy().into_owned();
                }
            }
            (name, cfg)
        })
        .collect()
}

fn quote_remote_target_dir(remote_path: &str) -> String {
    if remote_path == "~" {
        "\"$HOME\"".to_string()
    } else if let Some(rest) = remote_path.strip_prefix("~/") {
        format!("\"$HOME\"/{}", shell_quote(rest))
    } else {
        shell_quote(remote_path)
    }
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
         printf 'REPO_ROOT=%s\\nHAS_VIGNOBLE=%s\\nHAS_TMUX=%s\\n' \"$repo_root\" \"$has_vignoble\" \"$has_tmux\""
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
    })
}

fn probe_remote_repo(
    host: &str,
    remote_path: &str,
    parcelle_hint: Option<&str>,
) -> Result<RemoteProbeResult> {
    let script = build_remote_probe_script(remote_path);
    let output = run_ssh_background(host, parcelle_hint, &script, None)?;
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

fn execute_local(
    args: &PlantArgs,
    local_path: &Path,
    expand_ctx: &PathExpandContext,
    debug: bool,
) -> Result<()> {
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
    let normalized_registered = normalize_registered_local_paths(registered);

    let name = match &args.name {
        Some(raw_name) => {
            let trimmed = raw_name.trim();
            validate_parcelle_name(trimmed)?;
            trimmed.to_string()
        }
        None => derive_local_parcelle_name(&repo_root, &normalized_registered)?,
    };

    let parcelles_path = target_parcelles_toml_path(expand_ctx);
    let cfg = ParcelleConfig::local(repo_root.to_string_lossy().into_owned());
    upsert_parcelle_in_toml_file(&parcelles_path, &name, &cfg)?;

    println!(
        "{}Planted parcelle {} at {}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&name, "cyan"),
        repo_root.display()
    );

    Ok(())
}

fn execute_remote(
    args: &PlantArgs,
    host: &str,
    remote_path: &str,
    expand_ctx: &PathExpandContext,
) -> Result<()> {
    let custom_name = match &args.name {
        Some(raw_name) => {
            let trimmed = raw_name.trim();
            validate_parcelle_name(trimmed)?;
            Some(trimmed.to_string())
        }
        None => None,
    };

    let probe = probe_remote_repo(host, remote_path, custom_name.as_deref())?;
    let canonical_remote_root = probe.repo_root;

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

    let parcelles_path = target_parcelles_toml_path(expand_ctx);
    let cfg = ParcelleConfig::remote(host.to_string(), canonical_remote_root.clone());
    upsert_parcelle_in_toml_file(&parcelles_path, &name, &cfg)?;

    println!(
        "{}Planted parcelle {} at {}:{}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&name, "cyan"),
        host,
        canonical_remote_root
    );

    Ok(())
}

pub fn execute(args: &PlantArgs, debug: bool) -> Result<()> {
    let cwd = env::current_dir()?;
    let expand_ctx = PathExpandContext::from_env()?;
    let target = parse_plant_target(&args.target, &cwd, &expand_ctx)?;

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

        // Treat an existing local directory with ':' in its name as a local path.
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

        let parsed = parse_remote_probe_output(
            "REPO_ROOT=/home/user/projects/web-ui\nHAS_VIGNOBLE=1\nHAS_TMUX=0\n",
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
            }
        );

        assert!(parse_remote_probe_output(
            "HAS_VIGNOBLE=1\nHAS_TMUX=1\n",
            "user@devbox",
            "~/projects/web-ui"
        )
        .is_err());
    }
}
