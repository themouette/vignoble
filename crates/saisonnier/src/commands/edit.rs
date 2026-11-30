use crate::{
    commands::{
        resolve_run_target_in,
        tick::{self, TickArgs},
        ExecutionContext,
    },
    parcelle,
    store::{
        apply_label_spec, apply_label_specs, format_labels_display, normalize_title,
        validate_label_map, QueuedTask,
    },
};
use anyhow::{bail, Context, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use git_core::worktree::list_worktrees;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Args, Debug, Clone, Default)]
pub struct EditArgs {
    /// Queued task ID or run target (<cep>, <branch>, or <run-id>) to edit
    pub id: String,

    /// Update task or run title (pass "" to reset to prompt fallback)
    #[arg(short = 't', long = "title")]
    pub title: Option<String>,

    /// Replace the task prompt text directly
    #[arg(short = 'p', long = "prompt")]
    pub prompt: Option<String>,

    /// Replace the task prompt from a file
    #[arg(short = 'f', long = "file")]
    pub file: Option<PathBuf>,

    /// Update target branch name (pass "" to reset to auto-generated branch)
    #[arg(short = 'b', long = "branch")]
    pub branch: Option<String>,

    /// Update base ref (pass "" to reset to default base ref)
    #[arg(long = "base")]
    pub base: Option<String>,

    /// Update agent profile name (pass "" to reset to default profile)
    #[arg(long = "profile")]
    pub profile: Option<String>,

    /// Update model name (pass "" to reset to default model)
    #[arg(short = 'm', long = "model")]
    pub model: Option<String>,

    /// Replace the full label map before applying incremental `--label` specs
    #[arg(skip)]
    pub replace_labels: Option<BTreeMap<String, String>>,

    /// Add, overwrite, or remove key:value labels (e.g. -l key:val -l +a:b -l -old)
    #[arg(
        short = 'l',
        long = "label",
        value_name = "SPEC",
        allow_hyphen_values = true
    )]
    pub label: Vec<String>,

    /// Put the queued task on hold so workers skip it until unheld
    #[arg(long = "hold", conflicts_with = "unhold")]
    pub hold: bool,

    /// Release hold on the queued task so workers can claim it
    #[arg(long = "unhold", conflicts_with = "hold")]
    pub unhold: bool,

    /// Do not run tick when unholding a task
    #[arg(long = "no-tick")]
    pub no_tick: bool,

    /// Execute claimed tasks inline instead of spawning detached tmux sessions
    #[arg(long = "inline")]
    pub inline: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

pub fn execute(ctx: &ExecutionContext, args: &EditArgs) -> Result<()> {
    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["edit".to_string(), args.id.clone()];
        if let Some(ref title) = args.title {
            forwarded.push("--title".to_string());
            forwarded.push(title.clone());
        }
        if let Some(ref prompt) = args.prompt {
            forwarded.push("--prompt".to_string());
            forwarded.push(prompt.clone());
        }
        if let Some(ref file) = args.file {
            let text = fs::read_to_string(file)
                .with_context(|| format!("Failed to read prompt file {}", file.display()))?;
            forwarded.push("--prompt".to_string());
            forwarded.push(text);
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
            forwarded.push("--label".to_string());
            forwarded.push(spec.clone());
        }
        if args.hold {
            forwarded.push("--hold".to_string());
        }
        if args.unhold {
            forwarded.push("--unhold".to_string());
        }
        if args.no_tick {
            forwarded.push("--no-tick".to_string());
        }
        if args.inline {
            forwarded.push("--inline".to_string());
        }
        let interactive = args.title.is_none()
            && args.prompt.is_none()
            && args.file.is_none()
            && args.branch.is_none()
            && args.base.is_none()
            && args.profile.is_none()
            && args.model.is_none()
            && args.label.is_empty()
            && !args.hold
            && !args.unhold;
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, interactive);
    }

    let has_non_title_edits = args.prompt.is_some()
        || args.file.is_some()
        || args.branch.is_some()
        || args.base.is_some()
        || args.profile.is_some()
        || args.model.is_some()
        || args.replace_labels.is_some()
        || !args.label.is_empty()
        || args.hold
        || args.unhold;
    let has_flag_edits = args.title.is_some() || has_non_title_edits;

    let (task_id, was_held, is_held) = if has_flag_edits {
        let _lock = ctx.store.acquire_tick_lock()?;
        let Some(mut task) = ctx.store.find_task(&args.id)? else {
            let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
            if let Some(mut receipt) = resolve_run_target_in(&ctx.store, &worktrees, &args.id)? {
                if has_non_title_edits {
                    bail!(
                        "Task '{}' has already started or finished; only queued tasks can be edited (or pass '--title <title>' to update a run's title).",
                        args.id
                    );
                }
                if let Some(ref title) = args.title {
                    receipt.title = normalize_title(Some(title));
                    ctx.store.write_receipt(&receipt)?;
                    println!(
                        "{}Updated run {}",
                        color_str(GREEN_TICK_SYMBOL, "green"),
                        color_str(&receipt.run_id, "cyan")
                    );
                    return Ok(());
                }
            }
            bail!("No queued task found matching '{}'", args.id);
        };
        let was_held = task.hold;

        if let Some(ref title) = args.title {
            task.title = normalize_title(Some(title));
        }

        if let Some(ref file) = args.file {
            let content = fs::read_to_string(file)
                .with_context(|| format!("Failed to read prompt file {}", file.display()))?;
            if content.trim().is_empty() {
                bail!("Task prompt cannot be empty");
            }
            task.prompt = content;
        } else if let Some(ref prompt) = args.prompt {
            if prompt.trim().is_empty() {
                bail!("Task prompt cannot be empty");
            }
            task.prompt = prompt.clone();
        }

        if let Some(ref branch) = args.branch {
            let trimmed = branch.trim();
            task.branch = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(ref base) = args.base {
            let trimmed = base.trim();
            task.base = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(ref profile) = args.profile {
            let trimmed = profile.trim();
            if trimmed.is_empty() {
                task.profile = None;
            } else {
                if !ctx.config.profiles.contains_key(trimmed) {
                    bail!(
                        "Unknown profile '{}'. Configure [saisonnier.profiles.{}] in .vignoble.toml.",
                        trimmed,
                        trimmed
                    );
                }
                task.profile = Some(trimmed.to_string());
            }
        }
        if let Some(ref model) = args.model {
            let trimmed = model.trim();
            task.model = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
        if let Some(ref map) = args.replace_labels {
            task.labels = validate_label_map(map)?;
        }
        if !args.label.is_empty() {
            apply_label_specs(&mut task.labels, &args.label)?;
        }
        if args.hold {
            task.hold = true;
        } else if args.unhold {
            task.hold = false;
        }

        ctx.store.write_task(&task)?;
        (task.task_id, was_held, task.hold)
    } else {
        let Some(mut task) = ctx.store.find_task(&args.id)? else {
            let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
            if resolve_run_target_in(&ctx.store, &worktrees, &args.id)?.is_some() {
                bail!(
                    "Task '{}' has already started or finished; only queued tasks can be edited (or pass '--title <title>' to update a run's title).",
                    args.id
                );
            }
            bail!("No queued task found matching '{}'", args.id);
        };
        let was_held = task.hold;
        let initial_buffer = render_editor_buffer(&task);
        let edited = edit_prompt_in_editor(&task.task_id, &initial_buffer)?;
        parse_editor_buffer(&mut task, &edited)?;
        if let Some(ref profile) = task.profile {
            if !ctx.config.profiles.contains_key(profile) {
                bail!(
                    "Unknown profile '{}'. Configure [saisonnier.profiles.{}] in .vignoble.toml.",
                    profile,
                    profile
                );
            }
        }

        let _lock = ctx.store.acquire_tick_lock()?;
        if ctx.store.find_task(&task.task_id)?.is_none() {
            bail!(
                "Task '{}' was claimed or cancelled while editing.",
                task.task_id
            );
        }
        ctx.store.write_task(&task)?;
        (task.task_id, was_held, task.hold)
    };

    println!(
        "{}Updated queued task {}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&task_id, "cyan")
    );

    if was_held && !is_held && !args.no_tick {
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

pub fn render_editor_buffer(task: &QueuedTask) -> String {
    let title = task.title.as_deref().unwrap_or("");
    let branch = task.branch.as_deref().unwrap_or("");
    let base = task.base.as_deref().unwrap_or("");
    let profile = task.profile.as_deref().unwrap_or("");
    let model = task.model.as_deref().unwrap_or("");
    let labels = format_labels_display(&task.labels);
    format!(
        "# Edit queued task {}\n\
         # title: {}\n\
         # branch: {}\n\
         # base: {}\n\
         # profile: {}\n\
         # model: {}\n\
         # labels: {}\n\
         # hold: {}\n\
         #\n\
         {}",
        task.task_id, title, branch, base, profile, model, labels, task.hold, task.prompt
    )
}

pub fn parse_editor_buffer(task: &mut QueuedTask, content: &str) -> Result<()> {
    let mut title_opt: Option<String> = None;
    let mut branch_opt: Option<String> = None;
    let mut base_opt: Option<String> = None;
    let mut profile_opt: Option<String> = None;
    let mut model_opt: Option<String> = None;
    let mut labels_line: Option<String> = None;
    let mut label_ops: Vec<String> = Vec::new();
    let mut hold_opt: Option<String> = None;

    let mut prompt_byte_offset = 0;
    for line in content.split_inclusive('\n') {
        let trimmed = line.trim();
        let is_header = if trimmed == "#" || trimmed.starts_with("# Edit queued task") {
            true
        } else if let Some(comment) = trimmed.strip_prefix('#') {
            let directive = comment.trim_start();
            if let Some(val) = directive.strip_prefix("title:") {
                title_opt = Some(val.trim().to_string());
                true
            } else if let Some(val) = directive.strip_prefix("branch:") {
                branch_opt = Some(val.trim().to_string());
                true
            } else if let Some(val) = directive.strip_prefix("base:") {
                base_opt = Some(val.trim().to_string());
                true
            } else if let Some(val) = directive.strip_prefix("profile:") {
                profile_opt = Some(val.trim().to_string());
                true
            } else if let Some(val) = directive.strip_prefix("model:") {
                model_opt = Some(val.trim().to_string());
                true
            } else if let Some(val) = directive.strip_prefix("labels:") {
                labels_line = Some(val.trim().to_string());
                true
            } else if let Some(val) = directive.strip_prefix("label:") {
                let spec = val.trim();
                if !spec.is_empty() {
                    label_ops.push(spec.to_string());
                }
                true
            } else if let Some(val) = directive.strip_prefix("hold:") {
                hold_opt = Some(val.trim().to_string());
                true
            } else {
                false
            }
        } else {
            false
        };

        if is_header {
            prompt_byte_offset += line.len();
        } else {
            break;
        }
    }

    let prompt_body = &content[prompt_byte_offset..];
    if prompt_body.trim().is_empty() {
        bail!(
            "Edited prompt is empty; aborting update for task '{}'",
            task.task_id
        );
    }

    if let Some(title) = title_opt {
        task.title = normalize_title(Some(&title));
    }
    if let Some(branch) = branch_opt {
        task.branch = if branch.is_empty() {
            None
        } else {
            Some(branch)
        };
    }
    if let Some(base) = base_opt {
        task.base = if base.is_empty() { None } else { Some(base) };
    }
    if let Some(profile) = profile_opt {
        task.profile = if profile.is_empty() {
            None
        } else {
            Some(profile)
        };
    }
    if let Some(model) = model_opt {
        task.model = if model.is_empty() { None } else { Some(model) };
    }
    if let Some(labels_raw) = labels_line {
        let mut updated = BTreeMap::new();
        for spec in labels_raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            apply_label_spec(&mut updated, spec)?;
        }
        apply_label_specs(&mut updated, &label_ops)?;
        task.labels = updated;
    } else if !label_ops.is_empty() {
        apply_label_specs(&mut task.labels, &label_ops)?;
    }
    if let Some(raw_hold) = hold_opt {
        match raw_hold.to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" | "on" => task.hold = true,
            "false" | "no" | "0" | "off" | "" => task.hold = false,
            _ => bail!(
                "Invalid hold value '{}': expected 'true' or 'false'",
                raw_hold
            ),
        }
    }

    task.prompt = prompt_body.to_string();
    Ok(())
}

fn edit_prompt_in_editor(task_id: &str, current_prompt: &str) -> Result<String> {
    let editor = env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| env::var("EDITOR").ok().filter(|s| !s.trim().is_empty()))
        .unwrap_or_else(|| "vi".to_string());

    let edit_path = env::temp_dir().join(format!(
        "saisonnier-edit-{}-{}.md",
        task_id,
        std::process::id()
    ));
    fs::write(&edit_path, current_prompt).with_context(|| {
        format!(
            "Failed to write temporary prompt file {}",
            edit_path.display()
        )
    })?;

    let status_res = Command::new("sh")
        .arg("-c")
        .arg(format!("{} \"$1\"", editor))
        .arg("sh")
        .arg(&edit_path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("Failed to launch editor '{}'", editor));

    let status = match status_res {
        Ok(status) => status,
        Err(err) => {
            let _ = fs::remove_file(&edit_path);
            return Err(err);
        }
    };

    if !status.success() {
        let _ = fs::remove_file(&edit_path);
        bail!("Editor '{}' exited with status {}", editor, status);
    }

    let updated = fs::read_to_string(&edit_path)
        .with_context(|| format!("Failed to read edited prompt from {}", edit_path.display()));
    let _ = fs::remove_file(&edit_path);
    updated
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::SCHEMA_VERSION;

    fn sample_task() -> QueuedTask {
        let mut labels = BTreeMap::new();
        labels.insert("env".to_string(), "staging".to_string());
        labels.insert("feature".to_string(), "auth".to_string());
        QueuedTask {
            schema_version: SCHEMA_VERSION,
            task_id: "20261129-0001-abcdef".to_string(),
            created_at: "2026-11-29T00:00:00Z".to_string(),
            title: Some("OAuth Login".to_string()),
            prompt: "Implement OAuth login\nWith refresh tokens\n".to_string(),
            branch: Some("feat/oauth".to_string()),
            base: Some("origin/main".to_string()),
            profile: Some("pi".to_string()),
            model: Some("opus".to_string()),
            continue_from: None,
            labels,
            hold: false,
            interactive: false,
        }
    }

    #[test]
    fn test_render_and_parse_editor_buffer_roundtrip_and_mutations() {
        let mut task = sample_task();
        let rendered = render_editor_buffer(&task);
        assert!(rendered.contains("# labels: env:staging, feature:auth\n"));
        assert!(rendered.contains("# hold: false\n"));

        // Roundtrip without changes preserves all fields and prompt.
        parse_editor_buffer(&mut task, &rendered).unwrap();
        assert_eq!(task, sample_task());

        // Editing headers and repeatable `# label:` directives mutates task metadata, labels, and hold state.
        let edited = "\
# Edit queued task 20261129-0001-abcdef
# branch: feat/new-oauth
# base: 
# profile: claude
# model: sonnet
# labels: env=prod, team:security
# label: +priority:high
# label: -team:security
# hold: true
#
# Markdown Heading Preserved
Updated body line
";
        parse_editor_buffer(&mut task, edited).unwrap();
        assert_eq!(task.branch.as_deref(), Some("feat/new-oauth"));
        assert_eq!(task.base, None);
        assert_eq!(task.profile.as_deref(), Some("claude"));
        assert_eq!(task.model.as_deref(), Some("sonnet"));
        assert!(task.hold);
        assert_eq!(task.labels.len(), 2);
        assert_eq!(task.labels.get("env").map(String::as_str), Some("prod"));
        assert_eq!(
            task.labels.get("priority").map(String::as_str),
            Some("high")
        );
        assert_eq!(
            task.prompt,
            "# Markdown Heading Preserved\nUpdated body line\n"
        );
    }
}
