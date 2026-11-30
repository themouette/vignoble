use crate::{
    commands::{
        tick::{self, TickArgs},
        ExecutionContext,
    },
    parcelle,
    store::{matches_label_filters, parse_label_filters, QueuedTask},
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};

#[derive(Args, Debug, Clone, Default)]
pub struct HoldArgs {
    /// Queued task ID(s) (or prefix) or target branch name(s) to put on hold
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Match queued tasks by label filter (e.g. key:value, key, -key, -key:value)
    #[arg(
        short = 'l',
        long = "label",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub label: Vec<String>,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct UnholdArgs {
    /// Queued task ID(s) (or prefix) or target branch name(s) to unhold
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Match queued tasks by label filter (e.g. key:value, key, -key, -key:value)
    #[arg(
        short = 'l',
        long = "label",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub label: Vec<String>,

    /// Release hold without immediately running tick
    #[arg(long = "no-tick")]
    pub no_tick: bool,

    /// Execute claimed tasks inline instead of spawning detached tmux sessions
    #[arg(long = "inline")]
    pub inline: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

pub fn execute_hold(ctx: &ExecutionContext, args: &HoldArgs) -> Result<()> {
    if args.targets.is_empty() && args.label.is_empty() {
        bail!(
            "No target specified. Provide at least one queued task ID/branch or '--label <FILTER>'."
        );
    }
    let label_filters = parse_label_filters(&args.label)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["hold".to_string()];
        for filter in &args.label {
            forwarded.push("--label".to_string());
            forwarded.push(filter.clone());
        }
        if !args.targets.is_empty() {
            forwarded.push("--".to_string());
            forwarded.extend(args.targets.iter().cloned());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    let _lock = ctx.store.acquire_tick_lock()?;
    let matched = resolve_matching_tasks(ctx, &args.targets, &label_filters)?;

    for mut task in matched {
        task.hold = true;
        ctx.store.write_task(&task)?;
        let branch = task.branch.as_deref().unwrap_or("(auto)");
        println!(
            "{} Held task {} ({})",
            color_str("⏸", "yellow"),
            color_str(&task.task_id, "cyan"),
            color_str(branch, "yellow")
        );
    }

    Ok(())
}

pub fn execute_unhold(ctx: &ExecutionContext, args: &UnholdArgs) -> Result<()> {
    if args.targets.is_empty() && args.label.is_empty() {
        bail!(
            "No target specified. Provide at least one queued task ID/branch or '--label <FILTER>'."
        );
    }
    let label_filters = parse_label_filters(&args.label)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["unhold".to_string()];
        for filter in &args.label {
            forwarded.push("--label".to_string());
            forwarded.push(filter.clone());
        }
        if args.no_tick {
            forwarded.push("--no-tick".to_string());
        }
        if args.inline {
            forwarded.push("--inline".to_string());
        }
        if !args.targets.is_empty() {
            forwarded.push("--".to_string());
            forwarded.extend(args.targets.iter().cloned());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    {
        let _lock = ctx.store.acquire_tick_lock()?;
        let matched = resolve_matching_tasks(ctx, &args.targets, &label_filters)?;

        for mut task in matched {
            task.hold = false;
            ctx.store.write_task(&task)?;
            let branch = task.branch.as_deref().unwrap_or("(auto)");
            println!(
                "{}Unheld task {} ({})",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(&task.task_id, "cyan"),
                color_str(branch, "yellow")
            );
        }
    }

    if !args.no_tick {
        tick::execute(
            ctx,
            &TickArgs {
                model: None,
                parcelle: None,
                inline: args.inline,
            },
        )?;
    }

    Ok(())
}

fn resolve_matching_tasks(
    ctx: &ExecutionContext,
    targets: &[String],
    label_filters: &[crate::store::LabelFilter],
) -> Result<Vec<QueuedTask>> {
    let all_tasks = ctx.store.list_tasks()?;

    if targets.is_empty() {
        let matched: Vec<QueuedTask> = all_tasks
            .into_iter()
            .filter(|t| matches_label_filters(&t.labels, label_filters))
            .collect();
        if matched.is_empty() {
            bail!("No queued tasks found matching label filter");
        }
        return Ok(matched);
    }

    let mut matched = Vec::new();
    for target in targets {
        let resolved = find_tasks_by_target(&all_tasks, target)?;
        for task in resolved {
            if !label_filters.is_empty() && !matches_label_filters(&task.labels, label_filters) {
                continue;
            }
            if !matched
                .iter()
                .any(|existing: &QueuedTask| existing.task_id == task.task_id)
            {
                matched.push(task);
            }
        }
    }

    if matched.is_empty() {
        bail!("No queued tasks found matching targets and label filter");
    }

    Ok(matched)
}

fn find_tasks_by_target(all_tasks: &[QueuedTask], target: &str) -> Result<Vec<QueuedTask>> {
    if let Some(exact) = all_tasks.iter().find(|t| t.task_id == target) {
        return Ok(vec![exact.clone()]);
    }

    let branch_matches: Vec<QueuedTask> = all_tasks
        .iter()
        .filter(|t| t.branch.as_deref() == Some(target))
        .cloned()
        .collect();
    if !branch_matches.is_empty() {
        return Ok(branch_matches);
    }

    let prefix_matches: Vec<&QueuedTask> = all_tasks
        .iter()
        .filter(|t| t.task_id.starts_with(target))
        .collect();
    match prefix_matches.as_slice() {
        [only] => Ok(vec![(*only).clone()]),
        [] => bail!("No queued task found matching '{}'", target),
        _ => bail!("Task ID prefix '{}' is ambiguous", target),
    }
}
