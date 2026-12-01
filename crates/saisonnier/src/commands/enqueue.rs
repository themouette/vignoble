use crate::{
    commands::{
        tick::{self, TickArgs},
        ExecutionContext,
    },
    parcelle,
    store::{
        apply_label_specs, generate_sortable_id, normalize_title, now_iso8601_utc,
        validate_label_map, Labels, QueuedTask, SCHEMA_VERSION,
    },
};
use anyhow::{bail, Context, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use std::fs;
use std::io::{self, IsTerminal, Read};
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
    #[arg(long = "continue-from", value_name = "TARGET")]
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

fn resolve_prompt(args: &EnqueueArgs) -> Result<String> {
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

    bail!("No prompt provided. Pass a prompt argument, --prompt, --file, or pipe via stdin.")
}

pub fn execute(ctx: &mut ExecutionContext, args: &EnqueueArgs) -> Result<()> {
    let prompt = resolve_prompt(args)?;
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
        return parcelle::relay_command(
            &ctx.config,
            parcelle_name,
            &forwarded,
            Some(&prompt),
            false,
        );
    }

    let parent_receipt = match args.continue_from.as_deref() {
        Some(target) => Some(crate::commands::resolve_run_receipt(ctx, target.trim())?),
        None => None,
    };

    if let Some(ref parent) = parent_receipt {
        if parent.status != crate::store::RunStatus::Running
            && !crate::commands::is_receipt_process_alive(parent)
        {
            if let Ok(worktrees) = git_core::worktree::list_worktrees(&ctx.git) {
                if let Some(wt) = worktrees
                    .iter()
                    .find(|w| crate::commands::is_worktree_owned_by_run(w, &parent.run_id))
                {
                    let dirty =
                        git_core::worktree::is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(true);
                    if !dirty
                        && git_core::worktree::detach_worktree_head(&ctx.git, &wt.path).is_ok()
                        && git_core::worktree::unlock_worktree(&ctx.git, &wt.path).is_ok()
                    {
                        let _ = git_core::worktree::clear_agent_marker(&ctx.git, &wt.short_name);
                    }
                }
            }
        }
    }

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
        .or_else(|| parent_receipt.as_ref().and_then(|p| p.model.clone()));
    let continue_from = parent_receipt.as_ref().map(|p| p.run_id.clone());
    let title = match args.title.as_deref() {
        Some(explicit) => normalize_title(Some(explicit)),
        None => parent_receipt
            .as_ref()
            .and_then(|p| normalize_title(p.title.as_deref())),
    };

    let task = QueuedTask {
        schema_version: SCHEMA_VERSION,
        task_id: generate_sortable_id(),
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
    };

    ctx.store.write_task(&task)?;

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

    if !args.no_tick && !args.hold {
        tick::execute(
            ctx,
            &TickArgs {
                parcelle: None,
                inline: args.inline,
                model: None,
            },
        )?;
    }

    Ok(())
}
