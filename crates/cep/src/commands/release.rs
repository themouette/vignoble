use crate::commands::{ensure_not_managed_saisonnier, ExecutionContext};
use anyhow::{anyhow, bail, Result};
use clap::Args;
use cli_core::ui::{color_str, AgentMarker, GREEN_TICK_SYMBOL};
use git_core::{
    worktree::{
        extract_saisonnier_run_id, get_agent_marker, is_worktree_dirty, list_worktrees,
        release_worktree_to_pool, resolve_worktree_target, snapshot_and_clean_worktree,
        stash_and_clean_manual_worktree,
    },
    GitRunner,
};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
struct ReceiptProbe {
    #[serde(default)]
    tmux_session: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    pid: Option<u32>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct ReleaseArgs {
    /// Target worktree name, branch, path, or '<parcelle>:<cep>' (defaults to current worktree)
    pub target: Option<String>,

    /// Target parcelle (by full name, repo short name, host key for the current repository, name prefix, local path, or '[user@]host:path')
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,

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

    if wt.is_main && wt.locked.is_none() {
        bail!("Cannot release the main repository worktree");
    }

    let saisonnier_run_id = wt
        .locked
        .as_deref()
        .and_then(extract_saisonnier_run_id)
        .map(str::to_string);

    if !args.force {
        let locked_by_saisonnier = wt
            .locked
            .as_deref()
            .map(|r| r.starts_with("saisonnier:"))
            .unwrap_or(false);
        if locked_by_saisonnier {
            let session_alive = saisonnier_run_id
                .as_deref()
                .map(|id| is_saisonnier_session_alive(&ctx.git, id))
                .unwrap_or(false);
            let marker = get_agent_marker(&ctx.git, &wt.short_name);
            let active_marker = match marker.as_deref().map(AgentMarker::from_raw) {
                Some(m @ (AgentMarker::Working | AgentMarker::Blocked)) => Some(m),
                Some(m @ AgentMarker::Waiting) if session_alive || saisonnier_run_id.is_none() => {
                    Some(m)
                }
                _ => None,
            };
            if let Some(m) = active_marker {
                bail!(
                    "Worktree '{}' has an active saisonnier running ({}). Stop it with 'saisonnier cancel {}' or pass '--force'.",
                    wt.short_name,
                    m.as_str(),
                    wt.short_name
                );
            }
            if session_alive {
                if let Some(m) = marker.as_deref() {
                    bail!(
                        "Worktree '{}' has an active saisonnier running ({}). Stop it with 'saisonnier cancel {}' or pass '--force'.",
                        wt.short_name,
                        m,
                        wt.short_name
                    );
                }
                bail!(
                    "Worktree '{}' has an active saisonnier running. Stop it with 'saisonnier cancel {}' or pass '--force'.",
                    wt.short_name,
                    wt.short_name
                );
            }
        }

        if is_worktree_dirty(&ctx.git, &wt.path)? {
            bail!(
                "Worktree '{}' has uncommitted changes. Commit/stash them or pass '--force'.",
                wt.short_name
            );
        }
    }

    if let Some(ref run_id) = saisonnier_run_id {
        kill_saisonnier_tmux_session_if_alive(&ctx.git, run_id);
    }

    if args.force && !args.keep_branch && is_worktree_dirty(&ctx.git, &wt.path)? {
        if let Some(ref run_id) = saisonnier_run_id {
            if is_saisonnier_session_alive(&ctx.git, run_id) {
                bail!(
                    "Worktree '{}' still has a live saisonnier worker for run '{}' after waiting for shutdown.",
                    wt.short_name,
                    run_id
                );
            }
            snapshot_and_clean_worktree(&ctx.git, &wt.path, run_id)?;
        } else {
            stash_and_clean_manual_worktree(&ctx.git, &wt.path, &wt.short_name)?;
        }
    }

    release_worktree_to_pool(&ctx.git, &wt.path, &wt.short_name, args.keep_branch)?;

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
    let exe = cli_core::version::resolve_suite_subtool_exe(current_exe, arg0, "saisonnier");
    let args = if cli_core::version::invoked_tool_name(&exe) == Some("saisonnier") {
        vec!["tick".to_string()]
    } else {
        vec!["saisonnier".to_string(), "tick".to_string()]
    };
    (exe, args)
}

fn parse_receipt_probe(raw: &str) -> Option<ReceiptProbe> {
    serde_json::from_str(raw).ok()
}

fn read_saisonnier_receipt_probe(git: &GitRunner, run_id: &str) -> Option<ReceiptProbe> {
    let common_dir = git.git_common_dir().ok()?;
    let receipt_path = common_dir
        .join("vignoble")
        .join("runs")
        .join(format!("{}.json", run_id));
    let raw = std::fs::read_to_string(receipt_path).ok()?;
    parse_receipt_probe(&raw)
}

fn existing_saisonnier_tmux_session(probe: &ReceiptProbe) -> Option<&str> {
    let session = probe.tmux_session.as_deref()?;
    if session.is_empty() {
        return None;
    }

    let socket = cli_core::tmux_socket_name();
    let exact = format!("={}", session);
    let exists = Command::new("tmux")
        .env_remove("TMUX")
        .args(["-L", &socket, "has-session", "-t", &exact])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if exists {
        Some(session)
    } else {
        None
    }
}

fn is_tmux_session_active(session: &str) -> bool {
    let socket = cli_core::tmux_socket_name();
    let target = format!("={}:", session);
    let output = Command::new("tmux")
        .env_remove("TMUX")
        .args([
            "-L",
            &socket,
            "list-panes",
            "-t",
            &target,
            "-F",
            "#{pane_dead}\t#{pane_start_command}",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    if let Ok(out) = output {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if cli_core::is_tmux_pane_dead_or_resurrected_output(&stdout) {
                return false;
            }
        }
    }
    true
}

fn is_saisonnier_session_alive(git: &GitRunner, run_id: &str) -> bool {
    let Some(probe) = read_saisonnier_receipt_probe(git, run_id) else {
        return false;
    };
    if probe.status.as_deref() != Some("running") {
        return false;
    }
    if let Some(session) = existing_saisonnier_tmux_session(&probe) {
        if is_tmux_session_active(session) {
            return true;
        }
    }
    if let Some(pid) = probe.pid {
        return cli_core::is_pid_alive(pid);
    }
    false
}

fn kill_saisonnier_tmux_session_if_alive(git: &GitRunner, run_id: &str) {
    let Some(probe) = read_saisonnier_receipt_probe(git, run_id) else {
        return;
    };
    if let Some(session) = existing_saisonnier_tmux_session(&probe) {
        let socket = cli_core::tmux_socket_name();
        let exact = format!("={}", session);
        let _ = Command::new("tmux")
            .env_remove("TMUX")
            .args(["-L", &socket, "kill-session", "-t", &exact])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    if let Some(pid) = probe.pid {
        if pid != std::process::id() && cli_core::is_pid_alive(pid) {
            #[cfg(unix)]
            {
                let _ = Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while is_saisonnier_session_alive(git, run_id) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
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
        .stdin(Stdio::null())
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

    #[test]
    fn test_extract_saisonnier_run_id_and_receipt_probe_deserialization() {
        assert_eq!(
            extract_saisonnier_run_id("saisonnier:20261128-0001-a1b2c3 (feat/x)"),
            Some("20261128-0001-a1b2c3")
        );
        assert_eq!(
            extract_saisonnier_run_id("saisonnier:resume:20261128-0002-d4e5f6 (feat/y)"),
            Some("20261128-0002-d4e5f6")
        );
        assert_eq!(extract_saisonnier_run_id("saisonnier:../evil"), None);
        assert_eq!(extract_saisonnier_run_id("manual-lock"), None);

        let sample_receipt = r#"{
  "schema_version": 1,
  "run_id": "20261128-0001-a1b2c3",
  "summary": "mentions \"tmux_session\": \"fake\" inside string",
  "tmux_session": "my-repo/syrah",
  "status": "running",
  "pid": 4242
}"#;
        let probe = parse_receipt_probe(sample_receipt).unwrap();
        assert_eq!(
            probe,
            ReceiptProbe {
                tmux_session: Some("my-repo/syrah".to_string()),
                status: Some("running".to_string()),
                pid: Some(4242),
            }
        );

        let partial_receipt = r#"{
  "schema_version": 1,
  "run_id": "20261128-0002-d4e5f6",
  "status": "completed",
  "pid": null
}"#;
        let partial_probe = parse_receipt_probe(partial_receipt).unwrap();
        assert_eq!(
            partial_probe,
            ReceiptProbe {
                tmux_session: None,
                status: Some("completed".to_string()),
                pid: None,
            }
        );

        assert_eq!(parse_receipt_probe("{not valid json"), None);
        assert_eq!(parse_receipt_probe(r#"{"pid": "not-a-u32"}"#), None);
    }

    #[test]
    fn test_is_pid_alive_checks_self_and_invalid_pids() {
        assert!(!cli_core::is_pid_alive(0));
        assert!(cli_core::is_pid_alive(std::process::id()));
        assert!(!cli_core::is_pid_alive(i32::MAX as u32));
        assert!(!cli_core::is_pid_alive(u32::MAX));
    }
}
