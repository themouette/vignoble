use crate::{
    error::{CliError, Result},
    version::{self, REPO_NAME, REPO_OWNER},
};
use clap::Args;
use std::path::Path;

#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdateArgs {
    /// Version to update to (for example v0.2.0, 0.2.0, or latest)
    pub version: Option<String>,

    /// Check for updates without installing
    #[arg(long)]
    pub check: bool,

    /// Skip confirmation prompt
    #[arg(long, short = 'y')]
    pub yes: bool,

    /// Target a registered local or remote parcelle (by full name, repo short name, host key for the current repository, name prefix, local path, or '[user@]host:path')
    #[arg(short = 'P', long = "parcelle", conflicts_with_all = ["all", "host"])]
    pub parcelle: Option<String>,

    /// Target one remote machine by host key (short SSH host label or host_alias) over SSH
    #[arg(long = "host", value_name = "HOST", conflicts_with_all = ["parcelle", "all"])]
    pub host: Option<String>,

    /// Target all unique remote parcelle hosts in parallel over SSH, deduplicated by host key
    #[arg(long = "all", conflicts_with_all = ["parcelle", "host"])]
    pub all: bool,
}

/// Check or update `bin_name` from GitHub releases.
/// Returns `Ok(true)` when the binary on disk was updated to a new version.
pub fn execute(bin_name: &str, current_version: &str, args: &UpdateArgs) -> Result<bool> {
    if args.check {
        check_and_display(bin_name, current_version)?;
        Ok(false)
    } else {
        let target_version = match resolve_target_version(current_version, args.version.as_deref())?
        {
            Some(v) => v,
            None => return Ok(false),
        };
        perform_update_binary(bin_name, None, current_version, &target_version, args.yes)?;
        Ok(true)
    }
}

fn check_and_display(bin_name: &str, current_version: &str) -> Result<()> {
    println!("Current version: {}", current_version);
    println!("\nChecking for updates...");

    match get_latest_version()? {
        Some(latest) if version::is_newer_version(current_version, &latest) => {
            println!("New version available: {}", latest);
            println!("\nRun '{} update' to upgrade", bin_name);
        }
        Some(_) => println!("You're already running the latest version"),
        None => println!("Unable to check for updates"),
    }
    Ok(())
}

fn resolve_target_version(current_version: &str, target: Option<&str>) -> Result<Option<String>> {
    println!("Current version: {}", current_version);

    let requested_version = match target {
        Some("latest") | None => None,
        Some(v) => Some(v.trim_start_matches('v').to_string()),
    };

    match requested_version {
        Some(v) => Ok(Some(v)),
        None => match get_latest_version()? {
            Some(latest) => {
                if !version::is_newer_version(current_version, &latest) {
                    println!("You're already running the latest version");
                    return Ok(None);
                }
                println!("New version available: {}", latest);
                Ok(Some(latest))
            }
            None => Err(CliError::UpdateError(
                "Unable to fetch latest version".into(),
            )),
        },
    }
}

fn perform_update_binary(
    bin_name: &str,
    install_path: Option<&Path>,
    current_version: &str,
    target_version: &str,
    skip_confirm: bool,
) -> Result<()> {
    println!("\nDownloading update for {}...", bin_name);

    let clean_current = current_version.split('-').next().unwrap_or(current_version);
    let mut update_builder = self_update::backends::github::Update::configure();
    update_builder
        .repo_owner(REPO_OWNER)
        .repo_name(REPO_NAME)
        .bin_name(bin_name)
        .asset_identifier(bin_name)
        .target(version::current_platform()?)
        .current_version(clean_current)
        .release_tag(format!("v{}", target_version))
        .show_download_progress(true)
        .no_confirm(skip_confirm);

    if let Some(path) = install_path {
        update_builder.bin_install_path(path);
    }

    let updater = update_builder
        .build()
        .map_err(|e| CliError::UpdateError(e.to_string()))?;

    let status = updater.update().map_err(|e| {
        let msg = e.to_string();
        if msg.contains("Permission denied") || msg.contains("EACCES") {
            CliError::PermissionDenied(format!(
                "Cannot replace binary. Try: sudo {} update",
                bin_name
            ))
        } else {
            CliError::UpdateError(msg)
        }
    })?;

    println!(
        "\nSuccessfully updated {} to version {}",
        bin_name,
        status.version()
    );
    Ok(())
}

pub fn get_latest_version() -> Result<Option<String>> {
    let releases = match self_update::backends::github::ReleaseList::configure()
        .repo_owner(REPO_OWNER)
        .repo_name(REPO_NAME)
        .build()
    {
        Ok(list) => list,
        Err(_) => return Ok(None),
    };

    match releases.fetch() {
        Ok(list) => Ok(list
            .into_vec()
            .first()
            .map(|r| r.version().trim_start_matches('v').to_string())),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser, Debug)]
    struct TestCli {
        #[command(flatten)]
        update: UpdateArgs,
    }

    #[test]
    fn test_update_args_fields() {
        let args = UpdateArgs {
            version: Some("v0.2.0".to_string()),
            check: false,
            yes: true,
            parcelle: Some("devbox/web-ui".to_string()),
            host: None,
            all: false,
        };
        assert_eq!(args.version.as_deref(), Some("v0.2.0"));
        assert!(!args.check);
        assert!(args.yes);
        assert_eq!(args.parcelle.as_deref(), Some("devbox/web-ui"));
        assert_eq!(args.host, None);
        assert!(!args.all);
    }

    #[test]
    fn test_update_args_parcelle_and_all_flags_conflict() {
        let by_short = TestCli::try_parse_from(["test", "-P", "devbox/web-ui", "--check"]).unwrap();
        assert_eq!(by_short.update.parcelle.as_deref(), Some("devbox/web-ui"));
        assert_eq!(by_short.update.host, None);
        assert!(by_short.update.check);
        assert!(!by_short.update.all);

        let by_host = TestCli::try_parse_from(["test", "--host", "devbox", "--check"]).unwrap();
        assert_eq!(by_host.update.host.as_deref(), Some("devbox"));
        assert_eq!(by_host.update.parcelle, None);
        assert!(by_host.update.check);
        assert!(!by_host.update.all);

        let by_all = TestCli::try_parse_from(["test", "--all", "0.4.0"]).unwrap();
        assert!(by_all.update.all);
        assert_eq!(by_all.update.version.as_deref(), Some("0.4.0"));
        assert_eq!(by_all.update.parcelle, None);
        assert_eq!(by_all.update.host, None);

        let conflict = TestCli::try_parse_from(["test", "--parcelle", "devbox", "--all"]);
        assert!(conflict.is_err());

        let host_parcelle_conflict =
            TestCli::try_parse_from(["test", "--host", "devbox", "-P", "devbox/web-ui"]);
        assert!(host_parcelle_conflict.is_err());

        let host_all_conflict = TestCli::try_parse_from(["test", "--host", "devbox", "--all"]);
        assert!(host_all_conflict.is_err());
    }
}
