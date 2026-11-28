use crate::commands::{ensure_not_managed_saisonnier, ExecutionContext};
use anyhow::{anyhow, bail, Result};
use clap::Args;
use cli_core::ui::{color_str, AGENT_WORKING_SYMBOL, GREEN_TICK_SYMBOL};
use git_core::{
    worktree::{
        clear_agent_marker, detach_worktree_head, get_agent_marker, is_worktree_dirty,
        list_worktrees, resolve_worktree_target, unlock_worktree,
    },
    GitRunner,
};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Args, Debug, Clone)]
pub struct ReleaseArgs {
    /// Target worktree name, branch, or path (defaults to current worktree)
    pub target: Option<String>,

    /// Keep the currently checked-out branch instead of detaching HEAD
    #[arg(long = "keep-branch")]
    pub keep_branch: bool,

    /// Do not run 'saisonnier tick' after releasing the worktree
    #[arg(long = "no-tick")]
    pub no_tick: bool,

    /// Release even if the worktree has uncommitted changes or an active saisonnier marker
    #[arg(short = 'f', long = "force")]
    pub force: bool,
}

pub fn execute(ctx: &ExecutionContext, args: &ReleaseArgs) -> Result<()> {
    ensure_not_managed_saisonnier("release")?;
    let worktrees = list_worktrees(&ctx.git)?;

    let wt = match &args.target {
        Some(target) => resolve_worktree_target(&ctx.git, &worktrees, target)
            .ok_or_else(|| anyhow!("No worktree matching '{}'", target))?,
        None => worktrees
            .iter()
            .find(|wt| wt.is_current)
            .cloned()
            .ok_or_else(|| anyhow!("Unable to determine current worktree"))?,
    };

    if wt.is_main {
        bail!("Cannot release the main repository worktree");
    }

    if !args.force {
        let locked_by_saisonnier = wt
            .locked
            .as_deref()
            .map(|r| r.starts_with("saisonnier:"))
            .unwrap_or(false);
        if locked_by_saisonnier
            && get_agent_marker(&ctx.git, &wt.short_name).as_deref() == Some(AGENT_WORKING_SYMBOL)
        {
            bail!(
                "Worktree '{}' has an active saisonnier running ({}). Stop it with 'saisonnier cancel {}' or pass '--force'.",
                wt.short_name,
                AGENT_WORKING_SYMBOL,
                wt.short_name
            );
        }

        if is_worktree_dirty(&ctx.git, &wt.path)? {
            bail!(
                "Worktree '{}' has uncommitted changes. Commit/stash them or pass '--force'.",
                wt.short_name
            );
        }
    }

    if !args.keep_branch {
        detach_worktree_head(&ctx.git, &wt.path)?;
    }

    if wt.locked.is_some() {
        unlock_worktree(&ctx.git, &wt.path)?;
    }

    let _ = clear_agent_marker(&ctx.git, &wt.short_name);

    println!(
        "{}Released worktree {}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&wt.short_name, "cyan")
    );

    if !args.no_tick && !args.keep_branch {
        trigger_saisonnier_tick(&ctx.git, &ctx.main_repo_root);
    }

    Ok(())
}

fn has_queued_saisonnier_tasks(git: &GitRunner) -> bool {
    let Ok(common_dir) = git.git_common_dir() else {
        return false;
    };
    let queue_dir = common_dir.join("vignoble").join("queue");
    let Ok(entries) = std::fs::read_dir(queue_dir) else {
        return false;
    };
    entries
        .flatten()
        .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
}

/// Resolve the matching `saisonnier` invocation so `-dev` and `-debug` flavors invoke the same build.
pub fn resolve_saisonnier_tick_command(
    current_exe: Option<&Path>,
    arg0: Option<&Path>,
) -> (PathBuf, Vec<String>) {
    let flavor_suffix = arg0
        .and_then(extract_flavor_suffix)
        .or_else(|| current_exe.and_then(extract_flavor_suffix))
        .unwrap_or("");

    if let Some(exe) = current_exe {
        if let Some(stem) = file_stem_without_exe(exe) {
            let base = strip_flavor_suffix(stem);
            if base == "vignoble" {
                return (
                    exe.to_path_buf(),
                    vec!["saisonnier".to_string(), "tick".to_string()],
                );
            }
        }

        if let Some(parent) = exe.parent() {
            let saisonnier_sibling = parent.join(format!(
                "saisonnier{}{}",
                flavor_suffix,
                std::env::consts::EXE_SUFFIX
            ));
            if saisonnier_sibling.is_file() {
                return (saisonnier_sibling, vec!["tick".to_string()]);
            }

            let vignoble_sibling = parent.join(format!(
                "vignoble{}{}",
                flavor_suffix,
                std::env::consts::EXE_SUFFIX
            ));
            if vignoble_sibling.is_file() {
                return (
                    vignoble_sibling,
                    vec!["saisonnier".to_string(), "tick".to_string()],
                );
            }
        }
    }

    (
        PathBuf::from(format!("saisonnier{}", flavor_suffix)),
        vec!["tick".to_string()],
    )
}

fn file_stem_without_exe(path: &Path) -> Option<&str> {
    let name = path.file_name()?.to_str()?;
    Some(name.strip_suffix(".exe").unwrap_or(name))
}

fn extract_flavor_suffix(path: &Path) -> Option<&'static str> {
    let stem = file_stem_without_exe(path)?;
    if stem.ends_with("-dev") {
        return Some("-dev");
    }
    if stem.ends_with("-debug") {
        return Some("-debug");
    }
    if let Some(parent) = path.parent() {
        if parent.parent().and_then(|g| g.file_name()) == Some(std::ffi::OsStr::new("target")) {
            match parent.file_name().and_then(|s| s.to_str()) {
                Some("release") => return Some("-dev"),
                Some("debug") => return Some("-debug"),
                _ => {}
            }
        }
    }
    None
}

fn strip_flavor_suffix(stem: &str) -> &str {
    stem.strip_suffix("-dev")
        .or_else(|| stem.strip_suffix("-debug"))
        .unwrap_or(stem)
}

fn trigger_saisonnier_tick(git: &GitRunner, main_repo_root: &Path) {
    if !has_queued_saisonnier_tasks(git) {
        return;
    }

    let current_exe = std::env::current_exe().ok();
    let arg0 = std::env::args_os().next().map(PathBuf::from);
    let (program, args) = resolve_saisonnier_tick_command(current_exe.as_deref(), arg0.as_deref());

    let _ = Command::new(program)
        .args(args)
        .current_dir(main_repo_root)
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_saisonnier_tick_command_preserves_vignoble_and_build_flavors() {
        let (prog, args) = resolve_saisonnier_tick_command(
            Some(Path::new("/repo/target/release/vignoble")),
            Some(Path::new("/Users/dev/.local/bin/cep-dev")),
        );
        assert_eq!(prog, PathBuf::from("/repo/target/release/vignoble"));
        assert_eq!(args, vec!["saisonnier", "tick"]);

        let (prog_fallback, args_fallback) = resolve_saisonnier_tick_command(
            None,
            Some(Path::new("/Users/dev/.local/bin/cep-debug")),
        );
        assert_eq!(prog_fallback, PathBuf::from("saisonnier-debug"));
        assert_eq!(args_fallback, vec!["tick"]);
    }
}
