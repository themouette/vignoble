use crate::{
    commands::{
        read_prompt_from_path_or_stdin, resolve_filtered_targets,
        tick::{self, TickArgs},
        ExecutionContext, TargetScope,
    },
    parcelle,
    store::{
        apply_label_spec, apply_label_specs, format_labels_display, normalize_title,
        parse_label_filters, parse_label_spec, split_label_spec_list, validate_label_map, Labels,
        QueuedTask,
    },
};
use anyhow::{bail, Context, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Args, Debug, Clone, Default)]
pub struct EditArgs {
    /// Queued task ID or run target (<cep>, <branch>, or <run-id>) to edit (optional when --filter is used)
    pub id: Option<String>,

    /// Filter tasks and runs by label (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(
        short = 'f',
        long = "filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

    /// Update task or run title (pass "" to reset to prompt fallback)
    #[arg(short = 't', long = "title")]
    pub title: Option<String>,

    /// Replace the task prompt text directly
    #[arg(short = 'p', long = "prompt")]
    pub prompt: Option<String>,

    /// Replace the task prompt from a file (use '-' for stdin)
    #[arg(short = 'F', long = "file")]
    pub file: Option<PathBuf>,

    /// Update target branch name (pass "" to reset to auto-generated branch)
    #[arg(short = 'b', long = "branch")]
    pub branch: Option<String>,

    /// Update base ref (pass "" to reset to default base ref; exported as SAISONNIER_BASE)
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
    pub replace_labels: Option<Labels>,

    /// Add, overwrite, or remove key:value labels (e.g. -l key:val -l +k:v1,v2 -l -old)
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

fn read_prompt_file(path: &Path) -> Result<String> {
    let content = read_prompt_from_path_or_stdin(path)?;
    if content.trim().is_empty() {
        bail!("Task prompt cannot be empty");
    }
    Ok(content)
}

pub fn execute(ctx: &ExecutionContext, args: &EditArgs) -> Result<()> {
    if args.id.is_none() && args.filter.is_empty() {
        bail!(
            "No target specified. Provide a target (<cep>, <branch>, <task-id>, or <run-id>) or '--filter <FILTER>'."
        );
    }
    let label_filters = parse_label_filters(&args.filter)?;

    let has_task_only_edits = args.prompt.is_some()
        || args.file.is_some()
        || args.branch.is_some()
        || args.base.is_some()
        || args.profile.is_some()
        || args.model.is_some()
        || args.hold
        || args.unhold;
    let has_shared_edits =
        args.title.is_some() || args.replace_labels.is_some() || !args.label.is_empty();
    let has_flag_edits = has_task_only_edits || has_shared_edits;

    if !has_flag_edits && (args.id.is_none() || !args.filter.is_empty()) {
        bail!(
            "Interactive $EDITOR mode requires a single target without '--filter'. Pass a target (<task-id>) or specify at least one mutation flag (such as --title, --prompt, -F/--file, -b/--branch, --base, --profile, -m/--model, -l/--label, --hold, or --unhold)."
        );
    }

    let file_prompt = args.file.as_deref().map(read_prompt_file).transpose()?;
    if let Some(ref prompt) = args.prompt {
        if prompt.trim().is_empty() {
            bail!("Task prompt cannot be empty");
        }
    }
    let validated_replace = args
        .replace_labels
        .as_ref()
        .map(validate_label_map)
        .transpose()?;
    for spec in &args.label {
        parse_label_spec(spec)?;
    }

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["edit".to_string()];
        if let Some(ref id) = args.id {
            forwarded.push(id.clone());
        }
        for filter in &args.filter {
            forwarded.push("--filter".to_string());
            forwarded.push(filter.clone());
        }
        if let Some(ref title) = args.title {
            forwarded.push("--title".to_string());
            forwarded.push(title.clone());
        }
        let stdin_payload = if let Some(ref text) = file_prompt {
            forwarded.push("--file".to_string());
            forwarded.push("-".to_string());
            Some(text.as_str())
        } else {
            if let Some(ref prompt) = args.prompt {
                forwarded.push("--prompt".to_string());
                forwarded.push(prompt.clone());
            }
            None
        };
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
        let interactive = !has_flag_edits;
        return parcelle::relay_command(
            &ctx.config,
            parcelle_name,
            &forwarded,
            stdin_payload,
            interactive,
        );
    }

    let explicit_targets: Vec<String> = args.id.iter().cloned().collect();

    if has_flag_edits {
        if let Some(ref profile) = args.profile {
            let trimmed = profile.trim();
            if !trimmed.is_empty() && !ctx.config.profiles.contains_key(trimmed) {
                bail!(
                    "Unknown profile '{}'. Configure [saisonnier.profiles.{}] in .vignoble.toml.",
                    trimmed,
                    trimmed
                );
            }
        }

        let mut any_unheld = false;
        {
            let _lock = ctx.store.acquire_tick_lock()?;
            let matched = resolve_filtered_targets(
                ctx,
                TargetScope::QueuedAndAllRuns,
                &explicit_targets,
                &label_filters,
            )?;

            if has_task_only_edits && matched.tasks.is_empty() {
                if let Some(ref id) = args.id {
                    bail!(
                        "Task '{}' has already started or finished; only queued tasks can be edited (or pass '--title <title>' or '--label <spec>' to update a run).",
                        id
                    );
                }
                bail!(
                    "Matching task(s) have already started or finished; only queued tasks can be edited with prompt, branch, base, profile, model, or hold flags (or pass '--title' / '--label' to update runs)."
                );
            }

            for mut task in matched.tasks {
                let was_held = task.hold;

                if let Some(ref title) = args.title {
                    task.title = normalize_title(Some(title));
                }

                if let Some(ref content) = file_prompt {
                    task.prompt = content.clone();
                } else if let Some(ref prompt) = args.prompt {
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
                    task.profile = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    };
                }
                if let Some(ref model) = args.model {
                    let trimmed = model.trim();
                    task.model = if trimmed.is_empty() {
                        None
                    } else {
                        Some(trimmed.to_string())
                    };
                }
                if let Some(ref map) = validated_replace {
                    task.labels = map.clone();
                }
                if !args.label.is_empty() {
                    apply_label_specs(&mut task.labels, &args.label)?;
                }
                if args.hold {
                    task.hold = true;
                } else if args.unhold {
                    task.hold = false;
                }
                task.last_error = None;

                ctx.store.write_task(&task)?;
                println!(
                    "{}Updated queued task {}",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    color_str(&task.task_id, "cyan")
                );
                if was_held && !task.hold {
                    any_unheld = true;
                }
            }

            if !has_task_only_edits {
                for mut receipt in matched.runs {
                    if let Some(ref title) = args.title {
                        receipt.title = normalize_title(Some(title));
                    }
                    if let Some(ref map) = validated_replace {
                        receipt.labels = map.clone();
                    }
                    if !args.label.is_empty() {
                        apply_label_specs(&mut receipt.labels, &args.label)?;
                    }
                    ctx.store.write_receipt(&receipt)?;
                    println!(
                        "{}Updated run {}",
                        color_str(GREEN_TICK_SYMBOL, "green"),
                        color_str(&receipt.run_id, "cyan")
                    );
                }
            }
        }

        if any_unheld && !args.no_tick {
            tick::execute(
                ctx,
                &TickArgs {
                    model: None,
                    parcelle: None,
                    inline: args.inline,
                },
            )?;
        }

        return Ok(());
    }

    let id = args.id.as_deref().unwrap_or_default();
    let matched = resolve_filtered_targets(
        ctx,
        TargetScope::QueuedAndAllRuns,
        &explicit_targets,
        &label_filters,
    )?;
    if matched.tasks.is_empty() {
        bail!(
            "Task '{}' has already started or finished; only queued tasks can be edited (or pass '--title <title>' to update a run's title).",
            id
        );
    }
    if matched.tasks.len() > 1 {
        bail!(
            "Interactive $EDITOR mode requires a single queued task target ('{}' matched {} tasks).",
            id,
            matched.tasks.len()
        );
    }
    let mut task = matched.tasks.into_iter().next().unwrap();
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

    let is_held = {
        let _lock = ctx.store.acquire_tick_lock()?;
        if ctx.store.find_task(&task.task_id)?.is_none() {
            bail!(
                "Task '{}' was claimed or cancelled while editing.",
                task.task_id
            );
        }
        ctx.store.write_task(&task)?;
        task.hold
    };

    println!(
        "{}Updated queued task {}",
        color_str(GREEN_TICK_SYMBOL, "green"),
        color_str(&task.task_id, "cyan")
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
        let mut updated = Labels::new();
        for spec in split_label_spec_list(&labels_raw) {
            apply_label_spec(&mut updated, &spec)?;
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
    task.last_error = None;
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

    fn sample_task() -> QueuedTask {
        let mut labels = Labels::new();
        apply_label_specs(&mut labels, ["env:staging", "feature:auth"]).unwrap();
        QueuedTask {
            created_at: "2026-11-29T00:00:00Z".to_string(),
            title: Some("OAuth Login".to_string()),
            branch: Some("feat/oauth".to_string()),
            base: Some("origin/main".to_string()),
            profile: Some("pi".to_string()),
            model: Some("opus".to_string()),
            labels,
            ..QueuedTask::sample_for_test(
                "20261129-0001-abcdef",
                "Implement OAuth login\nWith refresh tokens\n",
            )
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
        assert_eq!(
            task.labels.values_of("env"),
            Some(&["prod".to_string()][..])
        );
        assert_eq!(
            task.labels.values_of("priority"),
            Some(&["high".to_string()][..])
        );
        assert_eq!(
            task.prompt,
            "# Markdown Heading Preserved\nUpdated body line\n"
        );
    }

    #[test]
    fn test_edit_clears_last_error_on_editor_parse_and_flag_execute() {
        let mut task = sample_task();
        task.hold = true;
        task.last_error =
            Some("Base ref 'missing' does not resolve to a valid commit.".to_string());
        let rendered = render_editor_buffer(&task);
        parse_editor_buffer(&mut task, &rendered).unwrap();
        assert_eq!(task.last_error, None);

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        let git = git_core::GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();

        let store =
            crate::store::VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();

        let mut stored_task = sample_task();
        stored_task.hold = true;
        stored_task.last_error = Some("Unknown profile 'bogus'".to_string());
        store.write_task(&stored_task).unwrap();

        let ctx = ExecutionContext {
            git,
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: crate::config::EffectiveConfig::default(),
        };

        execute(
            &ctx,
            &EditArgs {
                id: Some(stored_task.task_id.clone()),
                base: Some("main".to_string()),
                no_tick: true,
                ..EditArgs::default()
            },
        )
        .unwrap();

        let updated = store.find_task(&stored_task.task_id).unwrap().unwrap();
        assert_eq!(updated.base.as_deref(), Some("main"));
        assert!(updated.hold);
        assert_eq!(updated.last_error, None);
    }
}
