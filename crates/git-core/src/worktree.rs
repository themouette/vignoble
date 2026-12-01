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

pub fn get_agent_marker(git: &GitRunner, worktree_name: &str) -> Option<String> {
    let key = format!("cep.state.{}.marker", worktree_name);
    git.git(&["config", "--get", &key])
        .ok()
        .filter(|v| !v.is_empty())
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
    parse_agent_markers(&out)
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

pub fn set_agent_marker(git: &GitRunner, worktree_name: &str, marker: &str) -> Result<()> {
    let key = format!("cep.state.{}.marker", worktree_name);
    git.git(&["config", &key, marker])?;
    Ok(())
}

pub fn clear_agent_marker(git: &GitRunner, worktree_name: &str) -> Result<()> {
    let key = format!("cep.state.{}.marker", worktree_name);
    let _ = git.git(&["config", "--unset-all", &key]);
    Ok(())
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
        .or_else(|| lock_reason.strip_prefix("saisonnier:"))?;
    let run_id = match rest.split_once(' ') {
        Some((id, _)) => id,
        None => rest,
    };
    if run_id.is_empty()
        || !run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(run_id)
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
    }

    #[test]
    fn test_lock_and_unlock_main_worktree_uses_vignoble_main_locked() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["commit", "--allow-empty", "-m", "initial"])
            .unwrap();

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
        std::fs::create_dir_all(&repo_dir).unwrap();
        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["commit", "--allow-empty", "-m", "initial"])
            .unwrap();

        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/retry", true, Some("main")).unwrap();

        unlock_worktree(&git, &wt_dir).unwrap();
        lock_worktree(&git, &wt_dir, Some("saisonnier:run-1")).unwrap();
        unlock_worktree(&git, &wt_dir).unwrap();
        unlock_worktree(&git, &wt_dir).unwrap();

        let wt_git_dir = PathBuf::from(
            git.git(&[
                "-C",
                wt_dir.to_string_lossy().as_ref(),
                "rev-parse",
                "--git-dir",
            ])
            .unwrap(),
        );
        let index_lock = if wt_git_dir.is_absolute() {
            wt_git_dir.join("index.lock")
        } else {
            wt_dir.join(wt_git_dir).join("index.lock")
        };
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
        let wt_git_dir = PathBuf::from(
            git.git(&[
                "-C",
                wt_dir.to_string_lossy().as_ref(),
                "rev-parse",
                "--git-dir",
            ])
            .unwrap(),
        );
        if wt_git_dir.is_absolute() {
            wt_git_dir.join("index.lock")
        } else {
            wt_dir.join(wt_git_dir).join("index.lock")
        }
    }

    #[test]
    fn test_is_worktree_dirty_ignores_and_preserves_index_lock() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        std::fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        git.git(&["add", "README.md"]).unwrap();
        git.git(&["commit", "-m", "initial"]).unwrap();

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
        std::fs::create_dir_all(&repo_dir).unwrap();
        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        git.git(&["commit", "--allow-empty", "-m", "initial"])
            .unwrap();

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
        std::fs::create_dir_all(&repo_dir).unwrap();
        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        git.git(&["commit", "--allow-empty", "-m", "initial"])
            .unwrap();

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
        std::fs::create_dir_all(&repo_dir).unwrap();
        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        git.git(&["commit", "--allow-empty", "-m", "initial"])
            .unwrap();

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
}
