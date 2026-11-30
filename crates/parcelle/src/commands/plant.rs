use anyhow::{bail, Result};
use clap::Args;
use cli_core::{
    config::PathExpandContext,
    error::CliError,
    parcelle::{
        default_parcelles_toml_path, derive_local_parcelle_name, discover_parcelles_toml_paths,
        load_registered_parcelles, upsert_parcelle_in_toml_file, validate_parcelle_name,
        validate_parcelle_token, validate_ssh_host, ParcelleConfig,
    },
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
    /// Path to the local Git repository to register (defaults to current directory '.')
    #[arg(default_value = ".")]
    pub target: String,

    /// Custom parcelle name (defaults to '<repo>' or '<parent>/<repo>')
    #[arg(long, short = 'n')]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlantTarget {
    Local(PathBuf),
    Remote { host: String, path: String },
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

pub fn execute(args: &PlantArgs, debug: bool) -> Result<()> {
    let cwd = env::current_dir()?;
    let expand_ctx = PathExpandContext::from_env()?;
    let target = parse_plant_target(&args.target, &cwd, &expand_ctx)?;

    let local_path = match target {
        PlantTarget::Local(path) => path,
        PlantTarget::Remote { host, path } => {
            return Err(CliError::Parcelle(format!(
                "Remote parcelle planting ('{host}:{path}') is not supported yet. Pass a local repository path."
            ))
            .into());
        }
    };

    if !local_path.exists() {
        bail!("Path '{}' does not exist.", local_path.display());
    }
    if !local_path.is_dir() {
        bail!("Path '{}' is not a directory.", local_path.display());
    }

    let git = GitRunner::new(&local_path, debug);
    let main_root = git.main_repo_root()?;
    let repo_root = main_root.canonicalize().unwrap_or(main_root);

    let registered = load_registered_parcelles(&expand_ctx)?;
    let normalized_registered = normalize_registered_local_paths(registered);

    let name = match &args.name {
        Some(raw_name) => {
            let trimmed = raw_name.trim();
            validate_parcelle_name(trimmed)?;
            trimmed.to_string()
        }
        None => derive_local_parcelle_name(&repo_root, &normalized_registered)?,
    };

    let parcelles_path = target_parcelles_toml_path(&expand_ctx);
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

        // An existing local directory with a colon in its name is treated as a local path.
        let colon_dir = cwd.join("local:repo");
        fs::create_dir_all(&colon_dir).unwrap();
        assert_eq!(
            parse_plant_target("local:repo", &cwd, &ctx).unwrap(),
            PlantTarget::Local(colon_dir)
        );

        assert_eq!(
            parse_plant_target("user@devbox.corp:repos/web-ui", &cwd, &ctx).unwrap(),
            PlantTarget::Remote {
                host: "user@devbox.corp".to_string(),
                path: "repos/web-ui".to_string(),
            }
        );

        assert!(parse_plant_target("-oProxyCommand=evil:path", &cwd, &ctx).is_err());
        assert!(parse_plant_target("user@devbox:-badpath", &cwd, &ctx).is_err());
        assert!(parse_plant_target("user@devbox:", &cwd, &ctx).is_err());
    }
}
