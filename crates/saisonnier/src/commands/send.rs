use crate::{
    commands::{
        enqueue::{self, EnqueueArgs},
        is_receipt_process_alive, is_worktree_owned_by_run, reconcile_running_receipts,
        resolve_prompt_input, resolve_run_target,
        wait::{self, WaitArgs, WaitUntil},
        ExecutionContext,
    },
    parcelle,
    store::{
        generate_sortable_id, now_iso8601_utc, RunReceipt, RunStatus, RunTurn, TurnKind,
        TurnLocation,
    },
    tmux,
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, AGENT_WORKING_SYMBOL, GREEN_TICK_SYMBOL};
use git_core::worktree::{
    clear_agent_marker, get_agent_marker, list_agent_markers, list_worktrees, set_agent_marker,
};
use std::ffi::OsStr;
use std::path::PathBuf;

#[derive(Args, Debug, Clone)]
pub struct SendArgs {
    /// Target cep, branch, or run ID to send the prompt to
    pub target: String,

    /// Prompt text to send to the running session or enqueue as a continuation
    pub prompt_arg: Option<String>,

    /// Prompt text to send to the running session or enqueue as a continuation
    #[arg(short = 'p', long = "prompt")]
    pub prompt: Option<String>,

    /// Read prompt text from a file (use '-' for stdin)
    #[arg(short = 'f', long = "file")]
    pub file: Option<PathBuf>,

    /// Wait for the worker to finish its turn or request input after sending
    #[arg(short = 'w', long = "wait")]
    pub wait: bool,

    /// Condition(s) to wait for when --wait is passed: blocked (❓), waiting (💬), or finished
    #[arg(long = "until", value_enum, value_delimiter = ',')]
    pub until: Vec<WaitUntil>,

    /// Maximum time in seconds to wait when --wait is passed
    #[arg(long = "timeout")]
    pub timeout: Option<u64>,

    /// Output machine-readable JSON when --wait is passed
    #[arg(long = "json")]
    pub json: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

pub(crate) fn ensure_agent_not_actively_working(
    receipt: &RunReceipt,
    target_cep: &str,
    marker: Option<&str>,
) -> Result<()> {
    if marker.map(str::trim) == Some(AGENT_WORKING_SYMBOL) {
        bail!(
            "Run '{}' in worktree '{}' is actively working ({}). Wait for the current turn to finish with 'saisonnier wait {}', inspect live with 'saisonnier attach {}', or pause it with 'saisonnier hold {}'.",
            receipt.run_id,
            target_cep,
            AGENT_WORKING_SYMBOL,
            receipt.run_id,
            receipt.run_id,
            receipt.run_id
        );
    }
    Ok(())
}

pub fn execute(ctx: &mut ExecutionContext, args: &SendArgs) -> Result<()> {
    execute_with_program(ctx, args, OsStr::new("tmux"))
}

pub fn execute_with_program(
    ctx: &mut ExecutionContext,
    args: &SendArgs,
    tmux_bin: &OsStr,
) -> Result<()> {
    let prompt = resolve_prompt_input(
        args.prompt.as_deref(),
        args.file.as_deref(),
        args.prompt_arg.as_deref(),
        true,
    )?
    .unwrap_or_default();

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec![
            "send".to_string(),
            args.target.clone(),
            "--file".to_string(),
            "-".to_string(),
        ];
        if args.wait {
            forwarded.push("--wait".to_string());
        }
        if !args.until.is_empty() {
            let joined = args
                .until
                .iter()
                .map(|u| u.as_str())
                .collect::<Vec<_>>()
                .join(",");
            forwarded.push("--until".to_string());
            forwarded.push(joined);
        }
        if let Some(timeout) = args.timeout {
            forwarded.push("--timeout".to_string());
            forwarded.push(timeout.to_string());
        }
        if args.json {
            forwarded.push("--json".to_string());
        }
        return parcelle::relay_command(
            &ctx.config,
            parcelle_name,
            &forwarded,
            Some(&prompt),
            false,
        );
    }

    let (receipt, target_cep, initial_marker) = {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;
        let receipt = resolve_run_target(ctx, &args.target)?;
        let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
        let markers = list_agent_markers(&ctx.git);
        let target_cep = worktrees
            .iter()
            .find(|wt| is_worktree_owned_by_run(wt, &receipt.run_id))
            .map(|wt| wt.short_name.clone())
            .unwrap_or_else(|| receipt.cep.clone());
        let marker = wait::resolve_receipt_marker(&receipt, &worktrees, &markers);
        if receipt.status == RunStatus::Running
            && is_receipt_process_alive(&receipt)
            && !receipt.tmux_session.is_empty()
        {
            ensure_agent_not_actively_working(&receipt, &target_cep, marker.as_deref())?;
        }
        (receipt, target_cep, marker)
    };

    if receipt.status != RunStatus::Running || !is_receipt_process_alive(&receipt) {
        let quiet = args.wait && args.json;
        let _task_id = enqueue::execute_with_options(
            ctx,
            &EnqueueArgs {
                prompt_arg: None,
                prompt: Some(prompt),
                file: None,
                title: receipt.title.clone(),
                branch: Some(receipt.branch.clone()),
                base: receipt.base.clone(),
                profile: Some(receipt.profile.clone()),
                model: None,
                continue_from: Some(receipt.run_id.clone()),
                replace_labels: Some(receipt.labels.clone()),
                label: Vec::new(),
                hold: false,
                parcelle: None,
                no_tick: false,
                inline: ExecutionContext::should_run_inline(false),
            },
            quiet,
        )?;

        if !args.wait {
            return Ok(());
        }

        return wait::execute(
            ctx,
            &WaitArgs {
                targets: vec![receipt.run_id],
                filter: Vec::new(),
                until: args.until.clone(),
                first: false,
                timeout: args.timeout,
                json: args.json,
                parcelle: None,
            },
        );
    }

    if receipt.tmux_session.is_empty()
        || !tmux::is_session_alive_with_program(tmux_bin, &receipt.tmux_session)
    {
        bail!(
            "Run '{}' does not have a live tmux session.",
            receipt.run_id
        );
    }

    let current_marker = get_agent_marker(&ctx.git, &target_cep)
        .or_else(|| get_agent_marker(&ctx.git, &receipt.cep))
        .or_else(|| initial_marker.clone());
    ensure_agent_not_actively_working(&receipt, &target_cep, current_marker.as_deref())?;

    set_agent_marker(&ctx.git, &target_cep, AGENT_WORKING_SYMBOL)?;
    if let Err(err) =
        tmux::send_prompt_to_session_with_program(tmux_bin, &receipt.tmux_session, &prompt)
    {
        match initial_marker.as_deref() {
            Some(prev) => {
                let _ = set_agent_marker(&ctx.git, &target_cep, prev);
            }
            None => {
                let _ = clear_agent_marker(&ctx.git, &target_cep);
            }
        }
        return Err(err);
    }

    {
        let _lock = ctx.store.acquire_tick_lock()?;
        let mut latest = ctx
            .store
            .read_receipt(&receipt.run_id)
            .unwrap_or_else(|_| receipt.clone());
        latest.ensure_initial_turn_recorded();
        let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
        let wt_path = crate::commands::resolve_receipt_worktree_path(ctx, &worktrees, &latest);
        let head_sha =
            git_core::worktree::worktree_head_sha(&ctx.git, &wt_path).unwrap_or_else(|_| {
                latest
                    .turns
                    .last()
                    .map(|t| t.start_sha.clone())
                    .unwrap_or_else(|| latest.start_sha.clone())
            });
        let now = now_iso8601_utc();
        let prev_status = latest
            .active_turn_mut()
            .map(|prev_turn| {
                if head_sha == prev_turn.start_sha {
                    RunStatus::NoChanges
                } else {
                    RunStatus::Completed
                }
            })
            .unwrap_or(RunStatus::NoChanges);
        latest.finalize_active_turn(
            prev_status,
            Some(head_sha.clone()),
            Some(now.clone()),
            Some(0),
            None,
        );
        let turn_id = generate_sortable_id();
        let prompt_file = ctx.store.write_prompt(&turn_id, &prompt)?;
        let turn_location = TurnLocation::from_context(ctx);
        latest.turns.push(RunTurn {
            turn_id,
            task_id: latest.task_id.clone(),
            kind: TurnKind::Send,
            cep: target_cep.clone(),
            parcelle: turn_location.parcelle,
            host_key: turn_location.host_key,
            repo_key: turn_location.repo_key,
            model: latest.model.clone(),
            prompt_file: prompt_file.clone(),
            log_path: latest.log_path.clone(),
            start_sha: head_sha,
            end_sha: None,
            started_at: now,
            finished_at: None,
            exit_code: None,
            status: RunStatus::Running,
            summary: None,
        });
        latest.prompt_file = prompt_file.clone();
        if let Err(err) = ctx.store.write_receipt(&latest) {
            let _ = std::fs::remove_file(&prompt_file);
            return Err(err);
        }
    }

    if !args.wait {
        println!(
            "{}Sent prompt to {} ({})",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(&receipt.cep, "green"),
            color_str(&receipt.run_id, "cyan")
        );
        return Ok(());
    }

    wait::execute(
        ctx,
        &WaitArgs {
            targets: vec![receipt.run_id],
            filter: Vec::new(),
            until: args.until.clone(),
            first: false,
            timeout: args.timeout,
            json: args.json,
            parcelle: None,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::EffectiveConfig, store::VignobleStore};
    use cli_core::ui::AGENT_WAITING_SYMBOL;
    use git_core::{
        worktree::{add_worktree_branch, lock_worktree},
        GitRunner,
    };
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn test_send_refuses_when_agent_marker_is_working_and_proceeds_when_waiting() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        git.git(&["add", "README.md"]).unwrap();
        git.git(&["commit", "-m", "initial"]).unwrap();

        let syrah_wt = tmp.path().join("syrah");
        add_worktree_branch(&git, &syrah_wt, "feat/send-guard", true, Some("main")).unwrap();

        let run_id = "20261202-0040-sendguard";
        lock_worktree(
            &git,
            &syrah_wt,
            Some(&format!("saisonnier:{} (feat/send-guard)", run_id)),
        )
        .unwrap();

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();

        let mut receipt =
            RunReceipt::sample_for_test(run_id, "syrah", "feat/send-guard", RunStatus::Running);
        receipt.tmux_session = format!("saisonnier-{}", run_id);
        receipt.pid = Some(std::process::id());
        store.write_receipt(&receipt).unwrap();

        let tmux_log = tmp.path().join("fake-tmux.log");
        let fake_tmux = tmp.path().join("fake-tmux.sh");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$3\" = \"list-panes\" ]; then\n  printf '0\\tsaisonnier exec\\n'\nelif [ \"$3\" = \"load-buffer\" ]; then\n  cat >/dev/null\nfi\nexit 0\n",
            tmux_log.display()
        );
        fs::write(&fake_tmux, script).unwrap();
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&fake_tmux).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_tmux, perms).unwrap();
        }

        let mut ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::default(),
        };

        let send_args = SendArgs {
            target: run_id.to_string(),
            prompt_arg: Some("Follow up prompt".to_string()),
            prompt: None,
            file: None,
            wait: false,
            until: Vec::new(),
            timeout: None,
            json: false,
            parcelle: None,
        };

        // 1. Refuse dispatch when agent marker is `🤖` (`AGENT_WORKING_SYMBOL`).
        set_agent_marker(&git, "syrah", AGENT_WORKING_SYMBOL).unwrap();
        let err = execute_with_program(&mut ctx, &send_args, fake_tmux.as_os_str())
            .unwrap_err()
            .to_string();
        assert!(err.contains("actively working (🤖)"));
        assert!(err.contains("saisonnier wait"));
        assert!(err.contains("saisonnier attach"));
        assert!(err.contains("saisonnier hold"));
        assert!(!tmux_log.exists());

        // 2. Proceed when agent marker is `💬` (`AGENT_WAITING_SYMBOL`).
        set_agent_marker(&git, "syrah", AGENT_WAITING_SYMBOL).unwrap();
        execute_with_program(&mut ctx, &send_args, fake_tmux.as_os_str()).unwrap();
        assert_eq!(
            get_agent_marker(&git, "syrah").as_deref(),
            Some(AGENT_WORKING_SYMBOL)
        );
        let logged = fs::read_to_string(&tmux_log).unwrap();
        assert!(logged.contains("load-buffer"));
        assert!(logged.contains("paste-buffer"));

        let updated = store.read_receipt(run_id).unwrap();
        assert_eq!(updated.turns.len(), 2);
        assert_eq!(updated.turns[0].turn_id, run_id);
        assert_eq!(updated.turns[0].status, RunStatus::Completed);
        assert_eq!(updated.turns[1].kind, TurnKind::Send);
        assert_eq!(updated.turns[1].status, RunStatus::Running);
        assert_eq!(updated.prompt_file, updated.turns[1].prompt_file);
        assert_eq!(
            fs::read_to_string(&updated.prompt_file).unwrap(),
            "Follow up prompt"
        );
    }
}
