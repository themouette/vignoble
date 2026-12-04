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
    store::{
        matches_label_filters, now_iso8601_utc, LabelFilter, Labels, QueuedTask, RunReceipt,
        RunStatus, VignobleStore,
    },
    tmux,
};
use anyhow::{anyhow, bail, Context, Result};
use cli_core::ui::{AgentMarker, AGENT_WARNING_SYMBOL};
pub use git_core::worktree::{extract_saisonnier_run_id, is_saisonnier_keep_lock};
use git_core::{
    worktree::{
        is_worktree_dirty, list_agent_markers, list_worktrees, release_worktree_to_pool,
        resolve_paused_stash_commit, set_agent_marker, worktree_head_sha,
    },
    GitRunner,
};
use std::collections::HashMap;
use std::fs;
use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedTarget {
    Run(Box<RunReceipt>),
    Queued(Box<QueuedTask>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetScope {
    QueuedOnly,
    QueuedAndRunning,
    FinishedRuns { include_all_statuses: bool },
    QueuedAndAllRuns,
    List { held_only: bool, ready_only: bool },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedTargets {
    pub tasks: Vec<QueuedTask>,
    pub runs: Vec<RunReceipt>,
}

pub struct ExecutionContext {
    pub git: GitRunner,
    pub main_repo_root: PathBuf,
    pub repo_name: String,
    pub store: VignobleStore,
    pub config: EffectiveConfig,
}

impl ExecutionContext {
    pub fn load(target_dir: &Path, parcelle_name: Option<&str>, debug: bool) -> Result<Self> {
        let expand_ctx = cli_core::config::PathExpandContext::from_env().ok();
        Self::load_with_context(target_dir, parcelle_name, expand_ctx.as_ref(), debug)
    }

    pub fn load_with_context(
        target_dir: &Path,
        parcelle_name: Option<&str>,
        expand_ctx: Option<&cli_core::config::PathExpandContext>,
        debug: bool,
    ) -> Result<Self> {
        let git = GitRunner::new(target_dir, debug);
        let main_repo_root = git.main_repo_root()?;
        let main_repo_root = main_repo_root.canonicalize().unwrap_or(main_repo_root);
        let common_dir = git.git_common_dir()?;
        let config = EffectiveConfig::load_with_context(
            target_dir,
            Some(&main_repo_root),
            parcelle_name,
            expand_ctx,
        )?;
        let repo_name = cli_core::config::resolve_repo_name(target_dir, Some(&main_repo_root))
            .unwrap_or_else(|| "repo".to_string());
        let store = VignobleStore::from_git_common_dir(&common_dir);
        Ok(Self {
            git,
            main_repo_root,
            repo_name,
            store,
            config,
        })
    }

    pub fn should_run_inline(cli_inline: bool) -> bool {
        if cli_inline {
            return true;
        }
        std::env::var("SAISONNIER_RUNNER")
            .map(|v| v.eq_ignore_ascii_case("inline"))
            .unwrap_or(false)
    }
}

pub fn read_prompt_from_path_or_stdin(path: &Path) -> Result<String> {
    if path.as_os_str() == "-" {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .context("Failed to read prompt from stdin")?;
        Ok(buf)
    } else {
        fs::read_to_string(path)
            .with_context(|| format!("Failed to read prompt file {}", path.display()))
    }
}

pub fn resolve_prompt_input(
    prompt_flag: Option<&str>,
    file: Option<&Path>,
    prompt_arg: Option<&str>,
    required: bool,
) -> Result<Option<String>> {
    if let Some(text) = prompt_flag {
        if !text.trim().is_empty() {
            return Ok(Some(text.to_string()));
        }
    }

    if let Some(path) = file {
        let content = read_prompt_from_path_or_stdin(path)?;
        if content.trim().is_empty() {
            bail!("Prompt file is empty");
        }
        return Ok(Some(content));
    }

    if let Some(text) = prompt_arg {
        if !text.trim().is_empty() {
            return Ok(Some(text.to_string()));
        }
    }

    if !io::stdin().is_terminal() {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .context("Failed to read prompt from stdin")?;
        if !buf.trim().is_empty() {
            return Ok(Some(buf));
        }
    }

    if required {
        bail!("No prompt provided. Pass a prompt argument, --prompt, --file, or pipe via stdin.");
    }

    Ok(None)
}

pub fn is_same_session_continuation(task: &QueuedTask, parent: &RunReceipt) -> bool {
    let references_parent = task.paused_from_run.as_deref() == Some(parent.run_id.as_str())
        || task.continue_from.as_deref() == Some(parent.run_id.as_str());
    if !references_parent {
        return false;
    }
    task.branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .is_none_or(|b| b == parent.branch.as_str())
}

pub fn resolve_same_session_parent<'a>(
    task: &QueuedTask,
    receipts: &'a [RunReceipt],
) -> Option<&'a RunReceipt> {
    let parent_id = task
        .paused_from_run
        .as_deref()
        .or(task.continue_from.as_deref())?;
    let parent = receipts.iter().find(|r| r.run_id == parent_id)?;
    is_same_session_continuation(task, parent).then_some(parent)
}

/// Reconciles `running` receipts after process exit, releases clean worktrees held by finished runs, and updates `dirty` receipts when their branch advances.
pub fn reconcile_running_receipts(ctx: &ExecutionContext) -> Result<usize> {
    reconcile_running_receipts_with_inline(ctx, ExecutionContext::should_run_inline(false))
}

pub fn reconcile_running_receipts_with_inline(
    ctx: &ExecutionContext,
    inline: bool,
) -> Result<usize> {
    let mut reconciled = 0;
    let mut worktrees = list_worktrees(&ctx.git).unwrap_or_default();
    let all_receipts = ctx.store.list_receipts()?;
    let all_tasks = ctx.store.list_tasks().unwrap_or_default();
    let mut crashed_for_hooks: Vec<(RunReceipt, PathBuf)> = Vec::new();
    let mut completed_for_hooks: Vec<(RunReceipt, PathBuf)> = Vec::new();
    let mut cached_origin_repo: Option<Option<(String, String)>> = None;

    for mut receipt in all_receipts.clone() {
        if receipt.status != RunStatus::Running {
            let has_ready_continuation = all_tasks.iter().any(|t| {
                !t.hold
                    && (t.continue_from.as_deref() == Some(receipt.run_id.as_str())
                        || t.paused_from_run.as_deref() == Some(receipt.run_id.as_str()))
            });
            let mut orphaned_released = false;
            if !has_ready_continuation
                && matches!(
                    receipt.status,
                    RunStatus::Completed
                        | RunStatus::NoChanges
                        | RunStatus::Dirty
                        | RunStatus::Failed
                        | RunStatus::Crashed
                        | RunStatus::Cancelled
                )
                && reconcile_orphaned_finished_worktree(ctx, &worktrees, &mut receipt)
            {
                worktrees = list_worktrees(&ctx.git).unwrap_or_default();
                orphaned_released = true;
            }

            let mut stash_backfilled = false;
            if matches!(
                receipt.status,
                RunStatus::Dirty | RunStatus::Failed | RunStatus::Crashed | RunStatus::Cancelled
            ) && receipt.paused_stash_sha.is_none()
                && find_worktree_owned_by_run(&worktrees, &receipt).is_none()
            {
                if let Some(stash_sha) = resolve_paused_stash_commit(&ctx.git, &receipt.run_id) {
                    receipt.paused_stash_sha = Some(stash_sha);
                    ctx.store.write_receipt(&receipt)?;
                    stash_backfilled = true;
                }
            }

            let prev_status = receipt.status;
            let branch_updated =
                reconcile_released_receipt_branch(ctx, &worktrees, &all_receipts, &mut receipt)?;
            if branch_updated || orphaned_released || stash_backfilled {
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

        let origin_repo = cached_origin_repo
            .get_or_insert_with(|| cli_core::repo_url::resolve_origin_github_repo(&ctx.git))
            .as_ref()
            .map(|(owner, repo)| (owner.as_str(), repo.as_str()));
        let pr_urls_updated =
            crate::agent::sync_receipt_pr_urls_with_origin(&ctx.config, origin_repo, &mut receipt);
        let metadata_updated = session_id_updated || pr_urls_updated;

        let alive = is_receipt_process_alive(&receipt);

        if !alive {
            if let Ok(latest) = ctx.store.read_receipt(&receipt.run_id) {
                if latest.status != RunStatus::Running {
                    continue;
                }
                if latest.pause_requested {
                    if hold::finalize_paused_run(ctx, &receipt.run_id).is_ok() {
                        reconciled += 1;
                    }
                    continue;
                }
            } else if receipt.pause_requested {
                if hold::finalize_paused_run(ctx, &receipt.run_id).is_ok() {
                    reconciled += 1;
                }
                continue;
            }
            let crashed_end_sha = resolve_crashed_end_sha(ctx, &worktrees, &receipt)
                .or_else(|| receipt.end_sha.clone());
            let finished_at = now_iso8601_utc();
            let crash_summary = Some(if !receipt.tmux_session.is_empty() {
                "tmux session terminated unexpectedly".to_string()
            } else {
                "inline worker process terminated unexpectedly".to_string()
            });
            receipt.finalize_active_turn(
                RunStatus::Crashed,
                crashed_end_sha.clone(),
                Some(finished_at.clone()),
                None,
                crash_summary.clone(),
            );
            receipt.end_sha = crashed_end_sha;
            receipt.status = RunStatus::Crashed;
            receipt.finished_at = Some(finished_at);
            receipt.summary = crash_summary;
            ctx.store.write_receipt(&receipt)?;
            let wt_path = resolve_receipt_worktree_path(ctx, &worktrees, &receipt);
            crashed_for_hooks.push((receipt, wt_path));
            reconciled += 1;
        } else if metadata_updated {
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
        let current_worktrees = list_worktrees(&ctx.git).unwrap_or_default();
        reconcile_crashed_worktree(ctx, &current_worktrees, &mut receipt);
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
        let origin_repo = cached_origin_repo
            .get_or_insert_with(|| cli_core::repo_url::resolve_origin_github_repo(&ctx.git))
            .as_ref()
            .map(|(owner, repo)| (owner.as_str(), repo.as_str()));
        if crate::agent::sync_receipt_pr_urls_with_origin(&ctx.config, origin_repo, &mut receipt) {
            let _ = ctx.store.write_receipt(&receipt);
        }
    }

    Ok(reconciled)
}

fn is_pid_zombie(pid: u32) -> bool {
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

pub fn is_receipt_process_alive(receipt: &crate::store::RunReceipt) -> bool {
    let tmux_alive =
        !receipt.tmux_session.is_empty() && tmux::is_session_alive(&receipt.tmux_session);
    let pid_alive = receipt
        .pid
        .map(|pid| cli_core::is_pid_alive(pid) && !is_pid_zombie(pid))
        .unwrap_or(false);
    tmux_alive || pid_alive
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

pub fn find_worktree_owned_by_run<'a>(
    worktrees: &'a [git_core::WorktreeInfo],
    receipt: &RunReceipt,
) -> Option<&'a git_core::WorktreeInfo> {
    worktrees
        .iter()
        .find(|w| w.short_name == receipt.cep && is_worktree_owned_by_run(w, &receipt.run_id))
        .or_else(|| {
            worktrees
                .iter()
                .find(|w| is_worktree_owned_by_run(w, &receipt.run_id))
        })
}

pub fn try_release_run_worktree(
    ctx: &ExecutionContext,
    receipt: &RunReceipt,
    force: bool,
) -> Result<Option<String>> {
    let worktrees = list_worktrees(&ctx.git)?;
    let Some(wt) = find_worktree_owned_by_run(&worktrees, receipt) else {
        return Ok(None);
    };

    if !force && is_worktree_dirty(&ctx.git, &wt.path)? {
        bail!(
            "Worktree '{}' held by run '{}' has uncommitted changes. Commit/stash them or pass '--force'.",
            wt.short_name,
            receipt.run_id
        );
    }

    if force {
        if let Ok(raw_git_dir) = ctx.git.git(&[
            "-C",
            wt.path.to_string_lossy().as_ref(),
            "rev-parse",
            "--git-dir",
        ]) {
            let git_dir = {
                let p = PathBuf::from(raw_git_dir.trim());
                if p.is_absolute() {
                    p
                } else {
                    wt.path.join(p)
                }
            };
            for dir_name in ["rebase-merge", "rebase-apply"] {
                let rebase_dir = git_dir.join(dir_name);
                if rebase_dir.exists() {
                    let _ = fs::remove_dir_all(rebase_dir);
                }
            }
        }
    }

    release_worktree_to_pool(&ctx.git, &wt.path, &wt.short_name, false)?;
    Ok(Some(wt.short_name.clone()))
}

/// Resolve `target` to a `RunReceipt` in precedence order:
/// 1. Claimed `cep` short name (`saisonnier:<run_id>` or `saisonnier:resume:<run_id>`)
/// 2. Branch name (`Running` first, then latest `run_id`)
/// 3. `run_id` (or `task_id`) exact or prefix match
/// 4. Unlocked `cep` short name (latest `RunReceipt` for that worktree)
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
        .find(|wt| wt.short_name == target || (wt.is_main && target == "main"));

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

    if let Some(wt) = pool_wt {
        if wt.locked.is_none() {
            if let Some(receipt) = store
                .list_receipts()?
                .into_iter()
                .find(|r| r.cep == wt.short_name || (wt.is_main && r.cep == "main"))
            {
                return Ok(Some(receipt));
            }
        }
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
/// 4. Unlocked `cep` short name (latest `RunReceipt` for that worktree)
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
        .find(|wt| wt.short_name == target || (wt.is_main && target == "main"));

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
        if task.task_id.starts_with(target) {
            return Ok(Some(ResolvedTarget::Queued(Box::new(task))));
        }
        if let Some(receipt) = store.find_receipt(target)? {
            return Ok(Some(ResolvedTarget::Run(Box::new(receipt))));
        }
        return Ok(Some(ResolvedTarget::Queued(Box::new(task))));
    }

    if let Some(receipt) = store.find_receipt(target)? {
        return Ok(Some(ResolvedTarget::Run(Box::new(receipt))));
    }

    if let Some(wt) = pool_wt {
        if wt.locked.is_none() {
            if let Some(receipt) = store
                .list_receipts()?
                .into_iter()
                .find(|r| r.cep == wt.short_name || (wt.is_main && r.cep == "main"))
            {
                return Ok(Some(ResolvedTarget::Run(Box::new(receipt))));
            }
        }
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

pub(crate) fn match_queued_tasks_by_target(
    all_tasks: &[QueuedTask],
    target: &str,
) -> Result<Vec<QueuedTask>> {
    if target.is_empty() {
        return Ok(Vec::new());
    }

    if let Some(exact) = all_tasks.iter().find(|t| t.task_id == target) {
        return Ok(vec![exact.clone()]);
    }

    let exact_parent_matches: Vec<QueuedTask> = all_tasks
        .iter()
        .filter(|t| {
            t.paused_from_run.as_deref() == Some(target)
                || t.continue_from.as_deref() == Some(target)
        })
        .cloned()
        .collect();
    if !exact_parent_matches.is_empty() {
        return Ok(exact_parent_matches);
    }

    let branch_matches: Vec<QueuedTask> = all_tasks
        .iter()
        .filter(|t| t.branch.as_deref() == Some(target))
        .cloned()
        .collect();
    if !branch_matches.is_empty() {
        return Ok(branch_matches);
    }

    let prefix_matches: Vec<&QueuedTask> = all_tasks
        .iter()
        .filter(|t| t.task_id.starts_with(target))
        .collect();
    match prefix_matches.as_slice() {
        [only] => return Ok(vec![(*only).clone()]),
        [] => {}
        _ => bail!("Task ID prefix '{}' is ambiguous", target),
    }

    let parent_prefix_matches: Vec<&QueuedTask> = all_tasks
        .iter()
        .filter(|t| {
            t.paused_from_run
                .as_deref()
                .is_some_and(|p| p.starts_with(target))
                || t.continue_from
                    .as_deref()
                    .is_some_and(|c| c.starts_with(target))
        })
        .collect();
    match parent_prefix_matches.as_slice() {
        [only] => Ok(vec![(*only).clone()]),
        [] => Ok(Vec::new()),
        _ => bail!("Task ID prefix '{}' is ambiguous", target),
    }
}

pub(crate) fn find_queued_tasks_by_target(
    all_tasks: &[QueuedTask],
    target: &str,
) -> Result<Vec<QueuedTask>> {
    let matched = match_queued_tasks_by_target(all_tasks, target)?;
    if matched.is_empty() {
        bail!("No queued task found matching '{}'", target);
    }
    Ok(matched)
}

pub(crate) fn push_unique_task(tasks: &mut Vec<QueuedTask>, task: QueuedTask) {
    if !tasks
        .iter()
        .any(|existing| existing.task_id == task.task_id)
    {
        tasks.push(task);
    }
}

pub(crate) fn push_unique_run(runs: &mut Vec<RunReceipt>, receipt: RunReceipt) {
    if !runs
        .iter()
        .any(|existing| existing.run_id == receipt.run_id)
    {
        runs.push(receipt);
    }
}

impl TargetScope {
    fn accepts_task(self, task: &QueuedTask) -> bool {
        match self {
            Self::List {
                held_only,
                ready_only,
            } => (!held_only || task.hold) && (!ready_only || !task.hold),
            Self::QueuedOnly | Self::QueuedAndRunning | Self::QueuedAndAllRuns => true,
            Self::FinishedRuns { .. } => false,
        }
    }

    fn accepts_run(self, receipt: &RunReceipt, explicit_target: bool) -> bool {
        match self {
            Self::List { .. } | Self::QueuedAndAllRuns => true,
            Self::QueuedOnly => false,
            Self::QueuedAndRunning => receipt.status == RunStatus::Running,
            Self::FinishedRuns {
                include_all_statuses,
            } => {
                receipt.status != RunStatus::Running
                    && (explicit_target || !is_receipt_process_alive(receipt))
                    && (explicit_target
                        || include_all_statuses
                        || matches!(receipt.status, RunStatus::Completed | RunStatus::NoChanges))
            }
        }
    }

    fn empty_error(self, has_targets: bool) -> Option<&'static str> {
        let suffix = if has_targets {
            "matching targets and label filter"
        } else {
            "matching label filter"
        };
        match (self, suffix) {
            (Self::List { .. } | Self::FinishedRuns { .. }, _) => None,
            (Self::QueuedOnly, "matching targets and label filter") => {
                Some("No queued tasks found matching targets and label filter")
            }
            (Self::QueuedOnly, _) => Some("No queued tasks found matching label filter"),
            (Self::QueuedAndRunning, "matching targets and label filter") => Some(
                "No queued tasks or running saisonniers found matching targets and label filter",
            ),
            (Self::QueuedAndRunning, _) => {
                Some("No queued tasks or running saisonniers found matching label filter")
            }
            (Self::QueuedAndAllRuns, "matching targets and label filter") => {
                Some("No queued tasks or runs found matching targets and label filter")
            }
            (Self::QueuedAndAllRuns, _) => {
                Some("No queued tasks or runs found matching label filter")
            }
        }
    }
}

pub fn resolve_filtered_targets_in(
    store: &VignobleStore,
    worktrees: &[git_core::WorktreeInfo],
    scope: TargetScope,
    targets: &[String],
    label_filters: &[LabelFilter],
) -> Result<ResolvedTargets> {
    let matches_filters =
        |labels: &Labels| label_filters.is_empty() || matches_label_filters(labels, label_filters);

    if targets.is_empty() {
        let tasks = if matches!(scope, TargetScope::FinishedRuns { .. }) {
            Vec::new()
        } else {
            store
                .list_tasks()?
                .into_iter()
                .filter(|t| scope.accepts_task(t) && matches_filters(&t.labels))
                .collect()
        };
        let runs = if matches!(scope, TargetScope::QueuedOnly) {
            Vec::new()
        } else {
            store
                .list_receipts()?
                .into_iter()
                .filter(|r| scope.accepts_run(r, false) && matches_filters(&r.labels))
                .collect()
        };
        if tasks.is_empty() && runs.is_empty() {
            if let Some(msg) = scope.empty_error(false) {
                bail!("{}", msg);
            }
        }
        return Ok(ResolvedTargets { tasks, runs });
    }

    let all_tasks = if matches!(scope, TargetScope::FinishedRuns { .. }) {
        Vec::new()
    } else {
        store.list_tasks()?
    };
    let mut tasks = Vec::new();
    let mut runs = Vec::new();

    for target in targets {
        match scope {
            TargetScope::QueuedOnly => {
                for task in find_queued_tasks_by_target(&all_tasks, target)? {
                    if matches_filters(&task.labels) {
                        push_unique_task(&mut tasks, task);
                    }
                }
            }
            TargetScope::FinishedRuns { .. } => {
                let receipt = store
                    .find_receipt(target)?
                    .ok_or_else(|| anyhow!("No run receipt found matching '{}'", target))?;
                if receipt.status == RunStatus::Running {
                    bail!(
                        "Run '{}' is still running. Stop it first with 'saisonnier cancel {}'.",
                        receipt.run_id,
                        receipt.run_id
                    );
                }
                if scope.accepts_run(&receipt, true) && matches_filters(&receipt.labels) {
                    push_unique_run(&mut runs, receipt);
                }
            }
            TargetScope::QueuedAndRunning
            | TargetScope::QueuedAndAllRuns
            | TargetScope::List { .. } => {
                let mut parent_matched_task: Option<QueuedTask> = None;
                if let Some(task) = store.find_task(target)? {
                    if task.task_id.starts_with(target) {
                        if scope.accepts_task(&task) && matches_filters(&task.labels) {
                            push_unique_task(&mut tasks, task);
                        }
                        continue;
                    }
                    parent_matched_task = Some(task);
                }

                let branch_tasks: Vec<&QueuedTask> = all_tasks
                    .iter()
                    .filter(|t| t.branch.as_deref() == Some(target.as_str()))
                    .collect();
                let mut push_branch_tasks = || {
                    for task in &branch_tasks {
                        if scope.accepts_task(task) && matches_filters(&task.labels) {
                            push_unique_task(&mut tasks, (*task).clone());
                        }
                    }
                };

                match resolve_run_target_in(store, worktrees, target) {
                    Ok(Some(receipt)) if scope.accepts_run(&receipt, true) => {
                        if scope != TargetScope::QueuedAndRunning {
                            if let Some(ref task) = parent_matched_task {
                                if scope.accepts_task(task) && matches_filters(&task.labels) {
                                    push_unique_task(&mut tasks, task.clone());
                                }
                            }
                        }
                        for task in all_tasks
                            .iter()
                            .filter(|t| is_same_session_continuation(t, &receipt))
                        {
                            if scope.accepts_task(task) && matches_filters(&task.labels) {
                                push_unique_task(&mut tasks, task.clone());
                            }
                        }
                        if matches_filters(&receipt.labels) {
                            push_unique_run(&mut runs, receipt);
                        }
                    }
                    Ok(Some(receipt)) => {
                        let same_session_tasks: Vec<&QueuedTask> = all_tasks
                            .iter()
                            .filter(|t| is_same_session_continuation(t, &receipt))
                            .collect();
                        if !same_session_tasks.is_empty() {
                            for task in same_session_tasks {
                                if scope.accepts_task(task) && matches_filters(&task.labels) {
                                    push_unique_task(&mut tasks, (*task).clone());
                                }
                            }
                            if let Some(task) = parent_matched_task {
                                if scope.accepts_task(&task) && matches_filters(&task.labels) {
                                    push_unique_task(&mut tasks, task);
                                }
                            }
                        } else if let Some(task) = parent_matched_task {
                            if scope.accepts_task(&task) && matches_filters(&task.labels) {
                                push_unique_task(&mut tasks, task);
                            }
                        } else if !branch_tasks.is_empty() {
                            push_branch_tasks();
                        } else {
                            bail!(
                                "Run '{}' is not running (status: {})",
                                receipt.run_id,
                                receipt.status.as_str()
                            );
                        }
                    }
                    Ok(None) | Err(_) if parent_matched_task.is_some() => {
                        if let Some(task) = parent_matched_task {
                            if scope.accepts_task(&task) && matches_filters(&task.labels) {
                                push_unique_task(&mut tasks, task);
                            }
                        }
                    }
                    Ok(None) if !branch_tasks.is_empty() => push_branch_tasks(),
                    Err(_) if !branch_tasks.is_empty() => push_branch_tasks(),
                    Ok(None) => match scope {
                        TargetScope::QueuedAndRunning => {
                            bail!(
                                "No queued task or running saisonnier found matching '{}'",
                                target
                            )
                        }
                        _ => bail!("No run or queued task found matching '{}'", target),
                    },
                    Err(err) => return Err(err),
                }
            }
        }
    }

    if tasks.is_empty() && runs.is_empty() {
        if let Some(msg) = scope.empty_error(true) {
            bail!("{}", msg);
        }
    }
    Ok(ResolvedTargets { tasks, runs })
}

pub fn resolve_filtered_targets(
    ctx: &ExecutionContext,
    scope: TargetScope,
    targets: &[String],
    label_filters: &[LabelFilter],
) -> Result<ResolvedTargets> {
    let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
    resolve_filtered_targets_in(&ctx.store, &worktrees, scope, targets, label_filters)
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
                    .any(|wt| is_worktree_owned_by_run(wt, &r.run_id))
        })
        .collect();

    if active_or_claimed.is_empty() {
        if let Some(recoverable) = receipts.iter().find(|r| {
            matches!(
                r.status,
                RunStatus::Paused | RunStatus::Dirty | RunStatus::Failed | RunStatus::Crashed
            )
        }) {
            return Ok(recoverable.clone());
        }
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
                .find(|wt| is_worktree_owned_by_run(wt, &r.run_id))
                .and_then(|wt| markers.get(&wt.short_name))
                .or_else(|| markers.get(&r.cep));
            marker
                .map(|m| AgentMarker::from_raw(m).needs_user_attention())
                .unwrap_or(false)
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
    find_worktree_owned_by_run(worktrees, receipt)
        .or_else(|| {
            worktrees
                .iter()
                .find(|w| w.short_name == receipt.cep || (w.is_main && receipt.cep == "main"))
        })
        .map(|w| w.path.clone())
        .unwrap_or_else(|| ctx.main_repo_root.clone())
}

pub(crate) fn resolve_crashed_end_sha(
    ctx: &ExecutionContext,
    worktrees: &[git_core::WorktreeInfo],
    receipt: &crate::store::RunReceipt,
) -> Option<String> {
    if let Some(wt) = find_worktree_owned_by_run(worktrees, receipt) {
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
        .find(|w| w.short_name == receipt.cep && w.locked.is_none())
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
    receipt: &mut crate::store::RunReceipt,
) {
    let Some(wt) = find_worktree_owned_by_run(worktrees, receipt) else {
        if receipt.paused_stash_sha.is_none() {
            if let Some(stash_sha) = resolve_paused_stash_commit(&ctx.git, &receipt.run_id) {
                receipt.paused_stash_sha = Some(stash_sha);
                let _ = ctx.store.write_receipt(receipt);
            }
        }
        return;
    };
    if is_receipt_process_alive(receipt) {
        return;
    }

    let clean = !is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(true);
    let head_unchanged =
        worktree_head_sha(&ctx.git, &wt.path).ok().as_deref() == Some(receipt.start_sha.as_str());
    let on_expected_branch = wt.branch_name() == Some(receipt.branch.as_str());

    if clean {
        if (head_unchanged || on_expected_branch)
            && release_worktree_to_pool(&ctx.git, &wt.path, &wt.short_name, false).is_ok()
        {
            return;
        }
        let _ = set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL);
        return;
    }

    if head_unchanged || on_expected_branch {
        if let Ok(stash_sha) =
            git_core::worktree::snapshot_and_clean_worktree(&ctx.git, &wt.path, &receipt.run_id)
        {
            if let Some(sha) = stash_sha {
                receipt.paused_stash_sha = Some(sha);
                let _ = ctx.store.write_receipt(receipt);
            }
            if release_worktree_to_pool(&ctx.git, &wt.path, &wt.short_name, false).is_ok() {
                return;
            }
        }
    }

    let _ = set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL);
}

pub(crate) fn reconcile_orphaned_finished_worktree(
    ctx: &ExecutionContext,
    worktrees: &[git_core::WorktreeInfo],
    receipt: &mut crate::store::RunReceipt,
) -> bool {
    let Some(wt) = find_worktree_owned_by_run(worktrees, receipt) else {
        return false;
    };
    if is_saisonnier_keep_lock(wt.locked.as_deref()) {
        return false;
    }
    if is_receipt_process_alive(receipt) {
        return false;
    }

    let current_head = worktree_head_sha(&ctx.git, &wt.path).ok();
    let cancelled_on_expected_branch =
        receipt.status == RunStatus::Cancelled && wt.branch_name() == Some(receipt.branch.as_str());
    let head_matches = match receipt.end_sha.as_deref() {
        Some(expected_end) => {
            current_head.as_deref() == Some(expected_end) || cancelled_on_expected_branch
        }
        None => {
            current_head.as_deref() == Some(receipt.start_sha.as_str())
                || cancelled_on_expected_branch
        }
    };
    let branch_matches = wt.branch_name() == Some(receipt.branch.as_str())
        || (matches!(wt.head, git_core::WorktreeHead::Detached) && head_matches);

    if !head_matches || !branch_matches {
        let _ = set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL);
        return false;
    }

    let clean = !is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(true);
    if clean {
        let mut updated = false;
        if let Some(ref sha) = current_head {
            if receipt.end_sha.as_deref() != Some(sha.as_str()) {
                receipt.end_sha = Some(sha.clone());
                if let Some(turn) = receipt.active_turn_mut() {
                    turn.end_sha = Some(sha.clone());
                }
                updated = true;
            }
        }
        if receipt.pid.is_some() {
            receipt.pid = None;
            updated = true;
        }
        if receipt.pause_requested {
            receipt.pause_requested = false;
            updated = true;
        }
        if updated {
            let _ = ctx.store.write_receipt(receipt);
        }
        let _ = git_core::worktree::clear_pause_request(&ctx.git, &wt.short_name);
        if release_worktree_to_pool(&ctx.git, &wt.path, &wt.short_name, false).is_ok() {
            return true;
        }
        let _ = set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL);
        return false;
    }

    if let Ok(stash_sha) =
        git_core::worktree::snapshot_and_clean_worktree(&ctx.git, &wt.path, &receipt.run_id)
    {
        let mut updated = false;
        if let Some(ref sha) = current_head {
            if receipt.end_sha.as_deref() != Some(sha.as_str()) {
                receipt.end_sha = Some(sha.clone());
                if let Some(turn) = receipt.active_turn_mut() {
                    turn.end_sha = Some(sha.clone());
                }
                updated = true;
            }
        }
        if receipt.pid.is_some() {
            receipt.pid = None;
            updated = true;
        }
        if receipt.pause_requested {
            receipt.pause_requested = false;
            updated = true;
        }
        if let Some(sha) = stash_sha {
            receipt.paused_stash_sha = Some(sha);
            updated = true;
        }
        if updated {
            let _ = ctx.store.write_receipt(receipt);
        }
        let _ = git_core::worktree::clear_pause_request(&ctx.git, &wt.short_name);
        if release_worktree_to_pool(&ctx.git, &wt.path, &wt.short_name, false).is_ok() {
            return true;
        }
    }

    let _ = set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL);
    false
}

fn reconcile_released_receipt_branch(
    ctx: &ExecutionContext,
    worktrees: &[git_core::WorktreeInfo],
    all_receipts: &[crate::store::RunReceipt],
    receipt: &mut crate::store::RunReceipt,
) -> Result<bool> {
    if matches!(receipt.status, RunStatus::Paused | RunStatus::Cancelled)
        || receipt.status != RunStatus::Dirty
        || receipt.paused_stash_sha.is_some()
        || resolve_paused_stash_commit(&ctx.git, &receipt.run_id).is_some()
    {
        return Ok(false);
    }

    let still_locked = worktrees.iter().any(|w| {
        is_worktree_owned_by_run(w, &receipt.run_id)
            || (w.locked.is_some() && w.branch_name() == Some(receipt.branch.as_str()))
    });
    if still_locked {
        return Ok(false);
    }

    if all_receipts
        .iter()
        .any(|other| other.branch == receipt.branch && other.run_id > receipt.run_id)
    {
        return Ok(false);
    }

    let branch_ref = format!("refs/heads/{}", receipt.branch);
    let Ok(branch_sha) = ctx
        .git
        .git(&["rev-parse", "--verify", "--quiet", &branch_ref])
    else {
        return Ok(false);
    };

    if receipt.end_sha.as_deref() == Some(branch_sha.as_str()) {
        return Ok(false);
    }

    if let Some(ref current_end) = receipt.end_sha {
        if current_end != &branch_sha && ctx.git.is_ancestor(&branch_sha, current_end) {
            return Ok(false);
        }
    }

    let mut changed = false;
    if branch_sha != receipt.start_sha && receipt.end_sha.as_deref() != Some(branch_sha.as_str()) {
        receipt.end_sha = Some(branch_sha.clone());
        receipt.status = RunStatus::Completed;
        if let Some(turn) = receipt.active_turn_mut() {
            turn.end_sha = Some(branch_sha);
            if turn.status == RunStatus::Dirty
                && turn.end_sha.as_deref() != Some(turn.start_sha.as_str())
            {
                turn.status = RunStatus::Completed;
            }
        }
        changed = true;
    } else if receipt.end_sha.as_deref() != Some(branch_sha.as_str()) {
        receipt.end_sha = Some(branch_sha.clone());
        if let Some(turn) = receipt.active_turn_mut() {
            turn.end_sha = Some(branch_sha);
        }
        changed = true;
    }

    if changed {
        ctx.store.write_receipt(receipt)?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::generate_sortable_id;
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
            prompt_file: store.prompt_path(run_id),
            log_path: store.log_path(run_id),
            session_path: store.session_path(run_id),
            started_at: started_at.to_string(),
            ..RunReceipt::sample_for_test(run_id, cep, branch, status)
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
            created_at: "2026-11-28T00:04:00Z".to_string(),
            branch: Some("feat/queued".to_string()),
            ..QueuedTask::sample_for_test("20261128-0004-queued", "Queued task")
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

        // 7. Claimed main worktree resolves by both its short_name ("repo") and "main".
        let mut worktrees_with_locked_main = worktrees.clone();
        worktrees_with_locked_main[0].locked =
            Some("saisonnier:20261128-0001-aaa (feat/alpha)".to_string());
        let by_main_short = resolve_run_target_in(&store, &worktrees_with_locked_main, "repo")
            .unwrap()
            .unwrap();
        assert_eq!(by_main_short.run_id, "20261128-0001-aaa");
        let by_main_alias = resolve_run_target_in(&store, &worktrees_with_locked_main, "main")
            .unwrap()
            .unwrap();
        assert_eq!(by_main_alias.run_id, "20261128-0001-aaa");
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
        markers.insert("syrah".to_string(), AGENT_WARNING_SYMBOL.to_string());
        markers.insert("merlot".to_string(), "🤖".to_string());
        let ambig_err = resolve_default_resume_target_in(&store, &worktrees, &markers).unwrap_err();
        assert!(ambig_err
            .to_string()
            .contains("Multiple active or claimed saisonnier runs found"));

        // 1 candidate has ❓ (`AGENT_BLOCKED_SYMBOL`) -> prioritized over 🤖/⚠️.
        markers.insert(
            "merlot".to_string(),
            cli_core::ui::AGENT_BLOCKED_SYMBOL.to_string(),
        );
        let selected_question =
            resolve_default_resume_target_in(&store, &worktrees, &markers).unwrap();
        assert_eq!(selected_question.run_id, "20261128-0002-bbb");

        // 1 candidate has 💬 (`AGENT_WAITING_SYMBOL`) -> prioritized over 🤖/⚠️.
        markers.insert("merlot".to_string(), "🤖".to_string());
        markers.insert(
            "syrah".to_string(),
            cli_core::ui::AGENT_WAITING_SYMBOL.to_string(),
        );
        let selected_waiting =
            resolve_default_resume_target_in(&store, &worktrees, &markers).unwrap();
        assert_eq!(selected_waiting.run_id, "20261128-0001-aaa");

        // Both candidates have ❓ / 💬 -> ambiguous error.
        markers.insert(
            "merlot".to_string(),
            cli_core::ui::AGENT_BLOCKED_SYMBOL.to_string(),
        );
        let ambig_waiting =
            resolve_default_resume_target_in(&store, &worktrees, &markers).unwrap_err();
        assert!(ambig_waiting
            .to_string()
            .contains("Multiple saisonnier runs are waiting for input"));
    }

    #[test]
    fn test_resolve_filtered_targets_across_all_scopes() {
        use crate::store::parse_label_filters;

        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();

        let make_labels = |pairs: &[(&str, &str)]| -> Labels {
            let mut labels = Labels::new();
            for (k, v) in pairs {
                crate::store::apply_label_spec(&mut labels, &format!("{}:{}", k, v)).unwrap();
            }
            labels
        };

        let t1 = QueuedTask {
            created_at: "2026-11-28T00:01:00Z".to_string(),
            branch: Some("feat/q-auth".to_string()),
            labels: make_labels(&[("feature", "auth"), ("env", "staging")]),
            hold: true,
            ..QueuedTask::sample_for_test("20261128-0001-t1", "Task 1")
        };
        let t2 = QueuedTask {
            created_at: "2026-11-28T00:02:00Z".to_string(),
            branch: Some("feat/q-billing".to_string()),
            labels: make_labels(&[("feature", "billing"), ("env", "prod")]),
            ..QueuedTask::sample_for_test("20261128-0002-t2", "Task 2")
        };
        store.write_task(&t1).unwrap();
        store.write_task(&t2).unwrap();

        let mut r_running = make_receipt(
            &store,
            "20261128-0010-run",
            "syrah",
            "feat/r-running",
            RunStatus::Running,
            "2026-11-28T00:10:00Z",
        );
        r_running.labels = make_labels(&[("feature", "auth"), ("env", "prod")]);

        let mut r_completed = make_receipt(
            &store,
            "20261128-0011-ok",
            "merlot",
            "feat/r-ok",
            RunStatus::Completed,
            "2026-11-28T00:11:00Z",
        );
        r_completed.labels = make_labels(&[("feature", "auth"), ("env", "staging")]);

        let mut r_failed = make_receipt(
            &store,
            "20261128-0012-fail",
            "merlot",
            "feat/r-fail",
            RunStatus::Failed,
            "2026-11-28T00:12:00Z",
        );
        r_failed.labels = make_labels(&[("feature", "auth"), ("env", "staging")]);

        store.write_receipt(&r_running).unwrap();
        store.write_receipt(&r_completed).unwrap();
        store.write_receipt(&r_failed).unwrap();

        let worktrees = vec![
            make_wt("repo", true, None),
            make_wt(
                "syrah",
                false,
                Some("saisonnier:20261128-0010-run (feat/r-running)"),
            ),
            make_wt("merlot", false, None),
        ];

        let auth_filter = parse_label_filters(["feature:auth"]).unwrap();
        let staging_filter = parse_label_filters(["env:staging"]).unwrap();

        // 1. TargetScope::List respects held/ready and filters both tasks and runs.
        let list_held = resolve_filtered_targets_in(
            &store,
            &worktrees,
            TargetScope::List {
                held_only: true,
                ready_only: false,
            },
            &[],
            &auth_filter,
        )
        .unwrap();
        assert_eq!(list_held.tasks.len(), 1);
        assert_eq!(list_held.tasks[0].task_id, t1.task_id);
        assert_eq!(list_held.runs.len(), 3);

        // 2. TargetScope::QueuedOnly filters tasks and intersects explicit targets with filters.
        let queued_auth = resolve_filtered_targets_in(
            &store,
            &worktrees,
            TargetScope::QueuedOnly,
            &[],
            &auth_filter,
        )
        .unwrap();
        assert_eq!(queued_auth.tasks, vec![t1.clone()]);

        let queued_intersect_err = resolve_filtered_targets_in(
            &store,
            &worktrees,
            TargetScope::QueuedOnly,
            std::slice::from_ref(&t2.task_id),
            &auth_filter,
        )
        .unwrap_err();
        assert!(queued_intersect_err
            .to_string()
            .contains("No queued tasks found matching targets and label filter"));

        // 3. TargetScope::QueuedAndRunning selects matching queued tasks + Running receipts.
        let cancel_auth = resolve_filtered_targets_in(
            &store,
            &worktrees,
            TargetScope::QueuedAndRunning,
            &[],
            &auth_filter,
        )
        .unwrap();
        assert_eq!(cancel_auth.tasks, vec![t1.clone()]);
        assert_eq!(cancel_auth.runs, vec![r_running.clone()]);

        // 4. TargetScope::FinishedRuns respects include_all_statuses.
        let clean_completed = resolve_filtered_targets_in(
            &store,
            &worktrees,
            TargetScope::FinishedRuns {
                include_all_statuses: false,
            },
            &[],
            &auth_filter,
        )
        .unwrap();
        assert_eq!(clean_completed.runs, vec![r_completed.clone()]);

        let clean_all = resolve_filtered_targets_in(
            &store,
            &worktrees,
            TargetScope::FinishedRuns {
                include_all_statuses: true,
            },
            &[],
            &auth_filter,
        )
        .unwrap();
        assert_eq!(clean_all.runs.len(), 2);

        // 5. TargetScope::QueuedAndAllRuns selects both queued tasks and all run receipts matching filter,
        //    and intersects explicit targets (including queued branch names) with filters.
        let all_staging = resolve_filtered_targets_in(
            &store,
            &worktrees,
            TargetScope::QueuedAndAllRuns,
            &[],
            &staging_filter,
        )
        .unwrap();
        assert_eq!(all_staging.tasks, vec![t1.clone()]);
        assert_eq!(all_staging.runs.len(), 2);

        let by_explicit_and_filter = resolve_filtered_targets_in(
            &store,
            &worktrees,
            TargetScope::QueuedAndAllRuns,
            &[
                "feat/q-auth".to_string(),
                "syrah".to_string(),
                r_completed.run_id.clone(),
            ],
            &staging_filter,
        )
        .unwrap();
        assert_eq!(by_explicit_and_filter.tasks, vec![t1]);
        assert_eq!(by_explicit_and_filter.runs, vec![r_completed.clone()]);

        // 6. TargetScope::FinishedRuns skips finished receipts whose worker process is still alive
        //    during bulk selection, while allowing explicit target resolution for `clean --force <id>`.
        let mut r_completed_alive = make_receipt(
            &store,
            "20261128-0013-alive",
            "merlot",
            "feat/r-alive",
            RunStatus::Completed,
            "2026-11-28T00:13:00Z",
        );
        r_completed_alive.labels = make_labels(&[("feature", "auth")]);
        r_completed_alive.pid = Some(std::process::id());
        store.write_receipt(&r_completed_alive).unwrap();

        let clean_bulk_with_alive = resolve_filtered_targets_in(
            &store,
            &worktrees,
            TargetScope::FinishedRuns {
                include_all_statuses: false,
            },
            &[],
            &auth_filter,
        )
        .unwrap();
        assert_eq!(clean_bulk_with_alive.runs, vec![r_completed]);

        let clean_explicit_alive = resolve_filtered_targets_in(
            &store,
            &worktrees,
            TargetScope::FinishedRuns {
                include_all_statuses: false,
            },
            std::slice::from_ref(&r_completed_alive.run_id),
            &auth_filter,
        )
        .unwrap();
        assert_eq!(clean_explicit_alive.runs, vec![r_completed_alive]);
    }

    #[test]
    fn test_find_worktree_owned_by_run_and_try_release_run_worktree() {
        let tmp = TestDir::new();
        let repo_dir = tmp.path().join("my-repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        git.git(&["add", "README.md"]).unwrap();
        git.git(&["commit", "-m", "initial"]).unwrap();

        let wt_dir = tmp.path().join("syrah");
        git_core::worktree::add_worktree_branch(&git, &wt_dir, "feat/release", true, Some("main"))
            .unwrap();
        git_core::worktree::lock_worktree(
            &git,
            &wt_dir,
            Some("saisonnier:20261128-0001-aaa (feat/release)"),
        )
        .unwrap();
        git_core::worktree::set_agent_marker(&git, "syrah", "🤖").unwrap();

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();
        let receipt = make_receipt(
            &store,
            "20261128-0001-aaa",
            "syrah",
            "feat/release",
            RunStatus::Completed,
            "2026-11-28T00:01:00Z",
        );

        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store,
            config: EffectiveConfig::default(),
        };

        fs::write(wt_dir.join("dirty.txt"), "uncommitted\n").unwrap();
        let dirty_err = try_release_run_worktree(&ctx, &receipt, false).unwrap_err();
        assert!(dirty_err
            .to_string()
            .contains("Worktree 'syrah' held by run '20261128-0001-aaa' has uncommitted changes"));

        let forced_release = try_release_run_worktree(&ctx, &receipt, true).unwrap();
        assert_eq!(forced_release.as_deref(), Some("syrah"));
        assert_eq!(git_core::worktree::get_agent_marker(&git, "syrah"), None);

        git_core::worktree::lock_worktree(
            &git,
            &wt_dir,
            Some("saisonnier:20261128-0001-aaa (feat/release)"),
        )
        .unwrap();
        git_core::worktree::set_agent_marker(&git, "syrah", "🤖").unwrap();
        fs::remove_file(wt_dir.join("dirty.txt")).unwrap();
        let released = try_release_run_worktree(&ctx, &receipt, false).unwrap();
        assert_eq!(released.as_deref(), Some("syrah"));
        assert_eq!(git_core::worktree::get_agent_marker(&git, "syrah"), None);

        let released_again = try_release_run_worktree(&ctx, &receipt, false).unwrap();
        assert_eq!(released_again, None);
    }

    #[test]
    fn test_resolve_prompt_input_precedence_file_and_required() {
        let tmp = TestDir::new();
        let file_path = tmp.path().join("prompt.md");
        fs::write(&file_path, "Prompt from file\n").unwrap();

        // --prompt beats --file and positional arg.
        let resolved = resolve_prompt_input(
            Some("Prompt from flag"),
            Some(&file_path),
            Some("Prompt from arg"),
            true,
        )
        .unwrap();
        assert_eq!(resolved.as_deref(), Some("Prompt from flag"));

        // Whitespace-only --prompt falls through to --file, which beats positional arg.
        let resolved =
            resolve_prompt_input(Some("   "), Some(&file_path), Some("Prompt from arg"), true)
                .unwrap();
        assert_eq!(resolved.as_deref(), Some("Prompt from file\n"));

        // Positional arg is used when --prompt and --file are omitted.
        let resolved = resolve_prompt_input(None, None, Some("Prompt from arg"), true).unwrap();
        assert_eq!(resolved.as_deref(), Some("Prompt from arg"));

        // Empty or whitespace-only --file errors even when positional arg is present or required is false.
        let empty_path = tmp.path().join("empty.md");
        fs::write(&empty_path, "   \n").unwrap();
        let err =
            resolve_prompt_input(None, Some(&empty_path), Some("Fallback"), false).unwrap_err();
        assert_eq!(err.to_string(), "Prompt file is empty");

        // Missing prompt with required: false returns Ok(None).
        let optional = resolve_prompt_input(Some("  "), None, Some(""), false).unwrap();
        assert_eq!(optional, None);

        // Missing prompt with required: true returns an error.
        let err = resolve_prompt_input(None, None, None, true).unwrap_err();
        assert!(err.to_string().contains("No prompt provided."));
    }

    #[test]
    fn test_find_queued_tasks_by_target_matches_continue_from_and_paused_from_run_id() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();

        let paused_task = QueuedTask {
            branch: Some("feat/paused-branch".to_string()),
            continue_from: Some("20261201-010000-paused1".to_string()),
            paused_from_run: Some("20261201-010000-paused1".to_string()),
            hold: true,
            ..QueuedTask::sample_for_test("20261201-020000-task1", "Paused task prompt")
        };
        let followup_task = QueuedTask {
            branch: Some("feat/followup-branch".to_string()),
            continue_from: Some("20261201-015000-parent2".to_string()),
            hold: true,
            ..QueuedTask::sample_for_test("20261201-025000-task2", "Followup task prompt")
        };
        store.write_task(&paused_task).unwrap();
        store.write_task(&followup_task).unwrap();
        let all_tasks = store.list_tasks().unwrap();

        // Exact paused_from_run match
        let matched = find_queued_tasks_by_target(&all_tasks, "20261201-010000-paused1").unwrap();
        assert_eq!(matched, vec![paused_task.clone()]);
        assert_eq!(
            store.find_task("20261201-010000-paused1").unwrap(),
            Some(paused_task.clone())
        );

        // Prefix paused_from_run match
        let matched_prefix = find_queued_tasks_by_target(&all_tasks, "20261201-0100").unwrap();
        assert_eq!(matched_prefix, vec![paused_task.clone()]);
        assert_eq!(
            store.find_task("20261201-0100").unwrap(),
            Some(paused_task.clone())
        );

        // Exact continue_from match
        let matched_cont =
            find_queued_tasks_by_target(&all_tasks, "20261201-015000-parent2").unwrap();
        assert_eq!(matched_cont, vec![followup_task.clone()]);
        assert_eq!(
            store.find_task("20261201-015000-parent2").unwrap(),
            Some(followup_task.clone())
        );

        // Prefix continue_from match
        let matched_cont_prefix = find_queued_tasks_by_target(&all_tasks, "20261201-0150").unwrap();
        assert_eq!(matched_cont_prefix, vec![followup_task.clone()]);
        assert_eq!(
            store.find_task("20261201-0150").unwrap(),
            Some(followup_task)
        );

        // Ambiguous parent prefix errors
        let ambig = find_queued_tasks_by_target(&all_tasks, "20261201-01").unwrap_err();
        assert!(ambig.to_string().contains("ambiguous"));
        let store_ambig = store.find_task("20261201-01").unwrap_err();
        assert!(store_ambig.to_string().contains("ambiguous"));

        // Precedence when parent RunReceipt exists in store:
        // 1. resolve_target_in(<paused_run_id>) resolves to ResolvedTarget::Run(paused_receipt),
        //    while resolve_target_in(<task_id>) resolves to ResolvedTarget::Queued(paused_task).
        let paused_receipt = make_receipt(
            &store,
            "20261201-010000-paused1",
            "syrah",
            "feat/paused-branch",
            RunStatus::Paused,
            "2026-12-01T01:00:00Z",
        );
        let running_parent = make_receipt(
            &store,
            "20261201-015000-parent2",
            "merlot",
            "feat/running-two",
            RunStatus::Running,
            "2026-12-01T01:50:00Z",
        );
        store.write_receipt(&paused_receipt).unwrap();
        store.write_receipt(&running_parent).unwrap();

        match resolve_target_in(&store, &[], "20261201-010000-paused1").unwrap() {
            Some(ResolvedTarget::Run(r)) => assert_eq!(r.run_id, "20261201-010000-paused1"),
            other => panic!("expected ResolvedTarget::Run, got {:?}", other),
        }
        match resolve_target_in(&store, &[], "20261201-020000-task1").unwrap() {
            Some(ResolvedTarget::Queued(t)) => assert_eq!(t.task_id, "20261201-020000-task1"),
            other => panic!("expected ResolvedTarget::Queued, got {:?}", other),
        }

        // 2. In TargetScope::QueuedAndRunning:
        //    - targeting a Paused run_id resolves to its held continuation QueuedTask
        //    - targeting a Running run_id (that has a queued continue_from child) resolves to the Running RunReceipt
        let resolved_paused = resolve_filtered_targets_in(
            &store,
            &[],
            TargetScope::QueuedAndRunning,
            &["20261201-010000-paused1".to_string()],
            &[],
        )
        .unwrap();
        assert_eq!(resolved_paused.tasks.len(), 1);
        assert_eq!(resolved_paused.tasks[0].task_id, "20261201-020000-task1");
        assert!(resolved_paused.runs.is_empty());

        // Targeting the paused session by its initial turn task_id or unlocked cep also resolves its pending follow-up task.
        let resolved_by_turn1_task = resolve_filtered_targets_in(
            &store,
            &[make_wt("syrah", false, None)],
            TargetScope::QueuedAndRunning,
            &["syrah".to_string(), paused_receipt.task_id.clone()],
            &[],
        )
        .unwrap();
        assert_eq!(resolved_by_turn1_task.tasks.len(), 1);
        assert_eq!(
            resolved_by_turn1_task.tasks[0].task_id,
            "20261201-020000-task1"
        );
        assert!(resolved_by_turn1_task.runs.is_empty());

        let resolved_running = resolve_filtered_targets_in(
            &store,
            &[],
            TargetScope::QueuedAndRunning,
            &["20261201-015000-parent2".to_string()],
            &[],
        )
        .unwrap();
        assert!(resolved_running.tasks.is_empty());
        assert_eq!(resolved_running.runs.len(), 1);
        assert_eq!(resolved_running.runs[0].run_id, "20261201-015000-parent2");

        // When a Running parent also has a same-branch follow-up task, TargetScope::QueuedAndRunning
        // includes both the running receipt and the attached same-session follow-up while still
        // excluding cross-branch children.
        let same_branch_running_followup = QueuedTask {
            branch: Some("feat/running-two".to_string()),
            continue_from: Some("20261201-015000-parent2".to_string()),
            ..QueuedTask::sample_for_test("20261201-026000-task3", "Same branch followup")
        };
        store.write_task(&same_branch_running_followup).unwrap();
        let resolved_running_with_followup = resolve_filtered_targets_in(
            &store,
            &[],
            TargetScope::QueuedAndRunning,
            &["20261201-015000-parent2".to_string()],
            &[],
        )
        .unwrap();
        assert_eq!(resolved_running_with_followup.tasks.len(), 1);
        assert_eq!(
            resolved_running_with_followup.tasks[0].task_id,
            "20261201-026000-task3"
        );
        assert_eq!(resolved_running_with_followup.runs.len(), 1);
        assert_eq!(
            resolved_running_with_followup.runs[0].run_id,
            "20261201-015000-parent2"
        );
    }

    #[test]
    fn test_finalize_paused_run_is_idempotent_and_snapshots_worktree() {
        let tmp = TestDir::new();
        let repo_dir = tmp.path().join("my-repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        git.git(&["add", "README.md"]).unwrap();
        git.git(&["commit", "-m", "initial"]).unwrap();

        let wt_dir = tmp.path().join("syrah");
        git_core::worktree::add_worktree_branch(
            &git,
            &wt_dir,
            "feat/pause-idem",
            true,
            Some("main"),
        )
        .unwrap();
        let run_id = "20261201-0001-pause1";
        git_core::worktree::lock_worktree(
            &git,
            &wt_dir,
            Some(&format!("saisonnier:{} (feat/pause-idem)", run_id)),
        )
        .unwrap();
        git_core::worktree::set_agent_marker(&git, "syrah", "🤖").unwrap();
        git_core::worktree::set_pause_request(&git, "syrah", run_id).unwrap();

        fs::write(wt_dir.join("README.md"), "modified\n").unwrap();
        fs::write(wt_dir.join("untracked.txt"), "untracked\n").unwrap();

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();
        store.write_prompt(run_id, "Original task prompt").unwrap();
        let mut receipt = make_receipt(
            &store,
            run_id,
            "syrah",
            "feat/pause-idem",
            RunStatus::Running,
            "2026-12-01T00:01:00Z",
        );
        receipt.pause_requested = true;
        receipt.pid = Some(999999);
        store.write_receipt(&receipt).unwrap();

        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::default(),
        };

        let _lock = store.acquire_tick_lock().unwrap();
        let (paused1, task1) = hold::finalize_paused_run(&ctx, run_id).unwrap();
        let (paused2, task2) = hold::finalize_paused_run(&ctx, run_id).unwrap();

        assert_eq!(paused1.status, RunStatus::Paused);
        assert!(!paused1.pause_requested);
        assert_eq!(paused1.pid, None);
        assert!(paused1.paused_stash_sha.is_some());
        assert_eq!(paused1, paused2);
        assert_eq!(task1, task2);
        assert!(task1.hold);
        assert_eq!(task1.continue_from.as_deref(), Some(run_id));
        assert_eq!(task1.paused_from_run.as_deref(), Some(run_id));
        assert_eq!(task1.paused_stash_sha, paused1.paused_stash_sha);
        assert_eq!(store.list_tasks().unwrap().len(), 1);
        assert!(!is_worktree_dirty(&git, &wt_dir).unwrap());
        assert_eq!(git_core::worktree::get_agent_marker(&git, "syrah"), None);
        assert_eq!(git_core::worktree::get_pause_request(&git, "syrah"), None);

        // Verify 💬 is a cooperative checkpoint while 🤖 and ❓ are not.
        let mut live_receipt = make_receipt(
            &store,
            "20261201-0002-live",
            "syrah",
            "feat/live",
            RunStatus::Running,
            "2026-12-01T00:02:00Z",
        );
        live_receipt.pid = Some(std::process::id());
        store.write_receipt(&live_receipt).unwrap();
        git_core::worktree::set_agent_marker(&git, "syrah", "🤖").unwrap();
        assert!(!hold::has_reached_cooperative_checkpoint(
            &ctx,
            &live_receipt
        ));

        git_core::worktree::set_agent_marker(&git, "syrah", cli_core::ui::AGENT_WAITING_SYMBOL)
            .unwrap();
        assert!(hold::has_reached_cooperative_checkpoint(
            &ctx,
            &live_receipt
        ));

        git_core::worktree::set_agent_marker(&git, "syrah", cli_core::ui::AGENT_BLOCKED_SYMBOL)
            .unwrap();
        assert!(!hold::has_reached_cooperative_checkpoint(
            &ctx,
            &live_receipt
        ));

        // Verify snapshot failure (e.g. active rebase) clears pause_requested, sets ⚠️, and transitions out of Running.
        let rebase_run_id = "20261201-0003-rebase";
        git_core::worktree::checkout_branch_in_worktree(
            &git,
            &wt_dir,
            "feat/pause-idem",
            false,
            None,
        )
        .unwrap();
        git_core::worktree::lock_worktree(
            &git,
            &wt_dir,
            Some(&format!("saisonnier:{} (feat/pause-idem)", rebase_run_id)),
        )
        .unwrap();
        git_core::worktree::set_pause_request(&git, "syrah", rebase_run_id).unwrap();
        let wt_git_dir_raw = git
            .git(&["-C", wt_dir.to_str().unwrap(), "rev-parse", "--git-dir"])
            .unwrap();
        let wt_git_dir = {
            let p = PathBuf::from(wt_git_dir_raw.trim());
            if p.is_absolute() {
                p
            } else {
                wt_dir.join(p)
            }
        };
        fs::create_dir_all(wt_git_dir.join("rebase-merge")).unwrap();

        let mut rebase_receipt = make_receipt(
            &store,
            rebase_run_id,
            "syrah",
            "feat/pause-idem",
            RunStatus::Running,
            "2026-12-01T00:03:00Z",
        );
        rebase_receipt.pause_requested = true;
        rebase_receipt.pid = Some(999999);
        store.write_receipt(&rebase_receipt).unwrap();

        let err = hold::finalize_paused_run(&ctx, rebase_run_id).unwrap_err();
        assert!(err.to_string().contains("interactive rebase"));
        let updated_rebase = store.read_receipt(rebase_run_id).unwrap();
        assert_eq!(updated_rebase.status, RunStatus::Dirty);
        assert!(!updated_rebase.pause_requested);
        assert_eq!(updated_rebase.pid, None);
        assert_eq!(git_core::worktree::get_pause_request(&git, "syrah"), None);
        assert_eq!(
            git_core::worktree::get_agent_marker(&git, "syrah").as_deref(),
            Some(AGENT_WARNING_SYMBOL)
        );

        // Verify cross-cep resume on a Paused receipt falls back to a free cep, restores snapshot,
        // clears paused_stash_sha, and removes the held QueuedTask.
        fs::remove_dir_all(wt_git_dir.join("rebase-merge")).unwrap();
        git_core::worktree::detach_worktree_head(&git, &wt_dir).unwrap();
        let merlot_dir = tmp.path().join("merlot");
        git_core::worktree::add_worktree_detached(&git, &merlot_dir, Some("main")).unwrap();

        let (mut paused_for_resume, held_for_resume) =
            hold::finalize_paused_run(&ctx, run_id).unwrap();
        assert_eq!(store.list_tasks().unwrap().len(), 1);
        assert_eq!(
            store.list_tasks().unwrap()[0].task_id,
            held_for_resume.task_id
        );

        // syrah is still locked by rebase_run_id, so resume must fall back to merlot.
        let prev_paused_snapshot = paused_for_resume.clone();
        let worktrees = list_worktrees(&git).unwrap();
        let claimed = resume::select_or_claim_cep_for_resume(
            &ctx,
            &worktrees,
            &mut paused_for_resume,
            &resume::ResumeBranchOptions::default(),
        )
        .unwrap();
        assert_eq!(claimed.cep.short_name, "merlot");
        assert!(claimed.applied_stash);
        assert!(paused_for_resume.paused_stash_sha.is_some());
        assert_eq!(store.list_tasks().unwrap().len(), 1);

        // Rolling back a failed resume spawn cleans the applied stash on merlot, releases merlot,
        // and preserves the paused stash ref and held QueuedTask.
        resume::rollback_failed_resume_spawn(&ctx, &prev_paused_snapshot, &claimed);
        assert!(!git_core::worktree::is_worktree_dirty(&git, &merlot_dir).unwrap());
        assert!(!merlot_dir.join("untracked.txt").exists());
        assert_eq!(store.list_tasks().unwrap().len(), 1);
        assert!(store
            .read_receipt(run_id)
            .unwrap()
            .paused_stash_sha
            .is_some());

        let worktrees = list_worktrees(&git).unwrap();
        let claimed = resume::select_or_claim_cep_for_resume(
            &ctx,
            &worktrees,
            &mut paused_for_resume,
            &resume::ResumeBranchOptions::default(),
        )
        .unwrap();
        assert_eq!(claimed.cep.short_name, "merlot");
        assert!(claimed.applied_stash);
        resume::commit_resume_claim(&ctx, &mut paused_for_resume, &claimed).unwrap();
        assert_eq!(paused_for_resume.paused_stash_sha, None);
        assert_eq!(
            fs::read_to_string(merlot_dir.join("README.md")).unwrap(),
            "modified\n"
        );
        assert_eq!(
            fs::read_to_string(merlot_dir.join("untracked.txt")).unwrap(),
            "untracked\n"
        );
        assert!(store.list_tasks().unwrap().is_empty());
    }

    #[test]
    fn test_reconcile_released_receipt_branch_does_not_overwrite_paused_or_cancelled_receipt() {
        let tmp = TestDir::new();
        let repo_dir = tmp.path().join("my-repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        fs::write(repo_dir.join("README.md"), "v1\n").unwrap();
        git.git(&["add", "README.md"]).unwrap();
        git.git(&["commit", "-m", "v1"]).unwrap();
        let start_sha = git.git(&["rev-parse", "HEAD"]).unwrap();

        git.git(&["checkout", "-b", "feat/paused-branch"]).unwrap();
        fs::write(repo_dir.join("README.md"), "v2\n").unwrap();
        git.git(&["add", "README.md"]).unwrap();
        git.git(&["commit", "-m", "v2"]).unwrap();
        let advanced_sha = git.git(&["rev-parse", "HEAD"]).unwrap();
        git.git(&["checkout", "main"]).unwrap();

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();

        let mut paused_receipt = make_receipt(
            &store,
            "20261201-0001-paused",
            "syrah",
            "feat/paused-branch",
            RunStatus::Paused,
            "2026-12-01T00:01:00Z",
        );
        paused_receipt.start_sha = start_sha.clone();
        paused_receipt.end_sha = Some(start_sha.clone());
        store.write_receipt(&paused_receipt).unwrap();

        let mut cancelled_receipt = make_receipt(
            &store,
            "20261201-0002-cancelled",
            "syrah",
            "feat/paused-branch",
            RunStatus::Cancelled,
            "2026-12-01T00:02:00Z",
        );
        cancelled_receipt.start_sha = start_sha.clone();
        cancelled_receipt.end_sha = Some(start_sha.clone());
        store.write_receipt(&cancelled_receipt).unwrap();

        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::default(),
        };

        let worktrees = list_worktrees(&git).unwrap();
        let all_receipts = store.list_receipts().unwrap();

        assert!(!reconcile_released_receipt_branch(
            &ctx,
            &worktrees,
            &all_receipts,
            &mut paused_receipt
        )
        .unwrap());
        assert_eq!(paused_receipt.status, RunStatus::Paused);
        assert_eq!(paused_receipt.end_sha.as_deref(), Some(start_sha.as_str()));

        assert!(!reconcile_released_receipt_branch(
            &ctx,
            &worktrees,
            &all_receipts,
            &mut cancelled_receipt
        )
        .unwrap());
        assert_eq!(cancelled_receipt.status, RunStatus::Cancelled);
        assert_eq!(
            cancelled_receipt.end_sha.as_deref(),
            Some(start_sha.as_str())
        );
        assert_ne!(start_sha, advanced_sha);

        // A Dirty receipt that already recorded end_sha == branch_sha (or holds paused_stash_sha)
        // stays Dirty until a later commit advances the branch.
        let mut dirty_with_commit = make_receipt(
            &store,
            "20261201-0003-dirty",
            "syrah",
            "feat/paused-branch",
            RunStatus::Dirty,
            "2026-12-01T00:03:00Z",
        );
        dirty_with_commit.start_sha = start_sha;
        dirty_with_commit.end_sha = Some(advanced_sha.clone());
        store.write_receipt(&dirty_with_commit).unwrap();
        let all_receipts = store.list_receipts().unwrap();
        assert!(!reconcile_released_receipt_branch(
            &ctx,
            &worktrees,
            &all_receipts,
            &mut dirty_with_commit
        )
        .unwrap());
        assert_eq!(dirty_with_commit.status, RunStatus::Dirty);
    }

    #[test]
    fn test_resolve_run_target_falls_back_to_latest_receipt_for_unlocked_cep() {
        let tmp = TestDir::new();
        let store = VignobleStore::from_git_common_dir(tmp.path());
        store.ensure_dirs().unwrap();

        let older = make_receipt(
            &store,
            "20261201-0001-old",
            "syrah",
            "feat/first",
            RunStatus::Completed,
            "2026-12-01T00:01:00Z",
        );
        let newer = make_receipt(
            &store,
            "20261201-0002-new",
            "syrah",
            "feat/second",
            RunStatus::Failed,
            "2026-12-01T00:02:00Z",
        );
        let main_receipt = make_receipt(
            &store,
            "20261201-0003-main",
            "main",
            "feat/main-task",
            RunStatus::Dirty,
            "2026-12-01T00:03:00Z",
        );
        store.write_receipt(&older).unwrap();
        store.write_receipt(&newer).unwrap();
        store.write_receipt(&main_receipt).unwrap();

        let worktrees = vec![
            make_wt("repo", true, None),
            make_wt("syrah", false, None),
            make_wt("merlot", false, None),
        ];

        // Unlocked cep with past runs resolves to the most recent receipt for that worktree.
        let resolved_syrah = resolve_run_target_in(&store, &worktrees, "syrah")
            .unwrap()
            .unwrap();
        assert_eq!(resolved_syrah.run_id, newer.run_id);

        let target_syrah = resolve_target_in(&store, &worktrees, "syrah")
            .unwrap()
            .unwrap();
        assert_eq!(target_syrah, ResolvedTarget::Run(Box::new(newer.clone())));

        // Unlocked main worktree resolves receipts recorded under "main" via either short_name or "main".
        let resolved_main_short = resolve_run_target_in(&store, &worktrees, "repo")
            .unwrap()
            .unwrap();
        assert_eq!(resolved_main_short.run_id, main_receipt.run_id);
        let resolved_main_alias = resolve_run_target_in(&store, &worktrees, "main")
            .unwrap()
            .unwrap();
        assert_eq!(resolved_main_alias.run_id, main_receipt.run_id);

        // Default resume target falls back to the newest recoverable receipt when all worktrees are unlocked.
        let default_resume =
            resolve_default_resume_target_in(&store, &worktrees, &HashMap::new()).unwrap();
        assert_eq!(default_resume.run_id, main_receipt.run_id);

        // Unlocked cep with no receipts still reports the unclaimed worktree error.
        let err = resolve_run_target_in(&store, &worktrees, "merlot").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Worktree 'merlot' is not currently claimed by any saisonnier run."
        );
    }

    #[test]
    fn test_reconcile_orphaned_cancelled_worktree_releases_normal_lock_and_preserves_keep_lock() {
        let tmp = TestDir::new();
        let repo_dir = tmp.path().join("my-repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        fs::write(repo_dir.join("README.md"), "v1\n").unwrap();
        git.git(&["add", "README.md"]).unwrap();
        git.git(&["commit", "-m", "v1"]).unwrap();
        let start_sha = git.git(&["rev-parse", "HEAD"]).unwrap();

        let syrah_dir = tmp.path().join("syrah");
        let merlot_dir = tmp.path().join("merlot");
        git_core::worktree::add_worktree_branch(
            &git,
            &syrah_dir,
            "feat/cancelled-orphan",
            true,
            Some("main"),
        )
        .unwrap();
        git_core::worktree::add_worktree_branch(
            &git,
            &merlot_dir,
            "feat/cancelled-keep",
            true,
            Some("main"),
        )
        .unwrap();

        let orphan_id = "20261202-010000-orphan";
        let keep_id = "20261202-010001-keep";
        git_core::worktree::lock_worktree(
            &git,
            &syrah_dir,
            Some(&format!("saisonnier:{} (feat/cancelled-orphan)", orphan_id)),
        )
        .unwrap();
        git_core::worktree::lock_worktree(
            &git,
            &merlot_dir,
            Some(&format!(
                "saisonnier:keep:{} (feat/cancelled-keep)",
                keep_id
            )),
        )
        .unwrap();

        fs::write(syrah_dir.join("README.md"), "dirty cancelled edit\n").unwrap();
        fs::write(merlot_dir.join("README.md"), "kept cancelled edit\n").unwrap();

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();

        let mut orphan_receipt = make_receipt(
            &store,
            orphan_id,
            "syrah",
            "feat/cancelled-orphan",
            RunStatus::Cancelled,
            "2026-12-02T01:00:00Z",
        );
        orphan_receipt.start_sha = start_sha.clone();
        orphan_receipt.end_sha = None;
        store.write_receipt(&orphan_receipt).unwrap();

        let mut keep_receipt = make_receipt(
            &store,
            keep_id,
            "merlot",
            "feat/cancelled-keep",
            RunStatus::Cancelled,
            "2026-12-02T01:00:01Z",
        );
        keep_receipt.start_sha = start_sha.clone();
        keep_receipt.end_sha = Some(start_sha);
        store.write_receipt(&keep_receipt).unwrap();

        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::default(),
        };

        let reconciled = reconcile_running_receipts_with_inline(&ctx, true).unwrap();
        assert_eq!(reconciled, 1);

        let updated_orphan = store.read_receipt(orphan_id).unwrap();
        assert!(updated_orphan.paused_stash_sha.is_some());
        assert!(updated_orphan.end_sha.is_some());

        let updated_keep = store.read_receipt(keep_id).unwrap();
        assert_eq!(updated_keep.paused_stash_sha, None);

        let worktrees = list_worktrees(&git).unwrap();
        let syrah = worktrees.iter().find(|w| w.short_name == "syrah").unwrap();
        assert!(syrah.locked.is_none());
        assert!(!is_worktree_dirty(&git, &syrah_dir).unwrap());

        let merlot = worktrees.iter().find(|w| w.short_name == "merlot").unwrap();
        assert_eq!(
            merlot.locked.as_deref(),
            Some("saisonnier:keep:20261202-010001-keep (feat/cancelled-keep)")
        );
        assert!(is_worktree_dirty(&git, &merlot_dir).unwrap());
    }

    #[test]
    fn test_is_same_session_continuation_and_resolve_same_session_parent() {
        let parent = RunReceipt::sample_for_test(
            "20261204-0001-parent",
            "syrah",
            "feat/same-branch",
            RunStatus::Completed,
        );
        let other = RunReceipt::sample_for_test(
            "20261204-0002-other",
            "merlot",
            "feat/other-branch",
            RunStatus::Completed,
        );
        let receipts = vec![parent.clone(), other];

        let mut same_implicit = QueuedTask::sample_for_test("20261204-0003-t1", "Follow up");
        same_implicit.continue_from = Some(parent.run_id.clone());
        assert!(is_same_session_continuation(&same_implicit, &parent));
        assert_eq!(
            resolve_same_session_parent(&same_implicit, &receipts),
            Some(&parent)
        );

        let mut same_explicit = same_implicit.clone();
        same_explicit.branch = Some("  feat/same-branch  ".to_string());
        assert!(is_same_session_continuation(&same_explicit, &parent));
        assert_eq!(
            resolve_same_session_parent(&same_explicit, &receipts),
            Some(&parent)
        );

        let mut same_paused = QueuedTask::sample_for_test("20261204-0004-t2", "Resume paused");
        same_paused.paused_from_run = Some(parent.run_id.clone());
        same_paused.branch = Some(String::new());
        assert!(is_same_session_continuation(&same_paused, &parent));

        let mut cross_branch = same_implicit.clone();
        cross_branch.branch = Some("feat/forked-branch".to_string());
        assert!(!is_same_session_continuation(&cross_branch, &parent));
        assert_eq!(resolve_same_session_parent(&cross_branch, &receipts), None);

        let unrelated = QueuedTask::sample_for_test("20261204-0005-t3", "New task");
        assert!(!is_same_session_continuation(&unrelated, &parent));
        assert_eq!(resolve_same_session_parent(&unrelated, &receipts), None);
    }
}
