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
pub use git_core::worktree::extract_saisonnier_run_id;
use git_core::{
    worktree::{
        is_worktree_dirty, list_agent_markers, list_worktrees, release_worktree_to_pool,
        set_agent_marker, worktree_head_sha,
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
    let mut crashed_for_hooks: Vec<(RunReceipt, PathBuf)> = Vec::new();
    let mut completed_for_hooks: Vec<(RunReceipt, PathBuf)> = Vec::new();

    for mut receipt in all_receipts.clone() {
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

        let pr_urls_updated =
            crate::agent::sync_receipt_pr_urls(&ctx.config, &ctx.git, &mut receipt);
        let metadata_updated = session_id_updated || pr_urls_updated;

        if receipt.status != RunStatus::Running {
            let mut orphaned_released = false;
            if matches!(receipt.status, RunStatus::Completed | RunStatus::NoChanges)
                && !is_receipt_process_alive(&receipt)
                && reconcile_orphaned_finished_worktree(ctx, &worktrees, &receipt)
            {
                worktrees = list_worktrees(&ctx.git).unwrap_or_default();
                orphaned_released = true;
            }

            let prev_status = receipt.status;
            let branch_updated =
                reconcile_released_receipt_branch(ctx, &worktrees, &all_receipts, &mut receipt)?;
            if metadata_updated && !branch_updated {
                ctx.store.write_receipt(&receipt)?;
            }
            if branch_updated || metadata_updated || orphaned_released {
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
            if crate::agent::sync_receipt_pr_urls(&ctx.config, &ctx.git, &mut receipt) {
                let _ = ctx.store.write_receipt(&receipt);
            }
        }
    }

    Ok(reconciled)
}

pub fn is_receipt_process_alive(receipt: &crate::store::RunReceipt) -> bool {
    if !receipt.tmux_session.is_empty() {
        tmux::is_session_alive(&receipt.tmux_session)
    } else if let Some(pid) = receipt.pid {
        cli_core::is_pid_alive(pid)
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

    release_worktree_to_pool(&ctx.git, &wt.path, &wt.short_name, false)?;
    Ok(Some(wt.short_name.clone()))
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

fn find_queued_tasks_by_target(all_tasks: &[QueuedTask], target: &str) -> Result<Vec<QueuedTask>> {
    if let Some(exact) = all_tasks.iter().find(|t| t.task_id == target) {
        return Ok(vec![exact.clone()]);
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
        [only] => Ok(vec![(*only).clone()]),
        [] => bail!("No queued task found matching '{}'", target),
        _ => bail!("Task ID prefix '{}' is ambiguous", target),
    }
}

fn push_unique_task(tasks: &mut Vec<QueuedTask>, task: QueuedTask) {
    if !tasks
        .iter()
        .any(|existing| existing.task_id == task.task_id)
    {
        tasks.push(task);
    }
}

fn push_unique_run(runs: &mut Vec<RunReceipt>, receipt: RunReceipt) {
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
                if let Some(task) = store.find_task(target)? {
                    if scope.accepts_task(&task) && matches_filters(&task.labels) {
                        push_unique_task(&mut tasks, task);
                    }
                    continue;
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
                        if matches_filters(&receipt.labels) {
                            push_unique_run(&mut runs, receipt);
                        }
                    }
                    Ok(Some(receipt)) => {
                        if !branch_tasks.is_empty() {
                            push_branch_tasks();
                        } else {
                            bail!(
                                "Run '{}' is not running (status: {})",
                                receipt.run_id,
                                receipt.status.as_str()
                            );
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
    receipt: &crate::store::RunReceipt,
) {
    if let Some(wt) = find_worktree_owned_by_run(worktrees, receipt) {
        let clean = !is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(true);
        let head_unchanged = worktree_head_sha(&ctx.git, &wt.path).ok().as_deref()
            == Some(receipt.start_sha.as_str());

        if clean
            && head_unchanged
            && release_worktree_to_pool(&ctx.git, &wt.path, &wt.short_name, false).is_ok()
        {
            return;
        }
        let _ = set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL);
    }
}

pub(crate) fn reconcile_orphaned_finished_worktree(
    ctx: &ExecutionContext,
    worktrees: &[git_core::WorktreeInfo],
    receipt: &crate::store::RunReceipt,
) -> bool {
    let Some(wt) = find_worktree_owned_by_run(worktrees, receipt) else {
        return false;
    };

    let clean = !is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(true);
    let head_matches = match receipt.end_sha.as_deref() {
        Some(expected_end) => {
            worktree_head_sha(&ctx.git, &wt.path).ok().as_deref() == Some(expected_end)
        }
        None => false,
    };
    let branch_matches = wt.branch_name() == Some(receipt.branch.as_str())
        || matches!(wt.head, git_core::WorktreeHead::Detached);

    if clean
        && head_matches
        && branch_matches
        && release_worktree_to_pool(&ctx.git, &wt.path, &wt.short_name, false).is_ok()
    {
        return true;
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
    if receipt.status != RunStatus::Dirty {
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

    if let Some(ref current_end) = receipt.end_sha {
        if current_end != &branch_sha && ctx.git.is_ancestor(&branch_sha, current_end) {
            return Ok(false);
        }
    }

    let mut changed = false;
    if branch_sha != receipt.start_sha {
        if receipt.end_sha.as_deref() != Some(branch_sha.as_str()) {
            receipt.end_sha = Some(branch_sha);
        }
        receipt.status = RunStatus::Completed;
        changed = true;
    } else if receipt.end_sha.as_deref() != Some(branch_sha.as_str()) {
        receipt.end_sha = Some(branch_sha);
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
            pr_urls: Vec::new(),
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
            schema_version: SCHEMA_VERSION,
            task_id: "20261128-0001-t1".to_string(),
            created_at: "2026-11-28T00:01:00Z".to_string(),
            title: None,
            prompt: "Task 1".to_string(),
            branch: Some("feat/q-auth".to_string()),
            base: None,
            profile: None,
            model: None,
            continue_from: None,
            labels: make_labels(&[("feature", "auth"), ("env", "staging")]),
            hold: true,
            interactive: false,
        };
        let t2 = QueuedTask {
            schema_version: SCHEMA_VERSION,
            task_id: "20261128-0002-t2".to_string(),
            created_at: "2026-11-28T00:02:00Z".to_string(),
            title: None,
            prompt: "Task 2".to_string(),
            branch: Some("feat/q-billing".to_string()),
            base: None,
            profile: None,
            model: None,
            continue_from: None,
            labels: make_labels(&[("feature", "billing"), ("env", "prod")]),
            hold: false,
            interactive: false,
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
}
