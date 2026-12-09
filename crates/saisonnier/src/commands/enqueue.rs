use crate::{
    commands::{
        resolve_prompt_input,
        tick::{self, TickArgs},
        ExecutionContext,
    },
    parcelle,
    store::{
        apply_label_specs, generate_sortable_id, normalize_title, now_iso8601_utc,
        validate_label_map, Labels, QueuedTask, SCHEMA_VERSION,
    },
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use std::path::PathBuf;

#[derive(Args, Debug, Clone, Default)]
pub struct EnqueueArgs {
    /// Prompt text describing the autonomous task
    pub prompt_arg: Option<String>,

    /// Prompt text describing the autonomous task
    #[arg(short = 'p', long = "prompt")]
    pub prompt: Option<String>,

    /// Read prompt text from a file (use '-' for stdin)
    #[arg(short = 'f', long = "file")]
    pub file: Option<PathBuf>,

    /// Optional short title for the task (defaults to the first line of the prompt)
    #[arg(short = 't', long = "title")]
    pub title: Option<String>,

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

    /// Continue conversation session and inherit defaults from a previous run (<cep>, <branch>, or <run-id>)
    #[arg(short = 'c', long = "continue-from", value_name = "TARGET")]
    pub continue_from: Option<String>,

    /// Replace the full label map before applying incremental `--label` specs
    #[arg(skip)]
    pub replace_labels: Option<Labels>,

    /// Attach or remove key:value labels (repeatable or comma-separated values, e.g. -l feature:auth -l depends-on:3,5)
    #[arg(
        short = 'l',
        long = "label",
        value_name = "SPEC",
        allow_hyphen_values = true
    )]
    pub label: Vec<String>,

    /// Put the enqueued task on hold so workers skip it until unheld
    #[arg(short = 'H', long = "hold")]
    pub hold: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,

    /// Add task to the queue without immediately running tick
    #[arg(long = "no-tick")]
    pub no_tick: bool,

    /// Execute claimed tasks inline instead of spawning detached tmux sessions
    #[arg(long = "inline")]
    pub inline: bool,
}

pub fn execute(ctx: &mut ExecutionContext, args: &EnqueueArgs) -> Result<()> {
    execute_with_options(ctx, args, false).map(|_| ())
}

pub fn execute_with_options(
    ctx: &mut ExecutionContext,
    args: &EnqueueArgs,
    quiet: bool,
) -> Result<Option<String>> {
    let prompt = resolve_prompt_input(
        args.prompt.as_deref(),
        args.file.as_deref(),
        args.prompt_arg.as_deref(),
        true,
    )?
    .unwrap_or_default();
    let validated_replace = args
        .replace_labels
        .as_ref()
        .map(validate_label_map)
        .transpose()?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut labels = validated_replace.clone().unwrap_or_default();
        apply_label_specs(&mut labels, &args.label)?;
        let mut forwarded = vec!["enqueue".to_string(), "--file".to_string(), "-".to_string()];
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
        if let Some(ref continue_from) = args.continue_from {
            forwarded.push("--continue-from".to_string());
            forwarded.push(continue_from.clone());
        }
        if let Some(ref map) = validated_replace {
            for (k, vals) in map {
                if !vals.is_empty() {
                    forwarded.push("--label".to_string());
                    forwarded.push(format!("{}:{}", k, vals.join(",")));
                }
            }
        }
        for spec in &args.label {
            forwarded.push("--label".to_string());
            forwarded.push(spec.clone());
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
        parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, Some(&prompt), false)?;
        return Ok(None);
    }

    let parent_receipt = match args.continue_from.as_deref() {
        Some(target) => Some(crate::commands::resolve_run_receipt(ctx, target.trim())?),
        None => None,
    };

    let mut labels = match validated_replace {
        Some(map) => map,
        None => parent_receipt
            .as_ref()
            .map(|p| p.labels.clone())
            .unwrap_or_default(),
    };
    apply_label_specs(&mut labels, &args.label)?;

    let explicit_profile = args
        .profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            parent_receipt
                .as_ref()
                .map(|p| p.profile.trim())
                .filter(|s| !s.is_empty())
                .map(String::from)
        });
    match explicit_profile.as_deref() {
        Some(profile_name) => {
            if !ctx.config.profiles.contains_key(profile_name) {
                bail!(
                    "Unknown profile '{}'. Configure [saisonnier.profiles.{}] in .vignoble.toml.",
                    profile_name,
                    profile_name
                );
            }
        }
        None => {
            let expand_ctx = cli_core::config::PathExpandContext::from_env()?;
            let default_name = ctx.config.resolve_or_prompt_default_profile(&expand_ctx)?;
            if !ctx.config.profiles.contains_key(&default_name) {
                bail!(
                    "Unknown profile '{}'. Configure [saisonnier.profiles.{}] in .vignoble.toml.",
                    default_name,
                    default_name
                );
            }
        }
    }

    let branch = args
        .branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| parent_receipt.as_ref().map(|p| p.branch.clone()));
    let base = args
        .base
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| parent_receipt.as_ref().and_then(|p| p.base.clone()));
    let model = args
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            parent_receipt
                .as_ref()
                .and_then(|p| crate::agent::resolve_effective_receipt_model(&ctx.config, p))
        });
    let continue_from = parent_receipt.as_ref().map(|p| p.run_id.clone());
    let title = match args.title.as_deref() {
        Some(explicit) => normalize_title(Some(explicit)),
        None => parent_receipt
            .as_ref()
            .and_then(|p| normalize_title(p.title.as_deref())),
    };

    let paused_stash_sha = parent_receipt
        .as_ref()
        .and_then(|p| p.paused_stash_sha.clone());
    let task_id = generate_sortable_id();

    let mut task = QueuedTask {
        schema_version: SCHEMA_VERSION,
        task_id: task_id.clone(),
        created_at: now_iso8601_utc(),
        title,
        prompt,
        branch,
        base,
        profile: explicit_profile,
        model,
        continue_from,
        labels,
        hold: args.hold,
        interactive: false,
        paused_stash_sha,
        paused_from_run: None,
        last_error: None,
    };

    {
        let _lock = ctx.store.acquire_tick_lock()?;
        if let Some(mut parent) = parent_receipt {
            if let Ok(latest) = ctx.store.read_receipt(&parent.run_id) {
                parent = latest;
                if task.paused_stash_sha.is_none() {
                    task.paused_stash_sha = parent.paused_stash_sha.clone();
                }
                if args
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_none()
                {
                    if let Some(effective_model) =
                        crate::agent::resolve_effective_receipt_model(&ctx.config, &parent)
                    {
                        task.model = Some(effective_model);
                    }
                }
            }
            if (args.no_tick || args.hold)
                && parent.status != crate::store::RunStatus::Running
                && !crate::commands::is_receipt_process_alive(&parent)
            {
                let worktrees = git_core::worktree::list_worktrees(&ctx.git).unwrap_or_default();
                if let Some(wt) = crate::commands::find_worktree_owned_by_run(&worktrees, &parent) {
                    if let Ok(stash_sha) = git_core::worktree::snapshot_and_clean_worktree(
                        &ctx.git,
                        &wt.path,
                        &parent.run_id,
                    ) {
                        if let Some(sha) = stash_sha {
                            parent.paused_stash_sha = Some(sha.clone());
                            let _ = ctx.store.write_receipt(&parent);
                            task.paused_stash_sha = Some(sha);
                        }
                        let _ = git_core::worktree::release_worktree_to_pool(
                            &ctx.git,
                            &wt.path,
                            &wt.short_name,
                            false,
                        );
                    }
                }
            }
            if task.paused_stash_sha.is_none() {
                if let Some(sha) =
                    git_core::worktree::resolve_paused_stash_commit(&ctx.git, &parent.run_id)
                {
                    task.paused_stash_sha = Some(sha);
                }
            }

            ctx.store.write_task(&task)?;

            if let Ok(tasks) = ctx.store.list_tasks() {
                for existing in tasks {
                    if existing.task_id != task.task_id
                        && existing.hold
                        && (existing.paused_from_run.as_deref() == Some(parent.run_id.as_str())
                            || existing.continue_from.as_deref() == Some(parent.run_id.as_str()))
                    {
                        let _ = ctx.store.remove_task(&existing.task_id);
                    }
                }
            }
        } else {
            ctx.store.write_task(&task)?;
        }
    }

    if !quiet {
        if task.hold {
            println!(
                "{} Enqueued task {} {}",
                color_str("⏸", "yellow"),
                color_str(&task.task_id, "cyan"),
                color_str("(on hold)", "yellow")
            );
        } else {
            println!(
                "{}Enqueued task {}",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(&task.task_id, "cyan")
            );
        }
    }

    if !args.no_tick && !args.hold {
        let outcome = tick::execute_with_outcome(
            ctx,
            &TickArgs {
                parcelle: None,
                inline: args.inline,
                model: None,
            },
        )?;
        if !quiet
            && !outcome.started_runs.iter().any(|id| id == &task_id)
            && !outcome.skipped_tasks.iter().any(|(id, _)| id == &task_id)
        {
            if let Ok(Some(queued)) = ctx.store.find_task(&task_id) {
                if queued
                    .last_error
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    let worktrees =
                        git_core::worktree::list_worktrees(&ctx.git).unwrap_or_default();
                    if let Some(reason) =
                        git_core::worktree::describe_pool_unavailability(&ctx.git, &worktrees)
                    {
                        println!(
                            "  {}",
                            color_str(&format!("↳ waiting: no free cep ({})", reason), "grey")
                        );
                    }
                }
            }
        }
    }

    Ok(Some(task_id))
}
