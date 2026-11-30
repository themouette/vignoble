use crate::{
    commands::{resolve_filtered_targets, ExecutionContext, TargetScope},
    parcelle,
    store::{
        apply_label_specs, format_labels_display, parse_label_filters, parse_label_spec,
        validate_label_map,
    },
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use std::collections::BTreeMap;

#[derive(Args, Debug, Clone, Default)]
pub struct LabelArgs {
    /// Explicit target IDs when constructed programmatically
    #[arg(skip)]
    pub targets: Vec<String>,

    /// Replace the full label map before applying incremental label specifications
    #[arg(skip)]
    pub replace_labels: Option<BTreeMap<String, String>>,

    /// Filter tasks and runs by label (e.g. key:value, key, -key, -key:value)
    #[arg(
        short = 'f',
        long = "filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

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

    /// Target(s) (<cep>, <branch>, <task-id>, or <run-id>) and/or label specifications (key:value, +key:value, -key:value, -key)
    #[arg(
        value_name = "TARGET|SPEC",
        allow_hyphen_values = true,
        trailing_var_arg = true
    )]
    pub specs: Vec<String>,
}

fn is_positional_label_spec(token: &str) -> bool {
    let trimmed = token.trim();
    trimmed.starts_with('+')
        || trimmed.starts_with('-')
        || trimmed.contains(':')
        || trimmed.contains('=')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLabelArgs {
    pub targets: Vec<String>,
    pub filters: Vec<String>,
    pub specs: Vec<String>,
    pub parcelle: Option<String>,
}

impl LabelArgs {
    pub fn parcelle_query(&self) -> Result<Option<String>> {
        Ok(self.scan_args()?.parcelle)
    }

    pub fn clear_parcelle(&mut self) {
        self.parcelle = None;
        let mut filtered = Vec::with_capacity(self.specs.len());
        let mut idx = 0;
        while idx < self.specs.len() {
            let token = &self.specs[idx];
            if token == "-l" || token == "--label" || token == "-f" || token == "--filter" {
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

    fn scan_args(&self) -> Result<ResolvedLabelArgs> {
        let mut targets = self.targets.clone();
        let mut filters = self.filter.clone();
        let mut specs = self.label.clone();
        let mut parcelle = self.parcelle.clone();
        let mut seen_positional_spec = false;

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
            } else if token == "-f" || token == "--filter" {
                let Some(next) = self.specs.get(idx + 1) else {
                    bail!("Missing label filter after '{}'", token);
                };
                filters.push(next.clone());
                idx += 2;
            } else if let Some(rest) = token.strip_prefix("--filter=") {
                filters.push(rest.to_string());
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
            } else if token == "--" {
                idx += 1;
                while idx < self.specs.len() {
                    let rest_tok = &self.specs[idx];
                    if !seen_positional_spec && !is_positional_label_spec(rest_tok) {
                        targets.push(rest_tok.clone());
                    } else {
                        seen_positional_spec = true;
                        specs.push(rest_tok.clone());
                    }
                    idx += 1;
                }
            } else if !seen_positional_spec && !is_positional_label_spec(token) {
                targets.push(token.clone());
                idx += 1;
            } else {
                seen_positional_spec = true;
                specs.push(token.clone());
                idx += 1;
            }
        }

        Ok(ResolvedLabelArgs {
            targets,
            filters,
            specs,
            parcelle,
        })
    }

    pub fn resolve_args(&self) -> Result<ResolvedLabelArgs> {
        let resolved = self.scan_args()?;

        if resolved.targets.is_empty() && resolved.filters.is_empty() {
            bail!(
                "No target specified. Provide at least one target (<cep>, <branch>, <task-id>, or <run-id>) or '--filter <FILTER>'."
            );
        }

        if self.replace_labels.is_none() && resolved.specs.is_empty() {
            bail!(
                "No label specifications provided. Pass one or more label specs (e.g. key:value, +key:value, -key)."
            );
        }

        for spec in &resolved.specs {
            parse_label_spec(spec)?;
        }

        Ok(resolved)
    }
}

pub fn execute(ctx: &ExecutionContext, args: &LabelArgs) -> Result<()> {
    let resolved = args.resolve_args()?;
    let label_filters = parse_label_filters(&resolved.filters)?;
    let validated_replace = args
        .replace_labels
        .as_ref()
        .map(validate_label_map)
        .transpose()?;

    if let Some(ref parcelle_name) = resolved.parcelle {
        let mut forwarded = vec!["label".to_string()];
        for filter in &resolved.filters {
            forwarded.push("--filter".to_string());
            forwarded.push(filter.clone());
        }
        for spec in &resolved.specs {
            forwarded.push("--label".to_string());
            forwarded.push(spec.clone());
        }
        forwarded.extend(resolved.targets.iter().cloned());
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    let _lock = ctx.store.acquire_tick_lock()?;
    let matched = resolve_filtered_targets(
        ctx,
        TargetScope::QueuedAndAllRuns,
        &resolved.targets,
        &label_filters,
    )?;

    for mut task in matched.tasks {
        if let Some(ref map) = validated_replace {
            task.labels = map.clone();
        }
        apply_label_specs(&mut task.labels, &resolved.specs)?;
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
    }

    for mut receipt in matched.runs {
        if let Some(ref map) = validated_replace {
            receipt.labels = map.clone();
        }
        apply_label_specs(&mut receipt.labels, &resolved.specs)?;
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
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_label_args_resolves_targets_filters_specs_and_parcelle_tokens() {
        let mut args = LabelArgs {
            targets: Vec::new(),
            replace_labels: None,
            filter: vec!["stage:dev".to_string()],
            label: vec!["env:prod".to_string()],
            parcelle: None,
            specs: vec![
                "task-1".to_string(),
                "task-2".to_string(),
                "+feature:auth".to_string(),
                "-l".to_string(),
                "team:core".to_string(),
                "-f".to_string(),
                "-legacy".to_string(),
                "--filter=owner:platform".to_string(),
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
        let resolved = args.resolve_args().unwrap();
        assert_eq!(
            resolved.targets,
            vec!["task-1".to_string(), "task-2".to_string()]
        );
        assert_eq!(
            resolved.filters,
            vec![
                "stage:dev".to_string(),
                "-legacy".to_string(),
                "owner:platform".to_string()
            ]
        );
        assert_eq!(
            resolved.specs,
            vec![
                "env:prod".to_string(),
                "+feature:auth".to_string(),
                "team:core".to_string(),
                "stage:beta".to_string(),
                "-old".to_string()
            ]
        );
        assert_eq!(resolved.parcelle.as_deref(), Some("work/web-ui"));

        args.clear_parcelle();
        assert_eq!(args.parcelle_query().unwrap(), None);
        let cleared = args.resolve_args().unwrap();
        assert_eq!(cleared.targets, resolved.targets);
        assert_eq!(cleared.filters, resolved.filters);
        assert_eq!(cleared.specs, resolved.specs);
        assert_eq!(cleared.parcelle, None);

        let mut eq_args = LabelArgs {
            targets: Vec::new(),
            replace_labels: None,
            filter: Vec::new(),
            label: Vec::new(),
            parcelle: None,
            specs: vec![
                "task-1".to_string(),
                "+a:b".to_string(),
                "-P=devbox/web-ui".to_string(),
            ],
        };
        assert_eq!(
            eq_args.parcelle_query().unwrap().as_deref(),
            Some("devbox/web-ui")
        );
        eq_args.clear_parcelle();
        assert_eq!(eq_args.parcelle_query().unwrap(), None);
        assert_eq!(
            eq_args.specs,
            vec!["task-1".to_string(), "+a:b".to_string()]
        );

        let filter_only = LabelArgs {
            targets: Vec::new(),
            replace_labels: None,
            filter: vec!["feature:auth".to_string()],
            label: Vec::new(),
            parcelle: None,
            specs: vec!["+reviewed:yes".to_string(), "-wip".to_string()],
        };
        let f_resolved = filter_only.resolve_args().unwrap();
        assert!(f_resolved.targets.is_empty());
        assert_eq!(f_resolved.filters, vec!["feature:auth".to_string()]);
        assert_eq!(
            f_resolved.specs,
            vec!["+reviewed:yes".to_string(), "-wip".to_string()]
        );
    }
}
