use crate::{
    commands::{
        tick::{self, TickArgs},
        ExecutionContext,
    },
    config::CommandSpec,
    store::{format_labels_env, now_iso8601_utc, RunReceipt, RunStatus},
    template::{build_command, is_valid_env_var_name, render_placeholders, TemplateVars},
    tmux,
};
use anyhow::{anyhow, bail, Context, Result};
use clap::Args;
use cli_core::ui::{AGENT_WAITING_SYMBOL, AGENT_WARNING_SYMBOL, AGENT_WORKING_SYMBOL};
use git_core::worktree::{
    clear_agent_marker, detach_worktree_head_with_retry, get_pause_request, is_worktree_dirty,
    list_worktrees, set_agent_marker, snapshot_and_clean_worktree, unlock_worktree,
    worktree_head_sha,
};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Args, Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecArgs {
    /// Run ID to execute
    pub run_id: String,

    /// Propagate inline mode when triggering the post-release tick
    #[arg(long = "inline", hide = true)]
    pub inline: bool,

    /// Execute the profile's resume command instead of its run command
    #[arg(long = "resume", hide = true)]
    pub resume: bool,

    /// Execute the profile's interactive command in the terminal / tmux pane
    #[arg(long = "interactive", hide = true)]
    pub interactive: bool,

    /// Override model when resuming the session
    #[arg(short = 'm', long = "model", hide = true)]
    pub model: Option<String>,
}

pub fn execute(ctx: &ExecutionContext, args: &ExecArgs) -> Result<()> {
    execute_with_args(ctx, args)
}

pub fn execute_run(ctx: &ExecutionContext, run_id: &str, inline: bool) -> Result<()> {
    execute_with_args(
        ctx,
        &ExecArgs {
            run_id: run_id.to_string(),
            inline,
            resume: false,
            interactive: false,
            model: None,
        },
    )
}

fn execute_with_args(ctx: &ExecutionContext, args: &ExecArgs) -> Result<()> {
    let run_id = &args.run_id;
    let inline = ExecutionContext::should_run_inline(args.inline);
    let mut receipt = ctx.store.read_receipt(run_id)?;
    let is_interactive = args.interactive || receipt.interactive;

    let worktrees = list_worktrees(&ctx.git)?;
    let cep = worktrees
        .iter()
        .find(|wt| wt.short_name == receipt.cep)
        .ok_or_else(|| anyhow!("Worktree '{}' not found for run '{}'", receipt.cep, run_id))?;

    let profile = ctx.config.profiles.get(&receipt.profile).ok_or_else(|| {
        anyhow!(
            "Profile '{}' not found in configuration for run '{}'",
            receipt.profile,
            run_id
        )
    })?;
    let cmd_spec = if args.resume {
        profile.resume.as_ref().ok_or_else(|| {
            anyhow!(
                "Profile '{}' does not define a 'resume' command.",
                receipt.profile
            )
        })?
    } else if is_interactive && (receipt.continue_from.is_some() || receipt.turns.len() > 1) {
        profile
            .resume
            .as_ref()
            .or(profile.interactive.as_ref())
            .or(profile.run.as_ref())
            .ok_or_else(|| {
                anyhow!(
                    "Profile '{}' has no 'resume', 'interactive', or 'run' command configured",
                    receipt.profile
                )
            })?
    } else if is_interactive {
        profile
            .interactive
            .as_ref()
            .or(profile.resume.as_ref())
            .or(profile.run.as_ref())
            .ok_or_else(|| {
                anyhow!(
                    "Profile '{}' has no 'interactive', 'resume', or 'run' command configured",
                    receipt.profile
                )
            })?
    } else {
        profile.run.as_ref().ok_or_else(|| {
            anyhow!(
                "Profile '{}' has no 'run' command configured",
                receipt.profile
            )
        })?
    };

    let pre_run_session_raw = crate::agent::resolve_session_jsonl_path(&ctx.config, &receipt)
        .and_then(|p| fs::read_to_string(p).ok());

    let raw_prompt = if args.resume {
        if pre_run_session_raw.is_some() {
            String::new()
        } else {
            fs::read_to_string(&receipt.prompt_file)
                .ok()
                .unwrap_or_default()
        }
    } else if is_interactive {
        fs::read_to_string(&receipt.prompt_file)
            .ok()
            .unwrap_or_default()
    } else {
        fs::read_to_string(&receipt.prompt_file).with_context(|| {
            format!(
                "Failed to read prompt file {}",
                receipt.prompt_file.display()
            )
        })?
    };

    let parent_receipt_and_prompt = if receipt.turns.len() < 2 {
        receipt
            .continue_from
            .as_deref()
            .and_then(|parent_id| ctx.store.read_receipt(parent_id).ok())
            .map(|parent| {
                let parent_prompt = fs::read_to_string(&parent.prompt_file).unwrap_or_default();
                (parent, parent_prompt)
            })
    } else {
        None
    };

    let prompt = build_execution_prompt(
        &raw_prompt,
        args.resume || is_interactive,
        pre_run_session_raw.is_some(),
        &receipt,
        parent_receipt_and_prompt
            .as_ref()
            .map(|(p, text)| (p, text.as_str())),
        &cep.path,
    );

    let initial_marker = if args.resume || (is_interactive && prompt.is_empty()) {
        AGENT_WAITING_SYMBOL
    } else {
        AGENT_WORKING_SYMBOL
    };
    set_agent_marker(&ctx.git, &receipt.cep, initial_marker)?;

    if receipt.tmux_session.is_empty() && receipt.pid.is_none() {
        receipt.pid = Some(std::process::id());
        ctx.store.write_receipt(&receipt)?;
    }

    let resolved_model = ctx.config.resolve_model(
        &receipt.profile,
        receipt.model.as_deref(),
        args.model.as_deref(),
    );

    let pre_run_failed_code = if let Some(ref spec) = ctx.config.hooks.pre_run {
        match execute_hook(
            ctx,
            "pre_run",
            spec,
            &receipt,
            &cep.path,
            resolved_model.as_deref(),
            inline,
        ) {
            Ok(0) => {
                if let Ok(mut latest) = ctx.store.read_receipt(run_id) {
                    if latest.status == RunStatus::Cancelled {
                        if latest.pid.take().is_some() {
                            let _ = ctx.store.write_receipt(&latest);
                        }
                        return Ok(());
                    }
                    if latest.status == RunStatus::Paused
                        || latest.pause_requested
                        || get_pause_request(&ctx.git, &receipt.cep).as_deref()
                            == Some(run_id.as_str())
                    {
                        let _lock = ctx.store.acquire_tick_lock()?;
                        let _ = crate::commands::hold::finalize_paused_run(ctx, run_id);
                        return Ok(());
                    }
                    receipt.title = latest.title;
                    receipt.labels = latest.labels;
                    receipt.seen = receipt.seen || latest.seen;
                    receipt.pr_urls = latest.pr_urls;
                    if latest.paused_stash_sha.is_some() {
                        receipt.paused_stash_sha = latest.paused_stash_sha;
                    }
                    if latest.turns.len() > receipt.turns.len() {
                        receipt.turns = latest.turns;
                        receipt.prompt_file = latest.prompt_file;
                        receipt.log_path = latest.log_path;
                    }
                }
                None
            }
            Ok(code) => {
                if let Ok(latest) = ctx.store.read_receipt(run_id) {
                    if latest.status == RunStatus::Paused
                        || latest.pause_requested
                        || get_pause_request(&ctx.git, &receipt.cep).as_deref()
                            == Some(run_id.as_str())
                    {
                        let _lock = ctx.store.acquire_tick_lock()?;
                        let _ = crate::commands::hold::finalize_paused_run(ctx, run_id);
                        return Ok(());
                    }
                }
                let msg = format!(
                    "Error: lifecycle hook 'pre_run' for run '{}' exited with code {}\n",
                    receipt.run_id, code
                );
                eprint!("{}", msg);
                append_to_log_file(&receipt.log_path, msg.as_bytes());
                Some(code)
            }
            Err(err) => {
                let msg = format!(
                    "Error: lifecycle hook 'pre_run' for run '{}' failed to execute: {}\n",
                    receipt.run_id, err
                );
                eprint!("{}", msg);
                append_to_log_file(&receipt.log_path, msg.as_bytes());
                Some(127)
            }
        }
    } else {
        None
    };

    let exit_code = if let Some(failed_code) = pre_run_failed_code {
        failed_code
    } else {
        let labels_env = format_labels_env(&receipt.labels);
        let exit_code_str = receipt.exit_code.map(|c| c.to_string()).unwrap_or_default();
        let end_sha_str = receipt.end_sha.as_deref().unwrap_or("");
        let base_str = receipt.base.as_deref().unwrap_or("");
        let vars = TemplateVars {
            run_id: &receipt.run_id,
            task_id: &receipt.task_id,
            status: receipt.status.as_str(),
            prompt_file: &receipt.prompt_file,
            log_path: &receipt.log_path,
            branch: &receipt.branch,
            base: base_str,
            cep: &receipt.cep,
            path: &cep.path,
            start_sha: &receipt.start_sha,
            end_sha: end_sha_str,
            exit_code: &exit_code_str,
            session_path: &receipt.session_path,
            session_id: &receipt.session_id,
            model: resolved_model.as_deref().unwrap_or(""),
            labels: &labels_env,
        };

        let mut cmd = build_command(cmd_spec, &vars)?;
        if let Some(updated_path) = prepend_suite_bin_dirs_to_path() {
            cmd.env("PATH", updated_path);
        }
        for (key, val) in &profile.env {
            if !is_valid_env_var_name(key) {
                bail!("Invalid environment variable name '{}' in profile env", key);
            }
            cmd.env(key, render_placeholders(val, &vars));
        }
        cmd.env("VIGNOBLE_SAISONNIER", "1")
            .env_remove("VIGNOBLE_SAISONNIER_INTERNAL")
            .env_remove("CLICOLOR_FORCE")
            .env("SAISONNIER_RUN_ID", &receipt.run_id)
            .env("SAISONNIER_TASK_ID", &receipt.task_id)
            .env("SAISONNIER_STATUS", receipt.status.as_str())
            .env("SAISONNIER_PROMPT", &prompt)
            .env("SAISONNIER_PROMPT_FILE", &receipt.prompt_file)
            .env("SAISONNIER_LOG_PATH", &receipt.log_path)
            .env("SAISONNIER_SESSION_PATH", &receipt.session_path)
            .env("SAISONNIER_SESSION_ID", &receipt.session_id)
            .env("SAISONNIER_CEP", &receipt.cep)
            .env("SAISONNIER_WORKTREE_PATH", &cep.path)
            .env("SAISONNIER_BRANCH", &receipt.branch)
            .env("SAISONNIER_BASE", base_str)
            .env("SAISONNIER_START_SHA", &receipt.start_sha)
            .env("SAISONNIER_END_SHA", end_sha_str)
            .env("SAISONNIER_EXIT_CODE", &exit_code_str)
            .env("SAISONNIER_LABELS", &labels_env);
        if let Some(ref model) = resolved_model {
            cmd.env("SAISONNIER_MODEL", model);
        } else {
            cmd.env_remove("SAISONNIER_MODEL");
        }
        if let Some(parent_id) = resolve_continue_from_env(&receipt, pre_run_session_raw.is_some())
        {
            cmd.env("SAISONNIER_CONTINUE_FROM", parent_id);
        } else {
            cmd.env_remove("SAISONNIER_CONTINUE_FROM");
        }

        if args.resume || is_interactive {
            if !receipt.tmux_session.is_empty() {
                tmux::configure_session(&receipt.tmux_session, &receipt.cep, &receipt.branch);
            }
            cmd.stdin(Stdio::inherit())
                .stdout(Stdio::inherit())
                .stderr(Stdio::inherit());
            match cmd.status() {
                Ok(status) => status.code().unwrap_or(-1),
                Err(_) => 127,
            }
        } else {
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());

            if let Some(parent) = receipt.log_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let log_file = File::create(&receipt.log_path).with_context(|| {
                format!("Failed to create log file {}", receipt.log_path.display())
            })?;
            let shared_log = Arc::new(Mutex::new(log_file));

            let spawn_result = cmd.spawn();
            let code = match spawn_result {
                Ok(mut child) => {
                    let stdout_pipe = child.stdout.take();
                    let stderr_pipe = child.stderr.take();

                    let log_out = Arc::clone(&shared_log);
                    let out_handle = stdout_pipe
                        .map(|pipe| thread::spawn(move || tee_stream(pipe, log_out, false)));

                    let log_err = Arc::clone(&shared_log);
                    let err_handle = stderr_pipe
                        .map(|pipe| thread::spawn(move || tee_stream(pipe, log_err, true)));

                    let status = child
                        .wait()
                        .context("Failed while waiting for agent child process")?;

                    if let Some(h) = out_handle {
                        let _ = h.join();
                    }
                    if let Some(h) = err_handle {
                        let _ = h.join();
                    }

                    status.code().unwrap_or(-1)
                }
                Err(err) => {
                    if let Ok(mut f) = shared_log.lock() {
                        let _ = writeln!(f, "Failed to spawn agent process: {}", err);
                    }
                    127
                }
            };

            drop(shared_log);
            code
        }
    };

    let end_sha = worktree_head_sha(&ctx.git, &cep.path).ok();
    let dirty = is_worktree_dirty(&ctx.git, &cep.path).unwrap_or(true);

    let session_raw = crate::agent::resolve_session_jsonl_path(&ctx.config, &receipt)
        .and_then(|p| fs::read_to_string(p).ok());
    if let Some(ref raw) = session_raw {
        if let Some(minted_id) = crate::agent::extract_session_id_from_jsonl(raw) {
            receipt.session_id = minted_id;
        }
    }

    let session_updated = session_raw != pre_run_session_raw;
    let has_formatted_session = session_raw
        .as_deref()
        .map(|raw| !crate::agent::format_session_jsonl(raw).trim().is_empty())
        .unwrap_or(false);

    if pre_run_failed_code.is_none()
        && (args.resume || is_interactive)
        && !receipt.tmux_session.is_empty()
        && (!has_formatted_session || (exit_code != 0 && !session_updated))
    {
        if let Some(captured) = tmux::capture_pane_scrollback(&receipt.tmux_session) {
            persist_captured_session_log(
                &receipt.log_path,
                &captured,
                args.resume,
                is_interactive,
                has_formatted_session,
                exit_code,
                session_updated,
            );
        }
    }

    let trailing_session_summary = session_raw
        .as_deref()
        .and_then(crate::agent::extract_trailing_assistant_summary_from_session_jsonl);
    let fallback_session_summary = session_raw
        .as_deref()
        .and_then(crate::agent::extract_summary_from_session_jsonl);
    let log_summary = extract_log_summary(&receipt.log_path);

    let summary = select_run_summary(
        exit_code,
        session_updated,
        trailing_session_summary,
        fallback_session_summary,
        log_summary,
        receipt.summary.take(),
    );

    {
        let _lock = ctx.store.acquire_tick_lock()?;
        if let Ok(mut latest) = ctx.store.read_receipt(run_id) {
            if latest.status == RunStatus::Cancelled {
                if latest.pid.take().is_some() {
                    let _ = ctx.store.write_receipt(&latest);
                }
                return Ok(());
            }
            if latest.status == RunStatus::Paused
                || latest.pause_requested
                || get_pause_request(&ctx.git, &receipt.cep).as_deref() == Some(run_id.as_str())
            {
                let _ = crate::commands::hold::finalize_paused_run(ctx, run_id);
                return Ok(());
            }
            receipt.title = latest.title;
            receipt.labels = latest.labels;
            receipt.seen = receipt.seen || latest.seen;
            receipt.pr_urls = latest.pr_urls;
            if latest.paused_stash_sha.is_some() {
                receipt.paused_stash_sha = latest.paused_stash_sha;
            }
            if latest.turns.len() > receipt.turns.len() {
                receipt.turns = latest.turns;
                receipt.prompt_file = latest.prompt_file;
                receipt.log_path = latest.log_path;
            }
        }

        let finished_at = now_iso8601_utc();
        let turn_status = receipt
            .active_turn_mut()
            .map(|turn| {
                RunReceipt::classify_completion_status(
                    &turn.start_sha,
                    end_sha.as_deref(),
                    exit_code,
                    dirty,
                )
            })
            .unwrap_or_else(|| {
                RunReceipt::classify_completion_status(
                    &receipt.start_sha,
                    end_sha.as_deref(),
                    exit_code,
                    dirty,
                )
            });
        receipt.finalize_active_turn(
            turn_status,
            end_sha.clone(),
            Some(finished_at.clone()),
            Some(exit_code),
            summary.clone(),
        );
        receipt.finished_at = Some(finished_at);
        receipt.exit_code = Some(exit_code);
        receipt.end_sha = end_sha.clone();
        receipt.summary = summary;
        receipt.seen = receipt.seen || args.resume;
        // Exit code 0 with no dirty files and no commits since start_sha maps to NoChanges.
        // Non-zero exit codes map to Failed even when 0 session turns occurred.
        receipt.status = RunReceipt::classify_completion_status(
            &receipt.start_sha,
            end_sha.as_deref(),
            exit_code,
            dirty,
        );
        crate::agent::sync_receipt_pr_urls(&ctx.config, &ctx.git, &mut receipt);
        ctx.store.write_receipt(&receipt)?;
    }

    run_terminal_hooks(
        ctx,
        &mut receipt,
        &cep.path,
        resolved_model.as_deref(),
        inline,
    );

    let worktree_released = finalize_post_hook_worktree_release(ctx, &mut receipt)?;
    if receipt.status == RunStatus::Cancelled {
        return Ok(());
    }

    run_post_release_tick_if_needed(ctx, inline, args.inline, worktree_released)?;

    if exit_code == 0 || (inline && !args.resume) {
        Ok(())
    } else {
        bail!(
            "Run '{}' failed with exit code {}",
            receipt.run_id,
            exit_code
        );
    }
}

thread_local! {
    static INLINE_POST_RELEASE_TICK_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) struct InlinePostReleaseTickGuard {
    prev_depth: usize,
}

impl Drop for InlinePostReleaseTickGuard {
    fn drop(&mut self) {
        INLINE_POST_RELEASE_TICK_DEPTH.with(|cell| cell.set(self.prev_depth));
    }
}

#[cfg(test)]
pub(crate) fn inline_post_release_tick_depth() -> usize {
    INLINE_POST_RELEASE_TICK_DEPTH.with(|cell| cell.get())
}

pub(crate) fn try_enter_inline_post_release_tick() -> Option<InlinePostReleaseTickGuard> {
    INLINE_POST_RELEASE_TICK_DEPTH.with(|cell| {
        let depth = cell.get();
        if depth >= 1 {
            None
        } else {
            cell.set(depth + 1);
            Some(InlinePostReleaseTickGuard { prev_depth: depth })
        }
    })
}

pub(crate) fn run_post_release_tick_if_needed(
    ctx: &ExecutionContext,
    inline: bool,
    args_inline: bool,
    worktree_released: bool,
) -> Result<bool> {
    if !worktree_released {
        return Ok(false);
    }
    if !inline && !args_inline {
        tick::execute(
            ctx,
            &TickArgs {
                model: None,
                parcelle: None,
                inline: false,
            },
        )?;
        return Ok(true);
    }

    let has_ready_tasks = ctx
        .store
        .list_tasks()
        .map(|tasks| tasks.iter().any(|t| !t.hold))
        .unwrap_or(false);
    if !has_ready_tasks {
        return Ok(false);
    }

    let Some(_guard) = try_enter_inline_post_release_tick() else {
        return Ok(false);
    };

    tick::execute(
        ctx,
        &TickArgs {
            model: None,
            parcelle: None,
            inline: true,
        },
    )?;
    Ok(true)
}

pub(crate) fn finalize_post_hook_worktree_release(
    ctx: &ExecutionContext,
    receipt: &mut RunReceipt,
) -> Result<bool> {
    let _lock = ctx.store.acquire_tick_lock()?;
    let pid_cleared = receipt.pid.take().is_some();
    let latest = ctx.store.read_receipt(&receipt.run_id).ok();
    let receipt_exists = latest.is_some();
    if let Some(mut latest_receipt) = latest {
        if latest_receipt.status == RunStatus::Cancelled {
            if latest_receipt.pid.take().is_some() || pid_cleared {
                let _ = ctx.store.write_receipt(&latest_receipt);
            }
            receipt.status = RunStatus::Cancelled;
            return Ok(false);
        }
        refresh_receipt_metadata(ctx, receipt);
    }

    let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
    let Some(owned_wt) = crate::commands::find_worktree_owned_by_run(&worktrees, receipt)
        .filter(|wt| !crate::commands::is_saisonnier_keep_lock(wt.locked.as_deref()))
    else {
        if receipt_exists && pid_cleared {
            let _ = ctx.store.write_receipt(receipt);
        }
        return Ok(false);
    };

    let still_dirty = is_worktree_dirty(&ctx.git, &owned_wt.path).unwrap_or(true);
    let can_release = if !still_dirty {
        true
    } else {
        match snapshot_and_clean_worktree(&ctx.git, &owned_wt.path, &receipt.run_id) {
            Ok(stash_sha) => {
                if let Some(sha) = stash_sha {
                    receipt.paused_stash_sha = Some(sha);
                }
                true
            }
            Err(err) => {
                let msg = format!(
                    "Warning: failed to snapshot worktree '{}' for run '{}': {}; keeping worktree locked\n",
                    owned_wt.short_name, receipt.run_id, err
                );
                eprint!("{}", msg);
                append_to_log_file(&receipt.log_path, msg.as_bytes());
                let _ = set_agent_marker(&ctx.git, &owned_wt.short_name, AGENT_WARNING_SYMBOL);
                false
            }
        }
    };

    if receipt_exists && (pid_cleared || receipt.paused_stash_sha.is_some()) {
        let _ = ctx.store.write_receipt(receipt);
    }

    if can_release {
        match detach_worktree_head_with_retry(&ctx.git, &owned_wt.path) {
            Ok(()) => {
                if let Err(err) = unlock_worktree(&ctx.git, &owned_wt.path) {
                    let msg = format!(
                        "Warning: failed to unlock worktree '{}' for run '{}': {}\n",
                        owned_wt.short_name, receipt.run_id, err
                    );
                    eprint!("{}", msg);
                    append_to_log_file(&receipt.log_path, msg.as_bytes());
                }
                if let Err(err) = clear_agent_marker(&ctx.git, &owned_wt.short_name) {
                    let msg = format!(
                        "Warning: failed to clear agent marker on '{}' for run '{}': {}\n",
                        owned_wt.short_name, receipt.run_id, err
                    );
                    eprint!("{}", msg);
                    append_to_log_file(&receipt.log_path, msg.as_bytes());
                }
                Ok(true)
            }
            Err(err) => {
                let msg = format!(
                    "Warning: failed to detach worktree '{}' for run '{}': {}\n",
                    owned_wt.short_name, receipt.run_id, err
                );
                eprint!("{}", msg);
                append_to_log_file(&receipt.log_path, msg.as_bytes());
                let _ = set_agent_marker(&ctx.git, &owned_wt.short_name, AGENT_WARNING_SYMBOL);
                Ok(false)
            }
        }
    } else {
        Ok(false)
    }
}

/// Only export `SAISONNIER_CONTINUE_FROM` when a prior session file exists on disk.
pub(crate) fn resolve_continue_from_env(
    receipt: &RunReceipt,
    has_prior_session: bool,
) -> Option<&str> {
    if has_prior_session {
        receipt
            .continue_from
            .as_deref()
            .or_else(|| (receipt.turns.len() > 1).then_some(receipt.run_id.as_str()))
    } else {
        None
    }
}

pub(crate) fn select_run_summary(
    exit_code: i32,
    session_updated: bool,
    trailing_session_summary: Option<String>,
    fallback_session_summary: Option<String>,
    log_summary: Option<String>,
    prior_summary: Option<String>,
) -> Option<String> {
    if exit_code != 0 && !session_updated {
        log_summary
            .or(prior_summary)
            .or(trailing_session_summary)
            .or(fallback_session_summary)
    } else if session_updated {
        trailing_session_summary
            .or(fallback_session_summary)
            .or(log_summary)
            .or(prior_summary)
    } else {
        prior_summary
            .or(trailing_session_summary)
            .or(fallback_session_summary)
            .or(log_summary)
    }
}

pub(crate) fn persist_captured_session_log(
    log_path: &Path,
    captured: &str,
    is_resume: bool,
    is_interactive: bool,
    has_formatted_session: bool,
    exit_code: i32,
    session_updated: bool,
) {
    if captured.trim().is_empty() {
        return;
    }
    if has_formatted_session && (exit_code == 0 || session_updated) {
        return;
    }
    let existing = fs::read_to_string(log_path).ok().unwrap_or_default();
    let has_existing = !existing.trim().is_empty();
    if !is_resume && !is_interactive && has_existing {
        return;
    }
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if is_resume && has_existing {
        let mut combined = existing;
        if !combined.ends_with('\n') {
            combined.push('\n');
        }
        combined.push_str("\n--- Resumed session ---\n");
        combined.push_str(captured);
        let _ = fs::write(log_path, combined);
    } else {
        let _ = fs::write(log_path, captured);
    }
}

pub(crate) fn build_execution_prompt(
    raw_prompt: &str,
    is_resume_or_interactive: bool,
    has_prior_session: bool,
    receipt: &RunReceipt,
    parent: Option<(&RunReceipt, &str)>,
    worktree_path: &Path,
) -> String {
    let mut prompt = if is_resume_or_interactive && raw_prompt.trim().is_empty() {
        String::new()
    } else {
        raw_prompt.to_string()
    };

    if has_prior_session {
        let prior_context = if let Some((parent_receipt, parent_prompt)) = parent {
            Some((
                parent_receipt.status,
                parent_receipt.cep.as_str(),
                std::borrow::Cow::Borrowed(parent_prompt),
            ))
        } else if receipt.continue_from.is_none() && receipt.turns.len() >= 2 {
            let prev_turn = &receipt.turns[receipt.turns.len() - 2];
            let prev_prompt = fs::read_to_string(&prev_turn.prompt_file).unwrap_or_default();
            Some((
                prev_turn.status,
                prev_turn.cep.as_str(),
                std::borrow::Cow::Owned(prev_prompt),
            ))
        } else {
            None
        };

        if let Some((prior_status, prior_cep, prior_prompt)) = prior_context {
            if prior_status == RunStatus::Paused
                && !raw_prompt.trim().is_empty()
                && raw_prompt.trim() == prior_prompt.trim()
            {
                prompt =
                    "Continue working on the task from where this session was paused.".to_string();
            }
            if prior_cep != receipt.cep {
                let relocation_note = format!(
                    "[Note: This session was paused in worktree '{}' and resumed in worktree '{}' ({}) on branch '{}'. Use relative paths or '{}' for file operations.]",
                    prior_cep,
                    receipt.cep,
                    worktree_path.display(),
                    receipt.branch,
                    worktree_path.display()
                );
                if prompt.trim().is_empty() {
                    prompt = relocation_note;
                } else {
                    prompt = format!("{}\n\n{}", prompt.trim_end(), relocation_note);
                }
            }
        }
    }

    prompt
}

fn append_to_log_file(log_path: &Path, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = file.write_all(bytes);
        let _ = file.flush();
    }
}

pub(crate) fn refresh_receipt_metadata(ctx: &ExecutionContext, receipt: &mut RunReceipt) {
    if let Ok(latest) = ctx.store.read_receipt(&receipt.run_id) {
        receipt.title = latest.title;
        receipt.labels = latest.labels;
        receipt.seen = receipt.seen || latest.seen;
        receipt.pr_urls = latest.pr_urls;
        if latest.paused_stash_sha.is_some() {
            receipt.paused_stash_sha = latest.paused_stash_sha;
        }
        if latest.turns.len() > receipt.turns.len() {
            receipt.turns = latest.turns;
            receipt.prompt_file = latest.prompt_file;
            receipt.log_path = latest.log_path;
        }
    }
}

fn prepend_suite_bin_dirs_to_path() -> Option<std::ffi::OsString> {
    let current_path = std::env::var_os("PATH").unwrap_or_default();
    let mut paths: Vec<PathBuf> = std::env::split_paths(&current_path).collect();
    let mut candidate_dirs = Vec::new();
    if let Some(arg0) = std::env::args_os().next() {
        let p = PathBuf::from(arg0);
        if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
            let abs = if parent.is_absolute() {
                parent.to_path_buf()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(parent))
                    .unwrap_or_else(|_| parent.to_path_buf())
            };
            candidate_dirs.push(abs);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidate_dirs.push(parent.to_path_buf());
        }
        if let Ok(canon) = exe.canonicalize() {
            if let Some(parent) = canon.parent() {
                candidate_dirs.push(parent.to_path_buf());
            }
        }
    }
    for dir in candidate_dirs.into_iter().rev() {
        if !paths.iter().any(|p| p == &dir) {
            paths.insert(0, dir);
        }
    }
    std::env::join_paths(paths).ok()
}

pub fn execute_hook(
    ctx: &ExecutionContext,
    hook_name: &str,
    spec: &CommandSpec,
    receipt: &RunReceipt,
    worktree_path: &Path,
    model: Option<&str>,
    inline: bool,
) -> Result<i32> {
    execute_hook_with_options(
        ctx,
        hook_name,
        spec,
        receipt,
        worktree_path,
        model,
        inline,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn execute_hook_with_options(
    ctx: &ExecutionContext,
    hook_name: &str,
    spec: &CommandSpec,
    receipt: &RunReceipt,
    worktree_path: &Path,
    model: Option<&str>,
    inline: bool,
    echo_stdout: bool,
) -> Result<i32> {
    let append_output_to_log = hook_name != "pre_run";
    let labels_env = format_labels_env(&receipt.labels);
    let exit_code_str = receipt.exit_code.map(|c| c.to_string()).unwrap_or_default();
    let end_sha_str = receipt.end_sha.as_deref().unwrap_or("");
    let base_str = receipt.base.as_deref().unwrap_or("");
    let model_str = model.or(receipt.model.as_deref()).unwrap_or("");

    let vars = TemplateVars {
        run_id: &receipt.run_id,
        task_id: &receipt.task_id,
        status: receipt.status.as_str(),
        prompt_file: &receipt.prompt_file,
        log_path: &receipt.log_path,
        branch: &receipt.branch,
        base: base_str,
        cep: &receipt.cep,
        path: worktree_path,
        start_sha: &receipt.start_sha,
        end_sha: end_sha_str,
        exit_code: &exit_code_str,
        session_path: &receipt.session_path,
        session_id: &receipt.session_id,
        model: model_str,
        labels: &labels_env,
    };

    let mut cmd = build_command(spec, &vars)?;
    let hook_cwd = if worktree_path.is_dir() {
        worktree_path
    } else {
        &ctx.main_repo_root
    };
    cmd.current_dir(hook_cwd);

    if let Some(profile) = ctx.config.profiles.get(&receipt.profile) {
        for (key, val) in &profile.env {
            if is_valid_env_var_name(key) {
                cmd.env(key, render_placeholders(val, &vars));
            }
        }
    }

    if let Some(updated_path) = prepend_suite_bin_dirs_to_path() {
        cmd.env("PATH", updated_path);
    }

    cmd.env("VIGNOBLE_SAISONNIER", "1")
        .env_remove("VIGNOBLE_SAISONNIER_INTERNAL")
        .env_remove("CLICOLOR_FORCE")
        .env("SAISONNIER_HOOK", hook_name)
        .env("SAISONNIER_RUN_ID", &receipt.run_id)
        .env("SAISONNIER_TASK_ID", &receipt.task_id)
        .env("SAISONNIER_STATUS", receipt.status.as_str())
        .env("SAISONNIER_CEP", &receipt.cep)
        .env("SAISONNIER_WORKTREE_PATH", worktree_path)
        .env("SAISONNIER_BRANCH", &receipt.branch)
        .env("SAISONNIER_BASE", base_str)
        .env("SAISONNIER_START_SHA", &receipt.start_sha)
        .env("SAISONNIER_END_SHA", end_sha_str)
        .env("SAISONNIER_EXIT_CODE", &exit_code_str)
        .env("SAISONNIER_LABELS", &labels_env)
        .env("SAISONNIER_PROMPT_FILE", &receipt.prompt_file)
        .env("SAISONNIER_SESSION_PATH", &receipt.session_path)
        .env("SAISONNIER_SESSION_ID", &receipt.session_id)
        .env("SAISONNIER_LOG_PATH", &receipt.log_path);

    if !model_str.is_empty() {
        cmd.env("SAISONNIER_MODEL", model_str);
    } else {
        cmd.env_remove("SAISONNIER_MODEL");
    }
    if let Some(parent_id) = receipt
        .continue_from
        .as_deref()
        .or_else(|| (receipt.turns.len() > 1).then_some(receipt.run_id.as_str()))
    {
        cmd.env("SAISONNIER_CONTINUE_FROM", parent_id);
    } else {
        cmd.env_remove("SAISONNIER_CONTINUE_FROM");
    }

    if inline {
        cmd.env("SAISONNIER_RUNNER", "inline");
    }

    let output = ctx
        .store
        .with_tick_lock_released(|| {
            cmd.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
        })
        .with_context(|| format!("Failed to spawn hook '{}'", hook_name))?;

    let code = output.status.code().unwrap_or(1);
    if echo_stdout && !output.stdout.is_empty() {
        let mut stdout = io::stdout();
        let _ = stdout.write_all(&output.stdout);
        let _ = stdout.flush();
    }
    if !output.stderr.is_empty() {
        let mut stderr = io::stderr();
        let _ = stderr.write_all(&output.stderr);
        let _ = stderr.flush();
    }
    if append_output_to_log || code != 0 {
        append_to_log_file(&receipt.log_path, &output.stdout);
        append_to_log_file(&receipt.log_path, &output.stderr);
    }

    Ok(code)
}

pub fn run_warning_hook(
    ctx: &ExecutionContext,
    hook_name: &str,
    spec: &CommandSpec,
    receipt: &RunReceipt,
    worktree_path: &Path,
    model: Option<&str>,
    inline: bool,
) {
    run_warning_hook_with_options(
        ctx,
        hook_name,
        spec,
        receipt,
        worktree_path,
        model,
        inline,
        true,
    );
}

#[allow(clippy::too_many_arguments)]
pub fn run_warning_hook_with_options(
    ctx: &ExecutionContext,
    hook_name: &str,
    spec: &CommandSpec,
    receipt: &RunReceipt,
    worktree_path: &Path,
    model: Option<&str>,
    inline: bool,
    echo_stdout: bool,
) {
    match execute_hook_with_options(
        ctx,
        hook_name,
        spec,
        receipt,
        worktree_path,
        model,
        inline,
        echo_stdout,
    ) {
        Ok(0) => {}
        Ok(code) => {
            let msg = format!(
                "Warning: lifecycle hook '{}' for run '{}' exited with code {}\n",
                hook_name, receipt.run_id, code
            );
            eprint!("{}", msg);
            append_to_log_file(&receipt.log_path, msg.as_bytes());
        }
        Err(err) => {
            let msg = format!(
                "Warning: lifecycle hook '{}' for run '{}' failed to execute: {}\n",
                hook_name, receipt.run_id, err
            );
            eprint!("{}", msg);
            append_to_log_file(&receipt.log_path, msg.as_bytes());
        }
    }
}

pub fn run_terminal_hooks(
    ctx: &ExecutionContext,
    receipt: &mut RunReceipt,
    worktree_path: &Path,
    model: Option<&str>,
    inline: bool,
) {
    run_terminal_hooks_with_options(ctx, receipt, worktree_path, model, inline, true);
}

pub fn run_terminal_hooks_with_options(
    ctx: &ExecutionContext,
    receipt: &mut RunReceipt,
    worktree_path: &Path,
    model: Option<&str>,
    inline: bool,
    echo_stdout: bool,
) {
    match receipt.status {
        RunStatus::Completed => {
            if let Some(ref spec) = ctx.config.hooks.on_completed {
                run_warning_hook_with_options(
                    ctx,
                    "on_completed",
                    spec,
                    receipt,
                    worktree_path,
                    model,
                    inline,
                    echo_stdout,
                );
                refresh_receipt_metadata(ctx, receipt);
                if crate::agent::sync_receipt_pr_urls(&ctx.config, &ctx.git, receipt) {
                    let _ = ctx.store.write_receipt(receipt);
                }
            }
        }
        RunStatus::Dirty | RunStatus::Failed | RunStatus::Crashed => {
            if let Some(ref spec) = ctx.config.hooks.on_failed {
                run_warning_hook_with_options(
                    ctx,
                    "on_failed",
                    spec,
                    receipt,
                    worktree_path,
                    model,
                    inline,
                    echo_stdout,
                );
                refresh_receipt_metadata(ctx, receipt);
                if crate::agent::sync_receipt_pr_urls(&ctx.config, &ctx.git, receipt) {
                    let _ = ctx.store.write_receipt(receipt);
                }
            }
        }
        RunStatus::NoChanges | RunStatus::Running | RunStatus::Paused | RunStatus::Cancelled => {}
    }

    if let Some(ref spec) = ctx.config.hooks.post_run {
        run_warning_hook_with_options(
            ctx,
            "post_run",
            spec,
            receipt,
            worktree_path,
            model,
            inline,
            echo_stdout,
        );
        refresh_receipt_metadata(ctx, receipt);
        if crate::agent::sync_receipt_pr_urls(&ctx.config, &ctx.git, receipt) {
            let _ = ctx.store.write_receipt(receipt);
        }
    }
}

fn tee_stream<R: Read>(mut reader: R, log: Arc<Mutex<File>>, is_stderr: bool) {
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                if let Ok(mut file) = log.lock() {
                    let _ = file.write_all(chunk);
                    let _ = file.flush();
                }
                if is_stderr {
                    let mut stderr = io::stderr();
                    let _ = stderr.write_all(chunk);
                    let _ = stderr.flush();
                } else {
                    let mut stdout = io::stdout();
                    let _ = stdout.write_all(chunk);
                    let _ = stdout.flush();
                }
            }
            Err(_) => break,
        }
    }
}

pub const MAX_SUMMARY_CHARS: usize = 4000;

pub fn extract_log_summary(log_path: &Path) -> Option<String> {
    let content = fs::read_to_string(log_path).ok()?;
    extract_summary_from_str(&content)
}

pub fn extract_summary_from_str(content: &str) -> Option<String> {
    let lines: Vec<&str> = content.lines().collect();
    if !lines.iter().any(|l| !l.trim().is_empty()) {
        return None;
    }

    let last_tool_idx = lines.iter().rposition(|line| is_tool_call_line(line));
    let candidate = match last_tool_idx {
        Some(idx) => {
            let after = &lines[idx + 1..];
            if after.iter().any(|l| !l.trim().is_empty()) {
                after
            } else {
                &lines[idx..=idx]
            }
        }
        None => &lines[..],
    };

    let start = candidate.iter().position(|l| !l.trim().is_empty())?;
    let end = candidate.iter().rposition(|l| !l.trim().is_empty())?;
    let trimmed_lines: Vec<&str> = candidate[start..=end]
        .iter()
        .map(|l| l.trim_end())
        .collect();
    let joined = trimmed_lines.join("\n");
    let cleaned = joined.trim();
    if cleaned.is_empty() {
        return None;
    }

    if last_tool_idx.is_none()
        && trimmed_lines.len() > 1
        && cleaned.chars().count() > MAX_SUMMARY_CHARS
    {
        let mut tail_start = trimmed_lines.len() - 1;
        let mut total_chars = trimmed_lines[tail_start].chars().count();
        while tail_start > 0 {
            let prev_len = trimmed_lines[tail_start - 1].chars().count() + 1;
            if total_chars + prev_len > MAX_SUMMARY_CHARS {
                break;
            }
            total_chars += prev_len;
            tail_start -= 1;
        }
        let tail_joined = trimmed_lines[tail_start..].join("\n");
        let tail_cleaned = tail_joined.trim();
        if !tail_cleaned.is_empty() {
            return Some(truncate_summary(tail_cleaned));
        }
    }

    Some(truncate_summary(cleaned))
}

pub fn truncate_summary(cleaned: &str) -> String {
    let mut summary: String = cleaned.chars().take(MAX_SUMMARY_CHARS).collect();
    if cleaned.chars().count() > MAX_SUMMARY_CHARS {
        summary.push_str("...");
    }
    summary
}

fn is_tool_call_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix('[') else {
        return false;
    };
    let Some((name, after_bracket)) = rest.split_once(']') else {
        return false;
    };
    if !name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        || !name.bytes().any(|b| b.is_ascii_lowercase())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':' | b'/'))
    {
        return false;
    }
    if name
        .strip_prefix('v')
        .or_else(|| name.strip_prefix('V'))
        .is_some_and(|s| s.bytes().next().is_some_and(|b| b.is_ascii_digit()))
    {
        return false;
    }
    if matches!(
        name.to_ascii_lowercase().as_str(),
        "info"
            | "warn"
            | "warning"
            | "error"
            | "debug"
            | "trace"
            | "note"
            | "tip"
            | "important"
            | "caution"
            | "wip"
            | "todo"
            | "fixme"
    ) {
        return false;
    }
    after_bracket.is_empty() || after_bracket.starts_with(' ')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_summary_from_str_extracts_multiline_block_after_last_tool_call() {
        let log = concat!(
            "Exploring repository...\n",
            "[read] crates/saisonnier/src/agent.rs\n",
            "[bash] cargo test --workspace\n",
            "\n",
            "## Summary\n",
            "- Updated summary extraction to preserve multiple lines\n",
            "  - Handled markdown links like [docs](https://example.com)\n",
            "  - Handled task items like - [x] verified\n",
            "[INFO] Build finished cleanly\n",
            "[NOTE] Follow-up items documented\n",
            "[v0.3.1] Release notes updated\n",
            "\n",
            "All checks passed.\n",
        );

        assert_eq!(
            extract_summary_from_str(log).as_deref(),
            Some(concat!(
                "## Summary\n",
                "- Updated summary extraction to preserve multiple lines\n",
                "  - Handled markdown links like [docs](https://example.com)\n",
                "  - Handled task items like - [x] verified\n",
                "[INFO] Build finished cleanly\n",
                "[NOTE] Follow-up items documented\n",
                "[v0.3.1] Release notes updated\n",
                "\n",
                "All checks passed."
            ))
        );
    }

    #[test]
    fn test_extract_summary_from_str_falls_back_to_last_tool_line_or_truncates_huge_output() {
        let only_tools = "[read] foo.rs\n[bash] cargo build --release\n\n";
        assert_eq!(
            extract_summary_from_str(only_tools).as_deref(),
            Some("[bash] cargo build --release")
        );

        assert_eq!(extract_summary_from_str("   \n  \n"), None);

        let huge = "a".repeat(MAX_SUMMARY_CHARS + 50);
        let truncated = extract_summary_from_str(&huge).unwrap();
        assert_eq!(truncated.chars().count(), MAX_SUMMARY_CHARS + 3);
        assert!(truncated.ends_with("..."));

        let mut multiline_log = String::new();
        for idx in 0..200 {
            multiline_log.push_str(&format!("Compiling dependency_{:03} v0.1.0\n", idx));
        }
        multiline_log.push_str("error: build failed on final step\n");
        let tail_summary = extract_summary_from_str(&multiline_log).unwrap();
        assert!(tail_summary.chars().count() <= MAX_SUMMARY_CHARS);
        assert!(tail_summary.ends_with("error: build failed on final step"));
        assert!(!tail_summary.contains("Compiling dependency_000"));
    }

    #[test]
    fn test_build_execution_prompt_handles_unmodified_modified_and_relocated_paused_runs() {
        let parent = RunReceipt::sample_for_test(
            "20261201-0001-parent",
            "syrah",
            "feat/paused-work",
            RunStatus::Paused,
        );
        let mut child_same_cep = RunReceipt::sample_for_test(
            "20261201-0002-child",
            "syrah",
            "feat/paused-work",
            RunStatus::Running,
        );
        child_same_cep.continue_from = Some(parent.run_id.clone());

        // 1. Unmodified prompt on same cep substitutes focused continuation prompt.
        let unmodified = build_execution_prompt(
            "Original long task specification",
            false,
            true,
            &child_same_cep,
            Some((&parent, "Original long task specification\n")),
            Path::new("/tmp/wt/syrah"),
        );
        assert_eq!(
            unmodified,
            "Continue working on the task from where this session was paused."
        );

        // 2. Modified prompt on same cep preserves edited prompt.
        let modified = build_execution_prompt(
            "Updated instructions while held",
            false,
            true,
            &child_same_cep,
            Some((&parent, "Original long task specification")),
            Path::new("/tmp/wt/syrah"),
        );
        assert_eq!(modified, "Updated instructions while held");

        // 3. Relocated cep appends worktree change notice.
        let mut child_relocated = child_same_cep.clone();
        child_relocated.cep = "merlot".to_string();
        let relocated = build_execution_prompt(
            "Original long task specification",
            false,
            true,
            &child_relocated,
            Some((&parent, "Original long task specification")),
            Path::new("/tmp/wt/merlot"),
        );
        assert_eq!(
            relocated,
            concat!(
                "Continue working on the task from where this session was paused.\n\n",
                "[Note: This session was paused in worktree 'syrah' and resumed in worktree 'merlot' (/tmp/wt/merlot) on branch 'feat/paused-work'. Use relative paths or '/tmp/wt/merlot' for file operations.]"
            )
        );

        // 4. In-place multi-turn session (`receipt.continue_from.is_none()` and `receipt.turns.len() >= 2`)
        //    inspects `receipt.turns[len - 2]` for paused status, prompt file, and worktree relocation.
        let tmp = tempfile::TempDir::new().unwrap();
        let turn1_prompt = tmp.path().join("turn1.prompt.md");
        let turn2_prompt = tmp.path().join("turn2.prompt.md");
        fs::write(&turn1_prompt, "Original long task specification\n").unwrap();
        fs::write(&turn2_prompt, "Original long task specification\n").unwrap();

        let mut in_place = RunReceipt::sample_for_test(
            "20261201-0001-inplace",
            "syrah",
            "feat/paused-work",
            RunStatus::Paused,
        );
        in_place.prompt_file = turn1_prompt;
        in_place.ensure_initial_turn_recorded();
        in_place.turns.push(crate::store::RunTurn {
            turn_id: "20261201-0002-turn2".to_string(),
            task_id: "20261201-0002-task".to_string(),
            kind: crate::store::TurnKind::Run,
            cep: "merlot".to_string(),
            parcelle: None,
            host_key: None,
            repo_key: None,
            model: None,
            prompt_file: turn2_prompt.clone(),
            log_path: tmp.path().join("turn2.log"),
            start_sha: in_place.start_sha.clone(),
            end_sha: None,
            started_at: "2026-12-01T00:02:00Z".to_string(),
            finished_at: None,
            exit_code: None,
            status: RunStatus::Running,
            summary: None,
        });
        in_place.cep = "merlot".to_string();
        in_place.prompt_file = turn2_prompt;
        in_place.status = RunStatus::Running;

        assert_eq!(
            resolve_continue_from_env(&in_place, true),
            Some(in_place.run_id.as_str())
        );
        let in_place_relocated = build_execution_prompt(
            "Original long task specification",
            false,
            true,
            &in_place,
            None,
            Path::new("/tmp/wt/merlot"),
        );
        assert_eq!(
            in_place_relocated,
            concat!(
                "Continue working on the task from where this session was paused.\n\n",
                "[Note: This session was paused in worktree 'syrah' and resumed in worktree 'merlot' (/tmp/wt/merlot) on branch 'feat/paused-work'. Use relative paths or '/tmp/wt/merlot' for file operations.]"
            )
        );
    }

    #[test]
    fn test_continue_from_omitted_and_prompt_preserved_when_prior_session_missing() {
        let parent = RunReceipt::sample_for_test(
            "20261201-0001-parent",
            "syrah",
            "feat/startup-failure",
            RunStatus::Paused,
        );
        let mut child = RunReceipt::sample_for_test(
            "20261201-0002-child",
            "syrah",
            "feat/startup-failure",
            RunStatus::Running,
        );
        child.continue_from = Some(parent.run_id.clone());

        // When a prior run failed at startup before creating a session file,
        // SAISONNIER_CONTINUE_FROM is omitted and the original prompt stays intact.
        assert_eq!(resolve_continue_from_env(&child, false), None);
        assert_eq!(
            resolve_continue_from_env(&child, true),
            Some(parent.run_id.as_str())
        );

        let preserved = build_execution_prompt(
            "Original task specification",
            false,
            false,
            &child,
            Some((&parent, "Original task specification")),
            Path::new("/tmp/wt/syrah"),
        );
        assert_eq!(preserved, "Original task specification");
    }

    #[test]
    fn test_persist_captured_session_log_appends_separator_on_resume_without_truncating() {
        let tmp = tempfile::TempDir::new().unwrap();
        let log_path = tmp.path().join("20261202-0001-run.log");

        fs::write(&log_path, "Initial print output line 1\n").unwrap();

        // A non-resume, non-interactive run does not overwrite an existing print log.
        persist_captured_session_log(
            &log_path,
            "Ignored capture\n",
            false,
            false,
            false,
            0,
            false,
        );
        assert_eq!(
            fs::read_to_string(&log_path).unwrap(),
            "Initial print output line 1\n"
        );

        // When `.session.jsonl` has formatted turns and exit_code == 0 (or session_updated == true),
        // raw tmux capture-pane output is skipped so TUI chrome does not clobber `.log`.
        persist_captured_session_log(
            &log_path,
            "Raw TUI footer line\n",
            true,
            true,
            true,
            0,
            true,
        );
        assert_eq!(
            fs::read_to_string(&log_path).unwrap(),
            "Initial print output line 1\n"
        );
        persist_captured_session_log(
            &log_path,
            "Raw TUI footer after Ctrl-C\n",
            false,
            true,
            true,
            130,
            true,
        );
        assert_eq!(
            fs::read_to_string(&log_path).unwrap(),
            "Initial print output line 1\n"
        );

        // Resuming a run without formatted `.session.jsonl` appends a separator header and captured scrollback.
        persist_captured_session_log(
            &log_path,
            "Resumed session output line 2\n",
            true,
            false,
            false,
            0,
            false,
        );
        let combined = fs::read_to_string(&log_path).unwrap();
        assert!(combined.starts_with("Initial print output line 1\n"));
        assert!(combined.contains("\n--- Resumed session ---\n"));
        assert!(combined.ends_with("Resumed session output line 2\n"));

        // Pre-turn startup crash (`exit_code != 0 && !session_updated`) still captures scrollback
        // even when prior formatted session turns exist.
        persist_captured_session_log(
            &log_path,
            "Startup auth failure before first turn\n",
            true,
            false,
            true,
            1,
            false,
        );
        let with_crash = fs::read_to_string(&log_path).unwrap();
        assert!(with_crash.ends_with("Startup auth failure before first turn\n"));

        // Summary priority checks across `(exit_code, session_updated)` combinations.
        assert_eq!(
            select_run_summary(
                0,
                true,
                Some("Assistant trailing turn".to_string()),
                Some("Assistant fallback turn".to_string()),
                Some("TUI status bar".to_string()),
                Some("Prior summary".to_string()),
            )
            .as_deref(),
            Some("Assistant trailing turn")
        );
        assert_eq!(
            select_run_summary(
                130,
                true,
                None,
                Some("Assistant fallback turn".to_string()),
                Some("TUI status bar".to_string()),
                Some("Prior summary".to_string()),
            )
            .as_deref(),
            Some("Assistant fallback turn")
        );
        assert_eq!(
            select_run_summary(
                0,
                false,
                Some("Assistant trailing turn".to_string()),
                None,
                Some("TUI status bar".to_string()),
                Some("Prior summary".to_string()),
            )
            .as_deref(),
            Some("Prior summary")
        );
        assert_eq!(
            select_run_summary(
                0,
                false,
                Some("Assistant trailing turn".to_string()),
                None,
                Some("TUI status bar".to_string()),
                None,
            )
            .as_deref(),
            Some("Assistant trailing turn")
        );
        assert_eq!(
            select_run_summary(
                1,
                false,
                Some("Assistant trailing turn".to_string()),
                None,
                Some("Startup auth failure".to_string()),
                Some("Prior summary".to_string()),
            )
            .as_deref(),
            Some("Startup auth failure")
        );
    }

    #[test]
    fn test_inline_post_release_tick_guard_prevents_recursive_reentry() {
        assert_eq!(inline_post_release_tick_depth(), 0);
        let guard = try_enter_inline_post_release_tick().expect("first entry must succeed");
        assert_eq!(inline_post_release_tick_depth(), 1);
        assert!(
            try_enter_inline_post_release_tick().is_none(),
            "nested entry while guard is held must return None"
        );
        drop(guard);
        assert_eq!(inline_post_release_tick_depth(), 0);
        assert!(
            try_enter_inline_post_release_tick().is_some(),
            "entry after guard drop must succeed"
        );
    }

    #[test]
    fn test_finalize_post_hook_worktree_release_skips_when_cancelled_or_ownership_changed() {
        use crate::{
            config::EffectiveConfig,
            store::{QueuedTask, VignobleStore},
        };
        use git_core::{
            worktree::{add_worktree_branch, lock_worktree},
            GitRunner, WorktreeHead,
        };

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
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

        let syrah_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &syrah_dir, "feat/hook-race", true, Some("main")).unwrap();

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();
        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir.clone(),
            repo_name: "repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::load_with_context(&repo_dir, Some(&repo_dir), None, None)
                .unwrap(),
        };

        let run_id = "20261202-010000-hookrace";
        lock_worktree(
            &git,
            &syrah_dir,
            Some(&format!("saisonnier:{} (feat/hook-race)", run_id)),
        )
        .unwrap();

        // 1. Receipt became Cancelled during terminal hooks -> post-hook release skips cep release.
        let mut stored_cancelled =
            RunReceipt::sample_for_test(run_id, "syrah", "feat/hook-race", RunStatus::Cancelled);
        stored_cancelled.pid = Some(999_999);
        store.write_receipt(&stored_cancelled).unwrap();

        let mut in_memory =
            RunReceipt::sample_for_test(run_id, "syrah", "feat/hook-race", RunStatus::Completed);
        in_memory.pid = Some(999_999);
        let released = finalize_post_hook_worktree_release(&ctx, &mut in_memory).unwrap();
        assert!(!released);
        assert_eq!(in_memory.status, RunStatus::Cancelled);
        let wt = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        assert!(wt.locked.is_some());
        assert_eq!(wt.branch_name(), Some("feat/hook-race"));

        // 2. Worktree lock ownership changed to another run during hooks -> post-hook release skips cep release.
        let completed =
            RunReceipt::sample_for_test(run_id, "syrah", "feat/hook-race", RunStatus::Completed);
        store.write_receipt(&completed).unwrap();
        unlock_worktree(&git, &syrah_dir).unwrap();
        lock_worktree(
            &git,
            &syrah_dir,
            Some("saisonnier:20261202-020000-other (feat/hook-race)"),
        )
        .unwrap();

        let mut in_memory_other = completed.clone();
        let released_other =
            finalize_post_hook_worktree_release(&ctx, &mut in_memory_other).unwrap();
        assert!(!released_other);
        let wt_other = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        assert_eq!(
            wt_other.locked.as_deref(),
            Some("saisonnier:20261202-020000-other (feat/hook-race)")
        );
        assert_eq!(wt_other.branch_name(), Some("feat/hook-race"));

        // 3. Inline post-release tick respects recursion guard when ready tasks exist.
        store
            .write_task(&QueuedTask::sample_for_test(
                "20261202-030000-followup",
                "Follow up",
            ))
            .unwrap();
        let _guard = try_enter_inline_post_release_tick().unwrap();
        assert!(!run_post_release_tick_if_needed(&ctx, true, true, true).unwrap());
        drop(_guard);

        // 4. When still owned by run_id and not Cancelled, post-hook release detaches and unlocks syrah.
        unlock_worktree(&git, &syrah_dir).unwrap();
        lock_worktree(
            &git,
            &syrah_dir,
            Some(&format!("saisonnier:{} (feat/hook-race)", run_id)),
        )
        .unwrap();
        let mut in_memory_ok = completed;
        assert!(finalize_post_hook_worktree_release(&ctx, &mut in_memory_ok).unwrap());
        let wt_released = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        assert!(wt_released.locked.is_none());
        assert_eq!(wt_released.head, WorktreeHead::Detached);
    }
}
