use crate::{
    commands::{
        exec, find_worktree_owned_by_run, is_receipt_process_alive,
        reconcile_running_receipts_with_inline, resume, ExecutionContext,
    },
    parcelle,
    store::{
        generate_sortable_id, generate_uuid_v4, normalize_title, now_iso8601_utc, QueuedTask,
        RunReceipt, RunStatus, SCHEMA_VERSION,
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

    let inline = ExecutionContext::should_run_inline(args.inline);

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
                .map(|(task, parent)| {
                    task.branch
                        .as_deref()
                        .map(str::trim)
                        .filter(|b| !b.is_empty())
                        .map(str::to_string)
                        .or_else(|| {
                            parent
                                .as_ref()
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
                })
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

                active_branches.insert(claimed.receipt.branch.clone());
                all_worktrees = list_worktrees(&ctx.git)?;
                sync_free_ceps_with_worktrees(&mut free_ceps, &all_worktrees);
                started.push(claimed.receipt.run_id);
                if inline {
                    break;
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

    Ok(())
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
    for wt in worktrees {
        if wt.path == candidate_cep.path || wt.short_name == candidate_cep.short_name {
            continue;
        }
        if wt.branch_name() != Some(b) {
            continue;
        }
        let can_auto_detach =
            !wt.is_main && wt.locked.is_none() && !is_worktree_dirty(git, &wt.path).unwrap_or(true);
        if !can_auto_detach {
            return true;
        }
    }
    false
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

pub(crate) fn rollback_claimed_worktree(
    ctx: &ExecutionContext,
    cep: &WorktreeInfo,
    run_id: &str,
    prior_lock: Option<&str>,
    applied_stash: bool,
) {
    let _ = ctx.store.remove_receipt(run_id);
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

pub(crate) fn claim_and_prepare(
    ctx: &ExecutionContext,
    task: &QueuedTask,
    cep: &WorktreeInfo,
    inline: bool,
    cli_model: Option<&str>,
) -> Result<RunReceipt> {
    let claimed = claim_and_prepare_task(ctx, task, cep, inline, cli_model)?;
    commit_claimed_task(ctx, &claimed)?;
    Ok(claimed.receipt)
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
    let model = ctx
        .config
        .resolve_model(&profile_name, task.model.as_deref(), cli_model);
    let run_id = generate_sortable_id();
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

    let prompt_file = ctx.store.write_prompt(&run_id, &task.prompt)?;
    let log_path = ctx.store.log_path(&run_id);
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
            let _ = ctx.store.remove_receipt(&run_id);
            return Err(err);
        }
    }

    let lock_reason = format!("saisonnier:{} ({})", run_id, branch);
    if prior_lock.is_some() {
        if let Err(err) = unlock_worktree(&ctx.git, &cep.path) {
            let _ = ctx.store.remove_receipt(&run_id);
            return Err(err.into());
        }
    }
    if let Err(err) = lock_worktree(&ctx.git, &cep.path, Some(&lock_reason)) {
        if let Some(ref prev) = prior_lock {
            let _ = lock_worktree(&ctx.git, &cep.path, Some(prev));
        }
        let _ = ctx.store.remove_receipt(&run_id);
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

        let start_sha = worktree_head_sha(&ctx.git, &cep.path)?;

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

        let receipt = RunReceipt {
            schema_version: SCHEMA_VERSION,
            run_id: run_id.clone(),
            task_id: task.task_id.clone(),
            title: normalize_title(task.title.as_deref()),
            cep: cep.short_name.clone(),
            branch,
            base,
            start_sha,
            end_sha: None,
            profile: profile_name,
            model,
            prompt_file,
            log_path,
            session_path,
            session_id,
            tmux_session,
            pid,
            started_at: now_iso8601_utc(),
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
        };

        ctx.store.write_receipt(&receipt)?;

        Ok(receipt)
    })();

    let receipt = match prep_result {
        Ok(receipt) => receipt,
        Err(err) => {
            rollback_claimed_worktree(ctx, cep, &run_id, prior_lock.as_deref(), applied_stash);
            return Err(err);
        }
    };

    Ok(ClaimedTask {
        receipt,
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
