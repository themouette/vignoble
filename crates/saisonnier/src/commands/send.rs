use crate::{
    commands::{
        enqueue::{self, EnqueueArgs},
        is_receipt_process_alive, is_worktree_owned_by_run, reconcile_running_receipts,
        resolve_prompt_input, resolve_run_target,
        wait::{self, WaitArgs, WaitUntil},
        ExecutionContext,
    },
    parcelle,
    store::RunStatus,
    tmux,
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, AGENT_WORKING_SYMBOL, GREEN_TICK_SYMBOL};
use git_core::worktree::{
    clear_agent_marker, list_agent_markers, list_worktrees, set_agent_marker,
};
use std::path::PathBuf;

#[derive(Args, Debug, Clone)]
pub struct SendArgs {
    /// Target cep, branch, or run ID to send the prompt to
    pub target: String,

    /// Prompt text to send to the running session or enqueue as a continuation
    pub prompt_arg: Option<String>,

    /// Prompt text to send to the running session or enqueue as a continuation
    #[arg(short = 'p', long = "prompt")]
    pub prompt: Option<String>,

    /// Read prompt text from a file (use '-' for stdin)
    #[arg(short = 'f', long = "file")]
    pub file: Option<PathBuf>,

    /// Wait for the worker to finish its turn or request input after sending
    #[arg(short = 'w', long = "wait")]
    pub wait: bool,

    /// Condition(s) to wait for when --wait is passed: blocked (❓), waiting (💬), or finished
    #[arg(long = "until", value_enum, value_delimiter = ',')]
    pub until: Vec<WaitUntil>,

    /// Maximum time in seconds to wait when --wait is passed
    #[arg(long = "timeout")]
    pub timeout: Option<u64>,

    /// Output machine-readable JSON when --wait is passed
    #[arg(long = "json")]
    pub json: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

pub fn execute(ctx: &mut ExecutionContext, args: &SendArgs) -> Result<()> {
    let prompt = resolve_prompt_input(
        args.prompt.as_deref(),
        args.file.as_deref(),
        args.prompt_arg.as_deref(),
        true,
    )?
    .unwrap_or_default();

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec![
            "send".to_string(),
            args.target.clone(),
            "--file".to_string(),
            "-".to_string(),
        ];
        if args.wait {
            forwarded.push("--wait".to_string());
        }
        if !args.until.is_empty() {
            let joined = args
                .until
                .iter()
                .map(|u| u.as_str())
                .collect::<Vec<_>>()
                .join(",");
            forwarded.push("--until".to_string());
            forwarded.push(joined);
        }
        if let Some(timeout) = args.timeout {
            forwarded.push("--timeout".to_string());
            forwarded.push(timeout.to_string());
        }
        if args.json {
            forwarded.push("--json".to_string());
        }
        return parcelle::relay_command(
            &ctx.config,
            parcelle_name,
            &forwarded,
            Some(&prompt),
            false,
        );
    }

    let (receipt, target_cep, initial_marker) = {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;
        let receipt = resolve_run_target(ctx, &args.target)?;
        let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
        let markers = list_agent_markers(&ctx.git);
        let target_cep = worktrees
            .iter()
            .find(|wt| is_worktree_owned_by_run(wt, &receipt.run_id))
            .map(|wt| wt.short_name.clone())
            .unwrap_or_else(|| receipt.cep.clone());
        let marker = wait::resolve_receipt_marker(&receipt, &worktrees, &markers);
        (receipt, target_cep, marker)
    };

    if receipt.status != RunStatus::Running || !is_receipt_process_alive(&receipt) {
        let quiet = args.wait && args.json;
        let task_id = enqueue::execute_with_options(
            ctx,
            &EnqueueArgs {
                prompt_arg: None,
                prompt: Some(prompt),
                file: None,
                title: receipt.title.clone(),
                branch: Some(receipt.branch.clone()),
                base: receipt.base.clone(),
                profile: Some(receipt.profile.clone()),
                model: receipt.model.clone(),
                continue_from: Some(receipt.run_id.clone()),
                replace_labels: Some(receipt.labels.clone()),
                label: Vec::new(),
                hold: false,
                parcelle: None,
                no_tick: false,
                inline: ExecutionContext::should_run_inline(false),
            },
            quiet,
        )?;

        if !args.wait {
            return Ok(());
        }

        let wait_target = task_id.unwrap_or(receipt.branch);
        return wait::execute(
            ctx,
            &WaitArgs {
                targets: vec![wait_target],
                filter: Vec::new(),
                until: args.until.clone(),
                first: false,
                timeout: args.timeout,
                json: args.json,
                parcelle: None,
            },
        );
    }

    if receipt.tmux_session.is_empty() || !tmux::is_session_alive(&receipt.tmux_session) {
        bail!(
            "Run '{}' does not have a live tmux session.",
            receipt.run_id
        );
    }

    set_agent_marker(&ctx.git, &target_cep, AGENT_WORKING_SYMBOL)?;
    if let Err(err) = tmux::send_prompt_to_session(&receipt.tmux_session, &prompt) {
        match initial_marker.as_deref() {
            Some(prev) => {
                let _ = set_agent_marker(&ctx.git, &target_cep, prev);
            }
            None => {
                let _ = clear_agent_marker(&ctx.git, &target_cep);
            }
        }
        return Err(err);
    }

    if !args.wait {
        println!(
            "{}Sent prompt to {} ({})",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&receipt.cep, "green"),
            color_str(&receipt.run_id, "cyan")
        );
        return Ok(());
    }

    wait::execute(
        ctx,
        &WaitArgs {
            targets: vec![receipt.run_id],
            filter: Vec::new(),
            until: args.until.clone(),
            first: false,
            timeout: args.timeout,
            json: args.json,
            parcelle: None,
        },
    )
}
