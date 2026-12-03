use crate::{
    commands::{
        exec, is_worktree_owned_by_run, reconcile_running_receipts, resolve_default_resume_target,
        resolve_run_target, ExecutionContext,
    },
    parcelle,
    store::{RunReceipt, RunStatus},
    tmux,
};
use anyhow::{anyhow, bail, Context, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use dialoguer::{console::Term, theme::ColorfulTheme, Input, Select};
use git_core::{
    worktree::{
        apply_paused_worktree_snapshot, checkout_branch_in_worktree, checkout_detached_in_worktree,
        delete_paused_worktree_ref, detach_worktree_head, is_worktree_dirty, list_worktrees,
        lock_worktree, release_worktree_to_pool, unlock_worktree,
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

    /// Recreate the run's original branch at its commit if the branch was deleted locally
    #[arg(long = "recreate-branch")]
    pub recreate_branch: bool,

    /// Resume on detached HEAD in the run's original worktree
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
            detach_holder: false,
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
        if args.recreate_branch {
            forwarded.push("--recreate-branch".to_string());
        }
        if args.detach {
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
        if receipt.status == RunStatus::Running {
            if !args.no_attach && !is_running_session_interactive(&ctx.git, &receipt) {
                if !receipt.seen {
                    receipt.seen = true;
                    ctx.store.write_receipt(&receipt)?;
                }
                (receipt, None, None, None, true)
            } else if !args.no_attach
                && !receipt.tmux_session.is_empty()
                && tmux::is_session_alive_with_program(tmux_bin, &receipt.tmux_session)
            {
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
            let claimed =
                select_or_claim_cep_for_resume(ctx, &worktrees, &mut receipt, branch_opts)?;

            // Resume mutates the receipt in place and retains start_sha from the initial run.
            // Post-resume status classification compares final end_sha against that original start_sha.
            receipt.cep = claimed.cep.short_name.clone();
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
                rollback_failed_resume_spawn(ctx, &prev_receipt, &claimed);
                return Err(err);
            }
            (receipt, Some(prev_receipt), Some(claimed), None, false)
        }
    };

    if follow_oneshot_logs {
        eprintln!(
            "{}Following live logs for one-shot run {} in worktree {} (Ctrl-C to stop following)",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&receipt.run_id, "cyan"),
            color_str(&receipt.cep, "green")
        );
        return crate::commands::logs::execute(
            ctx,
            &crate::commands::logs::LogsArgs {
                run_id: receipt.run_id,
                follow: true,
                lines: None,
                raw: false,
                parcelle: None,
            },
        );
    }

    if let Some(session) = attach_session {
        eprintln!(
            "{}Attaching to running session {} in worktree {} ({})",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&receipt.run_id, "cyan"),
            color_str(&receipt.cep, "green"),
            session
        );
        tmux::configure_session_with_program(tmux_bin, &session, &receipt.cep, &receipt.branch);
        return tmux::attach_and_print_detach_notice(&session, &receipt.cep);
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
            tmux::attach_and_print_detach_notice(&receipt.tmux_session, &receipt.cep)?;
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

pub fn short_sha_for_ref(git: &GitRunner, target_ref: &str) -> String {
    git.git(&["rev-parse", "--short=7", target_ref])
        .unwrap_or_else(|_| target_ref.chars().take(7).collect())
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
        None if receipt.status != RunStatus::Paused && receipt.paused_stash_sha.is_none() => {
            bail!(
                "Cannot resume '{}': worktree '{}' no longer exists (session history is bound to its worktree path). Recreate it with 'cep create {}'.",
                receipt.run_id,
                receipt.cep,
                receipt.cep
            );
        }
        _ => {
            let mut free_ceps = crate::commands::tick::find_free_ceps(ctx)?;
            if free_ceps.is_empty() {
                if let Some(wt) = orig_candidate {
                    let lock_reason = wt.locked.as_deref().unwrap_or("locked");
                    bail!(
                        "Cannot resume '{}': worktree '{}' is currently claimed ({}) and no other free cep worktrees are available.",
                        receipt.run_id,
                        receipt.cep,
                        lock_reason
                    );
                }
                bail!(
                    "Cannot resume '{}': worktree '{}' no longer exists and no free cep worktrees are available.",
                    receipt.run_id,
                    receipt.cep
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

        if opts.detach_holder {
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
            let mut items = vec![format!("Resume on detached HEAD at '{}'", receipt.branch)];
            if holder_can_detach {
                items.push(format!(
                    "Detach '{}' and check out '{}' in '{}'",
                    holder.short_name, receipt.branch, orig.short_name
                ));
            }
            items.push(format!("Create a new branch from '{}'...", receipt.branch));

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
                (
                    receipt.branch.clone(),
                    CheckoutPlan::CheckoutDetached {
                        target_ref: receipt.branch.clone(),
                    },
                )
            } else if holder_can_detach && choice == 1 {
                (
                    receipt.branch.clone(),
                    CheckoutPlan::CheckoutExistingBranch {
                        branch: receipt.branch.clone(),
                        detach_holder: Some(holder.path.clone()),
                    },
                )
            } else {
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
        } else {
            bail!(
                "Cannot resume '{}': branch '{}' is currently checked out in worktree '{}'. Pass '--detach' to resume on detached HEAD or '-b <new-branch>' to create a new branch.",
                receipt.run_id,
                receipt.branch,
                holder.short_name
            );
        }
    } else if !branch_exists_locally {
        // Case D: `receipt.branch` no longer exists locally
        let target_ref = resolve_resume_commit_ref(&ctx.git, receipt);
        let short_sha = short_sha_for_ref(&ctx.git, &target_ref);

        if opts.recreate_branch {
            (
                receipt.branch.clone(),
                CheckoutPlan::CreateBranch {
                    branch: receipt.branch.clone(),
                    start_point: target_ref,
                },
            )
        } else if is_interactive_terminal(opts.allow_interactive) {
            let items = vec![
                format!("Recreate branch '{}' at {}", receipt.branch, short_sha),
                format!("Resume on detached HEAD at {}", short_sha),
                format!("Create a new branch at {}...", short_sha),
            ];
            let prompt = format!(
                "Branch '{}' for run '{}' no longer exists locally. How would you like to resume?",
                receipt.branch, receipt.run_id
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
                    CheckoutPlan::CreateBranch {
                        branch: receipt.branch.clone(),
                        start_point: target_ref,
                    },
                ),
                1 => (
                    receipt.branch.clone(),
                    CheckoutPlan::CheckoutDetached { target_ref },
                ),
                _ => {
                    let new_branch = prompt_new_branch_name()?;
                    build_new_branch_plan(
                        &ctx.git,
                        worktrees,
                        orig,
                        &receipt.run_id,
                        &new_branch,
                        &target_ref,
                    )?
                }
            }
        } else {
            bail!(
                "Cannot resume '{}': branch '{}' for run '{}' no longer exists locally. Pass '--recreate-branch' to recreate it at {}, '--detach' to resume on detached HEAD, or '-b <new-branch>' to create a new branch.",
                receipt.run_id,
                receipt.branch,
                receipt.run_id,
                short_sha
            );
        }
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
