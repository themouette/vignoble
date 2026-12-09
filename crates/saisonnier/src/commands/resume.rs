use crate::{
    commands::{
        exec, is_worktree_owned_by_run, reconcile_running_receipts, resolve_default_resume_target,
        resolve_run_target, ExecutionContext,
    },
    parcelle,
    store::{
        generate_sortable_id, now_iso8601_utc, RunReceipt, RunStatus, RunTurn, TurnKind,
        TurnLocation,
    },
    tmux,
};
use anyhow::{anyhow, bail, Context, Result};
use clap::Args;
use cli_core::ui::{color_str, AGENT_WORKING_SYMBOL, GREEN_TICK_SYMBOL};
use dialoguer::{console::Term, theme::ColorfulTheme, Input, Select};
use git_core::{
    worktree::{
        apply_paused_worktree_snapshot, checkout_branch_in_worktree, checkout_detached_in_worktree,
        delete_paused_worktree_ref, detach_worktree_head, is_worktree_dirty, list_worktrees,
        lock_worktree, release_worktree_to_pool, set_agent_marker, unlock_worktree,
    },
    GitRunner, WorktreeInfo,
};
use std::ffi::OsStr;
use std::io::IsTerminal;
use std::path::PathBuf;

#[derive(Args, Debug, Clone, Default)]
pub struct ResumeArgs {
    /// Target cep, branch, or run ID to resume or attach to (auto-selects when omitted)
    pub run_id: Option<String>,

    /// Override model when resuming the session
    #[arg(short = 'm', long = "model")]
    pub model: Option<String>,

    /// Resume on a new or existing branch name (updates the run receipt branch)
    #[arg(short = 'b', long = "branch")]
    pub branch: Option<String>,

    /// Recreate the run's original branch at its commit if the branch was deleted locally (default behavior)
    #[arg(long = "recreate-branch")]
    pub recreate_branch: bool,

    /// Detach another clean, unlocked worktree holding the run's branch and check out the branch in the resumed worktree
    #[arg(long = "detach-holder")]
    pub detach_holder: bool,

    /// Resume on detached HEAD in the resumed worktree
    #[arg(long = "detach")]
    pub detach: bool,

    /// Open or attach to a tmux session (default when tmux is available)
    #[arg(long = "tmux")]
    pub tmux: bool,

    /// Run interactively in the current terminal instead of opening a tmux session
    #[arg(long = "inline")]
    pub inline: bool,

    /// Spawn or reuse the detached tmux session without attaching the current terminal
    #[arg(skip)]
    pub no_attach: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResumeBranchOptions {
    pub branch: Option<String>,
    pub recreate_branch: bool,
    pub detach: bool,
    pub detach_holder: bool,
    pub allow_interactive: bool,
}

impl ResumeBranchOptions {
    pub fn from_cli(args: &ResumeArgs) -> Self {
        Self {
            branch: args.branch.clone(),
            recreate_branch: args.recreate_branch,
            detach: args.detach,
            detach_holder: args.detach_holder,
            allow_interactive: true,
        }
    }
}

pub fn execute(ctx: &ExecutionContext, args: &ResumeArgs) -> Result<()> {
    let branch_opts = ResumeBranchOptions::from_cli(args);
    execute_with_options(ctx, args, &branch_opts)
}

pub fn execute_with_options(
    ctx: &ExecutionContext,
    args: &ResumeArgs,
    branch_opts: &ResumeBranchOptions,
) -> Result<()> {
    execute_with_options_and_program(ctx, args, branch_opts, OsStr::new("tmux"))
}

fn is_running_session_interactive(git: &GitRunner, receipt: &RunReceipt) -> bool {
    if receipt.interactive {
        return true;
    }
    let Ok(worktrees) = list_worktrees(git) else {
        return false;
    };
    worktrees
        .iter()
        .find(|wt| is_worktree_owned_by_run(wt, &receipt.run_id))
        .and_then(|wt| wt.locked.as_deref())
        .map(|reason| reason.trim().starts_with("saisonnier:resume:"))
        .unwrap_or(false)
}

fn reconcile_live_session_worktree(
    ctx: &ExecutionContext,
    receipt: &RunReceipt,
    restore_working_marker: bool,
) {
    if let Ok(worktrees) = list_worktrees(&ctx.git) {
        if let Some(wt) = worktrees
            .iter()
            .find(|wt| wt.short_name == receipt.cep || (wt.is_main && receipt.cep == "main"))
        {
            if wt.locked.is_none() && wt.branch_name() == Some(receipt.branch.as_str()) {
                let reason = format!("saisonnier:{} ({})", receipt.run_id, receipt.branch);
                let _ = lock_worktree(&ctx.git, &wt.path, Some(&reason));
            }
        }
    }
    if restore_working_marker {
        let _ = set_agent_marker(&ctx.git, &receipt.cep, AGENT_WORKING_SYMBOL);
    }
}

pub fn execute_with_options_and_program(
    ctx: &ExecutionContext,
    args: &ResumeArgs,
    branch_opts: &ResumeBranchOptions,
    tmux_bin: &OsStr,
) -> Result<()> {
    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["resume".to_string()];
        if let Some(ref run_id) = args.run_id {
            forwarded.push(run_id.clone());
        }
        if let Some(ref model) = args.model {
            forwarded.push("--model".to_string());
            forwarded.push(model.clone());
        }
        if let Some(ref branch) = args.branch {
            forwarded.push("--branch".to_string());
            forwarded.push(branch.clone());
        }
        if args.recreate_branch || branch_opts.recreate_branch {
            forwarded.push("--recreate-branch".to_string());
        }
        if args.detach_holder || branch_opts.detach_holder {
            forwarded.push("--detach-holder".to_string());
        }
        if args.detach || branch_opts.detach {
            forwarded.push("--detach".to_string());
        }
        if args.tmux {
            forwarded.push("--tmux".to_string());
        }
        if args.inline {
            forwarded.push("--inline".to_string());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, true);
    }

    let force_inline = args.inline || (!args.tmux && ExecutionContext::should_run_inline(false));
    let use_tmux = !force_inline && tmux::is_tmux_program_available(tmux_bin);
    let (mut receipt, prev_receipt, claimed, attach_session, follow_oneshot_logs) = {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;

        let mut receipt = match args.run_id.as_deref() {
            Some(target) => resolve_run_target(ctx, target)?,
            None => resolve_default_resume_target(ctx)?,
        };
        let live_tmux_session = !receipt.tmux_session.is_empty()
            && tmux::is_session_alive_with_program(tmux_bin, &receipt.tmux_session);
        if receipt.status != RunStatus::Running && live_tmux_session {
            receipt.status = RunStatus::Running;
            receipt.finished_at = None;
            receipt.exit_code = None;
            receipt.seen = true;
            if let Some(turn) = receipt.active_turn_mut() {
                turn.status = RunStatus::Running;
                turn.finished_at = None;
                turn.exit_code = None;
            }
            reconcile_live_session_worktree(ctx, &receipt, true);
            ctx.store.write_receipt(&receipt)?;
            let session = receipt.tmux_session.clone();
            (receipt, None, None, Some(session), false)
        } else if receipt.status == RunStatus::Running {
            if live_tmux_session {
                reconcile_live_session_worktree(ctx, &receipt, false);
            }
            if !args.no_attach && !is_running_session_interactive(&ctx.git, &receipt) {
                (receipt, None, None, None, true)
            } else if !args.no_attach && live_tmux_session {
                if !receipt.seen {
                    receipt.seen = true;
                    ctx.store.write_receipt(&receipt)?;
                }
                let session = receipt.tmux_session.clone();
                (receipt, None, None, Some(session), false)
            } else {
                bail!(
                    "Run '{}' is still running. Follow logs with 'saisonnier logs -f {}' or stop it with 'saisonnier cancel {}'.",
                    receipt.run_id,
                    receipt.run_id,
                    receipt.run_id
                );
            }
        } else {
            let profile = ctx.config.profiles.get(&receipt.profile).ok_or_else(|| {
                anyhow!(
                    "Profile '{}' not found in configuration for run '{}'",
                    receipt.profile,
                    receipt.run_id
                )
            })?;
            if profile.resume.is_none() {
                bail!(
                    "Profile '{}' does not define a 'resume' command.",
                    receipt.profile
                );
            }

            let worktrees = list_worktrees(&ctx.git)?;
            let prev_receipt = receipt.clone();
            let cli_resume_model = args
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let effective_resume_model = if cli_resume_model.is_none() {
                crate::agent::resolve_effective_receipt_model(&ctx.config, &receipt)
            } else {
                None
            };
            let claimed =
                select_or_claim_cep_for_resume(ctx, &worktrees, &mut receipt, branch_opts)?;

            // Resume mutates the receipt in place and retains start_sha from the initial run.
            // Post-resume status classification compares final end_sha against that original start_sha.
            receipt.ensure_initial_turn_recorded();
            if let Some(effective_model) = effective_resume_model {
                receipt.model = Some(effective_model);
            }
            let turn_model = cli_resume_model.or_else(|| receipt.model.clone());
            let turn_id = generate_sortable_id();
            let turn_log_path = ctx.store.log_path(&turn_id);
            let has_formatted_session = prev_receipt.session_path.is_file()
                && std::fs::read_to_string(&prev_receipt.session_path)
                    .ok()
                    .is_some_and(|raw| !crate::agent::format_session_jsonl(&raw).trim().is_empty());
            if !has_formatted_session
                && prev_receipt.log_path.is_file()
                && prev_receipt.log_path != turn_log_path
            {
                if let Some(parent_dir) = turn_log_path.parent() {
                    let _ = std::fs::create_dir_all(parent_dir);
                }
                let _ = std::fs::copy(&prev_receipt.log_path, &turn_log_path);
            }
            let turn_start_sha = git_core::worktree::worktree_head_sha(&ctx.git, &claimed.cep.path)
                .unwrap_or_else(|_| resolve_resume_commit_ref(&ctx.git, &prev_receipt));
            let turn_location = TurnLocation::from_context(ctx);
            receipt.turns.push(RunTurn {
                turn_id,
                task_id: receipt.task_id.clone(),
                kind: TurnKind::Resume,
                cep: claimed.cep.short_name.clone(),
                parcelle: turn_location.parcelle,
                host_key: turn_location.host_key,
                repo_key: turn_location.repo_key,
                model: turn_model,
                prompt_file: receipt.prompt_file.clone(),
                log_path: turn_log_path.clone(),
                start_sha: turn_start_sha,
                end_sha: None,
                started_at: now_iso8601_utc(),
                finished_at: None,
                exit_code: None,
                status: RunStatus::Running,
                summary: None,
            });
            receipt.cep = claimed.cep.short_name.clone();
            receipt.log_path = turn_log_path;
            receipt.seen = true;
            receipt.status = RunStatus::Running;
            receipt.finished_at = None;
            receipt.exit_code = None;
            if use_tmux {
                receipt.tmux_session = tmux::run_session_name(&receipt.run_id);
                receipt.pid = None;
            } else {
                receipt.tmux_session = String::new();
                receipt.pid = Some(std::process::id());
            }
            if let Err(err) = ctx.store.write_receipt(&receipt) {
                if receipt.log_path != prev_receipt.log_path && receipt.log_path.is_file() {
                    let _ = std::fs::remove_file(&receipt.log_path);
                }
                rollback_failed_resume_spawn(ctx, &prev_receipt, &claimed);
                return Err(err);
            }
            (receipt, Some(prev_receipt), Some(claimed), None, false)
        }
    };

    if follow_oneshot_logs {
        let sigint = cli_core::ssh::SigintGuard::install();
        eprintln!(
            "{}Following live logs for one-shot run {} in worktree {} (Ctrl-C to stop following)",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&receipt.run_id, "cyan"),
            color_str(&receipt.cep, "green")
        );
        if !receipt.seen {
            receipt.seen = true;
            ctx.store.write_receipt(&receipt)?;
        }
        return crate::commands::logs::execute_resolved_with_sigint(
            ctx,
            &receipt,
            &crate::commands::logs::LogsArgs {
                run_id: receipt.run_id.clone(),
                turn: None,
                follow: true,
                lines: None,
                raw: false,
                parcelle: None,
            },
            Some(&sigint),
        );
    }

    if let Some(session) = attach_session {
        tmux::configure_session_with_program(tmux_bin, &session, &receipt.cep, &receipt.branch);
        if !args.no_attach {
            eprintln!(
                "{}Attaching to running session {} in worktree {} ({})",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(&receipt.run_id, "cyan"),
                color_str(&receipt.cep, "green"),
                session
            );
            return tmux::attach_and_print_detach_notice_with_program(
                tmux_bin,
                &session,
                &receipt.cep,
            );
        }
        return Ok(());
    }

    let claimed = claimed.expect("cep must be selected when resuming a finished run");

    eprintln!(
        "{}Resuming run {} in worktree {} (branch {})",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&receipt.run_id, "cyan"),
        color_str(&claimed.cep.short_name, "green"),
        receipt.branch
    );

    if use_tmux {
        let exe_path = std::env::current_exe()?;
        let shell_cmd = tmux::build_resume_exec_shell_command(
            &exe_path,
            &receipt.run_id,
            args.model.as_deref(),
        );
        if let Err(err) = tmux::spawn_or_reuse_detached_session_with_program(
            tmux_bin,
            &receipt.tmux_session,
            &claimed.cep.path,
            &shell_cmd,
        ) {
            if let Some(ref prev) = prev_receipt {
                let _lock = ctx.store.acquire_tick_lock().ok();
                rollback_failed_resume_spawn(ctx, prev, &claimed);
            }
            return Err(err);
        }
        {
            let _lock = ctx.store.acquire_tick_lock()?;
            commit_resume_claim(ctx, &mut receipt, &claimed)?;
        }
        if !args.no_attach {
            tmux::attach_and_print_detach_notice_with_program(
                tmux_bin,
                &receipt.tmux_session,
                &receipt.cep,
            )?;
        }
        return Ok(());
    }

    {
        let _lock = ctx.store.acquire_tick_lock()?;
        commit_resume_claim(ctx, &mut receipt, &claimed)?;
    }

    exec::execute(
        ctx,
        &exec::ExecArgs {
            run_id: receipt.run_id,
            inline: false,
            resume: true,
            interactive: false,
            model: args.model.clone(),
        },
    )
}

#[derive(Debug, Clone)]
pub struct ClaimedResumeWorktree {
    pub cep: WorktreeInfo,
    pub applied_stash: bool,
    pub clear_paused_stash: bool,
    pub claimed_new_lock: bool,
    pub previous_lock: Option<String>,
}

pub fn commit_resume_claim(
    ctx: &ExecutionContext,
    receipt: &mut RunReceipt,
    claimed: &ClaimedResumeWorktree,
) -> Result<()> {
    if claimed.clear_paused_stash {
        delete_paused_worktree_ref(&ctx.git, &receipt.run_id);
        receipt.paused_stash_sha = None;
        if let Ok(mut latest) = ctx.store.read_receipt(&receipt.run_id) {
            if latest.paused_stash_sha.take().is_some() {
                ctx.store.write_receipt(&latest)?;
            }
        }
    }
    if let Ok(tasks) = ctx.store.list_tasks() {
        for task in tasks {
            if task.paused_from_run.as_deref() == Some(receipt.run_id.as_str())
                || (task.hold && task.continue_from.as_deref() == Some(receipt.run_id.as_str()))
            {
                let _ = ctx.store.remove_task(&task.task_id);
            }
        }
    }
    Ok(())
}

pub fn rollback_failed_resume_spawn(
    ctx: &ExecutionContext,
    prev_receipt: &RunReceipt,
    claimed: &ClaimedResumeWorktree,
) {
    if let Ok(current) = ctx.store.read_receipt(&prev_receipt.run_id) {
        if current.log_path != prev_receipt.log_path && current.log_path.is_file() {
            let _ = std::fs::remove_file(&current.log_path);
        }
    }
    let _ = ctx.store.write_receipt(prev_receipt);
    if claimed.applied_stash {
        let wt_str = claimed.cep.path.to_string_lossy();
        let _ = ctx
            .git
            .git(&["-C", wt_str.as_ref(), "reset", "--hard", "-q"]);
        let _ = ctx.git.git(&["-C", wt_str.as_ref(), "clean", "-fd", "-q"]);
    }
    if claimed.claimed_new_lock {
        let _ =
            release_worktree_to_pool(&ctx.git, &claimed.cep.path, &claimed.cep.short_name, false);
    } else if let Some(ref prev_lock) = claimed.previous_lock {
        let _ = unlock_worktree(&ctx.git, &claimed.cep.path);
        let _ = lock_worktree(&ctx.git, &claimed.cep.path, Some(prev_lock));
    }
}

fn is_valid_commit(git: &GitRunner, spec: &str) -> bool {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return false;
    }
    let commit_spec = format!("{}^{{commit}}", trimmed);
    git.git(&["rev-parse", "--verify", "--quiet", &commit_spec])
        .is_ok()
}

pub fn resolve_resume_commit_ref(git: &GitRunner, receipt: &RunReceipt) -> String {
    if let Some(ref end_sha) = receipt.end_sha {
        if is_valid_commit(git, end_sha) {
            return end_sha.clone();
        }
    }
    let origin_branch = format!("origin/{}", receipt.branch);
    if is_valid_commit(git, &origin_branch) {
        return origin_branch;
    }
    if is_valid_commit(git, &receipt.start_sha) {
        return receipt.start_sha.clone();
    }
    if let Some(ref base) = receipt.base {
        if is_valid_commit(git, base) {
            return base.clone();
        }
    }
    "HEAD".to_string()
}

fn is_interactive_terminal(allow_interactive: bool) -> bool {
    allow_interactive && std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

fn prompt_new_branch_name() -> Result<String> {
    let raw: String = Input::with_theme(&ColorfulTheme::default())
        .with_prompt("New branch name")
        .interact_text_on(&Term::stderr())
        .context("Failed to read new branch name")?;
    let trimmed = raw.trim().to_string();
    if trimmed.is_empty() {
        bail!("New branch name cannot be empty.");
    }
    Ok(trimmed)
}

enum CheckoutPlan {
    KeepCurrent,
    CheckoutExistingBranch {
        branch: String,
        detach_holder: Option<PathBuf>,
    },
    CreateBranch {
        branch: String,
        start_point: String,
    },
    CheckoutDetached {
        target_ref: String,
    },
}

fn build_new_branch_plan(
    git: &GitRunner,
    worktrees: &[WorktreeInfo],
    orig: &WorktreeInfo,
    run_id: &str,
    new_branch: &str,
    start_point: &str,
) -> Result<(String, CheckoutPlan)> {
    let trimmed = new_branch.trim().to_string();
    if trimmed.is_empty() {
        bail!("Branch name cannot be empty.");
    }
    if orig.branch_name() == Some(trimmed.as_str()) {
        return Ok((trimmed, CheckoutPlan::KeepCurrent));
    }
    if git.branch_exists(&trimmed, None) {
        if let Some(holder) = worktrees.iter().find(|wt| {
            wt.short_name != orig.short_name && wt.branch_name() == Some(trimmed.as_str())
        }) {
            bail!(
                "Cannot resume '{}': branch '{}' is currently checked out in worktree '{}'.",
                run_id,
                trimmed,
                holder.short_name
            );
        }
        return Ok((
            trimmed.clone(),
            CheckoutPlan::CheckoutExistingBranch {
                branch: trimmed,
                detach_holder: None,
            },
        ));
    }
    Ok((
        trimmed.clone(),
        CheckoutPlan::CreateBranch {
            branch: trimmed,
            start_point: start_point.to_string(),
        },
    ))
}

pub fn select_or_claim_cep_for_resume(
    ctx: &ExecutionContext,
    worktrees: &[WorktreeInfo],
    receipt: &mut RunReceipt,
    opts: &ResumeBranchOptions,
) -> Result<ClaimedResumeWorktree> {
    let orig_candidate = worktrees
        .iter()
        .find(|wt| wt.short_name == receipt.cep || (wt.is_main && receipt.cep == "main"));

    let orig_owned = match orig_candidate {
        Some(wt) if is_worktree_owned_by_run(wt, &receipt.run_id) || wt.locked.is_none() => {
            wt.clone()
        }
        _ => {
            let mut free_ceps = crate::commands::tick::find_free_ceps(ctx)?;
            if free_ceps.is_empty() {
                let detail = git_core::worktree::describe_pool_unavailability(&ctx.git, worktrees)
                    .map(|r| format!(" ({})", r))
                    .unwrap_or_default();
                if let Some(wt) = orig_candidate {
                    let lock_reason = wt.locked.as_deref().unwrap_or("locked");
                    bail!(
                        "Cannot resume '{}': worktree '{}' is currently claimed ({}) and no other free cep worktrees are available.{}",
                        receipt.run_id,
                        receipt.cep,
                        lock_reason,
                        detail
                    );
                }
                bail!(
                    "Cannot resume '{}': worktree '{}' no longer exists and no free cep worktrees are available.{}",
                    receipt.run_id,
                    receipt.cep,
                    detail
                );
            }
            free_ceps.remove(0)
        }
    };
    let orig = &orig_owned;

    let was_already_owned = is_worktree_owned_by_run(orig, &receipt.run_id);

    let branch_exists_locally = ctx.git.branch_exists(&receipt.branch, None);
    let default_start_ref = if branch_exists_locally {
        receipt.branch.clone()
    } else {
        resolve_resume_commit_ref(&ctx.git, receipt)
    };

    let (effective_branch, plan) = if let Some(ref explicit_branch) = opts.branch {
        // Case A: Explicit `-b <new_branch>`
        build_new_branch_plan(
            &ctx.git,
            worktrees,
            orig,
            &receipt.run_id,
            explicit_branch,
            &default_start_ref,
        )?
    } else if opts.detach {
        // Case B: Explicit `--detach`
        (
            receipt.branch.clone(),
            CheckoutPlan::CheckoutDetached {
                target_ref: default_start_ref,
            },
        )
    } else if let Some(holder) = worktrees.iter().find(|wt| {
        wt.short_name != orig.short_name && wt.branch_name() == Some(receipt.branch.as_str())
    }) {
        // Case C: `receipt.branch` is currently checked out in another worktree `<holder>`
        let holder_can_detach =
            holder.locked.is_none() && !is_worktree_dirty(&ctx.git, &holder.path).unwrap_or(true);

        if (!holder.is_main && holder_can_detach) || opts.detach_holder {
            if holder.locked.is_some() {
                bail!(
                    "Cannot resume '{}': worktree '{}' holding branch '{}' is locked.",
                    receipt.run_id,
                    holder.short_name,
                    receipt.branch
                );
            }
            if is_worktree_dirty(&ctx.git, &holder.path).unwrap_or(true) {
                bail!(
                    "Cannot resume '{}': worktree '{}' holding branch '{}' has uncommitted changes.",
                    receipt.run_id,
                    holder.short_name,
                    receipt.branch
                );
            }
            (
                receipt.branch.clone(),
                CheckoutPlan::CheckoutExistingBranch {
                    branch: receipt.branch.clone(),
                    detach_holder: Some(holder.path.clone()),
                },
            )
        } else if is_interactive_terminal(opts.allow_interactive) {
            if holder_can_detach {
                let items = vec![
                    format!(
                        "Detach '{}' and check out '{}' in '{}'",
                        holder.short_name, receipt.branch, orig.short_name
                    ),
                    format!("Create a new branch from '{}'...", receipt.branch),
                    format!("Resume on detached HEAD at '{}'", receipt.branch),
                ];
                let prompt = format!(
                    "Branch '{}' is currently checked out in worktree '{}'. How would you like to resume?",
                    receipt.branch, holder.short_name
                );
                let choice = Select::with_theme(&ColorfulTheme::default())
                    .with_prompt(prompt)
                    .items(&items)
                    .default(0)
                    .interact_on(&Term::stderr())
                    .context("Failed to display branch recovery menu")?;

                match choice {
                    0 => (
                        receipt.branch.clone(),
                        CheckoutPlan::CheckoutExistingBranch {
                            branch: receipt.branch.clone(),
                            detach_holder: Some(holder.path.clone()),
                        },
                    ),
                    1 => {
                        let new_branch = prompt_new_branch_name()?;
                        build_new_branch_plan(
                            &ctx.git,
                            worktrees,
                            orig,
                            &receipt.run_id,
                            &new_branch,
                            &receipt.branch,
                        )?
                    }
                    _ => (
                        receipt.branch.clone(),
                        CheckoutPlan::CheckoutDetached {
                            target_ref: receipt.branch.clone(),
                        },
                    ),
                }
            } else {
                let items = vec![
                    format!("Create a new branch from '{}'...", receipt.branch),
                    format!("Resume on detached HEAD at '{}'", receipt.branch),
                ];
                let prompt = format!(
                    "Branch '{}' is currently checked out in worktree '{}'. How would you like to resume?",
                    receipt.branch, holder.short_name
                );
                let choice = Select::with_theme(&ColorfulTheme::default())
                    .with_prompt(prompt)
                    .items(&items)
                    .default(0)
                    .interact_on(&Term::stderr())
                    .context("Failed to display branch recovery menu")?;

                if choice == 0 {
                    let new_branch = prompt_new_branch_name()?;
                    build_new_branch_plan(
                        &ctx.git,
                        worktrees,
                        orig,
                        &receipt.run_id,
                        &new_branch,
                        &receipt.branch,
                    )?
                } else {
                    (
                        receipt.branch.clone(),
                        CheckoutPlan::CheckoutDetached {
                            target_ref: receipt.branch.clone(),
                        },
                    )
                }
            }
        } else if holder_can_detach {
            bail!(
                "Cannot resume '{}': branch '{}' is currently checked out in worktree '{}'. Pass '--detach-holder' to detach '{}', '--detach' to resume on detached HEAD, or '-b <new-branch>' to create a new branch.",
                receipt.run_id,
                receipt.branch,
                holder.short_name,
                holder.short_name
            );
        } else {
            bail!(
                "Cannot resume '{}': branch '{}' is currently checked out in worktree '{}'. Pass '--detach' to resume on detached HEAD or '-b <new-branch>' to create a new branch.",
                receipt.run_id,
                receipt.branch,
                holder.short_name
            );
        }
    } else if !branch_exists_locally {
        // Case D: `receipt.branch` no longer exists locally; recreate it at the last commit by default.
        let target_ref = resolve_resume_commit_ref(&ctx.git, receipt);
        (
            receipt.branch.clone(),
            CheckoutPlan::CreateBranch {
                branch: receipt.branch.clone(),
                start_point: target_ref,
            },
        )
    } else if orig.branch_name() == Some(receipt.branch.as_str()) {
        (receipt.branch.clone(), CheckoutPlan::KeepCurrent)
    } else {
        (
            receipt.branch.clone(),
            CheckoutPlan::CheckoutExistingBranch {
                branch: receipt.branch.clone(),
                detach_holder: None,
            },
        )
    };

    let relocated_cep = orig.short_name != receipt.cep && !(orig.is_main && receipt.cep == "main");
    if relocated_cep || receipt.status == RunStatus::Paused || receipt.paused_stash_sha.is_some() {
        if let Err(err) = crate::agent::copy_or_migrate_session_for_continuation(
            &ctx.config,
            receipt,
            &receipt.session_path,
            &orig.path,
        ) {
            eprintln!(
                "Warning: failed to migrate session for '{}': {}",
                receipt.run_id, err
            );
        }
    }

    let prior_lock_reason = orig.locked.clone();
    let reason = format!(
        "saisonnier:resume:{} ({})",
        receipt.run_id, effective_branch
    );
    if was_already_owned {
        if prior_lock_reason.as_deref() != Some(reason.as_str()) {
            let _ = unlock_worktree(&ctx.git, &orig.path);
            lock_worktree(&ctx.git, &orig.path, Some(&reason))?;
        }
    } else {
        lock_worktree(&ctx.git, &orig.path, Some(&reason))?;
    }

    let checkout_res: Result<()> = (|| {
        match plan {
            CheckoutPlan::KeepCurrent => {}
            CheckoutPlan::CheckoutExistingBranch {
                ref branch,
                ref detach_holder,
            } => {
                if let Some(holder_path) = detach_holder {
                    detach_worktree_head(&ctx.git, holder_path)?;
                }
                checkout_branch_in_worktree(&ctx.git, &orig.path, branch, false, None)?;
            }
            CheckoutPlan::CreateBranch {
                ref branch,
                ref start_point,
            } => {
                checkout_branch_in_worktree(&ctx.git, &orig.path, branch, true, Some(start_point))?;
            }
            CheckoutPlan::CheckoutDetached { ref target_ref } => {
                checkout_detached_in_worktree(&ctx.git, &orig.path, target_ref)?;
            }
        }
        Ok(())
    })();

    if let Err(err) = checkout_res {
        let _ = unlock_worktree(&ctx.git, &orig.path);
        if was_already_owned {
            if let Some(ref prev_reason) = prior_lock_reason {
                let _ = lock_worktree(&ctx.git, &orig.path, Some(prev_reason));
            }
        }
        return Err(err);
    }

    let mut applied_stash = false;
    let mut clear_paused_stash = false;
    if receipt.status == RunStatus::Paused || receipt.paused_stash_sha.is_some() {
        match apply_paused_worktree_snapshot(
            &ctx.git,
            &orig.path,
            &receipt.run_id,
            receipt.paused_stash_sha.as_deref(),
        ) {
            Ok(applied) => {
                applied_stash = applied;
                clear_paused_stash = true;
            }
            Err(err) => {
                eprintln!(
                    "Warning: failed to restore paused worktree snapshot for '{}': {}",
                    receipt.run_id, err
                );
            }
        }
    }

    receipt.branch = effective_branch;
    Ok(ClaimedResumeWorktree {
        cep: orig_owned,
        applied_stash,
        clear_paused_stash,
        claimed_new_lock: !was_already_owned,
        previous_lock: prior_lock_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::EffectiveConfig, store::VignobleStore};
    use git_core::{
        worktree::{add_worktree_branch, add_worktree_detached, worktree_head_sha},
        WorktreeHead,
    };
    use std::fs;
    use std::path::Path;

    fn init_test_repo(repo_dir: &Path) -> GitRunner {
        fs::create_dir_all(repo_dir).unwrap();
        let git = GitRunner::new(repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        git.git(&["add", "README.md"]).unwrap();
        git.git(&["commit", "-m", "initial"]).unwrap();
        git
    }

    #[test]
    fn test_select_or_claim_cep_for_resume_recreates_missing_local_branch_at_end_sha_by_default() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        let base_sha = git.git(&["rev-parse", "main"]).unwrap();

        let syrah_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &syrah_dir, "feat/deleted", true, Some("main")).unwrap();
        fs::write(syrah_dir.join("feature.txt"), "feature work\n").unwrap();
        let syrah_str = syrah_dir.to_string_lossy();
        git.git(&["-C", syrah_str.as_ref(), "add", "feature.txt"])
            .unwrap();
        git.git(&["-C", syrah_str.as_ref(), "commit", "-m", "feature commit"])
            .unwrap();
        let end_sha = worktree_head_sha(&git, &syrah_dir).unwrap();
        assert_ne!(end_sha, base_sha);

        detach_worktree_head(&git, &syrah_dir).unwrap();
        git.git(&["branch", "-D", "feat/deleted"]).unwrap();
        assert!(!git.branch_exists("feat/deleted", None));

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();
        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir.clone(),
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::load_with_context(&repo_dir, Some(&repo_dir), None, None)
                .unwrap(),
        };

        let mut receipt = RunReceipt::sample_for_test(
            "20261202-010000-deleted",
            "syrah",
            "feat/deleted",
            RunStatus::Completed,
        );
        receipt.base = Some("main".to_string());
        receipt.start_sha = base_sha;
        receipt.end_sha = Some(end_sha.clone());
        store.write_receipt(&receipt).unwrap();

        let worktrees = list_worktrees(&git).unwrap();
        // Default options (recreate_branch == false, allow_interactive == false) recreate the deleted branch at end_sha.
        let claimed = select_or_claim_cep_for_resume(
            &ctx,
            &worktrees,
            &mut receipt,
            &ResumeBranchOptions::default(),
        )
        .unwrap();
        assert_eq!(claimed.cep.short_name, "syrah");
        assert!(git.branch_exists("feat/deleted", None));
        assert_eq!(git.git(&["rev-parse", "feat/deleted"]).unwrap(), end_sha);
        let after = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        assert_eq!(after.branch_name(), Some("feat/deleted"));
    }

    #[test]
    fn test_select_or_claim_cep_for_resume_auto_detaches_clean_linked_cep_and_supports_detach_holder_on_main(
    ) {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);

        let syrah_dir = tmp.path().join("syrah");
        add_worktree_detached(&git, &syrah_dir, Some("main")).unwrap();

        let merlot_dir = tmp.path().join("merlot");
        add_worktree_branch(&git, &merlot_dir, "feat/held", true, Some("main")).unwrap();

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();
        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir.clone(),
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::load_with_context(&repo_dir, Some(&repo_dir), None, None)
                .unwrap(),
        };

        // 1. Clean unlocked linked cep `merlot` holding `feat/held` is auto-detached without flags.
        let mut receipt = RunReceipt::sample_for_test(
            "20261202-020000-held",
            "syrah",
            "feat/held",
            RunStatus::Completed,
        );
        store.write_receipt(&receipt).unwrap();

        let worktrees = list_worktrees(&git).unwrap();
        let claimed = select_or_claim_cep_for_resume(
            &ctx,
            &worktrees,
            &mut receipt,
            &ResumeBranchOptions::default(),
        )
        .unwrap();
        assert_eq!(claimed.cep.short_name, "syrah");
        let after_linked = list_worktrees(&git).unwrap();
        let merlot_wt = after_linked
            .iter()
            .find(|w| w.short_name == "merlot")
            .unwrap();
        let syrah_wt = after_linked
            .iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        assert_eq!(merlot_wt.head, WorktreeHead::Detached);
        assert_eq!(syrah_wt.branch_name(), Some("feat/held"));

        // Release syrah and check out `feat/held` in the clean, unlocked `main` worktree.
        release_worktree_to_pool(&git, &syrah_dir, "syrah", false).unwrap();
        git.git(&["checkout", "feat/held"]).unwrap();

        // 2. `--detach-holder` detaches clean unlocked `main` worktree and checks out `feat/held` in `syrah`.
        let worktrees_main = list_worktrees(&git).unwrap();
        let opts = ResumeBranchOptions::from_cli(&ResumeArgs {
            detach_holder: true,
            ..Default::default()
        });
        assert!(opts.detach_holder);
        let claimed_main =
            select_or_claim_cep_for_resume(&ctx, &worktrees_main, &mut receipt, &opts).unwrap();
        assert_eq!(claimed_main.cep.short_name, "syrah");
        let after_main = list_worktrees(&git).unwrap();
        let main_wt = after_main.iter().find(|w| w.is_main).unwrap();
        let syrah_wt2 = after_main.iter().find(|w| w.short_name == "syrah").unwrap();
        assert_eq!(main_wt.head, WorktreeHead::Detached);
        assert_eq!(syrah_wt2.branch_name(), Some("feat/held"));

        // 3. When a receipt's status is non-`Running` (`Cancelled` / `Failed`) while its `tmux` session
        //    is still alive, `execute_with_options_and_program` heals the receipt to `Running`,
        //    best-effort re-locks `syrah` on `feat/held`, restores `🤖`, and attaches without killing or respawning.
        #[cfg(unix)]
        {
            use git_core::worktree::{clear_agent_marker, get_agent_marker};
            use std::os::unix::fs::PermissionsExt;

            unlock_worktree(&git, &syrah_dir).unwrap();
            clear_agent_marker(&git, "syrah").unwrap();

            let tmux_log = tmp.path().join("resume-tmux.log");
            let fake_tmux = tmp.path().join("fake-resume-tmux.sh");
            fs::write(
                &fake_tmux,
                format!(
                    concat!(
                        "#!/bin/sh\n",
                        "printf '%s\\n' \"$*\" >> '{log}'\n",
                        "while [ $# -gt 0 ]; do\n",
                        "  case \"$1\" in -L|-f|-S) shift 2 ;; -V) echo 'tmux 3.4'; exit 0 ;; *) break ;; esac\n",
                        "done\n",
                        "subcmd=\"$1\"; shift\n",
                        "case \"$subcmd\" in\n",
                        "  has-session) exit 0 ;;\n",
                        "  list-panes) printf '0\\tsaisonnier exec\\n'; exit 0 ;;\n",
                        "  *) exit 0 ;;\n",
                        "esac\n",
                    ),
                    log = tmux_log.display()
                ),
            )
            .unwrap();
            let mut perms = fs::metadata(&fake_tmux).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_tmux, perms).unwrap();

            let live_run_id = "20261204-030000-liveheal";
            let mut desync_receipt = RunReceipt::sample_for_test(
                live_run_id,
                "syrah",
                "feat/held",
                RunStatus::Cancelled,
            );
            desync_receipt.tmux_session = format!("saisonnier-{}", live_run_id);
            desync_receipt.finished_at = Some("2026-12-04T03:01:00Z".to_string());
            desync_receipt.exit_code = Some(130);
            desync_receipt.seen = false;
            store.write_receipt(&desync_receipt).unwrap();

            execute_with_options_and_program(
                &ctx,
                &ResumeArgs {
                    run_id: Some(live_run_id.to_string()),
                    tmux: true,
                    detach: true,
                    ..Default::default()
                },
                &ResumeBranchOptions::default(),
                fake_tmux.as_os_str(),
            )
            .unwrap();

            let healed = store.read_receipt(live_run_id).unwrap();
            assert_eq!(healed.status, RunStatus::Running);
            assert!(healed.finished_at.is_none());
            assert!(healed.exit_code.is_none());
            assert!(healed.seen);

            let syrah_healed = list_worktrees(&git)
                .unwrap()
                .into_iter()
                .find(|w| w.short_name == "syrah")
                .unwrap();
            assert_eq!(
                syrah_healed.locked.as_deref(),
                Some("saisonnier:20261204-030000-liveheal (feat/held)")
            );
            assert_eq!(
                get_agent_marker(&git, "syrah").as_deref(),
                Some(AGENT_WORKING_SYMBOL)
            );

            let logged = fs::read_to_string(&tmux_log).unwrap();
            assert!(!logged.contains("kill-session"));
            assert!(!logged.contains("new-session"));
            assert!(
                logged.contains("attach-session -t =saisonnier-20261204-030000-liveheal")
                    || logged.contains("switch-client -t =saisonnier-20261204-030000-liveheal"),
                "expected attach-session or switch-client in:\n{logged}"
            );

            // With `no_attach: true`, healing still persists without invoking attach-session or switch-client.
            let _ = fs::remove_file(&tmux_log);
            unlock_worktree(&git, &syrah_dir).unwrap();
            clear_agent_marker(&git, "syrah").unwrap();
            desync_receipt.status = RunStatus::Failed;
            desync_receipt.seen = false;
            store.write_receipt(&desync_receipt).unwrap();

            execute_with_options_and_program(
                &ctx,
                &ResumeArgs {
                    run_id: Some(live_run_id.to_string()),
                    tmux: true,
                    no_attach: true,
                    ..Default::default()
                },
                &ResumeBranchOptions::default(),
                fake_tmux.as_os_str(),
            )
            .unwrap();

            let healed_no_attach = store.read_receipt(live_run_id).unwrap();
            assert_eq!(healed_no_attach.status, RunStatus::Running);
            assert!(healed_no_attach.seen);
            let logged_no_attach = fs::read_to_string(&tmux_log).unwrap();
            assert!(!logged_no_attach.contains("attach-session"));
            assert!(!logged_no_attach.contains("switch-client"));
        }
    }
}
