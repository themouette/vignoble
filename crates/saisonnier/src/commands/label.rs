use crate::{
    commands::ExecutionContext,
    parcelle,
    store::{apply_label_specs, format_labels_display, parse_label_spec, validate_label_map},
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use std::collections::BTreeMap;

#[derive(Args, Debug, Clone, Default)]
pub struct LabelArgs {
    /// Queued task ID or run ID (or prefix) to label
    pub id: String,

    /// Replace the full label map before applying incremental label specifications
    #[arg(skip)]
    pub replace_labels: Option<BTreeMap<String, String>>,

    /// Label specifications (key:value, +key:value, -key:value, -key)
    #[arg(
        short = 'l',
        long = "label",
        value_name = "SPEC",
        allow_hyphen_values = true
    )]
    pub label: Vec<String>,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,

    /// Label specifications (key:value, +key:value, -key:value, -key)
    #[arg(
        value_name = "SPEC",
        allow_hyphen_values = true,
        trailing_var_arg = true
    )]
    pub specs: Vec<String>,
}

impl LabelArgs {
    pub fn parcelle_query(&self) -> Result<Option<String>> {
        Ok(self.scan_specs()?.1)
    }

    pub fn clear_parcelle(&mut self) {
        self.parcelle = None;
        let mut filtered = Vec::with_capacity(self.specs.len());
        let mut idx = 0;
        while idx < self.specs.len() {
            let token = &self.specs[idx];
            if token == "-l" || token == "--label" {
                filtered.push(token.clone());
                if let Some(next) = self.specs.get(idx + 1) {
                    filtered.push(next.clone());
                }
                idx += 2;
            } else if token == "-P" || token == "--parcelle" {
                idx += 2;
            } else if token.starts_with("--parcelle=") || token.starts_with("-P=") {
                idx += 1;
            } else {
                filtered.push(token.clone());
                idx += 1;
            }
        }
        self.specs = filtered;
    }

    fn scan_specs(&self) -> Result<(Vec<String>, Option<String>)> {
        let mut specs = self.label.clone();
        let mut parcelle = self.parcelle.clone();

        let mut idx = 0;
        while idx < self.specs.len() {
            let token = &self.specs[idx];
            if token == "-l" || token == "--label" {
                let Some(next) = self.specs.get(idx + 1) else {
                    bail!("Missing label specification after '{}'", token);
                };
                specs.push(next.clone());
                idx += 2;
            } else if let Some(rest) = token.strip_prefix("--label=") {
                specs.push(rest.to_string());
                idx += 1;
            } else if token == "-P" || token == "--parcelle" {
                let Some(next) = self.specs.get(idx + 1) else {
                    bail!("Missing parcelle name after '{}'", token);
                };
                parcelle = Some(next.clone());
                idx += 2;
            } else if let Some(rest) = token
                .strip_prefix("--parcelle=")
                .or_else(|| token.strip_prefix("-P="))
            {
                parcelle = Some(rest.to_string());
                idx += 1;
            } else {
                specs.push(token.clone());
                idx += 1;
            }
        }

        Ok((specs, parcelle))
    }

    fn resolve_specs_and_parcelle(&self) -> Result<(Vec<String>, Option<String>)> {
        let (specs, parcelle) = self.scan_specs()?;

        if self.replace_labels.is_none() && specs.is_empty() {
            bail!(
                "No label specifications provided. Pass one or more label specs (e.g. key:value, +key:value, -key)."
            );
        }

        for spec in &specs {
            parse_label_spec(spec)?;
        }

        Ok((specs, parcelle))
    }
}

pub fn execute(ctx: &ExecutionContext, args: &LabelArgs) -> Result<()> {
    let (specs, parcelle_opt) = args.resolve_specs_and_parcelle()?;
    let validated_replace = args
        .replace_labels
        .as_ref()
        .map(validate_label_map)
        .transpose()?;

    if let Some(ref parcelle_name) = parcelle_opt {
        let mut forwarded = vec!["label".to_string(), args.id.clone()];
        for spec in &specs {
            forwarded.push(spec.clone());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    let _lock = ctx.store.acquire_tick_lock()?;

    if let Some(mut task) = ctx.store.find_task(&args.id)? {
        if let Some(map) = validated_replace {
            task.labels = map;
        }
        apply_label_specs(&mut task.labels, &specs)?;
        ctx.store.write_task(&task)?;
        let formatted = if task.labels.is_empty() {
            "(none)".to_string()
        } else {
            format!("[{}]", format_labels_display(&task.labels))
        };
        println!(
            "{}Updated labels on queued task {}: {}",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&task.task_id, "cyan"),
            formatted
        );
        return Ok(());
    }

    if let Some(mut receipt) = ctx.store.find_receipt(&args.id)? {
        if let Some(map) = validated_replace {
            receipt.labels = map;
        }
        apply_label_specs(&mut receipt.labels, &specs)?;
        ctx.store.write_receipt(&receipt)?;
        let formatted = if receipt.labels.is_empty() {
            "(none)".to_string()
        } else {
            format!("[{}]", format_labels_display(&receipt.labels))
        };
        println!(
            "{}Updated labels on run {}: {}",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&receipt.run_id, "cyan"),
            formatted
        );
        return Ok(());
    }

    bail!("No run or queued task found matching '{}'", args.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_label_args_resolves_and_clears_short_and_long_parcelle_tokens() {
        let mut args = LabelArgs {
            id: "task-1".to_string(),
            replace_labels: None,
            label: vec!["env:prod".to_string()],
            parcelle: None,
            specs: vec![
                "+feature:auth".to_string(),
                "-l".to_string(),
                "team:core".to_string(),
                "-P".to_string(),
                "work/web-ui".to_string(),
                "--label=stage:beta".to_string(),
                "-old".to_string(),
            ],
        };
        assert_eq!(
            args.parcelle_query().unwrap().as_deref(),
            Some("work/web-ui")
        );
        let (specs, parcelle) = args.resolve_specs_and_parcelle().unwrap();
        assert_eq!(
            specs,
            vec![
                "env:prod".to_string(),
                "+feature:auth".to_string(),
                "team:core".to_string(),
                "stage:beta".to_string(),
                "-old".to_string()
            ]
        );
        assert_eq!(parcelle.as_deref(), Some("work/web-ui"));

        args.clear_parcelle();
        assert_eq!(args.parcelle_query().unwrap(), None);
        let (cleared_specs, cleared_parcelle) = args.resolve_specs_and_parcelle().unwrap();
        assert_eq!(cleared_specs, specs);
        assert_eq!(cleared_parcelle, None);

        let mut eq_args = LabelArgs {
            id: "task-1".to_string(),
            replace_labels: None,
            label: Vec::new(),
            parcelle: None,
            specs: vec!["+a:b".to_string(), "-P=devbox/web-ui".to_string()],
        };
        assert_eq!(
            eq_args.parcelle_query().unwrap().as_deref(),
            Some("devbox/web-ui")
        );
        eq_args.clear_parcelle();
        assert_eq!(eq_args.parcelle_query().unwrap(), None);
        assert_eq!(eq_args.specs, vec!["+a:b".to_string()]);
    }
}
