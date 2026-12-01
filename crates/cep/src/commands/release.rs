use crate::commands::{ensure_not_managed_saisonnier, ExecutionContext};
use anyhow::{anyhow, bail, Result};
use clap::Args;
use cli_core::ui::{
    color_str, AGENT_BLOCKED_SYMBOL, AGENT_WAITING_SYMBOL, AGENT_WORKING_SYMBOL, GREEN_TICK_SYMBOL,
};
use git_core::{
    worktree::{
        clear_agent_marker, detach_worktree_head, extract_saisonnier_run_id, get_agent_marker,
        is_worktree_dirty, list_worktrees, resolve_worktree_target, unlock_worktree,
    },
    GitRunner,
};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const AGENT_QUESTION_SYMBOL: &str = AGENT_BLOCKED_SYMBOL;

#[derive(Args, Debug, Clone, Default)]
pub struct ReleaseArgs {
    /// Target worktree name, branch, path, or '<parcelle>:<cep>' (defaults to current worktree)
    pub target: Option<String>,

    /// Target parcelle (by full name, repo short name, or host prefix)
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
            let active_marker = match marker.as_deref() {
                Some(m @ (AGENT_WORKING_SYMBOL | AGENT_QUESTION_SYMBOL)) => Some(m),
                Some(m @ AGENT_WAITING_SYMBOL) if session_alive || saisonnier_run_id.is_none() => {
                    Some(m)
                }
                _ => None,
            };
            if let Some(m) = active_marker {
                bail!(
                    "Worktree '{}' has an active saisonnier running ({}). Stop it with 'saisonnier cancel {}' or pass '--force'.",
                    wt.short_name,
                    m,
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

fn read_saisonnier_receipt_raw(git: &GitRunner, run_id: &str) -> Option<String> {
    let common_dir = git.git_common_dir().ok()?;
    let receipt_path = common_dir
        .join("vignoble")
        .join("runs")
        .join(format!("{}.json", run_id));
    std::fs::read_to_string(receipt_path).ok()
}

fn existing_saisonnier_tmux_session_from_raw(raw: &str) -> Option<String> {
    let session = extract_json_string_field(raw, "tmux_session")?;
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
    let Some(raw) = read_saisonnier_receipt_raw(git, run_id) else {
        return false;
    };
    if extract_json_string_field(&raw, "status").as_deref() != Some("running") {
        return false;
    }
    if let Some(session) = existing_saisonnier_tmux_session_from_raw(&raw) {
        if is_tmux_session_active(&session) {
            return true;
        }
    }
    if let Some(pid) = extract_json_u32_field(&raw, "pid") {
        return is_pid_alive(pid);
    }
    false
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

fn kill_saisonnier_tmux_session_if_alive(git: &GitRunner, run_id: &str) {
    let Some(raw) = read_saisonnier_receipt_raw(git, run_id) else {
        return;
    };
    let Some(session) = existing_saisonnier_tmux_session_from_raw(&raw) else {
        return;
    };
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

fn extract_json_u32_field(raw: &str, field_name: &str) -> Option<u32> {
    let mut chars = raw.chars().peekable();
    let mut depth = 0usize;
    while let Some(ch) = chars.next() {
        match ch {
            '{' | '[' => depth += 1,
            '}' | ']' => depth = depth.saturating_sub(1),
            '"' => {
                let s = parse_json_string(&mut chars)?;
                while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
                    chars.next();
                }
                if depth == 1 && chars.peek() == Some(&':') {
                    chars.next();
                    while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
                        chars.next();
                    }
                    if s == field_name {
                        let mut digits = String::new();
                        while let Some(&d) = chars.peek() {
                            if d.is_ascii_digit() {
                                digits.push(d);
                                chars.next();
                            } else {
                                break;
                            }
                        }
                        if digits.is_empty() {
                            return None;
                        }
                        return digits.parse::<u32>().ok();
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn extract_json_string_field(raw: &str, field_name: &str) -> Option<String> {
    let mut chars = raw.chars().peekable();
    let mut depth = 0usize;
    while let Some(ch) = chars.next() {
        match ch {
            '{' | '[' => depth += 1,
            '}' | ']' => depth = depth.saturating_sub(1),
            '"' => {
                let s = parse_json_string(&mut chars)?;
                while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
                    chars.next();
                }
                if depth == 1 && chars.peek() == Some(&':') {
                    chars.next();
                    while chars.peek().is_some_and(|c| c.is_ascii_whitespace()) {
                        chars.next();
                    }
                    if s == field_name {
                        if chars.next() == Some('"') {
                            return parse_json_string(&mut chars);
                        }
                        return None;
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_json_string<I>(chars: &mut std::iter::Peekable<I>) -> Option<String>
where
    I: Iterator<Item = char>,
{
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'b' => out.push('\u{0008}'),
                'f' => out.push('\u{000c}'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    let mut hex = String::with_capacity(4);
                    for _ in 0..4 {
                        hex.push(chars.next()?);
                    }
                    let code = u32::from_str_radix(&hex, 16).ok()?;
                    if let Some(decoded) = char::from_u32(code) {
                        out.push(decoded);
                    }
                }
                other => out.push(other),
            },
            other => out.push(other),
        }
    }
    None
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

    #[test]
    fn test_extract_saisonnier_run_id_and_json_tmux_session() {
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
  "status": "running"
}"#;
        assert_eq!(
            extract_json_string_field(sample_receipt, "tmux_session").as_deref(),
            Some("my-repo/syrah")
        );
    }
}
