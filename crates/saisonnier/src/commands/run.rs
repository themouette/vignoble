use crate::{
    commands::{
        enqueue::{self, EnqueueArgs},
        exec, reconcile_running_receipts_with_inline, tick, ExecutionContext,
    },
    parcelle,
    store::{
        apply_label_specs, generate_sortable_id, normalize_title, now_iso8601_utc, Labels,
        QueuedTask, RunStatus, SCHEMA_VERSION,
    },
    tmux,
};
use anyhow::{bail, Context, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use git_core::worktree::{detach_worktree_head, unlock_worktree};
use std::fs;
use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;

#[derive(Args, Debug, Clone, Default)]
pub struct RunArgs {
    /// Optional initial prompt text for the interactive session (required with --print)
    pub prompt_arg: Option<String>,

    /// Initial prompt text
    #[arg(short = 'p', long = "prompt")]
    pub prompt: Option<String>,

    /// Read initial prompt text from a file (use '-' for stdin)
    #[arg(short = 'f', long = "file")]
    pub file: Option<PathBuf>,

    /// Optional short title for the run/task (defaults to the first line of the prompt)
    #[arg(short = 't', long = "title")]
    pub title: Option<String>,

    /// Start or queue the interactive session in the background without attaching
    #[arg(short = 'd', long = "detach")]
    pub detach: bool,

    /// Run in one-shot non-interactive mode (delegates to enqueue)
    #[arg(long = "print", visible_alias = "autonomous")]
    pub print: bool,

    /// Target branch name (auto-generated from branch_template when omitted)
    #[arg(short = 'b', long = "branch")]
    pub branch: Option<String>,

    /// Base ref to branch from when creating a new branch (exported as SAISONNIER_BASE)
    #[arg(long = "base")]
    pub base: Option<String>,

    /// Agent profile name (defaults to [saisonnier].default_profile)
    #[arg(long = "profile")]
    pub profile: Option<String>,

    /// Model name or pattern for the worker (defaults to profile or [saisonnier].default_model)
    #[arg(short = 'm', long = "model")]
    pub model: Option<String>,

    /// Add or remove key:value (or key=value) labels (repeatable or comma-separated values: -l key:v1,v2 -l -old)
    #[arg(short = 'l', long = "label", allow_hyphen_values = true)]
    pub label: Vec<String>,

    /// Put the queued task on hold until unheld
    #[arg(short = 'H', long = "hold")]
    pub hold: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,

    /// Add task to the queue without immediately claiming a cep
    #[arg(long = "no-tick", hide = true)]
    pub no_tick: bool,

    /// Execute session inline instead of spawning a tmux session
    #[arg(long = "inline")]
    pub inline: bool,
}

fn resolve_optional_prompt(args: &RunArgs) -> Result<String> {
    if let Some(ref text) = args.prompt {
        if !text.trim().is_empty() {
            return Ok(text.clone());
        }
    }

    if let Some(ref path) = args.file {
        let content = if path.as_os_str() == "-" {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .context("Failed to read prompt from stdin")?;
            buf
        } else {
            fs::read_to_string(path)
                .with_context(|| format!("Failed to read prompt file {}", path.display()))?
        };
        if content.trim().is_empty() {
            bail!("Prompt file is empty");
        }
        return Ok(content);
    }

    if let Some(ref text) = args.prompt_arg {
        if !text.trim().is_empty() {
            return Ok(text.clone());
        }
    }

    if !io::stdin().is_terminal() {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .context("Failed to read prompt from stdin")?;
        if !buf.trim().is_empty() {
            return Ok(buf);
        }
    }

    Ok(String::new())
}

pub fn execute(ctx: &mut ExecutionContext, args: &RunArgs) -> Result<()> {
    if args.print {
        return enqueue::execute(
            ctx,
            &EnqueueArgs {
                prompt_arg: args.prompt_arg.clone(),
                prompt: args.prompt.clone(),
                file: args.file.clone(),
                title: args.title.clone(),
                branch: args.branch.clone(),
                base: args.base.clone(),
                profile: args.profile.clone(),
                model: args.model.clone(),
                continue_from: None,
                replace_labels: None,
                label: args.label.clone(),
                hold: args.hold,
                parcelle: args.parcelle.clone(),
                no_tick: args.no_tick,
                inline: args.inline,
            },
        );
    }

    let prompt = resolve_optional_prompt(args)?;

    let mut labels = Labels::new();
    apply_label_specs(&mut labels, &args.label)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["run".to_string()];
        let stdin_payload = if !prompt.is_empty() {
            if args.detach {
                forwarded.push("--file".to_string());
                forwarded.push("-".to_string());
                Some(prompt.as_str())
            } else {
                forwarded.push("--prompt".to_string());
                forwarded.push(prompt.clone());
                None
            }
        } else {
            None
        };
        if args.detach {
            forwarded.push("--detach".to_string());
        }
        if let Some(ref title) = args.title {
            forwarded.push("--title".to_string());
            forwarded.push(title.clone());
        }
        if let Some(ref branch) = args.branch {
            forwarded.push("--branch".to_string());
            forwarded.push(branch.clone());
        }
        if let Some(ref base) = args.base {
            forwarded.push("--base".to_string());
            forwarded.push(base.clone());
        }
        if let Some(ref profile) = args.profile {
            forwarded.push("--profile".to_string());
            forwarded.push(profile.clone());
        }
        if let Some(ref model) = args.model {
            forwarded.push("--model".to_string());
            forwarded.push(model.clone());
        }
        for spec in &args.label {
            forwarded.push(format!("--label={}", spec));
        }
        if args.hold {
            forwarded.push("--hold".to_string());
        }
        if args.no_tick {
            forwarded.push("--no-tick".to_string());
        }
        if args.inline {
            forwarded.push("--inline".to_string());
        }
        return parcelle::relay_command(
            &ctx.config,
            parcelle_name,
            &forwarded,
            stdin_payload,
            !args.detach && stdin_payload.is_none(),
        );
    }

    let explicit_profile = args
        .profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let profile_name = match explicit_profile.clone() {
        Some(explicit) => explicit,
        None => {
            let expand_ctx = cli_core::config::PathExpandContext::from_env()?;
            ctx.config.resolve_or_prompt_default_profile(&expand_ctx)?
        }
    };
    let Some(profile) = ctx.config.profiles.get(&profile_name) else {
        bail!(
            "Unknown profile '{}'. Configure [saisonnier.profiles.{}] in .vignoble.toml.",
            profile_name,
            profile_name
        );
    };
    if profile.interactive.is_none() && profile.resume.is_none() && profile.run.is_none() {
        bail!(
            "Profile '{}' does not define an 'interactive', 'resume', or 'run' command.",
            profile_name
        );
    }

    let inline = ExecutionContext::should_run_inline(args.inline)
        || (!args.detach && !tmux::is_tmux_available());

    let task = QueuedTask {
        schema_version: SCHEMA_VERSION,
        task_id: generate_sortable_id(),
        created_at: now_iso8601_utc(),
        title: normalize_title(args.title.as_deref()),
        prompt,
        branch: args.branch.clone(),
        base: args.base.clone(),
        profile: explicit_profile,
        model: args
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from),
        continue_from: None,
        labels,
        hold: args.hold,
        interactive: true,
    };

    let claimed = {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts_with_inline(ctx, inline)?;

        let free_ceps = if args.no_tick || args.hold {
            Vec::new()
        } else {
            tick::find_free_ceps(ctx)?
        };

        if let Some(cep) = free_ceps.into_iter().next() {
            let mut receipt =
                tick::claim_and_prepare(ctx, &task, &cep, inline, args.model.as_deref())?;
            if !args.detach {
                receipt.seen = true;
                ctx.store.write_receipt(&receipt)?;
            }
            Some((receipt, cep))
        } else if args.detach {
            ctx.store.write_task(&task)?;
            None
        } else {
            bail!(
                "No free cep available in the worktree pool. Pass '-d' ('--detach') to queue this session, or release a worktree with 'cep release'."
            );
        }
    };

    if let Some((receipt, cep)) = claimed {
        if inline {
            return exec::execute(
                ctx,
                &exec::ExecArgs {
                    run_id: receipt.run_id,
                    inline: true,
                    resume: false,
                    interactive: true,
                    model: args.model.clone(),
                },
            );
        }

        let exe_path = std::env::current_exe()?;
        if let Err(err) = tmux::spawn_detached_interactive_exec(
            &receipt.tmux_session,
            &cep.path,
            &exe_path,
            &receipt.run_id,
            args.model.as_deref(),
        ) {
            let mut failed = receipt.clone();
            failed.status = RunStatus::Failed;
            failed.finished_at = Some(now_iso8601_utc());
            failed.summary = Some(format!("Failed to start tmux session: {}", err));
            let _ = ctx.store.write_receipt(&failed);
            let _ = detach_worktree_head(&ctx.git, &cep.path);
            let _ = unlock_worktree(&ctx.git, &cep.path);
            return Err(err);
        }

        if args.detach {
            println!(
                "{}Started detached interactive session {} in worktree {} ({})",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(&receipt.run_id, "cyan"),
                color_str(&receipt.cep, "green"),
                receipt.branch
            );
            return Ok(());
        }

        eprintln!(
            "{}Starting interactive session {} in worktree {} ({})",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&receipt.run_id, "cyan"),
            color_str(&receipt.cep, "green"),
            receipt.branch
        );
        return tmux::attach_and_print_detach_notice(&receipt.tmux_session, &receipt.cep);
    }

    println!(
        "{}Enqueued interactive task {}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&task.task_id, "cyan")
    );
    Ok(())
}
