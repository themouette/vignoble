use crate::{error::Result, runner::GitRunner};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// State of HEAD in a worktree.
/// Includes `Detached` and `Bare` so `cep` can inspect worktrees without a checked-out branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorktreeHead {
    Branch(String),
    Detached,
    Bare,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub short_name: String,
    pub head_sha: String,
    pub head: WorktreeHead,
    pub is_current: bool,
    pub is_main: bool,
    pub locked: Option<String>,
    pub prunable: Option<String>,
}

impl WorktreeInfo {
    pub fn branch_name(&self) -> Option<&str> {
        match &self.head {
            WorktreeHead::Branch(name) => Some(name.as_str()),
            _ => None,
        }
    }
}

pub fn list_worktrees(git: &GitRunner) -> Result<Vec<WorktreeInfo>> {
    let current_toplevel = git
        .ensure_git_repository()
        .ok()
        .and_then(|p| p.canonicalize().ok().or(Some(p)));
    list_worktrees_with_current_root(git, current_toplevel.as_deref())
}

pub fn list_worktrees_with_current_root(
    git: &GitRunner,
    current_worktree_root: Option<&Path>,
) -> Result<Vec<WorktreeInfo>> {
    let raw = git.git(&["worktree", "list", "--porcelain"])?;
    let mut worktrees = parse_porcelain_worktrees(&raw, current_worktree_root);
    if let Some(main_wt) = worktrees.iter_mut().find(|wt| wt.is_main) {
        if main_wt.locked.is_none() {
            main_wt.locked = read_main_worktree_lock(git);
        }
    }
    Ok(worktrees)
}

pub fn map_worktrees_by_branch(git: &GitRunner) -> Result<HashMap<String, WorktreeInfo>> {
    let worktrees = list_worktrees(git)?;
    let mut map = HashMap::new();
    for wt in worktrees {
        if let Some(branch) = wt.branch_name() {
            map.insert(branch.to_string(), wt);
        }
    }
    Ok(map)
}

pub fn parse_porcelain_worktrees(
    porcelain: &str,
    current_worktree_root: Option<&Path>,
) -> Vec<WorktreeInfo> {
    let mut worktrees = Vec::new();
    let canonical_current =
        current_worktree_root.map(|p| p.canonicalize().unwrap_or_else(|_| p.to_path_buf()));

    let mut path: Option<PathBuf> = None;
    let mut head_sha = String::new();
    let mut head = WorktreeHead::Detached;
    let mut locked: Option<String> = None;
    let mut prunable: Option<String> = None;

    let flush_entry = |worktrees: &mut Vec<WorktreeInfo>,
                       path: Option<PathBuf>,
                       head_sha: String,
                       head: WorktreeHead,
                       locked: Option<String>,
                       prunable: Option<String>| {
        if let Some(wt_path) = path {
            let short_name = wt_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("worktree")
                .to_string();
            let canonical_wt = wt_path.canonicalize().unwrap_or_else(|_| wt_path.clone());
            let is_current = canonical_current
                .as_ref()
                .map(|c| c == &canonical_wt)
                .unwrap_or(false);
            let is_main = worktrees.is_empty();

            worktrees.push(WorktreeInfo {
                path: wt_path,
                short_name,
                head_sha,
                head,
                is_current,
                is_main,
                locked,
                prunable,
            });
        }
    };

    for line in porcelain.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            flush_entry(
                &mut worktrees,
                path.take(),
                std::mem::take(&mut head_sha),
                std::mem::replace(&mut head, WorktreeHead::Detached),
                locked.take(),
                prunable.take(),
            );
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("worktree ") {
            if path.is_some() {
                flush_entry(
                    &mut worktrees,
                    path.take(),
                    std::mem::take(&mut head_sha),
                    std::mem::replace(&mut head, WorktreeHead::Detached),
                    locked.take(),
                    prunable.take(),
                );
            }
            path = Some(PathBuf::from(rest));
        } else if let Some(rest) = trimmed.strip_prefix("HEAD ") {
            head_sha = rest.to_string();
        } else if let Some(rest) = trimmed.strip_prefix("branch ") {
            let short_branch = rest.strip_prefix("refs/heads/").unwrap_or(rest);
            head = WorktreeHead::Branch(short_branch.to_string());
        } else if trimmed == "detached" {
            head = WorktreeHead::Detached;
        } else if trimmed == "bare" {
            head = WorktreeHead::Bare;
        } else if trimmed == "locked" {
            locked = Some(String::new());
        } else if let Some(reason) = trimmed.strip_prefix("locked ") {
            locked = Some(reason.to_string());
        } else if trimmed == "prunable" {
            prunable = Some(String::new());
        } else if let Some(reason) = trimmed.strip_prefix("prunable ") {
            prunable = Some(reason.to_string());
        }
    }

    flush_entry(&mut worktrees, path, head_sha, head, locked, prunable);
    worktrees
}

pub fn add_worktree_detached(git: &GitRunner, path: &Path, base_ref: Option<&str>) -> Result<()> {
    let path_str = path.to_string_lossy();
    let mut args = vec!["worktree", "add", "--detach", path_str.as_ref()];
    if let Some(base) = base_ref {
        args.push(base);
    }
    git.git(&args)?;
    Ok(())
}

pub fn add_worktree_branch(
    git: &GitRunner,
    path: &Path,
    branch: &str,
    create_branch: bool,
    base_ref: Option<&str>,
) -> Result<()> {
    let path_str = path.to_string_lossy();
    let mut args = vec!["worktree", "add"];
    if create_branch {
        args.push("--no-track");
        args.push("-b");
        args.push(branch);
        args.push(path_str.as_ref());
        if let Some(base) = base_ref {
            args.push(base);
        }
    } else {
        args.push(path_str.as_ref());
        args.push(branch);
    }
    git.git(&args)?;
    Ok(())
}

fn main_worktree_lock_path(git: &GitRunner) -> Result<PathBuf> {
    Ok(git.git_common_dir()?.join("vignoble").join("main.locked"))
}

fn read_main_worktree_lock(git: &GitRunner) -> Option<String> {
    let lock_path = main_worktree_lock_path(git).ok()?;
    std::fs::read_to_string(lock_path)
        .ok()
        .map(|s| s.trim().to_string())
}

fn is_main_worktree_path(git: &GitRunner, path: &Path) -> Result<bool> {
    let main_root = git.main_repo_root()?;
    let norm_main = normalize_path(&main_root);
    let candidate = if path.is_absolute() {
        path.to_path_buf()
    } else {
        git.cwd().join(path)
    };
    let norm_target = normalize_path(&candidate);
    Ok(norm_target == norm_main)
}

/// Lock a worktree. Git does not allow `git worktree lock` on the main checkout,
/// so locking the main worktree writes `<git_common_dir>/vignoble/main.locked` atomically.
pub fn lock_worktree(git: &GitRunner, path: &Path, reason: Option<&str>) -> Result<()> {
    if is_main_worktree_path(git, path)? {
        let lock_path = main_worktree_lock_path(git)?;
        if let Some(parent) = lock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)?;
        if let Some(r) = reason.filter(|r| !r.is_empty()) {
            use std::io::Write;
            file.write_all(r.as_bytes())?;
        }
        file.sync_all()?;
        return Ok(());
    }

    let path_str = path.to_string_lossy();
    let mut args = vec!["worktree", "lock"];
    if let Some(r) = reason.filter(|r| !r.is_empty()) {
        args.push("--reason");
        args.push(r);
    }
    args.push(path_str.as_ref());
    git.git(&args)?;
    Ok(())
}

pub fn unlock_worktree(git: &GitRunner, path: &Path) -> Result<()> {
    if is_main_worktree_path(git, path)? {
        let lock_path = main_worktree_lock_path(git)?;
        match std::fs::remove_file(&lock_path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        }
    }

    let path_str = path.to_string_lossy();
    match git.git(&["worktree", "unlock", path_str.as_ref()]) {
        Ok(_) => Ok(()),
        Err(crate::GitError::CommandFailed { ref stderr, .. })
            if stderr.contains("is not locked") =>
        {
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub fn update_worktree_lock_reason(git: &GitRunner, path: &Path, reason: &str) -> Result<()> {
    unlock_worktree(git, path)?;
    lock_worktree(git, path, Some(reason))
}

pub fn remove_worktree(git: &GitRunner, path: &Path, force: bool) -> Result<()> {
    let path_str = path.to_string_lossy();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(path_str.as_ref());
    git.git(&args)?;
    Ok(())
}

const CHECKOUT_RETRY_DELAYS: &[std::time::Duration] = &[
    std::time::Duration::from_millis(50),
    std::time::Duration::from_millis(100),
    std::time::Duration::from_millis(200),
    std::time::Duration::from_millis(400),
    std::time::Duration::from_millis(800),
];

pub fn is_transient_git_lock_error(err: &crate::GitError) -> bool {
    match err {
        crate::GitError::CommandFailed { stderr, .. } => {
            (stderr.contains(".lock")
                && (stderr.contains("File exists") || stderr.contains("Unable to create")))
                || stderr.contains("Another git process seems to be running")
        }
        _ => false,
    }
}

fn retry_on_git_lock_with_delays<F>(delays: &[std::time::Duration], mut op: F) -> Result<()>
where
    F: FnMut() -> Result<()>,
{
    let mut last_err = match op() {
        Ok(()) => return Ok(()),
        Err(err) if is_transient_git_lock_error(&err) => err,
        Err(err) => return Err(err),
    };

    for delay in delays {
        std::thread::sleep(*delay);
        match op() {
            Ok(()) => return Ok(()),
            Err(err) if is_transient_git_lock_error(&err) => {
                last_err = err;
            }
            Err(err) => return Err(err),
        }
    }

    Err(last_err)
}

fn retry_on_git_lock<F>(op: F) -> Result<()>
where
    F: FnMut() -> Result<()>,
{
    retry_on_git_lock_with_delays(CHECKOUT_RETRY_DELAYS, op)
}

fn detach_worktree_head_once(git: &GitRunner, worktree_path: &Path) -> Result<()> {
    let path_str = worktree_path.to_string_lossy();
    git.git(&["-C", path_str.as_ref(), "checkout", "--detach"])?;
    Ok(())
}

pub fn detach_worktree_head_with_retry(git: &GitRunner, worktree_path: &Path) -> Result<()> {
    retry_on_git_lock(|| detach_worktree_head_once(git, worktree_path))
}

pub fn detach_worktree_head(git: &GitRunner, worktree_path: &Path) -> Result<()> {
    detach_worktree_head_with_retry(git, worktree_path)
}

pub fn checkout_detached_in_worktree(
    git: &GitRunner,
    worktree_path: &Path,
    base_ref: &str,
) -> Result<()> {
    let path_str = worktree_path.to_string_lossy();
    retry_on_git_lock(|| {
        git.git(&["-C", path_str.as_ref(), "checkout", "--detach", base_ref])?;
        Ok(())
    })
}

pub fn checkout_branch_in_worktree(
    git: &GitRunner,
    worktree_path: &Path,
    branch: &str,
    create: bool,
    start_point: Option<&str>,
) -> Result<()> {
    let path_str = worktree_path.to_string_lossy();
    retry_on_git_lock(|| {
        if create {
            let mut args = vec![
                "-C",
                path_str.as_ref(),
                "checkout",
                "--no-track",
                "-b",
                branch,
            ];
            if let Some(base) = start_point {
                args.push(base);
            }
            git.git(&args)?;
        } else {
            git.git(&["-C", path_str.as_ref(), "checkout", branch])?;
        }
        Ok(())
    })
}

pub fn is_worktree_dirty(git: &GitRunner, worktree_path: &Path) -> Result<bool> {
    let path_str = worktree_path.to_string_lossy();
    let out = git.git_no_optional_locks(&["-C", path_str.as_ref(), "status", "--porcelain"])?;
    Ok(!out.trim().is_empty())
}

pub fn worktree_head_sha(git: &GitRunner, worktree_path: &Path) -> Result<String> {
    let path_str = worktree_path.to_string_lossy();
    git.git(&["-C", path_str.as_ref(), "rev-parse", "HEAD"])
}

pub const USE_MAIN_WORKTREE_CONFIG_KEY: &str = "cep.use-main-worktree";

pub fn get_use_main_worktree_config(git: &GitRunner) -> Option<bool> {
    match git
        .git(&["config", "--bool", "--get", USE_MAIN_WORKTREE_CONFIG_KEY])
        .ok()
        .as_deref()
        .map(str::trim)
    {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    }
}

pub fn is_main_worktree_pooled(git: &GitRunner) -> bool {
    get_use_main_worktree_config(git).unwrap_or(false)
}

pub fn set_use_main_worktree_config(git: &GitRunner, enabled: bool) -> Result<()> {
    let val = if enabled { "true" } else { "false" };
    git.git(&["config", USE_MAIN_WORKTREE_CONFIG_KEY, val])?;
    Ok(())
}

pub fn get_history_path(git: &GitRunner) -> Option<PathBuf> {
    git.git(&["config", "--get", "cep.history-path"])
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn set_history_path(git: &GitRunner, path: &Path) -> Result<()> {
    let path_str = path.to_string_lossy();
    git.git(&["config", "cep.history-path", path_str.as_ref()])?;
    Ok(())
}

fn is_sticky_warning_marker(marker: &str) -> bool {
    marker.trim() == "⚠️"
}

fn is_pid_zombie_local(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 || pid == std::process::id() {
            return false;
        }
        std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().starts_with('Z'))
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

pub fn is_agent_pid_alive(pid: u32) -> bool {
    is_pid_alive_local(pid) && !is_pid_zombie_local(pid)
}

fn raw_agent_pid(git: &GitRunner, worktree_name: &str) -> Option<u32> {
    let key = format!("cep.state.{}.pid", worktree_name);
    git.git(&["config", "--get", &key])
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|&pid| pid > 0)
}

pub fn get_agent_pid(git: &GitRunner, worktree_name: &str) -> Option<u32> {
    raw_agent_pid(git, worktree_name).filter(|&pid| is_agent_pid_alive(pid))
}

pub fn get_agent_marker(git: &GitRunner, worktree_name: &str) -> Option<String> {
    let key = format!("cep.state.{}.marker", worktree_name);
    let marker = git
        .git(&["config", "--get", &key])
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())?;
    if !is_sticky_warning_marker(&marker) {
        if let Some(pid) = raw_agent_pid(git, worktree_name) {
            if !is_agent_pid_alive(pid) {
                let _ = clear_agent_marker(git, worktree_name);
                return None;
            }
        }
    }
    Some(marker)
}

pub fn list_agent_markers(git: &GitRunner) -> HashMap<String, String> {
    let Ok(out) = git.git(&[
        "config",
        "--null",
        "--get-regexp",
        r"^cep\.state\..+\.marker$",
    ]) else {
        return HashMap::new();
    };
    let mut markers = parse_agent_markers(&out);
    if markers.is_empty() {
        return markers;
    }
    let raw_pids = list_raw_agent_pids(git);
    if raw_pids.is_empty() {
        return markers;
    }
    let mut dead_names = Vec::new();
    for (name, marker) in &markers {
        if !is_sticky_warning_marker(marker) {
            if let Some(&pid) = raw_pids.get(name) {
                if !is_agent_pid_alive(pid) {
                    dead_names.push(name.clone());
                }
            }
        }
    }
    for name in dead_names {
        markers.remove(&name);
        let _ = clear_agent_marker(git, &name);
    }
    markers
}

fn list_raw_agent_pids(git: &GitRunner) -> HashMap<String, u32> {
    let Ok(out) = git.git(&["config", "--null", "--get-regexp", r"^cep\.state\..+\.pid$"]) else {
        return HashMap::new();
    };
    parse_agent_pids(&out)
}

pub fn list_agent_pids(git: &GitRunner) -> HashMap<String, u32> {
    list_raw_agent_pids(git)
        .into_iter()
        .filter(|(_, pid)| is_agent_pid_alive(*pid))
        .collect()
}

fn parse_agent_pids(output: &str) -> HashMap<String, u32> {
    let mut pids = HashMap::new();
    for record in output.split('\0') {
        let Some((key, value)) = record.split_once('\n') else {
            continue;
        };
        let Some(rest) = key.strip_prefix("cep.state.") else {
            continue;
        };
        let Some(worktree_name) = rest.strip_suffix(".pid") else {
            continue;
        };
        if worktree_name.is_empty() {
            continue;
        }
        let value = value.trim();
        if let Ok(pid) = value.parse::<u32>() {
            if pid > 0 {
                pids.insert(worktree_name.to_string(), pid);
            } else {
                pids.remove(worktree_name);
            }
        } else {
            pids.remove(worktree_name);
        }
    }
    pids
}

fn parse_agent_markers(output: &str) -> HashMap<String, String> {
    let mut markers = HashMap::new();
    for record in output.split('\0') {
        let Some((key, value)) = record.split_once('\n') else {
            continue;
        };
        let Some(rest) = key.strip_prefix("cep.state.") else {
            continue;
        };
        let Some(worktree_name) = rest.strip_suffix(".marker") else {
            continue;
        };
        if worktree_name.is_empty() {
            continue;
        }
        let value = value.trim();
        if value.is_empty() {
            markers.remove(worktree_name);
        } else {
            markers.insert(worktree_name.to_string(), value.to_string());
        }
    }
    markers
}

pub fn set_agent_marker_with_pid(
    git: &GitRunner,
    worktree_name: &str,
    marker: &str,
    pid: Option<u32>,
) -> Result<()> {
    let key = format!("cep.state.{}.marker", worktree_name);
    git.git(&["config", &key, marker])?;
    let pid_key = format!("cep.state.{}.pid", worktree_name);
    if let Some(p) = pid.filter(|&p| p > 0 && !is_sticky_warning_marker(marker)) {
        git.git(&["config", &pid_key, &p.to_string()])?;
    } else {
        let _ = git.git(&["config", "--unset-all", &pid_key]);
    }
    Ok(())
}

pub fn set_agent_marker(git: &GitRunner, worktree_name: &str, marker: &str) -> Result<()> {
    set_agent_marker_with_pid(git, worktree_name, marker, None)
}

pub fn clear_agent_marker(git: &GitRunner, worktree_name: &str) -> Result<()> {
    let key = format!("cep.state.{}.marker", worktree_name);
    let _ = git.git(&["config", "--unset-all", &key]);
    let pid_key = format!("cep.state.{}.pid", worktree_name);
    let _ = git.git(&["config", "--unset-all", &pid_key]);
    Ok(())
}

/// Describe why no worktree in `worktrees` can be auto-claimed from the pool.
pub fn describe_pool_unavailability(git: &GitRunner, worktrees: &[WorktreeInfo]) -> Option<String> {
    let mut linked_claimed: Vec<(String, String)> = Vec::new();
    let mut linked_dirty: Vec<String> = Vec::new();
    let mut main_wt: Option<&WorktreeInfo> = None;

    for wt in worktrees {
        if wt.is_main {
            main_wt = Some(wt);
            continue;
        }
        if let Some(ref reason) = wt.locked {
            linked_claimed.push((wt.short_name.clone(), reason.trim().to_string()));
        } else if is_worktree_dirty(git, &wt.path).unwrap_or(true) {
            linked_dirty.push(wt.short_name.clone());
        } else {
            return None;
        }
    }

    let mut parts: Vec<String> = Vec::new();
    if linked_claimed.len() == 1 {
        let (name, reason) = &linked_claimed[0];
        if reason.is_empty() || reason == "claimed" {
            parts.push(format!("'{}' is claimed", name));
        } else {
            parts.push(format!("'{}' is claimed ({})", name, reason));
        }
    } else if linked_claimed.len() > 1 {
        let names: Vec<&str> = linked_claimed.iter().map(|(n, _)| n.as_str()).collect();
        parts.push(format!(
            "{} linked worktrees claimed ({})",
            linked_claimed.len(),
            names.join(", ")
        ));
    }

    if linked_dirty.len() == 1 {
        parts.push(format!("'{}' has uncommitted changes", linked_dirty[0]));
    } else if linked_dirty.len() > 1 {
        parts.push(format!(
            "{} linked worktrees have uncommitted changes ({})",
            linked_dirty.len(),
            linked_dirty.join(", ")
        ));
    }

    if let Some(wt) = main_wt {
        let main_pooled = is_main_worktree_pooled(git);
        if !main_pooled {
            parts.push(format!(
                "main '{}' is not pooled (enable with 'cep main --enable')",
                wt.short_name
            ));
        } else if let Some(ref reason) = wt.locked {
            let trimmed = reason.trim();
            if trimmed.is_empty() || trimmed == "claimed" {
                parts.push(format!("main '{}' is claimed", wt.short_name));
            } else {
                parts.push(format!("main '{}' is claimed ({})", wt.short_name, trimmed));
            }
        } else if is_worktree_dirty(git, &wt.path).unwrap_or(true) {
            parts.push(format!("main '{}' has uncommitted changes", wt.short_name));
        } else {
            let marker = get_agent_marker(git, &wt.short_name)?;
            if let Some(pid) = get_agent_pid(git, &wt.short_name) {
                parts.push(format!(
                    "main '{}' has active agent {} (pid {})",
                    wt.short_name, marker, pid
                ));
            } else {
                parts.push(format!(
                    "main '{}' has active agent {}",
                    wt.short_name, marker
                ));
            }
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

pub fn get_pause_request(git: &GitRunner, worktree_name: &str) -> Option<String> {
    let key = format!("cep.state.{}.pause", worktree_name);
    git.git(&["config", "--get", &key])
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub fn set_pause_request(git: &GitRunner, worktree_name: &str, value: &str) -> Result<()> {
    let key = format!("cep.state.{}.pause", worktree_name);
    git.git(&["config", &key, value])?;
    Ok(())
}

pub fn clear_pause_request(git: &GitRunner, worktree_name: &str) -> Result<()> {
    let key = format!("cep.state.{}.pause", worktree_name);
    let _ = git.git(&["config", "--unset-all", &key]);
    Ok(())
}

fn is_valid_run_id(run_id: &str) -> bool {
    !run_id.is_empty()
        && run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn paused_worktree_ref_name(run_id: &str) -> Result<String> {
    if !is_valid_run_id(run_id) {
        return Err(crate::GitError::CommandFailed {
            command: format!("update-ref refs/vignoble/paused/{}", run_id),
            stderr: format!("Invalid run ID '{}'", run_id),
        });
    }
    Ok(format!("refs/vignoble/paused/{}", run_id))
}

fn worktree_git_dir(git: &GitRunner, worktree_path: &Path) -> Result<PathBuf> {
    let wt_str = worktree_path.to_string_lossy();
    let raw = PathBuf::from(git.git(&["-C", wt_str.as_ref(), "rev-parse", "--git-dir"])?);
    if raw.is_absolute() {
        Ok(raw)
    } else {
        Ok(worktree_path.join(raw))
    }
}

#[derive(Debug)]
pub struct StashLockGuard {
    path: PathBuf,
}

impl Drop for StashLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn is_pid_alive_local(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn is_stash_lock_stale(lock_path: &Path, stale_age: std::time::Duration) -> bool {
    if let Ok(raw) = std::fs::read_to_string(lock_path) {
        if let Ok(pid) = raw.trim().parse::<u32>() {
            if !is_pid_alive_local(pid) {
                return true;
            }
        }
    }
    if let Ok(meta) = std::fs::metadata(lock_path) {
        if let Ok(modified) = meta.modified() {
            if let Ok(elapsed) = modified.elapsed() {
                if elapsed >= stale_age {
                    return true;
                }
            }
        }
    }
    false
}

/// Acquire `<git-common-dir>/vignoble/stash.lock` to serialize `refs/stash@{0}` operations across processes.
pub fn acquire_stash_lock(git: &GitRunner) -> Result<StashLockGuard> {
    let lock_path = git.git_common_dir()?.join("vignoble").join("stash.lock");
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    const STALE_LOCK_AGE: std::time::Duration = std::time::Duration::from_secs(60);
    const RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(25);
    const MAX_ATTEMPTS: usize = 400;

    for attempt in 0..MAX_ATTEMPTS {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut file) => {
                use std::io::Write;
                let _ = writeln!(file, "{}", std::process::id());
                let _ = file.sync_all();
                return Ok(StashLockGuard { path: lock_path });
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if is_stash_lock_stale(&lock_path, STALE_LOCK_AGE) {
                    let _ = std::fs::remove_file(&lock_path);
                    continue;
                }
                if attempt + 1 == MAX_ATTEMPTS {
                    return Err(err.into());
                }
                std::thread::sleep(RETRY_DELAY);
            }
            Err(err) => return Err(err.into()),
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        format!("Timed out acquiring stash lock at {}", lock_path.display()),
    )
    .into())
}

pub fn resolve_paused_stash_commit(git: &GitRunner, run_id: &str) -> Option<String> {
    let ref_name = paused_worktree_ref_name(run_id).ok()?;
    let ref_commit_spec = format!("{}^{{commit}}", ref_name);
    git.git(&["rev-parse", "--verify", "--quiet", &ref_commit_spec])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| {
            !s.is_empty() && !s.starts_with('-') && s.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

pub fn is_legacy_stash_commit(git: &GitRunner, commit_sha: &str) -> bool {
    let second_parent_spec = format!("{}^2", commit_sha);
    git.git_no_optional_locks(&["rev-parse", "--verify", "--quiet", &second_parent_spec])
        .is_ok()
}

fn prepare_worktree_for_stash(
    git: &GitRunner,
    worktree_path: &Path,
    action: &str,
) -> Result<Option<PathBuf>> {
    let wt_git_dir = worktree_git_dir(git, worktree_path)?;

    let index_lock = wt_git_dir.join("index.lock");
    if index_lock.exists() {
        let _ = std::fs::remove_file(&index_lock);
    }

    if wt_git_dir.join("rebase-merge").exists() || wt_git_dir.join("rebase-apply").exists() {
        let command = if action == "snapshot" {
            "snapshot worktree"
        } else {
            "stash push --include-untracked"
        };
        return Err(crate::GitError::CommandFailed {
            command: command.to_string(),
            stderr: format!(
                "Cannot {} worktree '{}': interactive rebase is in progress",
                action,
                worktree_path.display()
            ),
        });
    }

    if !is_worktree_dirty(git, worktree_path)? {
        return Ok(None);
    }

    Ok(Some(wt_git_dir))
}

fn clear_unmerged_worktree_state_files(wt_git_dir: &Path) {
    for state_file in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "MERGE_MSG",
        "AUTO_MERGE",
        "SQUASH_MSG",
    ] {
        let path = wt_git_dir.join(state_file);
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }
}

struct TempIndexGuard {
    path: PathBuf,
}

impl TempIndexGuard {
    fn new(wt_git_dir: &Path, run_id: &str) -> Self {
        let path = wt_git_dir.join(format!(
            "vignoble-snapshot-index.{}.{}",
            std::process::id(),
            run_id
        ));
        let guard = Self { path };
        guard.remove_files();
        guard
    }

    fn remove_files(&self) {
        let _ = std::fs::remove_file(&self.path);
        let mut lock_os = self.path.as_os_str().to_os_string();
        lock_os.push(".lock");
        let _ = std::fs::remove_file(PathBuf::from(lock_os));
    }
}

impl Drop for TempIndexGuard {
    fn drop(&mut self) {
        self.remove_files();
    }
}

fn git_with_index_file(git: &GitRunner, index_file: &Path, args: &[&str]) -> Result<String> {
    if git.debug() {
        println!(
            "+ GIT_INDEX_FILE={} git {}",
            index_file.display(),
            args.join(" ")
        );
    }

    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(git.cwd())
        .env("GIT_INDEX_FILE", index_file)
        .output()?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(crate::GitError::CommandFailed {
            command: args.join(" "),
            stderr,
        });
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn stash_push_with_conflict_reset(
    git: &GitRunner,
    worktree_path: &Path,
    wt_git_dir: &Path,
    user_name: &str,
    user_email: &str,
    stash_msg: &str,
) -> Result<()> {
    let wt_str = worktree_path.to_string_lossy();
    let user_name_cfg = format!("user.name={}", user_name);
    let user_email_cfg = format!("user.email={}", user_email);
    let stash_push = || -> Result<String> {
        git.git(&[
            "-c",
            "commit.gpgsign=false",
            "-c",
            "tag.gpgsign=false",
            "-c",
            &user_name_cfg,
            "-c",
            &user_email_cfg,
            "-C",
            wt_str.as_ref(),
            "stash",
            "push",
            "--include-untracked",
            "-m",
            stash_msg,
        ])
    };

    if stash_push().is_err() {
        clear_unmerged_worktree_state_files(wt_git_dir);
        git.git(&["-C", wt_str.as_ref(), "reset", "--mixed", "HEAD"])?;
        stash_push()?;
    }

    Ok(())
}

pub fn stash_and_clean_manual_worktree(
    git: &GitRunner,
    worktree_path: &Path,
    short_name: &str,
) -> Result<bool> {
    let _stash_lock = acquire_stash_lock(git)?;
    let Some(wt_git_dir) = prepare_worktree_for_stash(git, worktree_path, "stash")? else {
        return Ok(false);
    };

    let stash_msg = format!("cep-release:{}", short_name);
    stash_push_with_conflict_reset(
        git,
        worktree_path,
        &wt_git_dir,
        "Vignoble Cep",
        "cep@vignoble.local",
        &stash_msg,
    )?;

    if is_worktree_dirty(git, worktree_path)? {
        return Err(crate::GitError::CommandFailed {
            command: "stash push --include-untracked".to_string(),
            stderr: format!(
                "Worktree '{}' is still dirty after stash",
                worktree_path.display()
            ),
        });
    }

    Ok(true)
}

pub fn snapshot_and_clean_worktree(
    git: &GitRunner,
    worktree_path: &Path,
    run_id: &str,
) -> Result<Option<String>> {
    let ref_name = paused_worktree_ref_name(run_id)?;
    let Some(wt_git_dir) = prepare_worktree_for_stash(git, worktree_path, "snapshot")? else {
        return Ok(None);
    };

    let wt_str = worktree_path.to_string_lossy();
    let tree_sha = {
        let temp_index = TempIndexGuard::new(&wt_git_dir, run_id);
        git_with_index_file(
            git,
            &temp_index.path,
            &["-C", wt_str.as_ref(), "read-tree", "HEAD"],
        )?;
        git_with_index_file(git, &temp_index.path, &["-C", wt_str.as_ref(), "add", "-A"])?;
        git_with_index_file(
            git,
            &temp_index.path,
            &["-C", wt_str.as_ref(), "write-tree"],
        )?
    };

    let commit_msg = format!("saisonnier-pause:{}", run_id);
    let snapshot_sha = git.git(&[
        "-c",
        "commit.gpgsign=false",
        "-c",
        "tag.gpgsign=false",
        "-c",
        "user.name=Vignoble Saisonnier",
        "-c",
        "user.email=saisonnier@vignoble.local",
        "-C",
        wt_str.as_ref(),
        "commit-tree",
        &tree_sha,
        "-p",
        "HEAD",
        "-m",
        &commit_msg,
    ])?;

    git.git(&["update-ref", &ref_name, &snapshot_sha])?;

    let index_lock = wt_git_dir.join("index.lock");
    if index_lock.exists() {
        let _ = std::fs::remove_file(&index_lock);
    }
    clear_unmerged_worktree_state_files(&wt_git_dir);
    git.git(&["-C", wt_str.as_ref(), "reset", "--hard", "HEAD"])?;
    git.git(&["-C", wt_str.as_ref(), "clean", "-fdq"])?;

    if is_worktree_dirty(git, worktree_path)? {
        return Err(crate::GitError::CommandFailed {
            command: "clean -fdq".to_string(),
            stderr: format!(
                "Worktree '{}' is still dirty after snapshot",
                worktree_path.display()
            ),
        });
    }

    Ok(Some(snapshot_sha))
}

pub fn apply_paused_worktree_snapshot(
    git: &GitRunner,
    worktree_path: &Path,
    run_id: &str,
    stash_sha: Option<&str>,
) -> Result<bool> {
    let ref_name = paused_worktree_ref_name(run_id)?;
    let ref_commit_spec = format!("{}^{{commit}}", ref_name);
    let resolved_from_ref = git
        .git(&["rev-parse", "--verify", "--quiet", &ref_commit_spec])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let target_sha = match resolved_from_ref {
        Some(sha) => sha,
        None => match stash_sha.map(str::trim).filter(|s| !s.is_empty()) {
            Some(fallback) => {
                if fallback.starts_with('-') {
                    return Err(crate::GitError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("Invalid paused stash SHA '{}'", fallback),
                    )));
                }
                let fallback_commit_spec = format!("{}^{{commit}}", fallback);
                git.git(&["rev-parse", "--verify", "--quiet", &fallback_commit_spec])?
                    .trim()
                    .to_string()
            }
            None => return Ok(false),
        },
    };

    let wt_str = worktree_path.to_string_lossy();
    if is_legacy_stash_commit(git, &target_sha) {
        if git
            .git(&[
                "-C",
                wt_str.as_ref(),
                "stash",
                "apply",
                "--index",
                &target_sha,
            ])
            .is_err()
        {
            git.git(&["-C", wt_str.as_ref(), "stash", "apply", &target_sha])?;
        }
        return Ok(true);
    }

    let parent_spec = format!("{}^1", target_sha);
    let parent_sha = git
        .git(&["rev-parse", "--verify", "--quiet", &parent_spec])
        .ok()
        .map(|s| s.trim().to_string());
    let head_sha = worktree_head_sha(git, worktree_path)
        .ok()
        .map(|s| s.trim().to_string());
    let was_dirty = is_worktree_dirty(git, worktree_path)?;

    if !was_dirty && parent_sha.is_some() && parent_sha == head_sha {
        git.git(&[
            "-C",
            wt_str.as_ref(),
            "restore",
            &format!("--source={}", target_sha),
            "--worktree",
            "--",
            ".",
        ])?;
        return Ok(true);
    }

    if let Err(err) = git.git(&[
        "-C",
        wt_str.as_ref(),
        "cherry-pick",
        "--no-commit",
        &target_sha,
    ]) {
        let has_unmerged = !git
            .git(&["-C", wt_str.as_ref(), "ls-files", "-u"])
            .unwrap_or_default()
            .trim()
            .is_empty();
        if !was_dirty || has_unmerged {
            let _ = git.git(&["-C", wt_str.as_ref(), "reset", "--merge"]);
        }
        if let Ok(wt_git_dir) = worktree_git_dir(git, worktree_path) {
            clear_unmerged_worktree_state_files(&wt_git_dir);
        }
        return Err(err);
    }

    let _ = git.git(&["-C", wt_str.as_ref(), "reset", "--mixed", "HEAD"]);
    Ok(true)
}

pub fn restore_paused_worktree_snapshot(
    git: &GitRunner,
    worktree_path: &Path,
    run_id: &str,
    stash_sha: Option<&str>,
) -> Result<bool> {
    let applied = apply_paused_worktree_snapshot(git, worktree_path, run_id, stash_sha)?;
    if applied {
        delete_paused_worktree_ref(git, run_id);
    }
    Ok(applied)
}

pub fn delete_paused_worktree_ref(git: &GitRunner, run_id: &str) {
    if let Ok(ref_name) = paused_worktree_ref_name(run_id) {
        let _ = git.git(&["update-ref", "-d", &ref_name]);
    }
}

pub fn release_worktree_to_pool(
    git: &GitRunner,
    wt_path: &Path,
    short_name: &str,
    keep_branch: bool,
) -> Result<()> {
    if !keep_branch {
        detach_worktree_head(git, wt_path)?;
    }
    unlock_worktree(git, wt_path)?;
    let _ = clear_agent_marker(git, short_name);
    Ok(())
}

pub fn extract_saisonnier_run_id(lock_reason: &str) -> Option<&str> {
    let rest = lock_reason
        .strip_prefix("saisonnier:resume:")
        .or_else(|| lock_reason.strip_prefix("saisonnier:keep:"))
        .or_else(|| lock_reason.strip_prefix("saisonnier:"))?;
    let run_id = match rest.split_once(' ') {
        Some((id, _)) => id,
        None => rest,
    };
    if !is_valid_run_id(run_id) {
        return None;
    }
    Some(run_id)
}

pub fn is_saisonnier_keep_lock(lock_reason: Option<&str>) -> bool {
    let Some(reason) = lock_reason else {
        return false;
    };
    if !reason.starts_with("saisonnier:keep:") {
        return false;
    }
    extract_saisonnier_run_id(reason).is_some()
}

fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = path.canonicalize() {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(canon_parent) = parent.canonicalize() {
            return canon_parent.join(name);
        }
    }
    path.to_path_buf()
}

/// Resolve `target` against `worktrees` in strict precedence order:
/// 1. Exact match on `short_name`
/// 2. `"main"` alias for the main repository worktree (`is_main`)
/// 3. Exact match on checked-out branch name
/// 4. Filesystem path (canonicalized or relative to `git.cwd()`)
pub fn resolve_worktree_target(
    git: &GitRunner,
    worktrees: &[WorktreeInfo],
    target: &str,
) -> Option<WorktreeInfo> {
    if let Some(by_name) = worktrees.iter().find(|wt| wt.short_name == target) {
        return Some(by_name.clone());
    }

    if target == "main" {
        if let Some(main_wt) = worktrees.iter().find(|wt| wt.is_main) {
            return Some(main_wt.clone());
        }
    }

    if let Some(by_branch) = worktrees.iter().find(|wt| wt.branch_name() == Some(target)) {
        return Some(by_branch.clone());
    }

    let raw_target = Path::new(target);
    let candidate = if raw_target.is_absolute() {
        raw_target.to_path_buf()
    } else {
        git.cwd().join(raw_target)
    };
    let norm_candidate = normalize_path(&candidate);
    let norm_raw = normalize_path(raw_target);

    worktrees
        .iter()
        .find(|wt| {
            let norm_wt = normalize_path(&wt.path);
            norm_wt == norm_candidate
                || norm_wt == norm_raw
                || wt.path == candidate
                || wt.path == raw_target
        })
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_porcelain_worktrees_with_branch_detached_and_locked() {
        let sample = "\
worktree /Users/dev/repo
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /Users/dev/worktrees/pool-1
HEAD 2222222222222222222222222222222222222222
branch refs/heads/themouette/feature-a
locked claimed by agent-1

worktree /Users/dev/worktrees/pool-2
HEAD 3333333333333333333333333333333333333333
detached
";

        let list =
            parse_porcelain_worktrees(sample, Some(Path::new("/Users/dev/worktrees/pool-1")));
        assert_eq!(list.len(), 3);

        assert_eq!(list[0].short_name, "repo");
        assert!(list[0].is_main);
        assert!(!list[0].is_current);
        assert_eq!(list[0].head, WorktreeHead::Branch("main".to_string()));

        assert_eq!(list[1].short_name, "pool-1");
        assert!(!list[1].is_main);
        assert!(list[1].is_current);
        assert_eq!(
            list[1].head,
            WorktreeHead::Branch("themouette/feature-a".to_string())
        );
        assert_eq!(list[1].locked.as_deref(), Some("claimed by agent-1"));

        assert_eq!(list[2].short_name, "pool-2");
        assert_eq!(list[2].head, WorktreeHead::Detached);
        assert_eq!(list[2].branch_name(), None);
    }

    #[test]
    fn test_resolve_worktree_target_strict_precedence() {
        let git = GitRunner::new("/Users/dev/repo", false);
        let worktrees = vec![
            WorktreeInfo {
                path: PathBuf::from("/Users/dev/repo"),
                short_name: "repo".to_string(),
                head_sha: "1111111".to_string(),
                head: WorktreeHead::Branch("main".to_string()),
                is_current: true,
                is_main: true,
                locked: None,
                prunable: None,
            },
            WorktreeInfo {
                path: PathBuf::from("/Users/dev/worktrees/syrah"),
                short_name: "syrah".to_string(),
                head_sha: "2222222".to_string(),
                head: WorktreeHead::Branch("feat/login".to_string()),
                is_current: false,
                is_main: false,
                locked: None,
                prunable: None,
            },
            WorktreeInfo {
                path: PathBuf::from("/Users/dev/worktrees/merlot"),
                short_name: "merlot".to_string(),
                head_sha: "3333333".to_string(),
                head: WorktreeHead::Branch("syrah".to_string()),
                is_current: false,
                is_main: false,
                locked: None,
                prunable: None,
            },
        ];

        // 1. Short name beats checked-out branch with the same name ("syrah")
        let resolved = resolve_worktree_target(&git, &worktrees, "syrah").unwrap();
        assert_eq!(resolved.short_name, "syrah");

        // 2. Checked-out branch matches when no short name matches
        let by_branch = resolve_worktree_target(&git, &worktrees, "feat/login").unwrap();
        assert_eq!(by_branch.short_name, "syrah");

        // 3. Path matches when neither short name nor branch matches
        let by_path =
            resolve_worktree_target(&git, &worktrees, "/Users/dev/worktrees/merlot").unwrap();
        assert_eq!(by_path.short_name, "merlot");
    }

    #[test]
    fn test_parse_agent_markers_handles_spaces_overrides_and_empty_values() {
        let raw = concat!(
            "cep.state.syrah.marker\n🤖\0",
            "cep.state.my repo.marker\n🧪\0",
            "cep.state.syrah.marker\n⚡\0",
            "cep.state.merlot.marker\n🤖\0",
            "cep.state.merlot.marker\n\0",
        );
        let markers = parse_agent_markers(raw);
        assert_eq!(markers.len(), 2);
        assert_eq!(markers.get("syrah").map(String::as_str), Some("⚡"));
        assert_eq!(markers.get("my repo").map(String::as_str), Some("🧪"));
        assert!(!markers.contains_key("merlot"));
    }

    #[test]
    fn test_list_agent_markers_reads_git_config() {
        let tmp = tempfile::TempDir::new().unwrap();
        let git = GitRunner::new(tmp.path(), false);
        git.git(&["init", "-b", "main"]).unwrap();

        assert!(list_agent_markers(&git).is_empty());

        set_agent_marker(&git, "syrah", "🤖").unwrap();
        set_agent_marker(&git, "my repo", "🧪").unwrap();
        let markers = list_agent_markers(&git);
        assert_eq!(markers.len(), 2);
        assert_eq!(markers.get("syrah").map(String::as_str), Some("🤖"));
        assert_eq!(markers.get("my repo").map(String::as_str), Some("🧪"));

        clear_agent_marker(&git, "syrah").unwrap();
        let markers = list_agent_markers(&git);
        assert_eq!(markers.len(), 1);
        assert_eq!(markers.get("my repo").map(String::as_str), Some("🧪"));

        let live_pid = std::process::id();
        set_agent_marker_with_pid(&git, "syrah", "🤖", Some(live_pid)).unwrap();
        assert_eq!(get_agent_marker(&git, "syrah").as_deref(), Some("🤖"));
        assert_eq!(get_agent_pid(&git, "syrah"), Some(live_pid));
        assert_eq!(list_agent_pids(&git).get("syrah"), Some(&live_pid));

        // Dead PID auto-clears both marker and pid on read (except sticky ⚠️).
        let dead_pid = i32::MAX as u32;
        set_agent_marker_with_pid(&git, "syrah", "🤖", Some(dead_pid)).unwrap();
        assert_eq!(get_agent_marker(&git, "syrah"), None);
        assert_eq!(get_agent_pid(&git, "syrah"), None);
        assert!(!list_agent_markers(&git).contains_key("syrah"));
    }

    #[test]
    fn test_describe_pool_unavailability_reports_main_marker_pid_dirty_and_unpooled() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);

        let worktrees = list_worktrees(&git).unwrap();
        assert_eq!(
            describe_pool_unavailability(&git, &worktrees).as_deref(),
            Some("main 'my-repo' is not pooled (enable with 'cep main --enable')")
        );

        set_use_main_worktree_config(&git, true).unwrap();
        assert_eq!(describe_pool_unavailability(&git, &worktrees), None);

        let live_pid = std::process::id();
        set_agent_marker_with_pid(&git, "my-repo", "🤖", Some(live_pid)).unwrap();
        assert_eq!(
            describe_pool_unavailability(&git, &worktrees).as_deref(),
            Some(format!("main 'my-repo' has active agent 🤖 (pid {})", live_pid).as_str())
        );

        // Dead PID auto-clears so pooled main becomes eligible again.
        set_agent_marker_with_pid(&git, "my-repo", "🤖", Some(i32::MAX as u32)).unwrap();
        assert_eq!(describe_pool_unavailability(&git, &worktrees), None);

        std::fs::write(repo_dir.join("dirty.txt"), "uncommitted\n").unwrap();
        assert_eq!(
            describe_pool_unavailability(&git, &worktrees).as_deref(),
            Some("main 'my-repo' has uncommitted changes")
        );
    }

    #[test]
    fn test_lock_and_unlock_main_worktree_uses_vignoble_main_locked() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);

        let initial = list_worktrees(&git).unwrap();
        assert_eq!(initial.len(), 1);
        assert!(initial[0].is_main);
        assert_eq!(initial[0].locked, None);

        lock_worktree(&git, &repo_dir, Some("saisonnier:run-1 (feat/main-claim)")).unwrap();
        let lock_file = git.git_common_dir().unwrap().join("vignoble/main.locked");
        assert!(lock_file.is_file());
        assert_eq!(
            std::fs::read_to_string(&lock_file).unwrap(),
            "saisonnier:run-1 (feat/main-claim)"
        );

        // Locking again while already locked fails with AlreadyExists.
        let dup_err = lock_worktree(&git, &repo_dir, Some("second-lock")).unwrap_err();
        match dup_err {
            crate::GitError::Io(io_err) => {
                assert_eq!(io_err.kind(), std::io::ErrorKind::AlreadyExists);
            }
            other => panic!("Expected Io(AlreadyExists), got {:?}", other),
        }

        let locked_list = list_worktrees(&git).unwrap();
        assert_eq!(
            locked_list[0].locked.as_deref(),
            Some("saisonnier:run-1 (feat/main-claim)")
        );

        unlock_worktree(&git, &repo_dir).unwrap();
        assert!(!lock_file.exists());
        let unlocked_list = list_worktrees(&git).unwrap();
        assert_eq!(unlocked_list[0].locked, None);

        unlock_worktree(&git, &repo_dir).unwrap();
    }

    #[test]
    fn test_unlock_linked_worktree_is_idempotent_and_detach_retries_transient_index_lock() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/retry", true, Some("main")).unwrap();

        unlock_worktree(&git, &wt_dir).unwrap();
        lock_worktree(&git, &wt_dir, Some("saisonnier:run-1")).unwrap();
        unlock_worktree(&git, &wt_dir).unwrap();
        unlock_worktree(&git, &wt_dir).unwrap();

        let index_lock = worktree_index_lock_path(&git, &wt_dir);
        std::fs::write(&index_lock, b"locked").unwrap();

        let lock_to_remove = index_lock.clone();
        let remover = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            let _ = std::fs::remove_file(lock_to_remove);
        });

        detach_worktree_head_with_retry(&git, &wt_dir).unwrap();
        remover.join().unwrap();

        let worktrees = list_worktrees(&git).unwrap();
        let syrah = worktrees.iter().find(|w| w.short_name == "syrah").unwrap();
        assert_eq!(syrah.head, WorktreeHead::Detached);
    }

    #[test]
    fn test_use_main_worktree_config_tri_state() {
        let tmp = tempfile::TempDir::new().unwrap();
        let git = GitRunner::new(tmp.path(), false);
        git.git(&["init", "-b", "main"]).unwrap();

        assert_eq!(get_use_main_worktree_config(&git), None);
        assert!(!is_main_worktree_pooled(&git));

        set_use_main_worktree_config(&git, true).unwrap();
        assert_eq!(get_use_main_worktree_config(&git), Some(true));
        assert!(is_main_worktree_pooled(&git));

        set_use_main_worktree_config(&git, false).unwrap();
        assert_eq!(get_use_main_worktree_config(&git), Some(false));
        assert!(!is_main_worktree_pooled(&git));
    }

    fn worktree_index_lock_path(git: &GitRunner, wt_dir: &Path) -> PathBuf {
        worktree_git_dir(git, wt_dir).unwrap().join("index.lock")
    }

    fn init_test_repo(repo_dir: &Path) -> GitRunner {
        use crate::refs::tests::run_git;
        std::fs::create_dir_all(repo_dir).unwrap();
        run_git(repo_dir, &["init", "-b", "main"]);
        run_git(repo_dir, &["config", "user.email", "test@example.com"]);
        run_git(repo_dir, &["config", "user.name", "Test User"]);
        run_git(repo_dir, &["config", "commit.gpgsign", "false"]);
        run_git(repo_dir, &["commit", "--allow-empty", "-m", "initial"]);
        GitRunner::new(repo_dir, false)
    }

    #[test]
    fn test_is_worktree_dirty_ignores_and_preserves_index_lock() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        std::fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        crate::refs::tests::run_git(&repo_dir, &["add", "README.md"]);
        crate::refs::tests::run_git(&repo_dir, &["commit", "-m", "initial"]);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_detached(&git, &wt_dir, Some("main")).unwrap();

        let main_lock = worktree_index_lock_path(&git, &repo_dir);
        let linked_lock = worktree_index_lock_path(&git, &wt_dir);
        std::fs::write(&main_lock, b"main-lock").unwrap();
        std::fs::write(&linked_lock, b"linked-lock").unwrap();

        assert!(!is_worktree_dirty(&git, &repo_dir).unwrap());
        assert!(!is_worktree_dirty(&git, &wt_dir).unwrap());
        assert_eq!(std::fs::read(&main_lock).unwrap(), b"main-lock");
        assert_eq!(std::fs::read(&linked_lock).unwrap(), b"linked-lock");

        std::fs::write(repo_dir.join("README.md"), "dirty-main\n").unwrap();
        std::fs::write(wt_dir.join("README.md"), "dirty-linked\n").unwrap();

        assert!(is_worktree_dirty(&git, &repo_dir).unwrap());
        assert!(is_worktree_dirty(&git, &wt_dir).unwrap());
        assert_eq!(std::fs::read(&main_lock).unwrap(), b"main-lock");
        assert_eq!(std::fs::read(&linked_lock).unwrap(), b"linked-lock");
    }

    #[test]
    fn test_checkout_branch_and_detached_retry_transient_index_lock() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_detached(&git, &wt_dir, Some("main")).unwrap();
        let index_lock = worktree_index_lock_path(&git, &wt_dir);

        // Create a branch while a transient index.lock clears during backoff.
        std::fs::write(&index_lock, b"locked").unwrap();
        let lock_to_remove = index_lock.clone();
        let remover = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            let _ = std::fs::remove_file(lock_to_remove);
        });
        checkout_branch_in_worktree(&git, &wt_dir, "feat/new-branch", true, Some("main")).unwrap();
        remover.join().unwrap();
        let syrah = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        assert_eq!(
            syrah.head,
            WorktreeHead::Branch("feat/new-branch".to_string())
        );

        // Detach to a base ref while a transient index.lock clears during backoff.
        std::fs::write(&index_lock, b"locked").unwrap();
        let lock_to_remove = index_lock.clone();
        let remover = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            let _ = std::fs::remove_file(lock_to_remove);
        });
        checkout_detached_in_worktree(&git, &wt_dir, "main").unwrap();
        remover.join().unwrap();
        let syrah = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        assert_eq!(syrah.head, WorktreeHead::Detached);

        // Check out an existing branch while a transient index.lock clears during backoff.
        std::fs::write(&index_lock, b"locked").unwrap();
        let lock_to_remove = index_lock.clone();
        let remover = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            let _ = std::fs::remove_file(lock_to_remove);
        });
        checkout_branch_in_worktree(&git, &wt_dir, "feat/new-branch", false, None).unwrap();
        remover.join().unwrap();
        let syrah = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        assert_eq!(
            syrah.head,
            WorktreeHead::Branch("feat/new-branch".to_string())
        );
    }

    #[test]
    fn test_retry_on_git_lock_exhausts_delays_and_checkout_fails_fast_on_non_lock_errors() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/held", true, Some("main")).unwrap();
        let index_lock = worktree_index_lock_path(&git, &wt_dir);
        std::fs::write(&index_lock, b"persistent-lock").unwrap();

        let mut attempts = 0usize;
        let short_delays = [
            std::time::Duration::from_millis(10),
            std::time::Duration::from_millis(10),
        ];
        let err = retry_on_git_lock_with_delays(&short_delays, || {
            attempts += 1;
            detach_worktree_head_once(&git, &wt_dir)
        })
        .unwrap_err();
        assert_eq!(attempts, 3);
        assert!(is_transient_git_lock_error(&err));
        assert!(matches!(err, crate::GitError::CommandFailed { .. }));

        std::fs::remove_file(&index_lock).unwrap();

        let start = std::time::Instant::now();
        let branch_err =
            checkout_branch_in_worktree(&git, &wt_dir, "nonexistent-branch", false, None)
                .unwrap_err();
        assert!(!is_transient_git_lock_error(&branch_err));
        assert!(start.elapsed() < std::time::Duration::from_millis(500));

        let start = std::time::Instant::now();
        let detach_err =
            checkout_detached_in_worktree(&git, &wt_dir, "nonexistent-ref").unwrap_err();
        assert!(!is_transient_git_lock_error(&detach_err));
        assert!(start.elapsed() < std::time::Duration::from_millis(500));
    }

    #[test]
    fn test_release_worktree_to_pool_handles_keep_branch_detach_and_unlocked_idempotency() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/pool-release", true, Some("main")).unwrap();
        lock_worktree(&git, &wt_dir, Some("saisonnier:run-1")).unwrap();
        set_agent_marker(&git, "syrah", "🤖").unwrap();

        release_worktree_to_pool(&git, &wt_dir, "syrah", true).unwrap();
        let syrah_kept = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        assert_eq!(
            syrah_kept.head,
            WorktreeHead::Branch("feat/pool-release".to_string())
        );
        assert_eq!(syrah_kept.locked, None);
        assert_eq!(get_agent_marker(&git, "syrah"), None);

        set_agent_marker(&git, "syrah", "⚠️").unwrap();
        release_worktree_to_pool(&git, &wt_dir, "syrah", false).unwrap();
        let syrah_detached = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        assert_eq!(syrah_detached.head, WorktreeHead::Detached);
        assert_eq!(syrah_detached.locked, None);
        assert_eq!(get_agent_marker(&git, "syrah"), None);

        release_worktree_to_pool(&git, &wt_dir, "syrah", false).unwrap();
    }

    #[test]
    fn test_pause_request_config_set_get_and_clear() {
        let tmp = tempfile::TempDir::new().unwrap();
        let git = GitRunner::new(tmp.path(), false);
        git.git(&["init", "-b", "main"]).unwrap();

        assert_eq!(get_pause_request(&git, "syrah"), None);

        set_pause_request(&git, "syrah", "20261201-0001-run").unwrap();
        assert_eq!(
            get_pause_request(&git, "syrah").as_deref(),
            Some("20261201-0001-run")
        );

        set_pause_request(&git, "syrah", "1").unwrap();
        assert_eq!(get_pause_request(&git, "syrah").as_deref(), Some("1"));

        clear_pause_request(&git, "syrah").unwrap();
        assert_eq!(get_pause_request(&git, "syrah"), None);

        clear_pause_request(&git, "syrah").unwrap();
    }

    #[test]
    fn test_snapshot_and_clean_worktree_clean_noop() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        std::fs::write(repo_dir.join("README.md"), "clean\n").unwrap();
        crate::refs::tests::run_git(&repo_dir, &["add", "README.md"]);
        crate::refs::tests::run_git(&repo_dir, &["commit", "-m", "add readme"]);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/clean", true, Some("main")).unwrap();

        let run_id = "20261201-0001-clean";
        assert_eq!(
            snapshot_and_clean_worktree(&git, &wt_dir, run_id).unwrap(),
            None
        );
        assert!(git
            .git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/vignoble/paused/{}", run_id),
            ])
            .is_err());

        for bad_id in ["", "../evil", "bad/id", "bad id"] {
            assert!(snapshot_and_clean_worktree(&git, &wt_dir, bad_id).is_err());
            assert!(restore_paused_worktree_snapshot(&git, &wt_dir, bad_id, None).is_err());
            delete_paused_worktree_ref(&git, bad_id);
        }
    }

    #[test]
    fn test_snapshot_and_clean_worktree_captures_staged_unstaged_and_untracked_and_restores_with_index(
    ) {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        std::fs::write(repo_dir.join("staged.txt"), "base staged\n").unwrap();
        std::fs::write(repo_dir.join("unstaged.txt"), "base unstaged\n").unwrap();
        std::fs::write(repo_dir.join("deleted.txt"), "base deleted\n").unwrap();
        crate::refs::tests::run_git(
            &repo_dir,
            &["add", "staged.txt", "unstaged.txt", "deleted.txt"],
        );
        crate::refs::tests::run_git(&repo_dir, &["commit", "-m", "base files"]);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/dirty-all", true, Some("main")).unwrap();
        let head_sha = worktree_head_sha(&git, &wt_dir).unwrap();

        std::fs::write(wt_dir.join("staged.txt"), "staged modification\n").unwrap();
        crate::refs::tests::run_git(&wt_dir, &["add", "staged.txt"]);
        std::fs::write(wt_dir.join("unstaged.txt"), "unstaged modification\n").unwrap();
        std::fs::remove_file(wt_dir.join("deleted.txt")).unwrap();
        std::fs::create_dir_all(wt_dir.join("nested")).unwrap();
        std::fs::write(wt_dir.join("untracked.txt"), "top untracked\n").unwrap();
        std::fs::write(wt_dir.join("nested/new.txt"), "nested untracked\n").unwrap();

        let stash_lock_path = git.git_common_dir().unwrap().join("vignoble/stash.lock");
        assert!(!stash_lock_path.exists());

        let run_id = "20261201-0002-dirty";
        let stash_sha = snapshot_and_clean_worktree(&git, &wt_dir, run_id)
            .unwrap()
            .expect("expected stash sha for dirty worktree");

        assert!(!stash_lock_path.exists());
        let wt_git_dir = worktree_git_dir(&git, &wt_dir).unwrap();
        assert!(!wt_git_dir
            .join(format!(
                "vignoble-snapshot-index.{}.{}",
                std::process::id(),
                run_id
            ))
            .exists());
        assert!(!is_worktree_dirty(&git, &wt_dir).unwrap());
        assert!(wt_dir.join("deleted.txt").exists());
        assert!(!wt_dir.join("untracked.txt").exists());
        assert!(!wt_dir.join("nested/new.txt").exists());
        assert_eq!(
            git.git(&[
                "rev-parse",
                "--verify",
                &format!("refs/vignoble/paused/{}", run_id)
            ])
            .unwrap(),
            stash_sha
        );
        assert_eq!(
            git.git(&["rev-parse", "--verify", &format!("{}^1", stash_sha)])
                .unwrap(),
            head_sha
        );
        assert!(git
            .git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{}^2", stash_sha)
            ])
            .is_err());
        assert_eq!(
            git.git(&["log", "-1", "--format=%s", &stash_sha]).unwrap(),
            format!("saisonnier-pause:{}", run_id)
        );
        assert!(git
            .git(&["rev-parse", "--verify", "--quiet", "refs/stash@{0}"])
            .is_err());

        let restored =
            restore_paused_worktree_snapshot(&git, &wt_dir, run_id, Some(&stash_sha)).unwrap();
        assert!(restored);
        assert!(git
            .git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/vignoble/paused/{}", run_id),
            ])
            .is_err());

        let wt_str = wt_dir.to_string_lossy();
        let unstaged_names = git
            .git(&["-C", wt_str.as_ref(), "diff", "--name-only"])
            .unwrap();
        assert!(unstaged_names.lines().any(|l| l.trim() == "staged.txt"));
        assert!(unstaged_names.lines().any(|l| l.trim() == "unstaged.txt"));
        assert!(unstaged_names.lines().any(|l| l.trim() == "deleted.txt"));
        assert!(!wt_dir.join("deleted.txt").exists());
        assert_eq!(
            std::fs::read_to_string(wt_dir.join("staged.txt")).unwrap(),
            "staged modification\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt_dir.join("unstaged.txt")).unwrap(),
            "unstaged modification\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt_dir.join("untracked.txt")).unwrap(),
            "top untracked\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt_dir.join("nested/new.txt")).unwrap(),
            "nested untracked\n"
        );
    }

    #[test]
    fn test_snapshot_and_clean_worktree_removes_stale_index_lock() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        std::fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        crate::refs::tests::run_git(&repo_dir, &["add", "README.md"]);
        crate::refs::tests::run_git(&repo_dir, &["commit", "-m", "initial"]);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/stale-lock", true, Some("main")).unwrap();

        std::fs::write(wt_dir.join("README.md"), "dirty with stale lock\n").unwrap();
        let index_lock = worktree_index_lock_path(&git, &wt_dir);
        std::fs::write(&index_lock, b"stale-lock").unwrap();
        assert!(index_lock.exists());

        let run_id = "20261201-0003-lock";
        let stash_sha = snapshot_and_clean_worktree(&git, &wt_dir, run_id)
            .unwrap()
            .expect("expected stash sha");
        assert!(!index_lock.exists());
        assert!(!is_worktree_dirty(&git, &wt_dir).unwrap());
        assert!(!stash_sha.is_empty());
    }

    #[test]
    fn test_snapshot_and_clean_worktree_handles_unmerged_index_entries_without_data_loss() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        std::fs::write(repo_dir.join("conflict.txt"), "base line\n").unwrap();
        crate::refs::tests::run_git(&repo_dir, &["add", "conflict.txt"]);
        crate::refs::tests::run_git(&repo_dir, &["commit", "-m", "base conflict file"]);

        crate::refs::tests::run_git(&repo_dir, &["checkout", "-b", "other"]);
        std::fs::write(repo_dir.join("conflict.txt"), "other branch change\n").unwrap();
        crate::refs::tests::run_git(&repo_dir, &["add", "conflict.txt"]);
        crate::refs::tests::run_git(&repo_dir, &["commit", "-m", "other change"]);
        crate::refs::tests::run_git(&repo_dir, &["checkout", "main"]);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/conflict", true, Some("main")).unwrap();
        std::fs::write(wt_dir.join("conflict.txt"), "feat branch change\n").unwrap();
        crate::refs::tests::run_git(&wt_dir, &["add", "conflict.txt"]);
        crate::refs::tests::run_git(&wt_dir, &["commit", "-m", "feat change"]);

        let wt_str = wt_dir.to_string_lossy();
        assert!(git.git(&["-C", wt_str.as_ref(), "merge", "other"]).is_err());
        std::fs::write(wt_dir.join("extra.txt"), "untracked notes\n").unwrap();

        let wt_git_dir = worktree_git_dir(&git, &wt_dir).unwrap();
        assert!(wt_git_dir.join("MERGE_HEAD").exists());
        let conflicted_contents = std::fs::read_to_string(wt_dir.join("conflict.txt")).unwrap();
        assert!(conflicted_contents.contains("<<<<<<<"));

        let run_id = "20261201-0004-unmerged";
        let stash_sha = snapshot_and_clean_worktree(&git, &wt_dir, run_id)
            .unwrap()
            .expect("expected stash sha after resolving unmerged index");
        assert!(!wt_git_dir.join("MERGE_HEAD").exists());
        assert!(!is_worktree_dirty(&git, &wt_dir).unwrap());

        assert!(restore_paused_worktree_snapshot(&git, &wt_dir, run_id, Some(&stash_sha)).unwrap());
        assert_eq!(
            std::fs::read_to_string(wt_dir.join("conflict.txt")).unwrap(),
            conflicted_contents
        );
        assert_eq!(
            std::fs::read_to_string(wt_dir.join("extra.txt")).unwrap(),
            "untracked notes\n"
        );
    }

    #[test]
    fn test_snapshot_and_clean_worktree_bails_on_active_interactive_rebase() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        std::fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        crate::refs::tests::run_git(&repo_dir, &["add", "README.md"]);
        crate::refs::tests::run_git(&repo_dir, &["commit", "-m", "initial"]);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/rebase", true, Some("main")).unwrap();
        std::fs::write(wt_dir.join("README.md"), "dirty during rebase\n").unwrap();

        let wt_git_dir = worktree_git_dir(&git, &wt_dir).unwrap();
        let rebase_merge = wt_git_dir.join("rebase-merge");
        std::fs::create_dir_all(&rebase_merge).unwrap();

        let run_id = "20261201-0005-rebase";
        let err = snapshot_and_clean_worktree(&git, &wt_dir, run_id).unwrap_err();
        assert!(err.to_string().contains("interactive rebase"));
        assert!(is_worktree_dirty(&git, &wt_dir).unwrap());
        assert!(git
            .git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/vignoble/paused/{}", run_id),
            ])
            .is_err());

        std::fs::remove_dir_all(&rebase_merge).unwrap();
        let rebase_apply = wt_git_dir.join("rebase-apply");
        std::fs::create_dir_all(&rebase_apply).unwrap();
        let err_apply = snapshot_and_clean_worktree(&git, &wt_dir, run_id).unwrap_err();
        assert!(err_apply.to_string().contains("interactive rebase"));
    }

    #[test]
    fn test_snapshot_and_clean_worktree_does_not_drop_preexisting_user_stash() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        std::fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        crate::refs::tests::run_git(&repo_dir, &["add", "README.md"]);
        crate::refs::tests::run_git(&repo_dir, &["commit", "-m", "initial"]);

        std::fs::write(repo_dir.join("README.md"), "user stash content\n").unwrap();
        crate::refs::tests::run_git(&repo_dir, &["stash", "push", "-m", "user-wip"]);
        let user_stash_sha = git
            .git(&["rev-parse", "--verify", "refs/stash@{0}"])
            .unwrap();

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/user-stash", true, Some("main")).unwrap();

        // A clean worktree returns None and leaves the user stash intact.
        assert_eq!(
            snapshot_and_clean_worktree(&git, &wt_dir, "20261201-0006-clean").unwrap(),
            None
        );
        assert_eq!(
            git.git(&["rev-parse", "--verify", "refs/stash@{0}"])
                .unwrap(),
            user_stash_sha
        );

        // A dirty worktree snapshots its own changes, drops only the temporary top stash,
        // and preserves the pre-existing user stash at refs/stash@{0}.
        std::fs::write(wt_dir.join("agent.txt"), "agent work\n").unwrap();
        let agent_stash_sha = snapshot_and_clean_worktree(&git, &wt_dir, "20261201-0006-dirty")
            .unwrap()
            .expect("expected agent stash sha");
        assert_ne!(agent_stash_sha, user_stash_sha);
        assert_eq!(
            git.git(&["rev-parse", "--verify", "refs/stash@{0}"])
                .unwrap(),
            user_stash_sha
        );
        assert_eq!(
            git.git(&[
                "rev-parse",
                "--verify",
                "refs/vignoble/paused/20261201-0006-dirty"
            ])
            .unwrap(),
            agent_stash_sha
        );
    }

    #[test]
    fn test_restore_paused_worktree_snapshot_missing_ref_returns_false_and_conflict_preserves_ref()
    {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        std::fs::write(repo_dir.join("README.md"), "line 1\n").unwrap();
        crate::refs::tests::run_git(&repo_dir, &["add", "README.md"]);
        crate::refs::tests::run_git(&repo_dir, &["commit", "-m", "initial"]);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/restore", true, Some("main")).unwrap();

        // Return Ok(false) when both the ref and fallback SHA are absent.
        assert!(
            !restore_paused_worktree_snapshot(&git, &wt_dir, "20261201-0007-missing", None)
                .unwrap()
        );
        assert!(!restore_paused_worktree_snapshot(
            &git,
            &wt_dir,
            "20261201-0007-missing",
            Some("")
        )
        .unwrap());

        std::fs::write(wt_dir.join("README.md"), "stashed line\n").unwrap();
        let run_id = "20261201-0007-conflict";
        let stash_sha = snapshot_and_clean_worktree(&git, &wt_dir, run_id)
            .unwrap()
            .expect("expected stash sha");

        // Local edits to README.md fail both stash apply attempts and keep refs/vignoble/paused/<run_id>.
        std::fs::write(wt_dir.join("README.md"), "conflicting uncommitted line\n").unwrap();
        assert!(restore_paused_worktree_snapshot(&git, &wt_dir, run_id, Some(&stash_sha)).is_err());
        assert_eq!(
            git.git(&[
                "rev-parse",
                "--verify",
                &format!("refs/vignoble/paused/{}", run_id)
            ])
            .unwrap(),
            stash_sha
        );

        // Revert the conflicting edit so restore succeeds and deletes the ref.
        crate::refs::tests::run_git(&wt_dir, &["checkout", "--", "README.md"]);
        assert!(restore_paused_worktree_snapshot(&git, &wt_dir, run_id, None).unwrap());
        assert_eq!(
            std::fs::read_to_string(wt_dir.join("README.md")).unwrap(),
            "stashed line\n"
        );
        assert!(git
            .git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/vignoble/paused/{}", run_id),
            ])
            .is_err());

        // Restore from stash_sha when the ref does not exist.
        crate::refs::tests::run_git(&wt_dir, &["checkout", "--", "README.md"]);
        assert!(restore_paused_worktree_snapshot(&git, &wt_dir, run_id, Some(&stash_sha)).unwrap());
        assert_eq!(
            std::fs::read_to_string(wt_dir.join("README.md")).unwrap(),
            "stashed line\n"
        );

        // Reject invalid or flag-like fallback SHAs when the ref does not exist.
        assert!(restore_paused_worktree_snapshot(&git, &wt_dir, run_id, Some("--stat")).is_err());
    }

    #[test]
    fn test_restore_paused_worktree_snapshot_falls_back_when_index_apply_fails() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        std::fs::write(repo_dir.join("file.txt"), "line 1\nline 2\nline 3\n").unwrap();
        crate::refs::tests::run_git(&repo_dir, &["add", "file.txt"]);
        crate::refs::tests::run_git(&repo_dir, &["commit", "-m", "initial"]);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/index-fallback", true, Some("main")).unwrap();

        // Snapshot a worktree where file.txt has both staged and unstaged changes.
        std::fs::write(wt_dir.join("file.txt"), "line 1\nline 2\nstaged line 3\n").unwrap();
        crate::refs::tests::run_git(&wt_dir, &["add", "file.txt"]);
        std::fs::write(
            wt_dir.join("file.txt"),
            "line 1\nline 2\nstaged line 3\nunstaged line 4\n",
        )
        .unwrap();

        let run_id = "20261201-0008-index-fallback";
        let stash_sha = snapshot_and_clean_worktree(&git, &wt_dir, run_id)
            .unwrap()
            .expect("expected stash sha");

        // Advance the branch with a non-conflicting change on line 1 so `stash apply --index`
        // cannot reconstruct the exact index tree, forcing the non-`--index` fallback.
        std::fs::write(wt_dir.join("file.txt"), "updated line 1\nline 2\nline 3\n").unwrap();
        crate::refs::tests::run_git(&wt_dir, &["add", "file.txt"]);
        crate::refs::tests::run_git(&wt_dir, &["commit", "-m", "advance line 1"]);

        assert!(restore_paused_worktree_snapshot(&git, &wt_dir, run_id, Some(&stash_sha)).unwrap());
        let merged = std::fs::read_to_string(wt_dir.join("file.txt")).unwrap();
        assert!(merged.contains("updated line 1"));
        assert!(merged.contains("unstaged line 4"));
        assert!(git
            .git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/vignoble/paused/{}", run_id),
            ])
            .is_err());

        // Verify that a conflicting advance on `HEAD` fails cleanly without leaving unmerged entries
        // and preserves `refs/vignoble/paused/<run_id>`.
        crate::refs::tests::run_git(&wt_dir, &["reset", "--hard", "HEAD"]);
        std::fs::write(
            wt_dir.join("file.txt"),
            "updated line 1\nline 2\nsnapshotted line 3\n",
        )
        .unwrap();
        std::fs::write(wt_dir.join("snap_untracked.txt"), "untracked in snapshot\n").unwrap();
        let conflict_run_id = "20261201-0008-head-conflict";
        let conflict_sha = snapshot_and_clean_worktree(&git, &wt_dir, conflict_run_id)
            .unwrap()
            .expect("expected snapshot sha");

        std::fs::write(
            wt_dir.join("file.txt"),
            "updated line 1\nline 2\ncommitted conflicting line 3\n",
        )
        .unwrap();
        crate::refs::tests::run_git(&wt_dir, &["add", "file.txt"]);
        crate::refs::tests::run_git(&wt_dir, &["commit", "-m", "conflict line 3"]);

        assert!(restore_paused_worktree_snapshot(
            &git,
            &wt_dir,
            conflict_run_id,
            Some(&conflict_sha)
        )
        .is_err());
        assert!(!is_worktree_dirty(&git, &wt_dir).unwrap());
        assert!(!wt_dir.join("snap_untracked.txt").exists());
        assert_eq!(
            git.git(&[
                "rev-parse",
                "--verify",
                &format!("refs/vignoble/paused/{}", conflict_run_id),
            ])
            .unwrap(),
            conflict_sha
        );
        delete_paused_worktree_ref(&git, conflict_run_id);

        // Verify legacy multi-parent `git stash` commits (where `<sha>^2` exists) still restore
        // via `git stash apply --index` and fall back to `git stash apply` when `HEAD` advances.
        std::fs::write(
            wt_dir.join("file.txt"),
            "updated line 1\nline 2\nstaged legacy line 3\n",
        )
        .unwrap();
        crate::refs::tests::run_git(&wt_dir, &["add", "file.txt"]);
        std::fs::write(
            wt_dir.join("file.txt"),
            "updated line 1\nline 2\nstaged legacy line 3\nunstaged legacy line 4\n",
        )
        .unwrap();
        std::fs::write(wt_dir.join("legacy_note.txt"), "legacy untracked\n").unwrap();
        crate::refs::tests::run_git(
            &wt_dir,
            &["stash", "push", "--include-untracked", "-m", "legacy-stash"],
        );
        let legacy_sha = git
            .git(&["rev-parse", "--verify", "refs/stash@{0}"])
            .unwrap();
        let legacy_run_id = "20261201-0008-legacy-stash";
        git.git(&[
            "update-ref",
            &format!("refs/vignoble/paused/{}", legacy_run_id),
            &legacy_sha,
        ])
        .unwrap();
        crate::refs::tests::run_git(&wt_dir, &["stash", "drop", "refs/stash@{0}"]);
        assert!(git
            .git(&[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{}^2", legacy_sha)
            ])
            .is_ok());

        // 1) Legacy stash restore at matching HEAD preserves `--index`.
        assert!(
            apply_paused_worktree_snapshot(&git, &wt_dir, legacy_run_id, Some(&legacy_sha))
                .unwrap()
        );
        let wt_str = wt_dir.to_string_lossy();
        assert_eq!(
            git.git(&["-C", wt_str.as_ref(), "diff", "--cached", "--name-only"])
                .unwrap()
                .trim(),
            "file.txt"
        );
        assert_eq!(
            std::fs::read_to_string(wt_dir.join("legacy_note.txt")).unwrap(),
            "legacy untracked\n"
        );

        // 2) Legacy stash restore after advancing HEAD falls back to non-`--index` `git stash apply`.
        crate::refs::tests::run_git(&wt_dir, &["reset", "--hard", "HEAD"]);
        crate::refs::tests::run_git(&wt_dir, &["clean", "-fdq"]);
        std::fs::write(
            wt_dir.join("file.txt"),
            "advanced line 1\nline 2\ncommitted conflicting line 3\n",
        )
        .unwrap();
        crate::refs::tests::run_git(&wt_dir, &["add", "file.txt"]);
        crate::refs::tests::run_git(&wt_dir, &["commit", "-m", "advance legacy line 1"]);

        assert!(
            restore_paused_worktree_snapshot(&git, &wt_dir, legacy_run_id, Some(&legacy_sha))
                .unwrap()
        );
        let legacy_merged = std::fs::read_to_string(wt_dir.join("file.txt")).unwrap();
        assert!(legacy_merged.contains("advanced line 1"));
        assert!(legacy_merged.contains("unstaged legacy line 4"));
        assert_eq!(
            std::fs::read_to_string(wt_dir.join("legacy_note.txt")).unwrap(),
            "legacy untracked\n"
        );
    }

    #[test]
    fn test_acquire_stash_lock_recovers_stale_dead_pid_and_stash_manual_worktree() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        std::fs::write(repo_dir.join("README.md"), "base\n").unwrap();
        crate::refs::tests::run_git(&repo_dir, &["add", "README.md"]);
        crate::refs::tests::run_git(&repo_dir, &["commit", "-m", "initial"]);

        let lock_path = git.git_common_dir().unwrap().join("vignoble/stash.lock");
        std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        std::fs::write(&lock_path, format!("{}\n", i32::MAX)).unwrap();

        let guard = acquire_stash_lock(&git).unwrap();
        assert!(lock_path.is_file());
        drop(guard);
        assert!(!lock_path.exists());

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/manual", true, Some("main")).unwrap();
        assert!(!stash_and_clean_manual_worktree(&git, &wt_dir, "syrah").unwrap());

        std::fs::write(wt_dir.join("README.md"), "manual tracked edit\n").unwrap();
        std::fs::write(wt_dir.join("untracked.txt"), "manual untracked\n").unwrap();
        assert!(stash_and_clean_manual_worktree(&git, &wt_dir, "syrah").unwrap());
        assert!(!is_worktree_dirty(&git, &wt_dir).unwrap());
        assert!(!wt_dir.join("untracked.txt").exists());

        let stash_list = git.git(&["stash", "list"]).unwrap();
        assert!(stash_list.contains("cep-release:syrah"));
        let paused_refs = git.git(&["for-each-ref", "refs/vignoble/paused"]).unwrap();
        assert!(paused_refs.trim().is_empty());
    }

    #[test]
    fn test_apply_paused_worktree_snapshot_preserves_ref_until_deleted() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        std::fs::write(repo_dir.join("README.md"), "base\n").unwrap();
        crate::refs::tests::run_git(&repo_dir, &["add", "README.md"]);
        crate::refs::tests::run_git(&repo_dir, &["commit", "-m", "initial"]);

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/apply-only", true, Some("main")).unwrap();

        std::fs::write(wt_dir.join("README.md"), "stashed edit\n").unwrap();
        std::fs::write(wt_dir.join("notes.txt"), "untracked note\n").unwrap();

        let run_id = "20261202-0001-apply";
        let ref_name = format!("refs/vignoble/paused/{}", run_id);
        let stash_sha = snapshot_and_clean_worktree(&git, &wt_dir, run_id)
            .unwrap()
            .expect("expected stash sha");
        assert!(!is_worktree_dirty(&git, &wt_dir).unwrap());

        assert!(apply_paused_worktree_snapshot(&git, &wt_dir, run_id, Some(&stash_sha)).unwrap());
        assert_eq!(
            std::fs::read_to_string(wt_dir.join("README.md")).unwrap(),
            "stashed edit\n"
        );
        assert_eq!(
            std::fs::read_to_string(wt_dir.join("notes.txt")).unwrap(),
            "untracked note\n"
        );
        assert_eq!(
            git.git(&["rev-parse", "--verify", &ref_name]).unwrap(),
            stash_sha
        );

        delete_paused_worktree_ref(&git, run_id);
        assert!(git
            .git(&["rev-parse", "--verify", "--quiet", &ref_name])
            .is_err());
    }

    #[test]
    fn test_extract_saisonnier_run_id_keep_lock_and_update_lock_reason() {
        assert_eq!(
            extract_saisonnier_run_id("saisonnier:20261128-0001-a1b2c3 (feat/x)"),
            Some("20261128-0001-a1b2c3")
        );
        assert_eq!(
            extract_saisonnier_run_id("saisonnier:resume:20261128-0002-d4e5f6 (feat/y)"),
            Some("20261128-0002-d4e5f6")
        );
        assert_eq!(
            extract_saisonnier_run_id("saisonnier:keep:20261128-0003-f7a8b9 (feat/z)"),
            Some("20261128-0003-f7a8b9")
        );
        assert_eq!(extract_saisonnier_run_id("saisonnier:run-1"), Some("run-1"));
        assert_eq!(
            extract_saisonnier_run_id("saisonnier:resume:run-2"),
            Some("run-2")
        );
        assert_eq!(
            extract_saisonnier_run_id("saisonnier:keep:run-3"),
            Some("run-3")
        );
        assert_eq!(extract_saisonnier_run_id("saisonnier:"), None);
        assert_eq!(extract_saisonnier_run_id("saisonnier:resume:"), None);
        assert_eq!(extract_saisonnier_run_id("saisonnier:keep:"), None);
        assert_eq!(extract_saisonnier_run_id("saisonnier:keep:../evil"), None);
        assert_eq!(extract_saisonnier_run_id("manual-lock"), None);

        assert!(is_saisonnier_keep_lock(Some(
            "saisonnier:keep:20261128-0003-f7a8b9 (feat/z)"
        )));
        assert!(is_saisonnier_keep_lock(Some("saisonnier:keep:run-3")));
        assert!(!is_saisonnier_keep_lock(Some("saisonnier:keep:")));
        assert!(!is_saisonnier_keep_lock(Some("saisonnier:keep:../evil")));
        assert!(!is_saisonnier_keep_lock(Some(
            "saisonnier:20261128-0001-a1b2c3 (feat/x)"
        )));
        assert!(!is_saisonnier_keep_lock(Some(
            "saisonnier:resume:20261128-0002-d4e5f6 (feat/y)"
        )));
        assert!(!is_saisonnier_keep_lock(Some("manual-lock")));
        assert!(!is_saisonnier_keep_lock(None));

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/keep-lock", true, Some("main")).unwrap();

        lock_worktree(&git, &wt_dir, Some("saisonnier:run-1 (feat/keep-lock)")).unwrap();
        update_worktree_lock_reason(&git, &wt_dir, "saisonnier:keep:run-1 (feat/keep-lock)")
            .unwrap();
        let syrah = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        assert_eq!(
            syrah.locked.as_deref(),
            Some("saisonnier:keep:run-1 (feat/keep-lock)")
        );
        assert!(is_saisonnier_keep_lock(syrah.locked.as_deref()));

        lock_worktree(&git, &repo_dir, Some("saisonnier:run-main (main)")).unwrap();
        update_worktree_lock_reason(&git, &repo_dir, "saisonnier:keep:run-main (main)").unwrap();
        let main_wt = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.is_main)
            .unwrap();
        assert_eq!(
            main_wt.locked.as_deref(),
            Some("saisonnier:keep:run-main (main)")
        );
    }
}
