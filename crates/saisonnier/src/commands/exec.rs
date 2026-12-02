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
    } else if is_interactive && receipt.continue_from.is_some() {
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

    let raw_prompt = if args.resume || is_interactive {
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

    let pre_run_session_raw = crate::agent::resolve_session_jsonl_path(&ctx.config, &receipt)
        .and_then(|p| fs::read_to_string(p).ok());

    let parent_receipt_and_prompt = receipt
        .continue_from
        .as_deref()
        .and_then(|parent_id| ctx.store.read_receipt(parent_id).ok())
        .map(|parent| {
            let parent_prompt = fs::read_to_string(&parent.prompt_file).unwrap_or_default();
            (parent, parent_prompt)
        });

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
        if let Some(ref parent_id) = receipt.continue_from {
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
            let code = match cmd.status() {
                Ok(status) => status.code().unwrap_or(-1),
                Err(_) => 127,
            };
            if !receipt.tmux_session.is_empty() {
                let has_non_empty_print_log = !is_interactive
                    && fs::read_to_string(&receipt.log_path)
                        .map(|s| !s.trim().is_empty())
                        .unwrap_or(false);
                if !has_non_empty_print_log {
                    if let Some(captured) = tmux::capture_pane_scrollback(&receipt.tmux_session) {
                        if !captured.trim().is_empty() {
                            if let Some(parent) = receipt.log_path.parent() {
                                let _ = fs::create_dir_all(parent);
                            }
                            let _ = fs::write(&receipt.log_path, captured);
                        }
                    }
                }
            }
            code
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
    let trailing_session_summary = session_raw
        .as_deref()
        .filter(|_| session_updated)
        .and_then(crate::agent::extract_trailing_assistant_summary_from_session_jsonl);
    let fallback_session_summary = session_raw
        .as_deref()
        .filter(|_| session_updated)
        .and_then(crate::agent::extract_summary_from_session_jsonl);
    let log_summary = extract_log_summary(&receipt.log_path);

    let summary = if exit_code != 0 || !session_updated {
        log_summary
            .or(trailing_session_summary)
            .or(fallback_session_summary)
            .or_else(|| receipt.summary.take())
    } else {
        trailing_session_summary
            .or(log_summary)
            .or(fallback_session_summary)
            .or_else(|| receipt.summary.take())
    };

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
        }

        receipt.finished_at = Some(now_iso8601_utc());
        receipt.exit_code = Some(exit_code);
        receipt.end_sha = end_sha.clone();
        receipt.summary = summary;
        receipt.seen = receipt.seen || args.resume;
        receipt.status = if exit_code == 0 && !dirty {
            let head_unchanged = end_sha.as_deref() == Some(receipt.start_sha.as_str());
            if head_unchanged {
                RunStatus::NoChanges
            } else {
                RunStatus::Completed
            }
        } else if exit_code == 0 {
            RunStatus::Dirty
        } else {
            RunStatus::Failed
        };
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

    let worktree_released = {
        let _lock = ctx.store.acquire_tick_lock()?;
        let pid_cleared = receipt.pid.take().is_some();
        let receipt_exists = ctx.store.read_receipt(&receipt.run_id).is_ok();
        if receipt_exists {
            refresh_receipt_metadata(ctx, &mut receipt);
        }

        let still_dirty = is_worktree_dirty(&ctx.git, &cep.path).unwrap_or(true);
        let can_release = if !still_dirty {
            true
        } else {
            match snapshot_and_clean_worktree(&ctx.git, &cep.path, &receipt.run_id) {
                Ok(stash_sha) => {
                    if let Some(sha) = stash_sha {
                        receipt.paused_stash_sha = Some(sha);
                    }
                    true
                }
                Err(err) => {
                    let msg = format!(
                        "Warning: failed to snapshot worktree '{}' for run '{}': {}; keeping worktree locked\n",
                        receipt.cep, receipt.run_id, err
                    );
                    eprint!("{}", msg);
                    append_to_log_file(&receipt.log_path, msg.as_bytes());
                    let _ = set_agent_marker(&ctx.git, &receipt.cep, AGENT_WARNING_SYMBOL);
                    false
                }
            }
        };

        if receipt_exists && (pid_cleared || receipt.paused_stash_sha.is_some()) {
            let _ = ctx.store.write_receipt(&receipt);
        }

        if can_release {
            match detach_worktree_head_with_retry(&ctx.git, &cep.path) {
                Ok(()) => {
                    if let Err(err) = unlock_worktree(&ctx.git, &cep.path) {
                        let msg = format!(
                            "Warning: failed to unlock worktree '{}' for run '{}': {}\n",
                            receipt.cep, receipt.run_id, err
                        );
                        eprint!("{}", msg);
                        append_to_log_file(&receipt.log_path, msg.as_bytes());
                    }
                    if let Err(err) = clear_agent_marker(&ctx.git, &receipt.cep) {
                        let msg = format!(
                            "Warning: failed to clear agent marker on '{}' for run '{}': {}\n",
                            receipt.cep, receipt.run_id, err
                        );
                        eprint!("{}", msg);
                        append_to_log_file(&receipt.log_path, msg.as_bytes());
                    }
                    true
                }
                Err(err) => {
                    let msg = format!(
                        "Warning: failed to detach worktree '{}' for run '{}': {}\n",
                        receipt.cep, receipt.run_id, err
                    );
                    eprint!("{}", msg);
                    append_to_log_file(&receipt.log_path, msg.as_bytes());
                    let _ = set_agent_marker(&ctx.git, &receipt.cep, AGENT_WARNING_SYMBOL);
                    false
                }
            }
        } else {
            false
        }
    };

    if worktree_released && !args.inline {
        tick::execute(
            ctx,
            &TickArgs {
                model: None,
                parcelle: None,
                inline,
            },
        )?;
    }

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
        if let Some((parent_receipt, parent_prompt)) = parent {
            if parent_receipt.status == RunStatus::Paused
                && !raw_prompt.trim().is_empty()
                && raw_prompt.trim() == parent_prompt.trim()
            {
                prompt =
                    "Continue working on the task from where this session was paused.".to_string();
            }
            if parent_receipt.cep != receipt.cep {
                let relocation_note = format!(
                    "[Note: This session was paused in worktree '{}' and resumed in worktree '{}' ({}) on branch '{}'. Use relative paths or '{}' for file operations.]",
                    parent_receipt.cep,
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
    if let Some(ref parent_id) = receipt.continue_from {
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
    }
}
