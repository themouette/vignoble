use crate::{
    commands::{
        exec, find_worktree_owned_by_run, is_receipt_process_alive,
        reconcile_running_receipts_with_inline, resume, ExecutionContext,
    },
    parcelle,
    store::{
        generate_sortable_id, generate_uuid_v4, normalize_title, now_iso8601_utc, QueuedTask,
        RunReceipt, RunStatus, RunTurn, TurnKind, TurnLocation, SCHEMA_VERSION,
    },
    template::{current_user, render_branch_template},
    tmux,
};
use anyhow::{bail, Context, Result};
use clap::Args;
use cli_core::ui::AGENT_WARNING_SYMBOL;
use git_core::{
    worktree::{
        apply_paused_worktree_snapshot, checkout_branch_in_worktree, clear_agent_marker,
        delete_paused_worktree_ref, detach_worktree_head, get_agent_marker,
        is_main_worktree_pooled, is_worktree_dirty, list_worktrees, lock_worktree,
        release_worktree_to_pool, set_agent_marker, unlock_worktree, worktree_head_sha,
    },
    WorktreeHead, WorktreeInfo,
};
use std::collections::{HashSet, VecDeque};
use std::env;

#[derive(Args, Debug, Clone, Default)]
pub struct TickArgs {
    /// Override model for tasks claimed during this tick
    #[arg(short = 'm', long = "model")]
    pub model: Option<String>,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,

    /// Execute claimed tasks inline instead of spawning detached tmux sessions
    #[arg(long = "inline")]
    pub inline: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TickOutcome {
    pub started_runs: Vec<String>,
    pub skipped_tasks: Vec<(String, String)>,
}

fn record_skipped_collision(
    outcome: &mut TickOutcome,
    notified_skips: &mut HashSet<String>,
    task_id: &str,
    reason: String,
) {
    if notified_skips.insert(task_id.to_string()) {
        eprintln!("Note: task '{}' skipped: {}.", task_id, reason);
        outcome.skipped_tasks.push((task_id.to_string(), reason));
    }
}

pub fn execute(ctx: &ExecutionContext, args: &TickArgs) -> Result<()> {
    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["tick".to_string()];
        if let Some(ref model) = args.model {
            forwarded.push("--model".to_string());
            forwarded.push(model.clone());
        }
        if args.inline {
            forwarded.push("--inline".to_string());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    execute_with_outcome(ctx, args).map(|_| ())
}

pub fn execute_with_outcome(ctx: &ExecutionContext, args: &TickArgs) -> Result<TickOutcome> {
    let inline = ExecutionContext::should_run_inline(args.inline);
    let mut outcome = TickOutcome::default();
    let mut notified_skips: HashSet<String> = HashSet::new();

    loop {
        let claimed_runs = {
            let _lock = ctx.store.acquire_tick_lock()?;
            reconcile_running_receipts_with_inline(ctx, inline)?;

            let tasks: Vec<QueuedTask> = ctx
                .store
                .list_tasks()?
                .into_iter()
                .filter(|t| !t.hold)
                .collect();
            if tasks.is_empty() {
                break;
            }

            let mut all_worktrees = list_worktrees(&ctx.git)?;
            let mut free_ceps = find_free_ceps(ctx)?;
            let mut claimed_in_place: HashSet<String> = HashSet::new();
            let mut reserved_affinity_branches: HashSet<String> = HashSet::new();
            let mut active_branches: HashSet<String> = HashSet::new();

            let parent_receipts: Vec<Option<RunReceipt>> = tasks
                .iter()
                .map(|task| {
                    task.continue_from
                        .as_deref()
                        .or(task.paused_from_run.as_deref())
                        .and_then(|id| ctx.store.read_receipt(id).ok())
                })
                .collect();

            let known_branches: Vec<Option<String>> = tasks
                .iter()
                .zip(parent_receipts.iter())
                .map(|(task, parent)| resolve_known_task_branch(ctx, task, parent.as_ref()))
                .collect();

            let mut affinity_ceps: Vec<Option<(WorktreeInfo, bool)>> = vec![None; tasks.len()];

            for idx in 0..tasks.len() {
                if tasks[idx].continue_from.is_none() && tasks[idx].paused_from_run.is_none() {
                    continue;
                }
                let Some(ref parent) = parent_receipts[idx] else {
                    continue;
                };
                let branch = known_branches[idx].as_deref();

                if parent.status != RunStatus::Running && !is_receipt_process_alive(parent) {
                    if let Some(wt) = find_worktree_owned_by_run(&all_worktrees, parent)
                        .filter(|wt| !claimed_in_place.contains(&wt.short_name))
                    {
                        if !has_blocking_branch_collision(
                            &ctx.git,
                            &all_worktrees,
                            branch,
                            wt,
                            &reserved_affinity_branches,
                        ) {
                            claimed_in_place.insert(wt.short_name.clone());
                            if let Some(b) = branch {
                                reserved_affinity_branches.insert(b.to_string());
                            }
                            affinity_ceps[idx] = Some((wt.clone(), false));
                            continue;
                        }
                    }
                }

                if let Some(pos) = free_ceps.iter().position(|wt| {
                    wt.short_name == parent.cep || (wt.is_main && parent.cep == "main")
                }) {
                    if !has_blocking_branch_collision(
                        &ctx.git,
                        &all_worktrees,
                        branch,
                        &free_ceps[pos],
                        &reserved_affinity_branches,
                    ) {
                        let wt = free_ceps.remove(pos);
                        if let Some(b) = branch {
                            reserved_affinity_branches.insert(b.to_string());
                        }
                        affinity_ceps[idx] = Some((wt, true));
                    }
                }
            }

            let mut started = Vec::new();
            let mut indices_to_visit: VecDeque<usize> = (0..tasks.len()).collect();
            let mut skipped_for_no_free_cep: Vec<usize> = Vec::new();

            while let Some(idx) = indices_to_visit.pop_front() {
                let task = &tasks[idx];
                let branch = known_branches[idx].as_deref();

                let (cep, from_free_pool) = if let Some((wt, from_pool)) = affinity_ceps[idx].take()
                {
                    if has_blocking_branch_collision(
                        &ctx.git,
                        &all_worktrees,
                        branch,
                        &wt,
                        &active_branches,
                    ) {
                        if let Some(reason) = describe_blocking_branch_collision(
                            &ctx.git,
                            &all_worktrees,
                            branch,
                            Some(&wt),
                        ) {
                            record_skipped_collision(
                                &mut outcome,
                                &mut notified_skips,
                                &task.task_id,
                                reason,
                            );
                        }
                        if from_pool {
                            return_cep_to_free_pool(&ctx.git, &mut free_ceps, wt);
                            for skipped in skipped_for_no_free_cep.drain(..).rev() {
                                indices_to_visit.push_front(skipped);
                            }
                        }
                        continue;
                    }
                    (wt, from_pool)
                } else {
                    if free_ceps.is_empty() {
                        skipped_for_no_free_cep.push(idx);
                        continue;
                    }
                    let mut remaining_affinity_branches: HashSet<String> = active_branches.clone();
                    for other_idx in &indices_to_visit {
                        if affinity_ceps[*other_idx].is_some() {
                            if let Some(ref b) = known_branches[*other_idx] {
                                remaining_affinity_branches.insert(b.clone());
                            }
                        }
                    }
                    let preferred_pos = branch
                        .and_then(|b| {
                            free_ceps.iter().position(|wt| {
                                wt.branch_name() == Some(b)
                                    && !has_blocking_branch_collision(
                                        &ctx.git,
                                        &all_worktrees,
                                        branch,
                                        wt,
                                        &remaining_affinity_branches,
                                    )
                            })
                        })
                        .or_else(|| {
                            free_ceps.iter().position(|wt| {
                                !has_blocking_branch_collision(
                                    &ctx.git,
                                    &all_worktrees,
                                    branch,
                                    wt,
                                    &remaining_affinity_branches,
                                )
                            })
                        });
                    let Some(pos) = preferred_pos else {
                        if let Some(reason) = describe_blocking_branch_collision(
                            &ctx.git,
                            &all_worktrees,
                            branch,
                            None,
                        ) {
                            record_skipped_collision(
                                &mut outcome,
                                &mut notified_skips,
                                &task.task_id,
                                reason,
                            );
                        }
                        continue;
                    };
                    (free_ceps.remove(pos), true)
                };

                let claimed =
                    match claim_and_prepare_task(ctx, task, &cep, inline, args.model.as_deref()) {
                        Ok(claimed) => claimed,
                        Err(err) => {
                            hold_task_with_error(ctx, task, &err);
                            all_worktrees = list_worktrees(&ctx.git)?;
                            if from_free_pool {
                                return_cep_to_free_pool(&ctx.git, &mut free_ceps, cep);
                                for skipped in skipped_for_no_free_cep.drain(..).rev() {
                                    indices_to_visit.push_front(skipped);
                                }
                            }
                            continue;
                        }
                    };

                if !inline {
                    let exe_path = env::current_exe()?;
                    let spawn_res = if claimed.receipt.interactive {
                        tmux::spawn_detached_interactive_exec(
                            &claimed.receipt.tmux_session,
                            &cep.path,
                            &exe_path,
                            &claimed.receipt.run_id,
                            None,
                        )
                    } else {
                        tmux::spawn_detached_exec(
                            &claimed.receipt.tmux_session,
                            &cep.path,
                            &exe_path,
                            &claimed.receipt.run_id,
                        )
                    };
                    if let Err(err) = spawn_res {
                        rollback_claimed_worktree(
                            ctx,
                            &cep,
                            &claimed.receipt.run_id,
                            &claimed.turn_id,
                            claimed.prev_parent_receipt.as_ref(),
                            claimed.prior_lock.as_deref(),
                            claimed.applied_stash,
                        );
                        hold_task_with_error(ctx, task, &err);
                        all_worktrees = list_worktrees(&ctx.git)?;
                        if from_free_pool {
                            return_cep_to_free_pool(&ctx.git, &mut free_ceps, cep);
                            for skipped in skipped_for_no_free_cep.drain(..).rev() {
                                indices_to_visit.push_front(skipped);
                            }
                        }
                        continue;
                    }
                }

                if let Err(err) = commit_claimed_task(ctx, &claimed) {
                    rollback_claimed_worktree(
                        ctx,
                        &cep,
                        &claimed.receipt.run_id,
                        &claimed.turn_id,
                        claimed.prev_parent_receipt.as_ref(),
                        claimed.prior_lock.as_deref(),
                        claimed.applied_stash,
                    );
                    hold_task_with_error(ctx, task, &err);
                    all_worktrees = list_worktrees(&ctx.git)?;
                    if from_free_pool {
                        return_cep_to_free_pool(&ctx.git, &mut free_ceps, cep);
                        for skipped in skipped_for_no_free_cep.drain(..).rev() {
                            indices_to_visit.push_front(skipped);
                        }
                    }
                    continue;
                }

                outcome.skipped_tasks.retain(|(id, _)| id != &task.task_id);
                outcome.started_runs.push(claimed.receipt.run_id.clone());
                active_branches.insert(claimed.receipt.branch.clone());
                all_worktrees = list_worktrees(&ctx.git)?;
                sync_free_ceps_with_worktrees(&mut free_ceps, &all_worktrees);
                started.push(claimed.receipt.run_id);
                if inline {
                    break;
                }
            }

            if started.is_empty() {
                for skipped_idx in skipped_for_no_free_cep {
                    let task = &tasks[skipped_idx];
                    let branch = known_branches[skipped_idx].as_deref();
                    if let Some(reason) =
                        describe_blocking_branch_collision(&ctx.git, &all_worktrees, branch, None)
                    {
                        record_skipped_collision(
                            &mut outcome,
                            &mut notified_skips,
                            &task.task_id,
                            reason,
                        );
                    }
                }
            }

            started
        };

        if claimed_runs.is_empty() {
            break;
        }

        if inline {
            let mut stopped = false;
            for run_id in claimed_runs {
                exec::execute_run(ctx, &run_id, true)?;
                if let Ok(r) = ctx.store.read_receipt(&run_id) {
                    if matches!(r.status, RunStatus::Paused | RunStatus::Cancelled) {
                        stopped = true;
                        break;
                    }
                }
            }
            if stopped {
                break;
            }
        } else {
            break;
        }
    }

    Ok(outcome)
}

pub fn resolve_known_task_branch(
    ctx: &ExecutionContext,
    task: &QueuedTask,
    parent_receipt: Option<&RunReceipt>,
) -> Option<String> {
    task.branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .or_else(|| {
            parent_receipt
                .map(|p| p.branch.trim().to_string())
                .filter(|b| !b.is_empty())
        })
        .or_else(|| {
            if !ctx.config.branch_template.contains("{run_id}") {
                let slug_source = task
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .unwrap_or(&task.prompt);
                let rendered = render_branch_template(
                    &ctx.config.branch_template,
                    "",
                    slug_source,
                    &current_user(),
                );
                Some(avoid_git_ref_prefix_collision(&ctx.git, &rendered))
            } else {
                None
            }
        })
}

pub(crate) fn find_free_ceps(ctx: &ExecutionContext) -> Result<Vec<WorktreeInfo>> {
    let worktrees = list_worktrees(&ctx.git)?;
    let mut detached = Vec::new();
    let mut other = Vec::new();
    let mut main_candidate = None;
    let main_pooled = is_main_worktree_pooled(&ctx.git);
    for wt in worktrees {
        if wt.locked.is_some() {
            continue;
        }
        if wt.is_main {
            if main_pooled {
                main_candidate = Some(wt);
            }
            continue;
        }
        if is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(true) {
            continue;
        }
        if matches!(wt.head, WorktreeHead::Detached) {
            detached.push(wt);
        } else {
            other.push(wt);
        }
    }
    detached.extend(other);
    if let Some(main_wt) = main_candidate {
        let is_clean = !is_worktree_dirty(&ctx.git, &main_wt.path).unwrap_or(true);
        let has_no_marker = get_agent_marker(&ctx.git, &main_wt.short_name).is_none();
        if is_clean && has_no_marker {
            detached.push(main_wt);
        }
    }
    Ok(detached)
}

pub(crate) fn has_blocking_branch_collision(
    git: &git_core::GitRunner,
    worktrees: &[WorktreeInfo],
    branch: Option<&str>,
    candidate_cep: &WorktreeInfo,
    reserved: &HashSet<String>,
) -> bool {
    let Some(b) = branch else {
        return false;
    };
    if reserved.contains(b) {
        return true;
    }
    describe_blocking_branch_collision(git, worktrees, Some(b), Some(candidate_cep)).is_some()
}

pub fn describe_blocking_branch_collision(
    git: &git_core::GitRunner,
    worktrees: &[WorktreeInfo],
    branch: Option<&str>,
    candidate_cep: Option<&WorktreeInfo>,
) -> Option<String> {
    let b = branch?.trim();
    if b.is_empty() {
        return None;
    }
    for wt in worktrees {
        if let Some(candidate) = candidate_cep {
            if wt.path == candidate.path || wt.short_name == candidate.short_name {
                continue;
            }
        }
        if wt.branch_name() != Some(b) {
            continue;
        }
        if wt.is_main {
            let main_pooled = is_main_worktree_pooled(git);
            if candidate_cep.is_none()
                && main_pooled
                && wt.locked.is_none()
                && !is_worktree_dirty(git, &wt.path).unwrap_or(true)
                && get_agent_marker(git, &wt.short_name).is_none()
            {
                continue;
            }
            let reason = if main_pooled && wt.locked.is_some() {
                "locked"
            } else if main_pooled && is_worktree_dirty(git, &wt.path).unwrap_or(true) {
                "uncommitted changes"
            } else {
                "main worktree"
            };
            return Some(format!(
                "branch '{}' is checked out in worktree '{}' ({})",
                b, wt.short_name, reason
            ));
        }
        if wt.locked.is_some() {
            return Some(format!(
                "branch '{}' is checked out in worktree '{}' (locked)",
                b, wt.short_name
            ));
        }
        if is_worktree_dirty(git, &wt.path).unwrap_or(true) {
            return Some(format!(
                "branch '{}' is checked out in worktree '{}' (uncommitted changes)",
                b, wt.short_name
            ));
        }
    }
    None
}

pub fn describe_task_branch_collision(
    ctx: &ExecutionContext,
    task: &QueuedTask,
    worktrees: &[WorktreeInfo],
) -> Option<String> {
    if task.hold
        || task
            .last_error
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    {
        return None;
    }
    let parent = task
        .continue_from
        .as_deref()
        .or(task.paused_from_run.as_deref())
        .and_then(|id| ctx.store.read_receipt(id).ok());
    let branch = resolve_known_task_branch(ctx, task, parent.as_ref())?;
    let in_place_wt = parent
        .as_ref()
        .filter(|p| p.status != RunStatus::Running && !is_receipt_process_alive(p))
        .and_then(|p| find_worktree_owned_by_run(worktrees, p));
    describe_blocking_branch_collision(&ctx.git, worktrees, Some(&branch), in_place_wt)
}

fn hold_task_with_error(ctx: &ExecutionContext, task: &QueuedTask, err: &anyhow::Error) {
    let mut held_task = task.clone();
    held_task.hold = true;
    held_task.last_error = Some(err.to_string());
    if let Err(write_err) = ctx.store.write_task(&held_task) {
        eprintln!(
            "Warning: failed to persist error hold state for task '{}': {}",
            task.task_id, write_err
        );
    }
    eprintln!(
        "Warning: task '{}' placed on hold due to error: {}",
        task.task_id, err
    );
}

fn return_cep_to_free_pool(
    git: &git_core::GitRunner,
    free_ceps: &mut Vec<WorktreeInfo>,
    mut cep: WorktreeInfo,
) {
    if cep.locked.is_none() && !is_worktree_dirty(git, &cep.path).unwrap_or(true) {
        if let Ok(worktrees) = list_worktrees(git) {
            if let Some(updated) = worktrees.into_iter().find(|wt| wt.path == cep.path) {
                if updated.locked.is_none() {
                    free_ceps.insert(0, updated);
                    return;
                }
            }
        }
        cep.head = WorktreeHead::Detached;
        free_ceps.insert(0, cep);
    }
}

fn sync_free_ceps_with_worktrees(free_ceps: &mut [WorktreeInfo], worktrees: &[WorktreeInfo]) {
    for cep in free_ceps.iter_mut() {
        if let Some(updated) = worktrees.iter().find(|wt| wt.path == cep.path) {
            *cep = updated.clone();
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ClaimedTask {
    pub receipt: RunReceipt,
    pub turn_id: String,
    pub prev_parent_receipt: Option<RunReceipt>,
    pub task_id: String,
    pub parent_id: Option<String>,
    pub applied_stash: bool,
    pub clear_parent_stash: bool,
    pub prior_lock: Option<String>,
}

pub(crate) fn commit_claimed_task(ctx: &ExecutionContext, claimed: &ClaimedTask) -> Result<()> {
    if claimed.clear_parent_stash {
        if let Some(ref parent_id) = claimed.parent_id {
            delete_paused_worktree_ref(&ctx.git, parent_id);
            if let Ok(mut parent) = ctx.store.read_receipt(parent_id) {
                if parent.paused_stash_sha.take().is_some() {
                    let _ = ctx.store.write_receipt(&parent);
                }
            }
        }
    }
    ctx.store.remove_task(&claimed.task_id)?;
    Ok(())
}

fn cleanup_uncommitted_turn_artifacts(
    store: &crate::store::VignobleStore,
    run_id: &str,
    turn_id: &str,
    prev_parent_receipt: Option<&RunReceipt>,
) {
    if let Some(prev) = prev_parent_receipt {
        let _ = store.write_receipt(prev);
        for path in [store.prompt_path(turn_id), store.log_path(turn_id)] {
            if path != prev.prompt_file && path != prev.log_path && path.is_file() {
                let _ = std::fs::remove_file(path);
            }
        }
    } else {
        let _ = store.remove_receipt(run_id);
    }
}

pub(crate) fn rollback_claimed_worktree(
    ctx: &ExecutionContext,
    cep: &WorktreeInfo,
    run_id: &str,
    turn_id: &str,
    prev_parent_receipt: Option<&RunReceipt>,
    prior_lock: Option<&str>,
    applied_stash: bool,
) {
    cleanup_uncommitted_turn_artifacts(&ctx.store, run_id, turn_id, prev_parent_receipt);
    let wt_str = cep.path.to_string_lossy();
    if let Some(prev_lock) = prior_lock {
        if applied_stash {
            let _ = ctx
                .git
                .git(&["-C", wt_str.as_ref(), "reset", "--hard", "-q"]);
            let _ = ctx.git.git(&["-C", wt_str.as_ref(), "clean", "-fd", "-q"]);
        }
        if let Some(prev_branch) = cep.branch_name() {
            let _ = checkout_branch_in_worktree(&ctx.git, &cep.path, prev_branch, false, None);
        }
        let _ = unlock_worktree(&ctx.git, &cep.path);
        let _ = lock_worktree(&ctx.git, &cep.path, Some(prev_lock));
        if is_worktree_dirty(&ctx.git, &cep.path).unwrap_or(false) {
            let _ = set_agent_marker(&ctx.git, &cep.short_name, AGENT_WARNING_SYMBOL);
        }
    } else {
        if applied_stash || is_worktree_dirty(&ctx.git, &cep.path).unwrap_or(false) {
            let _ = ctx
                .git
                .git(&["-C", wt_str.as_ref(), "reset", "--hard", "-q"]);
            let _ = ctx.git.git(&["-C", wt_str.as_ref(), "clean", "-fd", "-q"]);
        }
        let _ = release_worktree_to_pool(&ctx.git, &cep.path, &cep.short_name, false);
        let _ = clear_agent_marker(&ctx.git, &cep.short_name);
    }
}

pub(crate) fn claim_and_prepare_task(
    ctx: &ExecutionContext,
    task: &QueuedTask,
    cep: &WorktreeInfo,
    inline: bool,
    cli_model: Option<&str>,
) -> Result<ClaimedTask> {
    let profile_name = match task
        .profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(explicit) => explicit.to_string(),
        None => ctx.config.default_profile_or_err()?.to_string(),
    };

    let Some(profile) = ctx.config.profiles.get(&profile_name) else {
        bail!(
            "Unknown profile '{}'. Configure [saisonnier.profiles.{}] in .vignoble.toml.",
            profile_name,
            profile_name
        );
    };
    if task.interactive {
        if profile.interactive.is_none() && profile.resume.is_none() && profile.run.is_none() {
            bail!(
                "Profile '{}' does not define an 'interactive', 'resume', or 'run' command.",
                profile_name
            );
        }
    } else if profile.run.is_none() {
        bail!(
            "Profile '{}' does not define a 'run' command.",
            profile_name
        );
    }

    let parent_receipt = task
        .continue_from
        .as_deref()
        .or(task.paused_from_run.as_deref())
        .and_then(|parent_id| ctx.store.read_receipt(parent_id).ok());
    let task_model = match parent_receipt.as_ref() {
        Some(parent) if task.model.is_none() || task.model == parent.model => {
            crate::agent::resolve_effective_receipt_model(&ctx.config, parent)
                .or_else(|| task.model.clone())
        }
        _ => task.model.clone(),
    };
    let model = ctx
        .config
        .resolve_model(&profile_name, task_model.as_deref(), cli_model);
    let same_session_parent = parent_receipt
        .as_ref()
        .filter(|parent| crate::commands::is_same_session_continuation(task, parent))
        .cloned();
    let (run_id, turn_id, prev_parent_receipt) = match same_session_parent {
        Some(ref parent) => (
            parent.run_id.clone(),
            generate_sortable_id(),
            Some(parent.clone()),
        ),
        None => {
            let id = generate_sortable_id();
            (id.clone(), id, None)
        }
    };
    let session_id = match parent_receipt.as_ref() {
        Some(parent) if !parent.session_id.trim().is_empty() => parent.session_id.clone(),
        _ => generate_uuid_v4(),
    };
    let base = ctx.config.resolve_base_ref(&ctx.git, task.base.as_deref());
    let branch = match task
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .or_else(|| {
            parent_receipt
                .as_ref()
                .map(|p| p.branch.trim())
                .filter(|b| !b.is_empty())
        }) {
        Some(explicit) => explicit.to_string(),
        None => {
            let slug_source = task
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or(&task.prompt);
            let rendered = render_branch_template(
                &ctx.config.branch_template,
                &run_id,
                slug_source,
                &current_user(),
            );
            avoid_git_ref_prefix_collision(&ctx.git, &rendered)
        }
    };

    let prior_lock = cep.locked.clone();
    let already_on_branch = prior_lock.is_some() && cep.branch_name() == Some(branch.as_str());
    let branch_exists = ctx.git.branch_exists(&branch, None);
    let start_point = match parent_receipt.as_ref() {
        Some(parent) if task.base.is_none() || task.base == parent.base => {
            Some(resume::resolve_resume_commit_ref(&ctx.git, parent))
        }
        _ => base.clone(),
    };

    if !already_on_branch && !branch_exists {
        if let Some(ref start_ref) = start_point {
            let commit_spec = format!("{start_ref}^{{commit}}");
            if ctx
                .git
                .git(&["rev-parse", "--verify", "--quiet", &commit_spec])
                .is_err()
            {
                bail!(
                    "Base ref '{}' does not resolve to a valid commit.",
                    start_ref
                );
            }
        }
    }

    let prompt_file = ctx.store.write_prompt(&turn_id, &task.prompt)?;
    let log_path = ctx.store.log_path(&turn_id);
    let session_path = ctx.store.session_path(&run_id);
    if let Some(ref parent) = parent_receipt {
        if let Err(err) = crate::agent::copy_or_migrate_session_for_continuation(
            &ctx.config,
            parent,
            &session_path,
            &cep.path,
        )
        .with_context(|| {
            format!(
                "Failed to copy or migrate parent session for '{}' to {}",
                parent.run_id,
                session_path.display()
            )
        }) {
            cleanup_uncommitted_turn_artifacts(
                &ctx.store,
                &run_id,
                &turn_id,
                prev_parent_receipt.as_ref(),
            );
            return Err(err);
        }
    }

    let lock_reason = format!("saisonnier:{} ({})", run_id, branch);
    if prior_lock.is_some() {
        if let Err(err) = unlock_worktree(&ctx.git, &cep.path) {
            cleanup_uncommitted_turn_artifacts(
                &ctx.store,
                &run_id,
                &turn_id,
                prev_parent_receipt.as_ref(),
            );
            return Err(err.into());
        }
    }
    if let Err(err) = lock_worktree(&ctx.git, &cep.path, Some(&lock_reason)) {
        if let Some(ref prev) = prior_lock {
            let _ = lock_worktree(&ctx.git, &cep.path, Some(prev));
        }
        cleanup_uncommitted_turn_artifacts(
            &ctx.store,
            &run_id,
            &turn_id,
            prev_parent_receipt.as_ref(),
        );
        return Err(err.into());
    }

    let mut applied_stash = false;
    let mut clear_parent_stash = false;
    let stash_parent_id = task
        .paused_from_run
        .as_deref()
        .or(task.continue_from.as_deref())
        .or_else(|| parent_receipt.as_ref().map(|p| p.run_id.as_str()))
        .map(str::to_string);

    let prep_result: Result<RunReceipt> = (|| {
        if !already_on_branch {
            if branch_exists {
                if let Ok(worktrees) = list_worktrees(&ctx.git) {
                    for holder in worktrees {
                        if holder.path != cep.path
                            && holder.short_name != cep.short_name
                            && holder.branch_name() == Some(branch.as_str())
                            && !holder.is_main
                            && holder.locked.is_none()
                            && !is_worktree_dirty(&ctx.git, &holder.path).unwrap_or(true)
                        {
                            detach_worktree_head(&ctx.git, &holder.path)?;
                        }
                    }
                }
            }
            checkout_branch_in_worktree(
                &ctx.git,
                &cep.path,
                &branch,
                !branch_exists,
                start_point.as_deref(),
            )?;
        }

        let turn_start_sha = worktree_head_sha(&ctx.git, &cep.path)?;

        if task.paused_stash_sha.is_some()
            || task.paused_from_run.is_some()
            || parent_receipt
                .as_ref()
                .is_some_and(|p| p.paused_stash_sha.is_some())
        {
            if let Some(ref parent_id) = stash_parent_id {
                let stash_sha = task.paused_stash_sha.as_deref().or_else(|| {
                    parent_receipt
                        .as_ref()
                        .and_then(|p| p.paused_stash_sha.as_deref())
                });
                match apply_paused_worktree_snapshot(&ctx.git, &cep.path, parent_id, stash_sha) {
                    Ok(applied) => {
                        applied_stash = applied;
                        clear_parent_stash = true;
                    }
                    Err(err) => {
                        eprintln!(
                            "Warning: failed to restore paused worktree snapshot for '{}': {}",
                            parent_id, err
                        );
                    }
                }
            }
        }
        let tmux_session = if inline {
            String::new()
        } else {
            tmux::run_session_name(&run_id)
        };
        let pid = if inline {
            Some(std::process::id())
        } else {
            None
        };
        let started_at = now_iso8601_utc();
        let turn_location = TurnLocation::from_context(ctx);

        let receipt = if let Some(mut parent) = same_session_parent {
            let prev_kind = parent
                .turns
                .last()
                .map(|t| t.kind)
                .unwrap_or(if parent.interactive {
                    TurnKind::Interactive
                } else {
                    TurnKind::Run
                });
            let turn_kind = if task.paused_from_run.is_some() {
                prev_kind
            } else if task.interactive {
                TurnKind::Interactive
            } else {
                TurnKind::Send
            };
            parent.ensure_initial_turn_recorded();
            parent.turns.push(RunTurn {
                turn_id: turn_id.clone(),
                task_id: task.task_id.clone(),
                kind: turn_kind,
                cep: cep.short_name.clone(),
                parcelle: turn_location.parcelle,
                host_key: turn_location.host_key,
                repo_key: turn_location.repo_key,
                model: model.clone(),
                prompt_file: prompt_file.clone(),
                log_path: log_path.clone(),
                start_sha: turn_start_sha,
                end_sha: None,
                started_at,
                finished_at: None,
                exit_code: None,
                status: RunStatus::Running,
                summary: None,
            });
            parent.task_id = task.task_id.clone();
            if let Some(title) = normalize_title(task.title.as_deref()) {
                parent.title = Some(title);
            }
            parent.cep = cep.short_name.clone();
            parent.branch = branch;
            if base.is_some() {
                parent.base = base;
            }
            parent.profile = profile_name;
            parent.model = model;
            parent.prompt_file = prompt_file;
            parent.log_path = log_path;
            parent.session_path = session_path;
            parent.session_id = session_id;
            parent.tmux_session = tmux_session;
            parent.pid = pid;
            parent.status = RunStatus::Running;
            parent.finished_at = None;
            parent.exit_code = None;
            parent.seen = false;
            if !task.labels.is_empty() {
                parent.labels = task.labels.clone();
            }
            parent.interactive = task.interactive;
            parent.pause_requested = false;
            parent
        } else {
            let initial_turn = RunTurn {
                turn_id: turn_id.clone(),
                task_id: task.task_id.clone(),
                kind: if task.interactive {
                    TurnKind::Interactive
                } else {
                    TurnKind::Run
                },
                cep: cep.short_name.clone(),
                parcelle: turn_location.parcelle,
                host_key: turn_location.host_key,
                repo_key: turn_location.repo_key,
                model: model.clone(),
                prompt_file: prompt_file.clone(),
                log_path: log_path.clone(),
                start_sha: turn_start_sha.clone(),
                end_sha: None,
                started_at: started_at.clone(),
                finished_at: None,
                exit_code: None,
                status: RunStatus::Running,
                summary: None,
            };
            RunReceipt {
                schema_version: SCHEMA_VERSION,
                run_id: run_id.clone(),
                task_id: task.task_id.clone(),
                title: normalize_title(task.title.as_deref()),
                cep: cep.short_name.clone(),
                branch,
                base,
                start_sha: turn_start_sha,
                end_sha: None,
                profile: profile_name,
                model,
                prompt_file,
                log_path,
                session_path,
                session_id,
                tmux_session,
                pid,
                started_at,
                finished_at: None,
                exit_code: None,
                status: RunStatus::Running,
                summary: None,
                seen: false,
                labels: task.labels.clone(),
                interactive: task.interactive,
                continue_from: task.continue_from.clone(),
                pr_urls: Vec::new(),
                pause_requested: false,
                paused_stash_sha: None,
                turns: vec![initial_turn],
            }
        };

        ctx.store.write_receipt(&receipt)?;

        Ok(receipt)
    })();

    let receipt = match prep_result {
        Ok(receipt) => receipt,
        Err(err) => {
            rollback_claimed_worktree(
                ctx,
                cep,
                &run_id,
                &turn_id,
                prev_parent_receipt.as_ref(),
                prior_lock.as_deref(),
                applied_stash,
            );
            return Err(err);
        }
    };

    Ok(ClaimedTask {
        receipt,
        turn_id,
        prev_parent_receipt,
        task_id: task.task_id.clone(),
        parent_id: stash_parent_id,
        applied_stash,
        clear_parent_stash,
        prior_lock,
    })
}

/// If a branch prefix `a/b` already exists as a local branch ref (`refs/heads/a/b`),
/// Git cannot create `refs/heads/a/b/c`. Replace the colliding `/` after `a/b` with `-`.
fn avoid_git_ref_prefix_collision(git: &git_core::GitRunner, candidate: &str) -> String {
    let mut current = candidate.to_string();
    loop {
        let mut prefix_collision_idx = None;
        for (idx, ch) in current.char_indices() {
            if ch == '/' {
                let prefix = &current[..idx];
                if !prefix.is_empty() && git.branch_exists(prefix, None) {
                    prefix_collision_idx = Some(idx);
                    break;
                }
            }
        }
        match prefix_collision_idx {
            Some(idx) => {
                current.replace_range(idx..idx + 1, "-");
            }
            None => return current,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CommandSpec, EffectiveConfig, ProfileConfig};
    use crate::store::VignobleStore;
    use git_core::worktree::{
        add_worktree_branch, add_worktree_detached, snapshot_and_clean_worktree,
    };
    use git_core::GitRunner;
    use std::fs;
    use std::path::PathBuf;

    fn setup_test_context() -> (tempfile::TempDir, PathBuf, ExecutionContext) {
        let tmp = tempfile::TempDir::new().unwrap();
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

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();

        let mut config = EffectiveConfig {
            default_profile: Some("test-fast".to_string()),
            ..EffectiveConfig::default()
        };
        config.profiles.insert(
            "test-fast".to_string(),
            ProfileConfig {
                run: Some(CommandSpec::Shell("echo ok".to_string())),
                ..ProfileConfig::default()
            },
        );

        let ctx = ExecutionContext {
            git,
            main_repo_root: repo_dir.clone(),
            repo_name: "my-repo".to_string(),
            store,
            config,
        };
        (tmp, repo_dir, ctx)
    }

    fn make_receipt(
        store: &VignobleStore,
        run_id: &str,
        cep: &str,
        branch: &str,
        status: RunStatus,
    ) -> RunReceipt {
        RunReceipt {
            prompt_file: store.prompt_path(run_id),
            log_path: store.log_path(run_id),
            session_path: store.session_path(run_id),
            ..RunReceipt::sample_for_test(run_id, cep, branch, status)
        }
    }

    #[test]
    fn test_tick_defers_transient_branch_collisions_and_runs_subsequent_ready_tasks() {
        let (tmp, _repo_dir, ctx) = setup_test_context();

        let syrah_dir = tmp.path().join("syrah");
        add_worktree_detached(&ctx.git, &syrah_dir, Some("main")).unwrap();

        let merlot_dir = tmp.path().join("merlot");
        add_worktree_branch(&ctx.git, &merlot_dir, "feat/locked", true, Some("main")).unwrap();
        lock_worktree(&ctx.git, &merlot_dir, Some("manual-lock")).unwrap();

        let pinot_dir = tmp.path().join("pinot");
        add_worktree_branch(&ctx.git, &pinot_dir, "feat/dirty", true, Some("main")).unwrap();
        fs::write(pinot_dir.join("dirty.txt"), "dirty\n").unwrap();

        let t_locked = QueuedTask {
            branch: Some("feat/locked".to_string()),
            ..QueuedTask::sample_for_test("20261202-0001-locked", "Task on locked branch")
        };
        let t_dirty = QueuedTask {
            branch: Some("feat/dirty".to_string()),
            ..QueuedTask::sample_for_test("20261202-0002-dirty", "Task on dirty branch")
        };
        let t_main = QueuedTask {
            branch: Some("main".to_string()),
            ..QueuedTask::sample_for_test("20261202-0003-main", "Task on main branch")
        };
        let t_ready = QueuedTask {
            branch: Some("feat/ready".to_string()),
            ..QueuedTask::sample_for_test("20261202-0004-ready", "Task on free branch")
        };
        for task in [&t_locked, &t_dirty, &t_main, &t_ready] {
            ctx.store.write_task(task).unwrap();
        }

        let outcome = execute_with_outcome(
            &ctx,
            &TickArgs {
                inline: true,
                ..TickArgs::default()
            },
        )
        .unwrap();

        assert_eq!(
            outcome.skipped_tasks,
            vec![
                (
                    t_locked.task_id.clone(),
                    "branch 'feat/locked' is checked out in worktree 'merlot' (locked)".to_string(),
                ),
                (
                    t_dirty.task_id.clone(),
                    "branch 'feat/dirty' is checked out in worktree 'pinot' (uncommitted changes)"
                        .to_string(),
                ),
                (
                    t_main.task_id.clone(),
                    "branch 'main' is checked out in worktree 'my-repo' (main worktree)"
                        .to_string(),
                ),
            ]
        );
        assert_eq!(outcome.started_runs.len(), 1);

        for deferred_id in [&t_locked.task_id, &t_dirty.task_id, &t_main.task_id] {
            let task = ctx.store.find_task(deferred_id).unwrap().unwrap();
            assert!(!task.hold);
            assert_eq!(task.last_error, None);
        }
        assert!(ctx.store.find_task(&t_ready.task_id).unwrap().is_none());
        let receipt = ctx
            .store
            .find_receipt_by_task_id(&t_ready.task_id)
            .unwrap()
            .expect("expected receipt for ready task");
        assert_eq!(receipt.branch, "feat/ready");
        assert_eq!(receipt.turns.len(), 1);
        assert_eq!(receipt.turns[0].repo_key.as_deref(), Some("my-repo"));
        if std::env::var("SAISONNIER_TEST_SUBPROC_TICK_ENV").as_deref() == Ok("1") {
            assert_eq!(receipt.turns[0].parcelle.as_deref(), Some("devbox/web-ui"));
            assert_eq!(receipt.turns[0].host_key.as_deref(), Some("devbox"));
        } else {
            assert_eq!(receipt.turns[0].parcelle, None);
            assert_eq!(receipt.turns[0].host_key.as_deref(), Some("local"));
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "commands::tick::tests::test_tick_defers_transient_branch_collisions_and_runs_subsequent_ready_tasks",
                    "--nocapture",
                ])
                .env("SAISONNIER_TEST_SUBPROC_TICK_ENV", "1")
                .env("VIGNOBLE_PARCELLE", "devbox/web-ui")
                .env("VIGNOBLE_HOST_KEY", "devbox")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "subprocess tick env test failed:\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn test_tick_auto_detaches_clean_unlocked_linked_cep_holding_target_branch() {
        let (tmp, _repo_dir, ctx) = setup_test_context();

        let syrah_dir = tmp.path().join("syrah");
        add_worktree_detached(&ctx.git, &syrah_dir, Some("main")).unwrap();

        let merlot_dir = tmp.path().join("merlot");
        add_worktree_branch(&ctx.git, &merlot_dir, "feat/shared", true, Some("main")).unwrap();

        let worktrees = list_worktrees(&ctx.git).unwrap();
        let syrah_wt = worktrees
            .iter()
            .find(|wt| wt.short_name == "syrah")
            .unwrap()
            .clone();
        assert!(!has_blocking_branch_collision(
            &ctx.git,
            &worktrees,
            Some("feat/shared"),
            &syrah_wt,
            &HashSet::new(),
        ));

        let task = QueuedTask {
            branch: Some("feat/shared".to_string()),
            ..QueuedTask::sample_for_test("20261202-0001-shared", "Claim shared branch")
        };
        ctx.store.write_task(&task).unwrap();

        let claimed = claim_and_prepare_task(&ctx, &task, &syrah_wt, true, None).unwrap();
        commit_claimed_task(&ctx, &claimed).unwrap();

        let after_worktrees = list_worktrees(&ctx.git).unwrap();
        let merlot_after = after_worktrees
            .iter()
            .find(|wt| wt.short_name == "merlot")
            .unwrap();
        let syrah_after = after_worktrees
            .iter()
            .find(|wt| wt.short_name == "syrah")
            .unwrap();
        assert_eq!(merlot_after.head, WorktreeHead::Detached);
        assert_eq!(syrah_after.branch_name(), Some("feat/shared"));
    }

    #[test]
    fn test_claim_and_prepare_recreates_deleted_continuation_branch_at_parent_end_sha() {
        let (tmp, _repo_dir, mut ctx) = setup_test_context();
        ctx.git
            .git(&["remote", "add", "origin", "git@github.com:owner/repo.git"])
            .unwrap();
        ctx.config.active_parcelle = Some("devbox/web-ui".to_string());
        let base_sha = ctx.git.git(&["rev-parse", "main"]).unwrap();

        let syrah_dir = tmp.path().join("syrah");
        add_worktree_branch(&ctx.git, &syrah_dir, "feat/cont", true, Some("main")).unwrap();
        fs::write(syrah_dir.join("feature.txt"), "parent commit work\n").unwrap();
        let syrah_str = syrah_dir.to_string_lossy();
        ctx.git
            .git(&["-C", syrah_str.as_ref(), "add", "feature.txt"])
            .unwrap();
        ctx.git
            .git(&["-C", syrah_str.as_ref(), "commit", "-m", "parent commit"])
            .unwrap();
        let end_sha = worktree_head_sha(&ctx.git, &syrah_dir).unwrap();
        assert_ne!(end_sha, base_sha);

        detach_worktree_head(&ctx.git, &syrah_dir).unwrap();
        ctx.git.git(&["branch", "-D", "feat/cont"]).unwrap();
        assert!(!ctx.git.branch_exists("feat/cont", None));

        let parent_id = "20261202-0001-parent";
        let mut parent_receipt = make_receipt(
            &ctx.store,
            parent_id,
            "syrah",
            "feat/cont",
            RunStatus::Completed,
        );
        parent_receipt.base = Some("main".to_string());
        parent_receipt.start_sha = base_sha.clone();
        parent_receipt.end_sha = Some(end_sha.clone());
        ctx.store.write_receipt(&parent_receipt).unwrap();

        let cont_task = QueuedTask {
            branch: Some("feat/cont".to_string()),
            base: Some("main".to_string()),
            continue_from: Some(parent_id.to_string()),
            ..QueuedTask::sample_for_test("20261202-0002-cont", "Continue parent work")
        };
        ctx.store.write_task(&cont_task).unwrap();

        let syrah_wt = list_worktrees(&ctx.git)
            .unwrap()
            .into_iter()
            .find(|wt| wt.short_name == "syrah")
            .unwrap();
        let claimed = claim_and_prepare_task(&ctx, &cont_task, &syrah_wt, true, None).unwrap();
        assert_eq!(claimed.receipt.run_id, parent_id);
        assert_eq!(claimed.receipt.branch, "feat/cont");
        assert_eq!(claimed.receipt.start_sha, base_sha);
        assert_eq!(claimed.receipt.turns.len(), 2);
        assert_eq!(claimed.receipt.turns[0].start_sha, base_sha);
        assert_eq!(claimed.receipt.turns[0].parcelle, None);
        assert_eq!(claimed.receipt.turns[0].host_key, None);
        assert_eq!(claimed.receipt.turns[0].repo_key, None);
        assert_eq!(claimed.receipt.turns[1].start_sha, end_sha);
        assert_eq!(
            claimed.receipt.turns[1].parcelle.as_deref(),
            Some("devbox/web-ui")
        );
        assert_eq!(claimed.receipt.turns[1].host_key.as_deref(), Some("local"));
        assert_eq!(
            claimed.receipt.turns[1].repo_key.as_deref(),
            Some("github.com/owner/repo")
        );
        assert_eq!(ctx.git.git(&["rev-parse", "feat/cont"]).unwrap(), end_sha);
    }

    #[test]
    fn test_tick_holds_failing_task_preserves_paused_stash_and_continues_loop() {
        let (tmp, _repo_dir, ctx) = setup_test_context();

        let syrah_dir = tmp.path().join("syrah");
        add_worktree_branch(&ctx.git, &syrah_dir, "feat/paused", true, Some("main")).unwrap();
        fs::write(syrah_dir.join("README.md"), "paused tracked edit\n").unwrap();
        fs::write(syrah_dir.join("wip.txt"), "paused untracked file\n").unwrap();

        let parent_id = "20261202-0001-paused";
        let stash_sha = snapshot_and_clean_worktree(&ctx.git, &syrah_dir, parent_id)
            .unwrap()
            .expect("expected paused stash sha");
        detach_worktree_head(&ctx.git, &syrah_dir).unwrap();

        let mut parent_receipt = make_receipt(
            &ctx.store,
            parent_id,
            "syrah",
            "feat/paused",
            RunStatus::Paused,
        );
        parent_receipt.paused_stash_sha = Some(stash_sha.clone());
        ctx.store.write_receipt(&parent_receipt).unwrap();

        let syrah_wt = list_worktrees(&ctx.git)
            .unwrap()
            .into_iter()
            .find(|wt| wt.short_name == "syrah")
            .unwrap();

        let rollback_task = QueuedTask {
            branch: Some("feat/paused".to_string()),
            continue_from: Some(parent_id.to_string()),
            paused_from_run: Some(parent_id.to_string()),
            paused_stash_sha: Some(stash_sha.clone()),
            ..QueuedTask::sample_for_test("20261202-0002-rollback", "Resume paused work")
        };
        ctx.store.write_task(&rollback_task).unwrap();

        let claimed = claim_and_prepare_task(&ctx, &rollback_task, &syrah_wt, true, None).unwrap();
        assert!(claimed.applied_stash);
        assert!(is_worktree_dirty(&ctx.git, &syrah_dir).unwrap());
        assert_eq!(
            ctx.git
                .git(&[
                    "rev-parse",
                    "--verify",
                    &format!("refs/vignoble/paused/{}", parent_id)
                ])
                .unwrap(),
            stash_sha
        );

        rollback_claimed_worktree(
            &ctx,
            &syrah_wt,
            &claimed.receipt.run_id,
            &claimed.turn_id,
            claimed.prev_parent_receipt.as_ref(),
            claimed.prior_lock.as_deref(),
            claimed.applied_stash,
        );
        assert!(!is_worktree_dirty(&ctx.git, &syrah_dir).unwrap());
        assert_eq!(
            ctx.git
                .git(&[
                    "rev-parse",
                    "--verify",
                    &format!("refs/vignoble/paused/{}", parent_id)
                ])
                .unwrap(),
            stash_sha
        );
        assert_eq!(
            ctx.store
                .read_receipt(parent_id)
                .unwrap()
                .paused_stash_sha
                .as_deref(),
            Some(stash_sha.as_str())
        );
        ctx.store.remove_task(&rollback_task.task_id).unwrap();

        let t_bad_profile = QueuedTask {
            branch: Some("feat/paused".to_string()),
            profile: Some("unknown-profile".to_string()),
            continue_from: Some(parent_id.to_string()),
            paused_from_run: Some(parent_id.to_string()),
            paused_stash_sha: Some(stash_sha.clone()),
            ..QueuedTask::sample_for_test("20261202-0003-bad-profile", "Fail on unknown profile")
        };
        let t_bad_base = QueuedTask {
            branch: Some("feat/new-branch".to_string()),
            base: Some("refs/heads/nonexistent-base".to_string()),
            ..QueuedTask::sample_for_test("20261202-0004-bad-base", "Fail on missing base")
        };
        let t_good = QueuedTask {
            branch: Some("feat/good".to_string()),
            ..QueuedTask::sample_for_test("20261202-0005-good", "Succeed after failures")
        };
        for task in [&t_bad_profile, &t_bad_base, &t_good] {
            ctx.store.write_task(task).unwrap();
        }

        execute(
            &ctx,
            &TickArgs {
                inline: true,
                ..TickArgs::default()
            },
        )
        .unwrap();

        let held_profile = ctx
            .store
            .find_task(&t_bad_profile.task_id)
            .unwrap()
            .unwrap();
        assert!(held_profile.hold);
        assert!(held_profile
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("Unknown profile 'unknown-profile'")));

        let held_base = ctx.store.find_task(&t_bad_base.task_id).unwrap().unwrap();
        assert!(held_base.hold);
        assert!(held_base
            .last_error
            .as_deref()
            .is_some_and(|e| e.contains("does not resolve to a valid commit")));

        assert_eq!(
            ctx.git
                .git(&[
                    "rev-parse",
                    "--verify",
                    &format!("refs/vignoble/paused/{}", parent_id)
                ])
                .unwrap(),
            stash_sha
        );
        assert!(ctx.store.find_task(&t_good.task_id).unwrap().is_none());
        let good_receipt = ctx
            .store
            .find_receipt_by_task_id(&t_good.task_id)
            .unwrap()
            .expect("expected receipt for good task");
        assert_eq!(good_receipt.status, RunStatus::NoChanges);
    }

    #[test]
    fn test_rollback_claimed_worktree_in_place_handoff_restores_prior_lock_and_preserves_dirty_files(
    ) {
        let (tmp, _repo_dir, ctx) = setup_test_context();

        let syrah_dir = tmp.path().join("syrah");
        add_worktree_branch(&ctx.git, &syrah_dir, "feat/in-place", true, Some("main")).unwrap();
        let parent_id = "20261202-0001-inplace";
        let prior_lock_reason = format!("saisonnier:{} (feat/in-place)", parent_id);
        lock_worktree(&ctx.git, &syrah_dir, Some(&prior_lock_reason)).unwrap();

        fs::write(syrah_dir.join("README.md"), "parent dirty tracked\n").unwrap();
        fs::write(syrah_dir.join("untracked.txt"), "parent dirty untracked\n").unwrap();

        let parent_receipt = make_receipt(
            &ctx.store,
            parent_id,
            "syrah",
            "feat/in-place",
            RunStatus::Dirty,
        );
        ctx.store.write_prompt(parent_id, "Parent prompt").unwrap();
        fs::write(ctx.store.log_path(parent_id), "Parent log\n").unwrap();
        ctx.store.write_receipt(&parent_receipt).unwrap();

        let task = QueuedTask {
            branch: Some("feat/in-place".to_string()),
            continue_from: Some(parent_id.to_string()),
            ..QueuedTask::sample_for_test("20261202-0002-child", "Continue in-place")
        };
        ctx.store.write_task(&task).unwrap();

        let syrah_wt = list_worktrees(&ctx.git)
            .unwrap()
            .into_iter()
            .find(|wt| wt.short_name == "syrah")
            .unwrap();
        let claimed = claim_and_prepare_task(&ctx, &task, &syrah_wt, true, None).unwrap();
        assert!(!claimed.applied_stash);
        assert_eq!(claimed.receipt.run_id, parent_id);
        assert_eq!(claimed.receipt.turns.len(), 2);
        assert!(ctx.store.prompt_path(&claimed.turn_id).is_file());
        fs::write(ctx.store.log_path(&claimed.turn_id), "Turn 2 partial log\n").unwrap();
        assert_eq!(
            claimed.prior_lock.as_deref(),
            Some(prior_lock_reason.as_str())
        );

        rollback_claimed_worktree(
            &ctx,
            &syrah_wt,
            &claimed.receipt.run_id,
            &claimed.turn_id,
            claimed.prev_parent_receipt.as_ref(),
            claimed.prior_lock.as_deref(),
            claimed.applied_stash,
        );

        let after_wt = list_worktrees(&ctx.git)
            .unwrap()
            .into_iter()
            .find(|wt| wt.short_name == "syrah")
            .unwrap();
        assert_eq!(after_wt.locked.as_deref(), Some(prior_lock_reason.as_str()));
        assert_eq!(
            fs::read_to_string(syrah_dir.join("README.md")).unwrap(),
            "parent dirty tracked\n"
        );
        assert_eq!(
            fs::read_to_string(syrah_dir.join("untracked.txt")).unwrap(),
            "parent dirty untracked\n"
        );
        assert_eq!(
            get_agent_marker(&ctx.git, "syrah").as_deref(),
            Some(AGENT_WARNING_SYMBOL)
        );
        let restored = ctx.store.read_receipt(parent_id).unwrap();
        assert_eq!(restored, parent_receipt);
        assert!(ctx.store.prompt_path(parent_id).is_file());
        assert!(ctx.store.log_path(parent_id).is_file());
        assert!(!ctx.store.prompt_path(&claimed.turn_id).exists());
        assert!(!ctx.store.log_path(&claimed.turn_id).exists());
    }
}
