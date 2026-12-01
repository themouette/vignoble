use crate::{
    commands::{
        resolve_filtered_targets,
        tick::{self, TickArgs},
        ExecutionContext, TargetScope,
    },
    parcelle,
    store::parse_label_filters,
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};

#[derive(Args, Debug, Clone, Default)]
pub struct HoldArgs {
    /// Queued task ID(s) (or prefix) or target branch name(s) to put on hold
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Match queued tasks by label filter (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(
        short = 'f',
        long = "filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

#[derive(Args, Debug, Clone, Default)]
pub struct UnholdArgs {
    /// Queued task ID(s) (or prefix) or target branch name(s) to unhold
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Match queued tasks by label filter (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(
        short = 'f',
        long = "filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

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
    if args.targets.is_empty() && args.filter.is_empty() {
        bail!(
            "No target specified. Provide at least one queued task ID/branch or '--filter <FILTER>'."
        );
    }
    let label_filters = parse_label_filters(&args.filter)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["hold".to_string()];
        for filter in &args.filter {
            forwarded.push("--filter".to_string());
            forwarded.push(filter.clone());
        }
        if !args.targets.is_empty() {
            forwarded.push("--".to_string());
            forwarded.extend(args.targets.iter().cloned());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    let _lock = ctx.store.acquire_tick_lock()?;
    let matched =
        resolve_filtered_targets(ctx, TargetScope::QueuedOnly, &args.targets, &label_filters)?;

    for mut task in matched.tasks {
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
    if args.targets.is_empty() && args.filter.is_empty() {
        bail!(
            "No target specified. Provide at least one queued task ID/branch or '--filter <FILTER>'."
        );
    }
    let label_filters = parse_label_filters(&args.filter)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["unhold".to_string()];
        for filter in &args.filter {
            forwarded.push("--filter".to_string());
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
        let matched =
            resolve_filtered_targets(ctx, TargetScope::QueuedOnly, &args.targets, &label_filters)?;

        for mut task in matched.tasks {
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
