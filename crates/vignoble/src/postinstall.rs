use crate::{
    parcelle::refresh::{refresh_repo_keys_with_ssh, RefreshSummary, DEFAULT_REFRESH_TIMEOUT},
    plugin,
};
use anyhow::{Context, Result};
use clap::Args;
use cli_core::{
    config::PathExpandContext,
    parcelle::load_registered_parcelles,
    ui::{color_str, prompt_yes_no, GREEN_TICK_SYMBOL},
};
use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub use cli_core::version::{BuildFlavor, SUITE_SUBTOOLS};
pub const RETIRED_SUBTOOLS: &[&str] = &["parcelle"];

#[derive(Args, Debug, Clone, Default)]
pub struct PostinstallArgs {
    /// Skip confirmation prompts when creating or updating suite links
    #[arg(long, short = 'y')]
    pub yes: bool,

    /// Custom destination directory for links (defaults to ~/.local/bin for -dev/-debug, or the executable directory for releases)
    #[arg(long)]
    pub destination: Option<PathBuf>,
}

/// Backfill missing `repo` keys for all registered parcelles without failing.
/// Return `None` when zero parcelles are registered.
pub fn backfill_registered_repo_keys(
    expand_ctx: &PathExpandContext,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
    timeout: Duration,
) -> Option<RefreshSummary> {
    let registered = load_registered_parcelles(expand_ctx).ok()?;
    if registered.is_empty() {
        return None;
    }
    Some(refresh_repo_keys_with_ssh(
        &registered,
        false,
        timeout,
        expand_ctx,
        ssh_program,
        control_dir,
    ))
}

/// Run `postinstall` with an explicit path expansion context and optional SSH overrides.
pub fn execute_with_context(
    args: &PostinstallArgs,
    version: &str,
    exe_path: &Path,
    expand_ctx: &PathExpandContext,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
    refresh_timeout: Duration,
) -> Result<Option<RefreshSummary>> {
    let flavor = BuildFlavor::from_exe_path(exe_path);

    let bin_dir = match &args.destination {
        Some(dir) => dir.clone(),
        None => match flavor {
            BuildFlavor::Release => exe_path
                .parent()
                .context("Executable path has no parent directory")?
                .to_path_buf(),
            BuildFlavor::Dev | BuildFlavor::Debug => expand_ctx.home_dir.join(".local").join("bin"),
        },
    };

    install_flavored_links(exe_path, &bin_dir, flavor, SUITE_SUBTOOLS, args.yes)?;

    let refresh_summary =
        backfill_registered_repo_keys(expand_ctx, ssh_program, control_dir, refresh_timeout);
    if let Some(ref summary) = refresh_summary {
        println!("{}", summary.render());
    }

    if flavor == BuildFlavor::Release {
        let config = saisonnier::config::EffectiveConfig::load_global_only(expand_ctx)?;
        let upgraded =
            plugin::upgrade_installed_with_profiles(&config.profiles, expand_ctx, version)?;
        for agent_name in upgraded {
            println!(
                "{}Upgraded vignoble plugin for {} to v{}",
                color_str(GREEN_TICK_SYMBOL, "green"),
                agent_name,
                version
            );
        }
    }

    Ok(refresh_summary)
}

pub fn execute(args: &PostinstallArgs, version: &str) -> Result<()> {
    let exe_path = env::current_exe().context("Could not determine current executable path")?;
    let expand_ctx = PathExpandContext::from_env()
        .context("Could not determine home directory for postinstall")?;
    let _ = execute_with_context(
        args,
        version,
        &exe_path,
        &expand_ctx,
        None,
        None,
        DEFAULT_REFRESH_TIMEOUT,
    )?;
    Ok(())
}

/// Ensure suite links for `flavor` exist in `bin_dir`.
///
/// For `BuildFlavor::Dev` (`-dev`) and `BuildFlavor::Debug` (`-debug`), first links
/// `<bin_dir>/vignoble-<suffix> -> <exe_path>`, then links `<bin_dir>/<tool>-<suffix> -> vignoble-<suffix>`.
/// For `BuildFlavor::Release`, links `<bin_dir>/<tool> -> vignoble`.
pub fn install_flavored_links(
    exe_path: &Path,
    bin_dir: &Path,
    flavor: BuildFlavor,
    tools: &[&str],
    yes: bool,
) -> Result<Vec<PathBuf>> {
    fs::create_dir_all(bin_dir)
        .with_context(|| format!("Failed to create directory {}", bin_dir.display()))?;

    let suffix = flavor.suffix();
    let mut linked = Vec::new();

    let umbrella_name = format!("vignoble{}{}", suffix, env::consts::EXE_SUFFIX);
    let umbrella_path = bin_dir.join(&umbrella_name);

    if flavor != BuildFlavor::Release && umbrella_path != exe_path {
        ensure_single_link(
            exe_path,
            exe_path,
            &umbrella_path,
            &format!("vignoble{}", suffix),
            yes,
            &mut linked,
        )?;
    }

    let target_for_subtools = if flavor != BuildFlavor::Release && umbrella_path != exe_path {
        Path::new(&umbrella_name)
    } else {
        exe_path
            .file_name()
            .map(Path::new)
            .context("Executable path has no file name")?
    };
    let canonical_umbrella = if umbrella_path.exists() {
        umbrella_path.as_path()
    } else {
        exe_path
    };

    for &tool in tools {
        let tool_label = format!("{}{}", tool, suffix);
        let tool_file_name = format!("{}{}", tool_label, env::consts::EXE_SUFFIX);
        let link_path = bin_dir.join(&tool_file_name);

        ensure_single_link(
            canonical_umbrella,
            target_for_subtools,
            &link_path,
            &tool_label,
            yes,
            &mut linked,
        )?;
    }

    for &retired in RETIRED_SUBTOOLS {
        let retired_file_name = format!("{}{}{}", retired, suffix, env::consts::EXE_SUFFIX);
        let stale_path = bin_dir.join(&retired_file_name);
        if is_already_linked_to(canonical_umbrella, target_for_subtools, &stale_path) {
            fs::remove_file(&stale_path).with_context(|| {
                format!("Failed to remove retired link at {}", stale_path.display())
            })?;
            println!(
                "{}Removed retired link {}",
                color_str(GREEN_TICK_SYMBOL, "green"),
                stale_path.display()
            );
        }
    }

    Ok(linked)
}

/// Ensure each tool in `tools` is linked to `exe_path` inside `exe_path.parent()`.
pub fn install_suite_links(exe_path: &Path, tools: &[&str], yes: bool) -> Result<Vec<PathBuf>> {
    let exe_dir = exe_path
        .parent()
        .context("Executable path has no parent directory")?;
    install_flavored_links(exe_path, exe_dir, BuildFlavor::Release, tools, yes)
}

fn ensure_single_link(
    source_exe: &Path,
    link_target: &Path,
    link_path: &Path,
    label: &str,
    yes: bool,
    linked: &mut Vec<PathBuf>,
) -> Result<()> {
    if is_already_linked_to(source_exe, link_target, link_path) {
        linked.push(link_path.to_path_buf());
        return Ok(());
    }

    let exists = fs::symlink_metadata(link_path).is_ok();
    if !yes {
        let prompt = if exists {
            format!(
                "Replace existing {} with link to {}?",
                link_path.display(),
                link_target.display()
            )
        } else {
            format!("Install '{}' at {}?", label, link_path.display())
        };
        if !prompt_yes_no(&prompt)? {
            return Ok(());
        }
    }

    if exists {
        fs::remove_file(link_path).with_context(|| {
            format!("Failed to remove existing file at {}", link_path.display())
        })?;
    }

    create_tool_link(source_exe, link_target, link_path)?;
    println!(
        "{}Linked {} -> {}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        link_path.display(),
        link_target.display()
    );
    linked.push(link_path.to_path_buf());
    Ok(())
}

#[cfg(unix)]
fn is_already_linked_to(exe_path: &Path, exe_file_name: &Path, link_path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(link_path) else {
        return false;
    };
    if !meta.file_type().is_symlink() {
        return false;
    }
    let Ok(target) = fs::read_link(link_path) else {
        return false;
    };
    if target == exe_file_name || target == exe_path {
        return true;
    }
    match (link_path.canonicalize(), exe_path.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

#[cfg(windows)]
fn is_already_linked_to(_exe_path: &Path, _exe_file_name: &Path, _link_path: &Path) -> bool {
    // Windows hardlinks point to the old inode after self-update replaces vignoble.exe.
    // Always refresh the hardlink when postinstall runs on Windows.
    false
}

#[cfg(unix)]
fn create_tool_link(_exe_path: &Path, exe_file_name: &Path, link_path: &Path) -> Result<()> {
    std::os::unix::fs::symlink(exe_file_name, link_path).with_context(|| {
        format!(
            "Failed to create symlink {} -> {}",
            link_path.display(),
            exe_file_name.display()
        )
    })
}

#[cfg(windows)]
fn create_tool_link(exe_path: &Path, _exe_file_name: &Path, link_path: &Path) -> Result<()> {
    if fs::hard_link(exe_path, link_path).is_err() {
        fs::copy(exe_path, link_path).with_context(|| {
            format!(
                "Failed to link or copy {} to {}",
                exe_path.display(),
                link_path.display()
            )
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_suite_subtools_excludes_retired_parcelle() {
        assert!(SUITE_SUBTOOLS.contains(&"sarment"));
        assert!(SUITE_SUBTOOLS.contains(&"cep"));
        assert!(SUITE_SUBTOOLS.contains(&"saisonnier"));
        assert!(!SUITE_SUBTOOLS.contains(&"parcelle"));
        assert!(RETIRED_SUBTOOLS.contains(&"parcelle"));
    }

    #[cfg(unix)]
    #[test]
    fn test_install_flavored_links_removes_stale_parcelle_symlinks_safely() {
        let tmp = tempdir().unwrap();

        // 1. Release flavor removes `parcelle -> vignoble`.
        let rel_dir = tmp.path().join("rel");
        fs::create_dir_all(&rel_dir).unwrap();
        let rel_exe = rel_dir.join("vignoble");
        fs::write(&rel_exe, b"release-bin").unwrap();
        let stale_parcelle = rel_dir.join("parcelle");
        std::os::unix::fs::symlink("vignoble", &stale_parcelle).unwrap();

        install_flavored_links(
            &rel_exe,
            &rel_dir,
            BuildFlavor::Release,
            SUITE_SUBTOOLS,
            true,
        )
        .unwrap();
        assert!(
            fs::symlink_metadata(&stale_parcelle).is_err(),
            "expected stale parcelle -> vignoble symlink to be removed"
        );

        // 2. Dev and Debug flavors remove `parcelle-dev -> vignoble-dev` and `parcelle-debug -> vignoble-debug`.
        let local_bin = tmp.path().join("local_bin");
        fs::create_dir_all(&local_bin).unwrap();
        for (subdir, flavor, suffix) in [
            ("release", BuildFlavor::Dev, "-dev"),
            ("debug", BuildFlavor::Debug, "-debug"),
        ] {
            let target_dir = tmp.path().join("target").join(subdir);
            fs::create_dir_all(&target_dir).unwrap();
            let exe = target_dir.join("vignoble");
            fs::write(&exe, b"flavored-bin").unwrap();

            let stale = local_bin.join(format!("parcelle{suffix}"));
            std::os::unix::fs::symlink(format!("vignoble{suffix}"), &stale).unwrap();

            install_flavored_links(&exe, &local_bin, flavor, SUITE_SUBTOOLS, true).unwrap();
            assert!(
                fs::symlink_metadata(&stale).is_err(),
                "expected stale parcelle{suffix} symlink to be removed"
            );
        }

        // 3. Unrelated regular file or symlink to another program named `parcelle` is never deleted.
        let regular_parcelle = rel_dir.join("parcelle");
        fs::write(&regular_parcelle, b"unrelated-regular-file").unwrap();
        install_flavored_links(
            &rel_exe,
            &rel_dir,
            BuildFlavor::Release,
            SUITE_SUBTOOLS,
            true,
        )
        .unwrap();
        assert_eq!(
            fs::read(&regular_parcelle).unwrap(),
            b"unrelated-regular-file"
        );
        fs::remove_file(&regular_parcelle).unwrap();

        let other_bin = tmp.path().join("other-program");
        fs::write(&other_bin, b"other").unwrap();
        std::os::unix::fs::symlink(&other_bin, &regular_parcelle).unwrap();
        install_flavored_links(
            &rel_exe,
            &rel_dir,
            BuildFlavor::Release,
            SUITE_SUBTOOLS,
            true,
        )
        .unwrap();
        assert!(
            fs::symlink_metadata(&regular_parcelle).is_ok(),
            "expected symlink to unrelated binary to be preserved"
        );
    }

    #[test]
    fn test_install_suite_links_creates_and_is_idempotent() {
        let tmp = tempdir().unwrap();
        let exe_path = tmp
            .path()
            .join(format!("vignoble{}", env::consts::EXE_SUFFIX));
        fs::write(&exe_path, b"vignoble-binary").unwrap();

        let linked = install_suite_links(&exe_path, &["sarment", "cep"], true).unwrap();
        assert_eq!(linked.len(), 2);

        let sarment_link = tmp
            .path()
            .join(format!("sarment{}", env::consts::EXE_SUFFIX));
        let cep_link = tmp.path().join(format!("cep{}", env::consts::EXE_SUFFIX));
        assert!(sarment_link.exists());
        assert!(cep_link.exists());

        #[cfg(unix)]
        {
            assert!(fs::symlink_metadata(&sarment_link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(
                fs::read_link(&sarment_link).unwrap(),
                PathBuf::from("vignoble")
            );
            // Second run with yes=false should be a silent no-op without prompting
            let linked_again = install_suite_links(&exe_path, &["sarment", "cep"], false).unwrap();
            assert_eq!(linked_again.len(), 2);
        }
    }

    #[test]
    fn test_install_suite_links_replaces_standalone_file_when_yes() {
        let tmp = tempdir().unwrap();
        let exe_path = tmp
            .path()
            .join(format!("vignoble{}", env::consts::EXE_SUFFIX));
        fs::write(&exe_path, b"vignoble-binary").unwrap();

        let sarment_path = tmp
            .path()
            .join(format!("sarment{}", env::consts::EXE_SUFFIX));
        fs::write(&sarment_path, b"old-standalone-binary").unwrap();

        install_suite_links(&exe_path, &["sarment"], true).unwrap();

        #[cfg(unix)]
        assert!(fs::symlink_metadata(&sarment_path)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn test_build_flavor_detection_and_dev_debug_links() {
        assert_eq!(
            BuildFlavor::from_exe_path(Path::new("/repo/target/release/vignoble")),
            BuildFlavor::Dev
        );
        assert_eq!(
            BuildFlavor::from_exe_path(Path::new("/repo/target/debug/vignoble")),
            BuildFlavor::Debug
        );
        assert_eq!(
            BuildFlavor::from_exe_path(Path::new("/Users/dev/.local/bin/vignoble")),
            BuildFlavor::Release
        );

        let tmp = tempdir().unwrap();
        let target_release = tmp.path().join("target").join("release");
        let local_bin = tmp.path().join("local_bin");
        fs::create_dir_all(&target_release).unwrap();

        let exe_path = target_release.join(format!("vignoble{}", env::consts::EXE_SUFFIX));
        fs::write(&exe_path, b"dev-binary").unwrap();

        let linked = install_flavored_links(
            &exe_path,
            &local_bin,
            BuildFlavor::Dev,
            &["sarment", "cep"],
            true,
        )
        .unwrap();
        assert_eq!(linked.len(), 3);

        let vignoble_dev = local_bin.join(format!("vignoble-dev{}", env::consts::EXE_SUFFIX));
        let sarment_dev = local_bin.join(format!("sarment-dev{}", env::consts::EXE_SUFFIX));
        let cep_dev = local_bin.join(format!("cep-dev{}", env::consts::EXE_SUFFIX));

        assert!(vignoble_dev.exists());
        assert!(sarment_dev.exists());
        assert!(cep_dev.exists());

        #[cfg(unix)]
        {
            use cli_core::parcelle::{
                default_parcelles_toml_path, load_parcelles_from_toml_file,
                upsert_parcelle_in_toml_file, ParcelleConfig,
            };
            use std::os::unix::fs::PermissionsExt;
            use std::process::Command;

            assert_eq!(fs::read_link(&vignoble_dev).unwrap(), exe_path);
            assert_eq!(
                fs::read_link(&sarment_dev).unwrap(),
                PathBuf::from("vignoble-dev")
            );
            assert_eq!(
                fs::read_link(&cep_dev).unwrap(),
                PathBuf::from("vignoble-dev")
            );

            let home = tmp.path().join("home");
            fs::create_dir_all(&home).unwrap();
            let ctx = PathExpandContext::for_home(&home);
            let args = PostinstallArgs {
                yes: true,
                destination: None,
            };

            // Zero registered parcelles: postinstall succeeds and returns None for summary.
            let rel_dir = tmp.path().join("rel_bin");
            fs::create_dir_all(&rel_dir).unwrap();
            let rel_exe = rel_dir.join("vignoble");
            fs::write(&rel_exe, b"release-binary").unwrap();
            assert_eq!(
                execute_with_context(
                    &args,
                    "0.6.2",
                    &rel_exe,
                    &ctx,
                    None,
                    Some(tmp.path()),
                    Duration::from_millis(100),
                )
                .unwrap(),
                None
            );

            let target_debug = tmp.path().join("target").join("debug");
            fs::create_dir_all(&target_debug).unwrap();
            let debug_exe = target_debug.join("vignoble");
            fs::write(&debug_exe, b"debug-binary").unwrap();

            let repo_dir = tmp.path().join("postinstall-repo");
            fs::create_dir_all(&repo_dir).unwrap();
            for git_args in [
                &["init", "-b", "main"][..],
                &[
                    "remote",
                    "add",
                    "origin",
                    "https://github.com/owner/postinstall-repo.git",
                ][..],
            ] {
                let st = Command::new("git")
                    .args(git_args)
                    .current_dir(&repo_dir)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .status()
                    .unwrap();
                assert!(st.success());
            }

            let fake_ssh = tmp.path().join("fake-ssh");
            fs::write(
                &fake_ssh,
                "#!/bin/sh\n\
                 case \"$*\" in\n\
                   *'/srv/down'*) exit 255 ;;\n\
                   *'/srv/slow'*) exec sleep 5 ;;\n\
                 esac\n\
                 exit 1\n",
            )
            .unwrap();
            let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_ssh, perms).unwrap();
            // macOS Endpoint Security scans a new script on first execution and exceeds the 100ms timeout.
            let _ = Command::new(&fake_ssh).status();

            let parcelles_path = default_parcelles_toml_path(&ctx);
            upsert_parcelle_in_toml_file(
                &parcelles_path,
                "postinstall-repo",
                &ParcelleConfig::local(repo_dir.to_string_lossy().into_owned()),
            )
            .unwrap();
            upsert_parcelle_in_toml_file(
                &parcelles_path,
                "devbox/down",
                &ParcelleConfig::remote("user@devbox", "/srv/down"),
            )
            .unwrap();
            upsert_parcelle_in_toml_file(
                &parcelles_path,
                "devbox/slow",
                &ParcelleConfig::remote("user@devbox", "/srv/slow"),
            )
            .unwrap();

            // Run postinstall across Release, Dev, and Debug flavors: non-fatal even with exit 255 and timeout.
            for (idx, exe) in [&rel_exe, &exe_path, &debug_exe].iter().enumerate() {
                let summary = execute_with_context(
                    &args,
                    "0.6.2",
                    exe,
                    &ctx,
                    Some(&fake_ssh),
                    Some(tmp.path()),
                    Duration::from_millis(100),
                )
                .unwrap()
                .expect("expected summary when parcelles are registered");

                if idx == 0 {
                    assert_eq!(summary.filled, 1);
                    assert_eq!(summary.already_set, 0);
                } else {
                    assert_eq!(summary.filled, 0);
                    assert_eq!(summary.already_set, 1);
                }
                assert_eq!(
                    summary.unreachable,
                    vec!["devbox/down".to_string(), "devbox/slow".to_string()]
                );
            }

            let loaded = load_parcelles_from_toml_file(&parcelles_path, &ctx).unwrap();
            assert_eq!(
                loaded.get("postinstall-repo").unwrap().repo.as_deref(),
                Some("github.com/owner/postinstall-repo")
            );
        }
    }
}
