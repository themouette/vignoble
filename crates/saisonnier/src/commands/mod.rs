pub mod cancel;
pub mod clean;
pub mod detach;
pub mod edit;
pub mod enqueue;
pub mod exec;
pub mod hold;
pub mod inspect;
pub mod label;
pub mod list;
pub mod logs;
pub mod resume;
pub mod run;
pub mod send;
pub mod tick;
pub mod wait;

use crate::{
    config::EffectiveConfig,
    store::{now_iso8601_utc, QueuedTask, RunReceipt, RunStatus, VignobleStore},
    tmux,
};
use anyhow::{anyhow, bail, Result};
use cli_core::ui::{AGENT_BLOCKED_SYMBOL, AGENT_WAITING_SYMBOL};
pub use git_core::worktree::extract_saisonnier_run_id;
use git_core::{
    worktree::{
        clear_agent_marker, detach_worktree_head, is_worktree_dirty, list_agent_markers,
        list_worktrees, set_agent_marker, unlock_worktree, worktree_head_sha,
    },
    GitRunner,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};

pub const AGENT_QUESTION_SYMBOL: &str = AGENT_BLOCKED_SYMBOL;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTarget {
    Run(Box<RunReceipt>),
    Queued(Box<QueuedTask>),
}

pub struct ExecutionContext {
    pub git: GitRunner,
    pub main_repo_root: PathBuf,
    pub repo_name: String,
    pub store: VignobleStore,
    pub config: EffectiveConfig,
}

impl ExecutionContext {
    pub fn should_run_inline(cli_inline: bool) -> bool {
        if cli_inline {
            return true;
        }
        std::env::var("SAISONNIER_RUNNER")
            .map(|v| v.eq_ignore_ascii_case("inline"))
            .unwrap_or(false)
    }
}

/// Reconcile `running` receipts whose worker process exited and update `end_sha` from
/// `refs/heads/<branch>` when a held worktree is released.
pub fn reconcile_running_receipts(ctx: &ExecutionContext) -> Result<usize> {
    reconcile_running_receipts_with_inline(ctx, ExecutionContext::should_run_inline(false))
}

pub fn reconcile_running_receipts_with_inline(
    ctx: &ExecutionContext,
    inline: bool,
) -> Result<usize> {
    let mut reconciled = 0;
    let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
    let mut crashed_for_hooks: Vec<(RunReceipt, PathBuf)> = Vec::new();
    let mut completed_for_hooks: Vec<(RunReceipt, PathBuf)> = Vec::new();

    for mut receipt in ctx.store.list_receipts()? {
        let mut session_id_updated = false;
        if let Some(session_path) = crate::agent::resolve_session_jsonl_path(&ctx.config, &receipt)
        {
            if let Ok(raw) = std::fs::read_to_string(&session_path) {
                if let Some(minted_id) = crate::agent::extract_session_id_from_jsonl(&raw) {
                    if receipt.session_id != minted_id {
                        receipt.session_id = minted_id;
                        session_id_updated = true;
                    }
                }
            }
        }

        if receipt.status != RunStatus::Running {
            let prev_status = receipt.status;
            let branch_updated = reconcile_released_receipt_branch(ctx, &worktrees, &mut receipt)?;
            if session_id_updated && !branch_updated {
                ctx.store.write_receipt(&receipt)?;
            }
            if branch_updated || session_id_updated {
                reconciled += 1;
            }
            if branch_updated
                && prev_status != RunStatus::Completed
                && receipt.status == RunStatus::Completed
            {
                let wt_path = resolve_receipt_worktree_path(ctx, &worktrees, &receipt);
                completed_for_hooks.push((receipt, wt_path));
            }
            continue;
        }

        let alive = is_receipt_process_alive(&receipt);

        if !alive {
            if let Ok(latest) = ctx.store.read_receipt(&receipt.run_id) {
                if latest.status != RunStatus::Running {
                    continue;
                }
            }
            if receipt.end_sha.is_none() {
                receipt.end_sha = resolve_crashed_end_sha(ctx, &worktrees, &receipt);
            }
            receipt.status = RunStatus::Crashed;
            receipt.finished_at = Some(now_iso8601_utc());
            receipt.summary = Some(if !receipt.tmux_session.is_empty() {
                "tmux session terminated unexpectedly".to_string()
            } else {
                "inline worker process terminated unexpectedly".to_string()
            });
            ctx.store.write_receipt(&receipt)?;
            reconcile_crashed_worktree(ctx, &worktrees, &receipt);
            let wt_path = resolve_receipt_worktree_path(ctx, &worktrees, &receipt);
            crashed_for_hooks.push((receipt, wt_path));
            reconciled += 1;
        } else if session_id_updated {
            ctx.store.write_receipt(&receipt)?;
        }
    }

    for (mut receipt, wt_path) in crashed_for_hooks {
        let resolved_model =
            ctx.config
                .resolve_model(&receipt.profile, receipt.model.as_deref(), None);
        exec::run_terminal_hooks_with_options(
            ctx,
            &mut receipt,
            &wt_path,
            resolved_model.as_deref(),
            inline,
            false,
        );
    }

    for (mut receipt, wt_path) in completed_for_hooks {
        let resolved_model =
            ctx.config
                .resolve_model(&receipt.profile, receipt.model.as_deref(), None);
        if let Some(ref spec) = ctx.config.hooks.on_completed {
            exec::run_warning_hook_with_options(
                ctx,
                "on_completed",
                spec,
                &receipt,
                &wt_path,
                resolved_model.as_deref(),
                inline,
                false,
            );
            exec::refresh_receipt_metadata(ctx, &mut receipt);
        }
    }

    Ok(reconciled)
}

pub fn is_receipt_process_alive(receipt: &crate::store::RunReceipt) -> bool {
    if !receipt.tmux_session.is_empty() {
        tmux::is_session_alive(&receipt.tmux_session)
    } else if let Some(pid) = receipt.pid {
        pid == std::process::id() || is_pid_alive(pid)
    } else {
        false
    }
}

pub fn is_worktree_owned_by_run(wt: &git_core::WorktreeInfo, run_id: &str) -> bool {
    if run_id.is_empty() {
        return false;
    }
    wt.locked
        .as_deref()
        .and_then(extract_saisonnier_run_id)
        .map(|locked_id| locked_id == run_id)
        .unwrap_or(false)
}

/// Resolve `target` to a `RunReceipt` in precedence order:
/// 1. Claimed `cep` short name (`saisonnier:<run_id>` or `saisonnier:resume:<run_id>`)
/// 2. Branch name (`Running` first, then latest `run_id`)
/// 3. `run_id` (or `task_id`) exact or prefix match
pub fn resolve_run_target_in(
    store: &VignobleStore,
    worktrees: &[git_core::WorktreeInfo],
    target: &str,
) -> Result<Option<RunReceipt>> {
    if target.is_empty() {
        return Ok(None);
    }

    let pool_wt = worktrees
        .iter()
        .find(|wt| !wt.is_main && wt.short_name == target);

    if let Some(wt) = pool_wt {
        if let Some(run_id) = wt.locked.as_deref().and_then(extract_saisonnier_run_id) {
            if let Ok(receipt) = store.read_receipt(run_id) {
                return Ok(Some(receipt));
            }
        }
    }

    if let Some(receipt) = store.find_receipt_by_branch(target)? {
        return Ok(Some(receipt));
    }

    if let Some(receipt) = store.find_receipt(target)? {
        return Ok(Some(receipt));
    }

    if pool_wt.is_some() {
        bail!(
            "Worktree '{}' is not currently claimed by any saisonnier run.",
            target
        );
    }

    Ok(None)
}

pub fn resolve_run_target(ctx: &ExecutionContext, target: &str) -> Result<RunReceipt> {
    let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
    resolve_run_target_in(&ctx.store, &worktrees, target)?
        .ok_or_else(|| anyhow!("No run receipt found matching '{}'", target))
}

pub fn resolve_run_receipt(ctx: &ExecutionContext, target: &str) -> Result<RunReceipt> {
    resolve_run_target(ctx, target)
}

/// Resolve `target` to a `RunReceipt` or queued `QueuedTask` in precedence order:
/// 1. Claimed `cep` short name (`saisonnier:<run_id>` or `saisonnier:resume:<run_id>`)
/// 2. Branch name (`Running` first, then latest `run_id`)
/// 3. `run_id` / `task_id` exact or prefix match
pub fn resolve_target_in(
    store: &VignobleStore,
    worktrees: &[git_core::WorktreeInfo],
    target: &str,
) -> Result<Option<ResolvedTarget>> {
    if target.is_empty() {
        return Ok(None);
    }

    let pool_wt = worktrees
        .iter()
        .find(|wt| !wt.is_main && wt.short_name == target);

    if let Some(wt) = pool_wt {
        if let Some(run_id) = wt.locked.as_deref().and_then(extract_saisonnier_run_id) {
            if let Ok(receipt) = store.read_receipt(run_id) {
                return Ok(Some(ResolvedTarget::Run(Box::new(receipt))));
            }
        }
    }

    if let Some(receipt) = store.find_receipt_by_branch(target)? {
        return Ok(Some(ResolvedTarget::Run(Box::new(receipt))));
    }

    if let Some(task) = store.find_task(target)? {
        return Ok(Some(ResolvedTarget::Queued(Box::new(task))));
    }

    if let Some(receipt) = store.find_receipt(target)? {
        return Ok(Some(ResolvedTarget::Run(Box::new(receipt))));
    }

    if pool_wt.is_some() {
        bail!(
            "Worktree '{}' is not currently claimed by any saisonnier run.",
            target
        );
    }

    Ok(None)
}

pub fn resolve_target(ctx: &ExecutionContext, target: &str) -> Result<Option<ResolvedTarget>> {
    let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
    resolve_target_in(&ctx.store, &worktrees, target)
}

pub fn resolve_default_resume_target_in(
    store: &VignobleStore,
    worktrees: &[git_core::WorktreeInfo],
    markers: &HashMap<String, String>,
) -> Result<RunReceipt> {
    let receipts = store.list_receipts()?;
    let active_or_claimed: Vec<&RunReceipt> = receipts
        .iter()
        .filter(|r| {
            r.status == RunStatus::Running
                || worktrees
                    .iter()
                    .any(|wt| !wt.is_main && is_worktree_owned_by_run(wt, &r.run_id))
        })
        .collect();

    if active_or_claimed.is_empty() {
        bail!(
            "No active or claimed saisonnier runs found. Specify a target (<cep>, <branch>, or <run-id>)."
        );
    }

    let prioritized: Vec<&RunReceipt> = active_or_claimed
        .iter()
        .copied()
        .filter(|r| {
            let marker = worktrees
                .iter()
                .find(|wt| !wt.is_main && is_worktree_owned_by_run(wt, &r.run_id))
                .and_then(|wt| markers.get(&wt.short_name))
                .or_else(|| markers.get(&r.cep));
            matches!(
                marker.map(String::as_str),
                Some(AGENT_QUESTION_SYMBOL | AGENT_WAITING_SYMBOL)
            )
        })
        .collect();

    match prioritized.as_slice() {
        [only] => return Ok((*only).clone()),
        [] => {}
        many => {
            let list = many
                .iter()
                .map(|r| format!("{} ({})", r.cep, r.run_id))
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "Multiple saisonnier runs are waiting for input ({}). Specify a target (<cep>, <branch>, or <run-id>).",
                list
            );
        }
    }

    match active_or_claimed.as_slice() {
        [only] => Ok((*only).clone()),
        many => {
            let list = many
                .iter()
                .map(|r| format!("{} ({})", r.cep, r.run_id))
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "Multiple active or claimed saisonnier runs found ({}). Specify a target (<cep>, <branch>, or <run-id>).",
                list
            );
        }
    }
}

pub fn resolve_default_resume_target(ctx: &ExecutionContext) -> Result<RunReceipt> {
    let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
    let markers = list_agent_markers(&ctx.git);
    resolve_default_resume_target_in(&ctx.store, &worktrees, &markers)
}

pub(crate) fn resolve_receipt_worktree_path(
    ctx: &ExecutionContext,
    worktrees: &[git_core::WorktreeInfo],
    receipt: &crate::store::RunReceipt,
) -> PathBuf {
    worktrees
        .iter()
        .find(|w| is_worktree_owned_by_run(w, &receipt.run_id))
        .or_else(|| {
            worktrees
                .iter()
                .find(|w| !w.is_main && w.short_name == receipt.cep)
        })
        .map(|w| w.path.clone())
        .unwrap_or_else(|| ctx.main_repo_root.clone())
}

pub(crate) fn resolve_crashed_end_sha(
    ctx: &ExecutionContext,
    worktrees: &[git_core::WorktreeInfo],
    receipt: &crate::store::RunReceipt,
) -> Option<String> {
    if let Some(wt) = worktrees
        .iter()
        .find(|w| is_worktree_owned_by_run(w, &receipt.run_id))
    {
        if let Ok(sha) = worktree_head_sha(&ctx.git, &wt.path) {
            return Some(sha);
        }
    }

    let branch_ref = format!("refs/heads/{}", receipt.branch);
    if let Ok(sha) = ctx
        .git
        .git(&["rev-parse", "--verify", "--quiet", &branch_ref])
    {
        return Some(sha);
    }

    if let Some(wt) = worktrees
        .iter()
        .find(|w| !w.is_main && w.short_name == receipt.cep && w.locked.is_none())
    {
        if let Ok(sha) = worktree_head_sha(&ctx.git, &wt.path) {
            return Some(sha);
        }
    }

    None
}

pub(crate) fn reconcile_crashed_worktree(
    ctx: &ExecutionContext,
    worktrees: &[git_core::WorktreeInfo],
    receipt: &crate::store::RunReceipt,
) {
    if let Some(wt) = worktrees
        .iter()
        .find(|w| is_worktree_owned_by_run(w, &receipt.run_id))
    {
        let clean = !is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(true);
        let head_unchanged = worktree_head_sha(&ctx.git, &wt.path).ok().as_deref()
            == Some(receipt.start_sha.as_str());

        if clean && head_unchanged {
            let _ = detach_worktree_head(&ctx.git, &wt.path);
            let _ = unlock_worktree(&ctx.git, &wt.path);
            let _ = clear_agent_marker(&ctx.git, &wt.short_name);
        } else {
            let _ = set_agent_marker(&ctx.git, &wt.short_name, "⚠️");
        }
    }
}

fn reconcile_released_receipt_branch(
    ctx: &ExecutionContext,
    worktrees: &[git_core::WorktreeInfo],
    receipt: &mut crate::store::RunReceipt,
) -> Result<bool> {
    let still_locked_by_run = worktrees
        .iter()
        .any(|w| is_worktree_owned_by_run(w, &receipt.run_id));
    if still_locked_by_run {
        return Ok(false);
    }

    let branch_ref = format!("refs/heads/{}", receipt.branch);
    let Ok(branch_sha) = ctx
        .git
        .git(&["rev-parse", "--verify", "--quiet", &branch_ref])
    else {
        return Ok(false);
    };

    let mut changed = false;
    if let Some(ref current_end) = receipt.end_sha {
        if current_end == &branch_sha || ctx.git.is_ancestor(&branch_sha, current_end) {
            return Ok(false);
        }
    }
    if receipt.end_sha.as_deref() != Some(branch_sha.as_str()) {
        receipt.end_sha = Some(branch_sha.clone());
        changed = true;
    }

    if matches!(receipt.status, RunStatus::Dirty | RunStatus::NoChanges)
        && branch_sha != receipt.start_sha
    {
        receipt.status = RunStatus::Completed;
        changed = true;
    } else if receipt.status == RunStatus::Dirty && branch_sha == receipt.start_sha {
        receipt.status = RunStatus::NoChanges;
        changed = true;
    }

    if changed {
        ctx.store.write_receipt(receipt)?;
    }
    Ok(changed)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{generate_sortable_id, SCHEMA_VERSION};
    use git_core::{WorktreeHead, WorktreeInfo};
    use std::fs;
    use std::path::Path;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let dir = std::env::temp_dir()
                .join(format!("saisonnier-target-test-{}", generate_sortable_id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_receipt(
        store: &VignobleStore,
        run_id: &str,
        cep: &str,
        branch: &str,
        status: RunStatus,
        started_at: &str,
    ) -> RunReceipt {
        RunReceipt {
            schema_version: SCHEMA_VERSION,
            run_id: run_id.to_string(),
            task_id: format!("{}-task", run_id),
            title: None,
            cep: cep.to_string(),
            branch: branch.to_string(),
            base: Some("origin/main".to_string()),
            start_sha: "1111111111111111111111111111111111111111".to_string(),
            end_sha: None,
            profile: "pi".to_string(),
            model: None,
            prompt_file: store.prompt_path(run_id),
            log_path: store.log_path(run_id),
            session_path: store.session_path(run_id),
            session_id: "00000000-0000-4000-8000-000000000001".to_string(),
            tmux_session: String::new(),
            pid: None,
            started_at: started_at.to_string(),
            finished_at: None,
            exit_code: None,
            status,
            summary: None,
            seen: false,
            labels: Default::default(),
            interactive: false,
            continue_from: None,
        }
    }

    fn make_wt(short_name: &str, is_main: bool, locked: Option<&str>) -> WorktreeInfo {
        WorktreeInfo {
            path: PathBuf::from(format!("/tmp/{}", short_name)),
            short_name: short_name.to_string(),
            head_sha: "1111111".to_string(),
            head: WorktreeHead::Detached,
            is_current: false,
            is_main,
            locked: locked.map(str::to_string),
            prunable: None,
        }
    }

    #[test]
    fn test_extract_saisonnier_run_id() {
        assert_eq!(
            extract_saisonnier_run_id("saisonnier:20261128-0001-a1b2c3 (feat/x)"),
            Some("20261128-0001-a1b2c3")
        );
        assert_eq!(
            extract_saisonnier_run_id("saisonnier:resume:20261128-0002-d4e5f6 (feat/y)"),
            Some("20261128-0002-d4e5f6")
        );
        assert_eq!(extract_saisonnier_run_id("saisonnier:run-1"), Some("run-1"));
        assert_eq!(
            extract_saisonnier_run_id("saisonnier:resume:run-2"),
            Some("run-2")
        );
        assert_eq!(extract_saisonnier_run_id("saisonnier:"), None);
        assert_eq!(extract_saisonnier_run_id("saisonnier:resume:"), None);
        assert_eq!(extract_saisonnier_run_id("saisonnier:../evil"), None);
        assert_eq!(extract_saisonnier_run_id("manual-lock"), None);
    }

    #[test]
    fn test_resolve_target_precedence_cep_branch_run_id_and_unclaimed_cep_error() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();

        let r1 = make_receipt(
            &store,
            "20261128-0001-aaa",
            "syrah",
            "feat/alpha",
            RunStatus::Completed,
            "2026-11-28T00:01:00Z",
        );
        let r2 = make_receipt(
            &store,
            "20261128-0002-bbb",
            "syrah",
            "feat/alpha",
            RunStatus::NoChanges,
            "2026-11-28T00:02:00Z",
        );
        let r3 = make_receipt(
            &store,
            "20261128-0003-ccc",
            "grenache",
            "syrah",
            RunStatus::Dirty,
            "2026-11-28T00:03:00Z",
        );
        store.write_receipt(&r1).unwrap();
        store.write_receipt(&r2).unwrap();
        store.write_receipt(&r3).unwrap();

        let task = QueuedTask {
            schema_version: SCHEMA_VERSION,
            task_id: "20261128-0004-queued".to_string(),
            created_at: "2026-11-28T00:04:00Z".to_string(),
            title: None,
            prompt: "Queued task".to_string(),
            branch: Some("feat/queued".to_string()),
            base: None,
            profile: None,
            model: None,
            continue_from: None,
            labels: Default::default(),
            hold: false,
            interactive: false,
        };
        store.write_task(&task).unwrap();

        let worktrees = vec![
            make_wt("repo", true, None),
            make_wt(
                "syrah",
                false,
                Some("saisonnier:20261128-0001-aaa (feat/alpha)"),
            ),
            make_wt(
                "grenache",
                false,
                Some("saisonnier:resume:20261128-0003-ccc (syrah)"),
            ),
            make_wt("merlot", false, None),
        ];

        // 1. Claimed cep short name ("syrah") beats branch with the same name ("syrah" on r3).
        let by_cep = resolve_run_target_in(&store, &worktrees, "syrah")
            .unwrap()
            .unwrap();
        assert_eq!(by_cep.run_id, "20261128-0001-aaa");

        // 2. Resume-locked cep ("grenache") resolves to r3.
        let by_resume_cep = resolve_run_target_in(&store, &worktrees, "grenache")
            .unwrap()
            .unwrap();
        assert_eq!(by_resume_cep.run_id, "20261128-0003-ccc");

        // 3. Branch name ("feat/alpha") resolves to the latest run for that branch (r2), even if released.
        let by_branch = resolve_run_target_in(&store, &worktrees, "feat/alpha")
            .unwrap()
            .unwrap();
        assert_eq!(by_branch.run_id, "20261128-0002-bbb");

        // 4. Run ID prefix resolves to r1.
        let by_prefix = resolve_run_target_in(&store, &worktrees, "20261128-0001")
            .unwrap()
            .unwrap();
        assert_eq!(by_prefix.run_id, "20261128-0001-aaa");

        // 5. Queued task ID resolves via resolve_target_in.
        let by_task = resolve_target_in(&store, &worktrees, "20261128-0004")
            .unwrap()
            .unwrap();
        assert_eq!(by_task, ResolvedTarget::Queued(Box::new(task)));

        // 6. Unclaimed pool worktree ("merlot") returns the clear unclaimed-worktree error.
        let err = resolve_run_target_in(&store, &worktrees, "merlot").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Worktree 'merlot' is not currently claimed by any saisonnier run."
        );
    }

    #[test]
    fn test_resolve_default_resume_target_prioritizes_question_and_waiting_markers() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();

        let worktrees = vec![
            make_wt("repo", true, None),
            make_wt(
                "syrah",
                false,
                Some("saisonnier:20261128-0001-aaa (feat/a)"),
            ),
            make_wt(
                "merlot",
                false,
                Some("saisonnier:20261128-0002-bbb (feat/b)"),
            ),
        ];

        // 0 candidates -> clear error.
        let empty_markers = HashMap::new();
        let err = resolve_default_resume_target_in(&store, &worktrees, &empty_markers).unwrap_err();
        assert!(err
            .to_string()
            .contains("No active or claimed saisonnier runs found"));

        // 1 claimed candidate -> selected even without ❓/💬 marker.
        let r1 = make_receipt(
            &store,
            "20261128-0001-aaa",
            "syrah",
            "feat/a",
            RunStatus::Dirty,
            "2026-11-28T00:01:00Z",
        );
        store.write_receipt(&r1).unwrap();
        let selected_single =
            resolve_default_resume_target_in(&store, &worktrees, &empty_markers).unwrap();
        assert_eq!(selected_single.run_id, "20261128-0001-aaa");

        // 2 claimed candidates without ❓/💬 -> ambiguous error.
        let r2 = make_receipt(
            &store,
            "20261128-0002-bbb",
            "merlot",
            "feat/b",
            RunStatus::Running,
            "2026-11-28T00:02:00Z",
        );
        store.write_receipt(&r2).unwrap();
        let mut markers = HashMap::new();
        markers.insert("syrah".to_string(), "⚠️".to_string());
        markers.insert("merlot".to_string(), "🤖".to_string());
        let ambig_err = resolve_default_resume_target_in(&store, &worktrees, &markers).unwrap_err();
        assert!(ambig_err
            .to_string()
            .contains("Multiple active or claimed saisonnier runs found"));

        // 1 candidate has ❓ (`AGENT_QUESTION_SYMBOL`) -> prioritized over 🤖/⚠️.
        markers.insert("merlot".to_string(), AGENT_QUESTION_SYMBOL.to_string());
        let selected_question =
            resolve_default_resume_target_in(&store, &worktrees, &markers).unwrap();
        assert_eq!(selected_question.run_id, "20261128-0002-bbb");

        // 1 candidate has 💬 (`AGENT_WAITING_SYMBOL`) -> prioritized over 🤖/⚠️.
        markers.insert("merlot".to_string(), "🤖".to_string());
        markers.insert("syrah".to_string(), AGENT_WAITING_SYMBOL.to_string());
        let selected_waiting =
            resolve_default_resume_target_in(&store, &worktrees, &markers).unwrap();
        assert_eq!(selected_waiting.run_id, "20261128-0001-aaa");

        // Both candidates have ❓ / 💬 -> ambiguous error.
        markers.insert("merlot".to_string(), AGENT_QUESTION_SYMBOL.to_string());
        let ambig_waiting =
            resolve_default_resume_target_in(&store, &worktrees, &markers).unwrap_err();
        assert!(ambig_waiting
            .to_string()
            .contains("Multiple saisonnier runs are waiting for input"));
    }
}
