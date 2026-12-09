use crate::{
    commands::{
        enqueue::{self, EnqueueArgs},
        exec, find_worktree_owned_by_run, is_receipt_process_alive,
        reconcile_running_receipts_with_inline, resolve_prompt_input, resolve_run_receipt, tick,
        ExecutionContext,
    },
    parcelle,
    store::{
        apply_label_specs, generate_sortable_id, normalize_title, now_iso8601_utc, Labels,
        QueuedTask, RunReceipt, RunStatus, SCHEMA_VERSION,
    },
    tmux,
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use git_core::{
    worktree::{
        describe_pool_unavailability, list_worktrees, release_worktree_to_pool,
        resolve_paused_stash_commit, snapshot_and_clean_worktree,
    },
    WorktreeInfo,
};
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

    /// Continue conversation session and inherit defaults from a previous run (<cep>, <branch>, or <run-id>)
    #[arg(short = 'c', long = "continue-from", value_name = "TARGET")]
    pub continue_from: Option<String>,

    /// Add or remove key:value (or key=value) labels (repeatable or comma-separated values: -l key:v1,v2 -l -old)
    #[arg(
        short = 'l',
        long = "label",
        value_name = "SPEC",
        allow_hyphen_values = true
    )]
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

pub(crate) fn build_enqueue_args_for_print(args: &RunArgs) -> EnqueueArgs {
    EnqueueArgs {
        prompt_arg: args.prompt_arg.clone(),
        prompt: args.prompt.clone(),
        file: args.file.clone(),
        title: args.title.clone(),
        branch: args.branch.clone(),
        base: args.base.clone(),
        profile: args.profile.clone(),
        model: args.model.clone(),
        continue_from: args.continue_from.clone(),
        replace_labels: None,
        label: args.label.clone(),
        hold: args.hold,
        parcelle: args.parcelle.clone(),
        no_tick: args.no_tick,
        inline: args.inline,
    }
}

pub(crate) fn build_forwarded_run_args<'a>(
    args: &RunArgs,
    prompt: &'a str,
) -> (Vec<String>, Option<&'a str>) {
    let mut forwarded = vec!["run".to_string()];
    let stdin_payload = if !prompt.is_empty() {
        if args.detach {
            forwarded.push("--file".to_string());
            forwarded.push("-".to_string());
            Some(prompt)
        } else {
            forwarded.push("--prompt".to_string());
            forwarded.push(prompt.to_string());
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
    if let Some(ref continue_from) = args.continue_from {
        forwarded.push("--continue-from".to_string());
        forwarded.push(continue_from.clone());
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
    (forwarded, stdin_payload)
}

pub(crate) fn select_cep_for_interactive_run(
    ctx: &ExecutionContext,
    task: &QueuedTask,
    parent: Option<&RunReceipt>,
) -> Result<Option<WorktreeInfo>> {
    if let Some(parent_receipt) = parent {
        if parent_receipt.status != RunStatus::Running && !is_receipt_process_alive(parent_receipt)
        {
            let all_worktrees = list_worktrees(&ctx.git).unwrap_or_default();
            if let Some(wt) = find_worktree_owned_by_run(&all_worktrees, parent_receipt) {
                return Ok(Some(wt.clone()));
            }
        }
    }

    let mut free_ceps = tick::find_free_ceps(ctx)?;
    if free_ceps.is_empty() {
        return Ok(None);
    }

    if let Some(parent_receipt) = parent {
        if let Some(pos) = free_ceps.iter().position(|wt| {
            wt.short_name == parent_receipt.cep || (wt.is_main && parent_receipt.cep == "main")
        }) {
            return Ok(Some(free_ceps.remove(pos)));
        }
    }

    if let Some(ref branch) = task.branch {
        if let Some(pos) = free_ceps
            .iter()
            .position(|wt| wt.branch_name() == Some(branch.as_str()))
        {
            return Ok(Some(free_ceps.remove(pos)));
        }
    }

    Ok(free_ceps.into_iter().next())
}

fn remove_held_continuation_tasks_for_parent(
    ctx: &ExecutionContext,
    parent_run_id: &str,
    keep_task_id: &str,
) {
    if let Ok(tasks) = ctx.store.list_tasks() {
        for existing in tasks {
            if existing.task_id != keep_task_id
                && existing.hold
                && (existing.paused_from_run.as_deref() == Some(parent_run_id)
                    || existing.continue_from.as_deref() == Some(parent_run_id))
            {
                let _ = ctx.store.remove_task(&existing.task_id);
            }
        }
    }
}

pub fn execute(ctx: &mut ExecutionContext, args: &RunArgs) -> Result<()> {
    if args.print {
        return enqueue::execute(ctx, &build_enqueue_args_for_print(args));
    }

    let prompt = resolve_prompt_input(
        args.prompt.as_deref(),
        args.file.as_deref(),
        args.prompt_arg.as_deref(),
        false,
    )?
    .unwrap_or_default();

    if let Some(ref parcelle_name) = args.parcelle {
        let mut labels = Labels::new();
        apply_label_specs(&mut labels, &args.label)?;
        let (forwarded, stdin_payload) = build_forwarded_run_args(args, &prompt);
        return parcelle::relay_command(
            &ctx.config,
            parcelle_name,
            &forwarded,
            stdin_payload,
            !args.detach && stdin_payload.is_none(),
        );
    }

    let parent_receipt = match args.continue_from.as_deref() {
        Some(target) => Some(resolve_run_receipt(ctx, target.trim())?),
        None => None,
    };

    let mut labels = parent_receipt
        .as_ref()
        .map(|p| p.labels.clone())
        .unwrap_or_default();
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

    let inline = ExecutionContext::should_run_inline(args.inline)
        || (!args.detach && !tmux::is_tmux_available());

    let mut task = QueuedTask {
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
        interactive: true,
        paused_stash_sha,
        paused_from_run: None,
        last_error: None,
    };

    let claimed = {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts_with_inline(ctx, inline)?;

        let mut latest_parent = parent_receipt;
        if let Some(ref mut parent) = latest_parent {
            if let Ok(latest) = ctx.store.read_receipt(&parent.run_id) {
                *parent = latest;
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
                        crate::agent::resolve_effective_receipt_model(&ctx.config, parent)
                    {
                        task.model = Some(effective_model);
                    }
                }
            }
            if (args.no_tick || args.hold)
                && parent.status != RunStatus::Running
                && !is_receipt_process_alive(parent)
            {
                let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
                if let Some(wt) = find_worktree_owned_by_run(&worktrees, parent) {
                    if let Ok(stash_sha) =
                        snapshot_and_clean_worktree(&ctx.git, &wt.path, &parent.run_id)
                    {
                        if let Some(sha) = stash_sha {
                            parent.paused_stash_sha = Some(sha.clone());
                            let _ = ctx.store.write_receipt(parent);
                            task.paused_stash_sha = Some(sha);
                        }
                        let _ = release_worktree_to_pool(&ctx.git, &wt.path, &wt.short_name, false);
                    }
                }
            }
            if task.paused_stash_sha.is_none() {
                if let Some(sha) = resolve_paused_stash_commit(&ctx.git, &parent.run_id) {
                    task.paused_stash_sha = Some(sha);
                }
            }
        }

        let target_cep = if args.no_tick || args.hold {
            None
        } else {
            select_cep_for_interactive_run(ctx, &task, latest_parent.as_ref())?
        };

        if let Some(cep) = target_cep {
            let mut claimed =
                tick::claim_and_prepare_task(ctx, &task, &cep, inline, args.model.as_deref())?;
            if !args.detach {
                claimed.receipt.seen = true;
                ctx.store.write_receipt(&claimed.receipt)?;
            }
            (Some((claimed, cep)), None)
        } else if args.detach {
            let wait_reason = if !args.no_tick && !args.hold {
                let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
                describe_pool_unavailability(&ctx.git, &worktrees)
            } else {
                None
            };
            ctx.store.write_task(&task)?;
            if let Some(ref parent) = latest_parent {
                remove_held_continuation_tasks_for_parent(ctx, &parent.run_id, &task.task_id);
            }
            (None, wait_reason)
        } else {
            let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
            let detail = describe_pool_unavailability(&ctx.git, &worktrees)
                .map(|r| format!(" ({})", r))
                .unwrap_or_default();
            bail!(
                "No free cep available in the worktree pool{}. Pass '-d' ('--detach') to queue this session, or release a worktree with 'cep release'.",
                detail
            );
        }
    };

    let (claimed, pool_wait_reason) = claimed;

    if let Some((claimed, cep)) = claimed {
        let receipt = claimed.receipt.clone();
        if inline {
            {
                let _lock = ctx.store.acquire_tick_lock()?;
                let _ = tick::commit_claimed_task(ctx, &claimed);
                if let Some(ref parent_id) = claimed.parent_id {
                    remove_held_continuation_tasks_for_parent(ctx, parent_id, &claimed.task_id);
                }
            }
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
            {
                let _lock = ctx.store.acquire_tick_lock().ok();
                tick::rollback_claimed_worktree(
                    ctx,
                    &cep,
                    &receipt.run_id,
                    &claimed.turn_id,
                    claimed.prev_parent_receipt.as_ref(),
                    claimed.prior_lock.as_deref(),
                    claimed.applied_stash,
                );
            }
            return Err(err);
        }

        {
            let _lock = ctx.store.acquire_tick_lock()?;
            let _ = tick::commit_claimed_task(ctx, &claimed);
            if let Some(ref parent_id) = claimed.parent_id {
                remove_held_continuation_tasks_for_parent(ctx, parent_id, &claimed.task_id);
            }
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
    if let Some(reason) = pool_wait_reason {
        println!(
            "  {}",
            color_str(&format!("↳ waiting: no free cep ({})", reason), "grey")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{EffectiveConfig, BUILTIN_PROFILE_SLUGS},
        store::VignobleStore,
    };
    use git_core::{
        worktree::{add_worktree_branch, add_worktree_detached, detach_worktree_head},
        GitRunner,
    };
    use std::fs;
    use std::path::Path;

    fn init_test_repo(repo_dir: &Path) -> GitRunner {
        fs::create_dir_all(repo_dir).unwrap();
        let git = GitRunner::new(repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        git.git(&["add", "README.md"]).unwrap();
        git.git(&["commit", "-m", "initial"]).unwrap();
        git
    }

    #[test]
    fn test_run_continue_from_inherits_parent_metadata_prefers_parent_cep_and_forwards_print_and_prompt(
    ) {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);

        let syrah_dir = tmp.path().join("syrah");
        add_worktree_detached(&git, &syrah_dir, Some("main")).unwrap();

        let merlot_dir = tmp.path().join("merlot");
        add_worktree_branch(&git, &merlot_dir, "feat/parent-branch", true, Some("main")).unwrap();
        fs::write(merlot_dir.join("README.md"), "stashed parent work\n").unwrap();
        let parent_id = "20261202-010000-parent";
        let stash_sha = snapshot_and_clean_worktree(&git, &merlot_dir, parent_id)
            .unwrap()
            .expect("expected stash sha");
        detach_worktree_head(&git, &merlot_dir).unwrap();

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();

        let mut parent_labels = Labels::new();
        apply_label_specs(&mut parent_labels, ["feature:auth", "team:core"]).unwrap();

        let mut parent = RunReceipt::sample_for_test(
            parent_id,
            "merlot",
            "feat/parent-branch",
            RunStatus::Paused,
        );
        parent.title = Some("Parent task title".to_string());
        parent.base = Some("main".to_string());
        parent.profile = "pi".to_string();
        parent.model = Some("sonnet:high".to_string());
        parent.session_id = "00000000-0000-4000-8000-000000000777".to_string();
        parent.labels = parent_labels.clone();
        parent.paused_stash_sha = Some(stash_sha.clone());
        store.write_receipt(&parent).unwrap();

        let mut ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir.clone(),
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::load_with_context(&repo_dir, Some(&repo_dir), None, None)
                .unwrap(),
        };

        // 1. `--print` delegation and parcelle forwarding preserve `continue_from`.
        let run_args = RunArgs {
            prompt_arg: Some("Follow up prompt".to_string()),
            continue_from: Some(parent_id.to_string()),
            detach: true,
            no_tick: true,
            label: vec!["stage:review".to_string()],
            ..Default::default()
        };
        let enqueue_args = build_enqueue_args_for_print(&run_args);
        assert_eq!(enqueue_args.continue_from.as_deref(), Some(parent_id));
        let (forwarded, _) = build_forwarded_run_args(&run_args, "Follow up prompt");
        assert!(forwarded
            .windows(2)
            .any(|w| w == ["--continue-from", parent_id]));

        // 2. `select_cep_for_interactive_run` prefers `parent.cep` (`merlot`) even when `syrah` comes first.
        execute(&mut ctx, &run_args).unwrap();
        let queued = store.list_tasks().unwrap();
        assert_eq!(queued.len(), 1);
        let task = &queued[0];
        assert_eq!(task.branch.as_deref(), Some("feat/parent-branch"));
        assert_eq!(task.base.as_deref(), Some("main"));
        assert_eq!(task.profile.as_deref(), Some("pi"));
        assert_eq!(task.model.as_deref(), Some("sonnet:high"));
        assert_eq!(task.title.as_deref(), Some("Parent task title"));
        assert_eq!(task.continue_from.as_deref(), Some(parent_id));
        assert_eq!(task.paused_stash_sha.as_deref(), Some(stash_sha.as_str()));
        assert_eq!(task.labels.get("feature"), Some(&vec!["auth".to_string()]));
        assert_eq!(task.labels.get("stage"), Some(&vec!["review".to_string()]));

        let selected_cep = select_cep_for_interactive_run(&ctx, task, Some(&parent))
            .unwrap()
            .expect("expected free cep");
        assert_eq!(selected_cep.short_name, "merlot");

        let claimed = tick::claim_and_prepare_task(&ctx, task, &selected_cep, true, None).unwrap();
        assert_eq!(claimed.receipt.cep, "merlot");
        assert_eq!(claimed.receipt.branch, "feat/parent-branch");
        assert_eq!(
            claimed.receipt.session_id,
            "00000000-0000-4000-8000-000000000777"
        );
        assert!(claimed.applied_stash);

        // 3. Built-in `resume` templates in `defaults.toml` forward `SAISONNIER_PROMPT`.
        let default_cfg = EffectiveConfig::default();
        for slug in BUILTIN_PROFILE_SLUGS {
            let profile = default_cfg.profiles.get(*slug).unwrap();
            let resume_spec = match profile.resume.as_ref().unwrap() {
                crate::config::CommandSpec::Shell(s) => s,
                crate::config::CommandSpec::Argv(v) => panic!("expected shell spec, got {:?}", v),
            };
            assert!(
                resume_spec.contains("${SAISONNIER_PROMPT:+\"$SAISONNIER_PROMPT\"}"),
                "Built-in profile '{}' resume template must forward SAISONNIER_PROMPT: {}",
                slug,
                resume_spec
            );
        }

        // 4. Short `-c` flag parses on `saisonnier run` and `saisonnier enqueue`.
        use clap::Parser;
        let parsed_run =
            crate::Cli::try_parse_from(["saisonnier", "run", "-c", parent_id, "Follow up"])
                .unwrap();
        match parsed_run.command {
            Some(crate::Commands::Run(a)) => {
                assert_eq!(a.continue_from.as_deref(), Some(parent_id))
            }
            other => panic!("expected Run, got {:?}", other),
        }
        let parsed_enqueue =
            crate::Cli::try_parse_from(["saisonnier", "enqueue", "-c", parent_id, "Follow up"])
                .unwrap();
        match parsed_enqueue.command {
            Some(crate::Commands::Enqueue(a)) => {
                assert_eq!(a.continue_from.as_deref(), Some(parent_id))
            }
            other => panic!("expected Enqueue, got {:?}", other),
        }
    }
}
