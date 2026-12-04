use crate::{
    commands::{
        find_worktree_owned_by_run, is_receipt_process_alive, is_worktree_owned_by_run,
        reconcile_running_receipts, resolve_filtered_targets,
        tick::{self, TickArgs},
        ExecutionContext, TargetScope,
    },
    parcelle,
    store::{now_iso8601_utc, parse_label_filters, RunReceipt, RunStatus},
    tmux,
};
use anyhow::{bail, Result};
use clap::Args;
use cli_core::ui::{color_str, AGENT_WARNING_SYMBOL, GREEN_TICK_SYMBOL};
use git_core::worktree::{
    clear_agent_marker, clear_pause_request, delete_paused_worktree_ref, is_worktree_dirty,
    list_worktrees, release_worktree_to_pool, set_agent_marker, snapshot_and_clean_worktree,
    update_worktree_lock_reason, worktree_head_sha,
};
use std::fs;
use std::time::{Duration, Instant};

const WAIT_FOR_EXIT_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Args, Debug, Clone, Default)]
pub struct CancelArgs {
    /// Target cep(s), branch(es), queued task ID(s), or run ID(s) to cancel
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Match queued tasks and active runs by label filter (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(
        short = 'f',
        long = "filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

    /// Keep the cep worktree claimed in place instead of auto-stashing and releasing it
    #[arg(
        long = "no-release",
        visible_alias = "keep-cep",
        conflicts_with = "release"
    )]
    pub no_release: bool,

    /// Backwards-compatible no-op flag (cancel auto-stashes and releases by default)
    #[arg(long = "release", hide = true)]
    pub release: bool,

    /// Do not trigger `saisonnier tick` after releasing a cancelled worker's cep
    #[arg(long = "no-tick")]
    pub no_tick: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

pub(crate) fn build_forwarded_cancel_args(args: &CancelArgs) -> Vec<String> {
    let mut forwarded = vec!["cancel".to_string()];
    if args.no_release {
        forwarded.push("--no-release".to_string());
    } else if args.release {
        forwarded.push("--release".to_string());
    }
    if args.no_tick {
        forwarded.push("--no-tick".to_string());
    }
    for filter in &args.filter {
        forwarded.push("--filter".to_string());
        forwarded.push(filter.clone());
    }
    if !args.targets.is_empty() {
        forwarded.push("--".to_string());
        forwarded.extend(args.targets.iter().cloned());
    }
    forwarded
}

fn terminate_running_worker(receipt: &RunReceipt) {
    if !receipt.tmux_session.is_empty() && tmux::is_session_alive(&receipt.tmux_session) {
        let log_is_empty = fs::read_to_string(&receipt.log_path)
            .map(|s| s.trim().is_empty())
            .unwrap_or(true);
        if receipt.interactive || log_is_empty {
            if let Some(captured) = tmux::capture_pane_scrollback(&receipt.tmux_session) {
                if !captured.trim().is_empty() {
                    if let Some(parent) = receipt.log_path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let _ = fs::write(&receipt.log_path, captured);
                }
            }
        }
        let _ = tmux::kill_session(&receipt.tmux_session);
    }
    if let Some(pid) = receipt.pid {
        if pid != std::process::id() && cli_core::is_pid_alive(pid) {
            #[cfg(unix)]
            {
                let _ = std::process::Command::new("kill")
                    .args(["-TERM", &pid.to_string()])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }
}

pub fn execute(ctx: &ExecutionContext, args: &CancelArgs) -> Result<()> {
    execute_with_timeout(ctx, args, WAIT_FOR_EXIT_TIMEOUT)
}

fn execute_with_timeout(
    ctx: &ExecutionContext,
    args: &CancelArgs,
    wait_timeout: Duration,
) -> Result<()> {
    if args.targets.is_empty() && args.filter.is_empty() {
        bail!(
            "No target specified. Provide at least one target (<cep>, <branch>, <task-id>, or <run-id>) or '--filter <FILTER>'."
        );
    }
    let label_filters = parse_label_filters(&args.filter)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let forwarded = build_forwarded_cancel_args(args);
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    let running_receipts = {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;

        let matched = resolve_filtered_targets(
            ctx,
            TargetScope::QueuedAndRunning,
            &args.targets,
            &label_filters,
        )?;

        for task in matched.tasks {
            ctx.store.remove_task(&task.task_id)?;
            if let Some(parent_id) = task
                .paused_from_run
                .as_deref()
                .or(task.continue_from.as_deref())
            {
                let still_referenced_by_task =
                    ctx.store.list_tasks().unwrap_or_default().iter().any(|t| {
                        t.paused_from_run.as_deref() == Some(parent_id)
                            || t.continue_from.as_deref() == Some(parent_id)
                    });
                let owned_by_parent_receipt = match ctx.store.read_receipt(parent_id) {
                    Ok(mut parent) => {
                        if parent.paused_stash_sha.is_none() {
                            if let Some(ref stash_sha) = task.paused_stash_sha {
                                parent.paused_stash_sha = Some(stash_sha.clone());
                                let _ = ctx.store.write_receipt(&parent);
                            }
                        }
                        parent.paused_stash_sha.is_some()
                    }
                    Err(_) => false,
                };
                if !still_referenced_by_task && !owned_by_parent_receipt {
                    delete_paused_worktree_ref(&ctx.git, parent_id);
                }
            }
            println!(
                "{}Removed queued task {}",
                color_str(GREEN_TICK_SYMBOL, "green"),
                color_str(&task.task_id, "cyan")
            );
        }

        let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
        let mut running = Vec::with_capacity(matched.runs.len());
        for mut receipt in matched.runs {
            let _ = clear_pause_request(&ctx.git, &receipt.cep);
            let mut owned_wt_name = None;
            if let Some(wt) = find_worktree_owned_by_run(&worktrees, &receipt) {
                owned_wt_name = Some(wt.short_name.clone());
                if wt.short_name != receipt.cep {
                    let _ = clear_pause_request(&ctx.git, &wt.short_name);
                }
                if let Ok(sha) = worktree_head_sha(&ctx.git, &wt.path) {
                    receipt.end_sha = Some(sha);
                }
                if args.no_release {
                    let keep_reason =
                        format!("saisonnier:keep:{} ({})", receipt.run_id, receipt.branch);
                    let _ = update_worktree_lock_reason(&ctx.git, &wt.path, &keep_reason);
                    set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL)?;
                }
            }
            let finished_at = now_iso8601_utc();
            let cancel_summary = Some("cancelled by user".to_string());
            receipt.pause_requested = false;
            receipt.status = RunStatus::Cancelled;
            receipt.finished_at = Some(finished_at.clone());
            receipt.summary = cancel_summary.clone();
            receipt.finalize_active_turn(
                RunStatus::Cancelled,
                receipt.end_sha.clone(),
                Some(finished_at),
                None,
                cancel_summary,
            );
            ctx.store.write_receipt(&receipt)?;
            terminate_running_worker(&receipt);
            if args.no_release {
                let cep_display = owned_wt_name.as_deref().unwrap_or(&receipt.cep);
                println!(
                    "{}Cancelled run {} (worktree {} preserved with {})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    color_str(&receipt.run_id, "cyan"),
                    color_str(cep_display, "yellow"),
                    AGENT_WARNING_SYMBOL
                );
            } else {
                running.push((receipt, owned_wt_name));
            }
        }
        running
    };

    if running_receipts.is_empty() {
        return Ok(());
    }

    let kill_deadline = Instant::now() + wait_timeout;
    while Instant::now() < kill_deadline
        && running_receipts.iter().any(|(r, _)| {
            ctx.store
                .read_receipt(&r.run_id)
                .map(|latest| is_receipt_process_alive(&latest))
                .unwrap_or_else(|_| is_receipt_process_alive(r))
        })
    {
        std::thread::sleep(POLL_INTERVAL);
    }

    let mut released_any_cep = false;
    {
        let _lock = ctx.store.acquire_tick_lock()?;
        let worktrees = list_worktrees(&ctx.git).unwrap_or_default();

        for (initial_receipt, initial_owned_wt) in running_receipts {
            let mut receipt = ctx
                .store
                .read_receipt(&initial_receipt.run_id)
                .unwrap_or(initial_receipt);

            let Some(wt) = find_worktree_owned_by_run(&worktrees, &receipt) else {
                if let Some(ref wt_name) = initial_owned_wt {
                    let already_released = worktrees
                        .iter()
                        .find(|w| &w.short_name == wt_name)
                        .map(|w| !is_worktree_owned_by_run(w, &receipt.run_id))
                        .unwrap_or(false);
                    if already_released {
                        released_any_cep = true;
                        println!(
                            "{}Cancelled run {} and released worktree {}",
                            color_str(GREEN_TICK_SYMBOL, "green"),
                            color_str(&receipt.run_id, "cyan"),
                            color_str(wt_name, "green")
                        );
                        continue;
                    }
                }
                println!(
                    "{}Cancelled run {} (worktree {} preserved with {})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    color_str(&receipt.run_id, "cyan"),
                    color_str(&receipt.cep, "yellow"),
                    AGENT_WARNING_SYMBOL
                );
                continue;
            };

            if is_receipt_process_alive(&receipt) {
                set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL)?;
                eprintln!(
                    "Warning: worker for run '{}' is still alive after timeout; keeping worktree '{}' locked with {}.",
                    receipt.run_id, wt.short_name, AGENT_WARNING_SYMBOL
                );
                println!(
                    "{}Cancelled run {} (worktree {} preserved with {})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    color_str(&receipt.run_id, "cyan"),
                    color_str(&wt.short_name, "yellow"),
                    AGENT_WARNING_SYMBOL
                );
                continue;
            }

            if let Ok(sha) = worktree_head_sha(&ctx.git, &wt.path) {
                receipt.end_sha = Some(sha.clone());
                if let Some(turn) = receipt.active_turn_mut() {
                    turn.end_sha = Some(sha);
                }
            }
            receipt.pid = None;

            let mut snapshot_ok = true;
            if is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(true) {
                match snapshot_and_clean_worktree(&ctx.git, &wt.path, &receipt.run_id) {
                    Ok(stash_sha) => {
                        if let Some(sha) = stash_sha {
                            receipt.paused_stash_sha = Some(sha);
                        }
                    }
                    Err(err) => {
                        snapshot_ok = false;
                        eprintln!(
                            "Warning: failed to snapshot worktree '{}' for cancelled run '{}': {}",
                            wt.short_name, receipt.run_id, err
                        );
                    }
                }
            }
            ctx.store.write_receipt(&receipt)?;

            if !snapshot_ok {
                set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL)?;
                println!(
                    "{}Cancelled run {} (worktree {} preserved with {})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    color_str(&receipt.run_id, "cyan"),
                    color_str(&wt.short_name, "yellow"),
                    AGENT_WARNING_SYMBOL
                );
                continue;
            }

            match release_worktree_to_pool(&ctx.git, &wt.path, &wt.short_name, false) {
                Ok(()) => {
                    let _ = clear_agent_marker(&ctx.git, &wt.short_name);
                    if wt.short_name != receipt.cep {
                        let _ = clear_agent_marker(&ctx.git, &receipt.cep);
                    }
                    released_any_cep = true;
                    println!(
                        "{}Cancelled run {} and released worktree {}",
                        color_str(GREEN_TICK_SYMBOL, "green"),
                        color_str(&receipt.run_id, "cyan"),
                        color_str(&wt.short_name, "green")
                    );
                }
                Err(err) => {
                    let _ = set_agent_marker(&ctx.git, &wt.short_name, AGENT_WARNING_SYMBOL);
                    eprintln!(
                        "Warning: failed to release worktree '{}' for cancelled run '{}': {}",
                        wt.short_name, receipt.run_id, err
                    );
                    println!(
                        "{}Cancelled run {} (worktree {} preserved with {})",
                        color_str(GREEN_TICK_SYMBOL, "green"),
                        color_str(&receipt.run_id, "cyan"),
                        color_str(&wt.short_name, "yellow"),
                        AGENT_WARNING_SYMBOL
                    );
                }
            }
        }
    }

    if released_any_cep && !args.no_tick {
        let _ = tick::execute(ctx, &TickArgs::default());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::EffectiveConfig,
        store::{QueuedTask, RunReceipt, VignobleStore},
    };
    use git_core::{
        worktree::{add_worktree_branch, snapshot_and_clean_worktree},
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
    fn test_cancel_queued_followup_task_preserves_parent_receipt_stash() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        let wt_dir = tmp.path().join("syrah");
        add_worktree_branch(&git, &wt_dir, "feat/dirty-parent", true, Some("main")).unwrap();

        fs::write(wt_dir.join("README.md"), "dirty parent work\n").unwrap();
        let parent_id = "20261202-010000-parent";
        let stash_sha = snapshot_and_clean_worktree(&git, &wt_dir, parent_id)
            .unwrap()
            .expect("expected parent stash sha");
        let paused_ref = format!("refs/vignoble/paused/{}", parent_id);

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();

        let mut parent_receipt =
            RunReceipt::sample_for_test(parent_id, "syrah", "feat/dirty-parent", RunStatus::Dirty);
        parent_receipt.paused_stash_sha = Some(stash_sha.clone());
        store.write_receipt(&parent_receipt).unwrap();

        let mut followup_task =
            QueuedTask::sample_for_test("20261202-020000-followup", "Continue dirty parent");
        followup_task.branch = Some("feat/dirty-parent".to_string());
        followup_task.continue_from = Some(parent_id.to_string());
        followup_task.paused_stash_sha = Some(stash_sha.clone());
        store.write_task(&followup_task).unwrap();

        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::default(),
        };

        // 1. Cancelling the follow-up task while parent receipt still owns paused_stash_sha
        //    preserves both refs/vignoble/paused/<parent_id> and parent.paused_stash_sha.
        execute(
            &ctx,
            &CancelArgs {
                targets: vec![followup_task.task_id.clone()],
                ..CancelArgs::default()
            },
        )
        .unwrap();

        assert!(store.list_tasks().unwrap().is_empty());
        assert_eq!(
            git.git(&["rev-parse", "--verify", &paused_ref]).unwrap(),
            stash_sha
        );
        assert_eq!(
            store.read_receipt(parent_id).unwrap().paused_stash_sha,
            Some(stash_sha.clone())
        );

        // 1b. Cancelling by the parent session `<run_id>` (when a pending follow-up is attached)
        //     also removes the queued follow-up task cleanly without dropping `paused_stash_sha`.
        store.write_task(&followup_task).unwrap();
        execute(
            &ctx,
            &CancelArgs {
                targets: vec![parent_id.to_string()],
                ..CancelArgs::default()
            },
        )
        .unwrap();
        assert!(store.list_tasks().unwrap().is_empty());
        assert_eq!(
            git.git(&["rev-parse", "--verify", &paused_ref]).unwrap(),
            stash_sha
        );
        assert_eq!(
            store.read_receipt(parent_id).unwrap().paused_stash_sha,
            Some(stash_sha.clone())
        );

        // 2. When parent receipt no longer owns the stash (or is removed), cancelling the last
        //    referencing queued task cleans up refs/vignoble/paused/<parent_id>.
        store.remove_receipt(parent_id).unwrap();

        let mut orphan_task =
            QueuedTask::sample_for_test("20261202-030000-orphan", "Orphan continuation");
        orphan_task.paused_from_run = Some(parent_id.to_string());
        orphan_task.paused_stash_sha = Some(stash_sha);
        store.write_task(&orphan_task).unwrap();

        execute(
            &ctx,
            &CancelArgs {
                targets: vec![orphan_task.task_id.clone()],
                ..CancelArgs::default()
            },
        )
        .unwrap();

        assert!(store.list_tasks().unwrap().is_empty());
        assert!(git
            .git(&["rev-parse", "--verify", "--quiet", &paused_ref])
            .is_err());
    }

    #[test]
    fn test_build_forwarded_cancel_args_includes_no_release_and_no_tick() {
        let forwarded = build_forwarded_cancel_args(&CancelArgs {
            targets: vec!["syrah".to_string()],
            filter: vec!["feature:auth".to_string()],
            no_release: true,
            release: false,
            no_tick: true,
            parcelle: Some("devbox".to_string()),
        });
        assert_eq!(
            forwarded,
            vec![
                "cancel",
                "--no-release",
                "--no-tick",
                "--filter",
                "feature:auth",
                "--",
                "syrah"
            ]
        );
    }

    #[test]
    fn test_cancel_running_worker_auto_stashes_and_releases_by_default_and_respects_no_release() {
        use git_core::worktree::{get_agent_marker, lock_worktree};

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        let syrah_dir = tmp.path().join("syrah");
        let merlot_dir = tmp.path().join("merlot");
        add_worktree_branch(&git, &syrah_dir, "feat/cancel-default", true, Some("main")).unwrap();
        add_worktree_branch(&git, &merlot_dir, "feat/cancel-keep", true, Some("main")).unwrap();

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();

        // 1. Default `cancel` on a dirty running worker snapshots dirty files to refs/vignoble/paused/<run_id>,
        //    sets paused_stash_sha and end_sha, detaches HEAD, unlocks syrah, and clears its marker.
        let mut child1 = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let run1_id = "20261202-040000-run1";
        lock_worktree(
            &git,
            &syrah_dir,
            Some(&format!("saisonnier:{} (feat/cancel-default)", run1_id)),
        )
        .unwrap();
        set_agent_marker(&git, "syrah", "🤖").unwrap();
        fs::write(syrah_dir.join("README.md"), "dirty tracked work\n").unwrap();
        fs::write(syrah_dir.join("untracked.txt"), "dirty untracked\n").unwrap();

        let mut r1 = RunReceipt::sample_for_test(
            run1_id,
            "syrah",
            "feat/cancel-default",
            RunStatus::Running,
        );
        r1.pid = Some(child1.id());
        r1.end_sha = None;
        store.write_receipt(&r1).unwrap();

        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::default(),
        };

        execute(
            &ctx,
            &CancelArgs {
                targets: vec![run1_id.to_string()],
                no_tick: true,
                ..CancelArgs::default()
            },
        )
        .unwrap();
        let _ = child1.wait();

        let cancelled1 = store.read_receipt(run1_id).unwrap();
        assert_eq!(cancelled1.status, RunStatus::Cancelled);
        assert!(cancelled1.end_sha.is_some());
        let stash_sha = cancelled1
            .paused_stash_sha
            .expect("expected paused_stash_sha on dirty cancelled run");
        assert_eq!(
            git.git(&[
                "rev-parse",
                "--verify",
                &format!("refs/vignoble/paused/{}", run1_id)
            ])
            .unwrap(),
            stash_sha
        );
        let worktrees = list_worktrees(&git).unwrap();
        let syrah = worktrees.iter().find(|w| w.short_name == "syrah").unwrap();
        assert!(syrah.locked.is_none());
        assert!(!is_worktree_dirty(&git, &syrah_dir).unwrap());
        assert_eq!(get_agent_marker(&git, "syrah"), None);

        // 2. `cancel --no-release` keeps merlot locked with `saisonnier:keep:<run_id> (<branch>)` and marker `⚠`.
        let mut child2 = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let run2_id = "20261202-040001-run2";
        lock_worktree(
            &git,
            &merlot_dir,
            Some(&format!("saisonnier:{} (feat/cancel-keep)", run2_id)),
        )
        .unwrap();
        set_agent_marker(&git, "merlot", "🤖").unwrap();
        fs::write(merlot_dir.join("README.md"), "kept dirty work\n").unwrap();

        let mut r2 =
            RunReceipt::sample_for_test(run2_id, "merlot", "feat/cancel-keep", RunStatus::Running);
        r2.pid = Some(child2.id());
        r2.end_sha = None;
        store.write_receipt(&r2).unwrap();

        execute(
            &ctx,
            &CancelArgs {
                targets: vec![run2_id.to_string()],
                no_release: true,
                no_tick: true,
                ..CancelArgs::default()
            },
        )
        .unwrap();
        let _ = child2.wait();

        let cancelled2 = store.read_receipt(run2_id).unwrap();
        assert_eq!(cancelled2.status, RunStatus::Cancelled);
        assert_eq!(cancelled2.paused_stash_sha, None);
        let worktrees = list_worktrees(&git).unwrap();
        let merlot = worktrees.iter().find(|w| w.short_name == "merlot").unwrap();
        assert_eq!(
            merlot.locked.as_deref(),
            Some("saisonnier:keep:20261202-040001-run2 (feat/cancel-keep)")
        );
        assert!(is_worktree_dirty(&git, &merlot_dir).unwrap());
        assert_eq!(
            get_agent_marker(&git, "merlot").as_deref(),
            Some(AGENT_WARNING_SYMBOL)
        );
    }

    #[test]
    fn test_cancel_fails_safe_when_process_alive_after_timeout_or_rebase_in_progress() {
        use git_core::worktree::{get_agent_marker, lock_worktree};

        let tmp = tempfile::TempDir::new().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        let git = init_test_repo(&repo_dir);
        let syrah_dir = tmp.path().join("syrah");
        let merlot_dir = tmp.path().join("merlot");
        add_worktree_branch(&git, &syrah_dir, "feat/cancel-alive", true, Some("main")).unwrap();
        add_worktree_branch(&git, &merlot_dir, "feat/cancel-rebase", true, Some("main")).unwrap();

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();
        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir,
            repo_name: "my-repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::default(),
        };

        // 1. Process still alive after timeout (using current process PID, which terminate_running_worker
        //    does not kill and is_receipt_process_alive reports as alive) keeps syrah locked with ⚠.
        let run1_id = "20261202-050000-alive";
        lock_worktree(
            &git,
            &syrah_dir,
            Some(&format!("saisonnier:{} (feat/cancel-alive)", run1_id)),
        )
        .unwrap();
        set_agent_marker(&git, "syrah", "🤖").unwrap();
        fs::write(syrah_dir.join("README.md"), "in-flight dirty edit\n").unwrap();

        let mut r1 =
            RunReceipt::sample_for_test(run1_id, "syrah", "feat/cancel-alive", RunStatus::Running);
        r1.pid = Some(std::process::id());
        store.write_receipt(&r1).unwrap();

        execute_with_timeout(
            &ctx,
            &CancelArgs {
                targets: vec![run1_id.to_string()],
                no_tick: true,
                ..CancelArgs::default()
            },
            Duration::ZERO,
        )
        .unwrap();

        let cancelled1 = store.read_receipt(run1_id).unwrap();
        assert_eq!(cancelled1.status, RunStatus::Cancelled);
        assert_eq!(cancelled1.paused_stash_sha, None);
        let worktrees = list_worktrees(&git).unwrap();
        let syrah = worktrees.iter().find(|w| w.short_name == "syrah").unwrap();
        assert!(syrah.locked.is_some());
        assert!(is_worktree_dirty(&git, &syrah_dir).unwrap());
        assert_eq!(
            get_agent_marker(&git, "syrah").as_deref(),
            Some(AGENT_WARNING_SYMBOL)
        );

        // 2. Active interactive rebase (rebase-merge dir present) causes snapshot_and_clean_worktree
        //    to fail safe, keeping merlot locked with ⚠ and preserving dirty changes.
        let mut child2 = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let run2_id = "20261202-050001-rebase";
        lock_worktree(
            &git,
            &merlot_dir,
            Some(&format!("saisonnier:{} (feat/cancel-rebase)", run2_id)),
        )
        .unwrap();
        set_agent_marker(&git, "merlot", "🤖").unwrap();
        fs::write(merlot_dir.join("README.md"), "rebase dirty edit\n").unwrap();
        let merlot_git_dir = git
            .git_common_dir()
            .unwrap()
            .join("worktrees")
            .join("merlot");
        fs::create_dir_all(merlot_git_dir.join("rebase-merge")).unwrap();

        let mut r2 = RunReceipt::sample_for_test(
            run2_id,
            "merlot",
            "feat/cancel-rebase",
            RunStatus::Running,
        );
        r2.pid = Some(child2.id());
        store.write_receipt(&r2).unwrap();

        execute(
            &ctx,
            &CancelArgs {
                targets: vec![run2_id.to_string()],
                no_tick: true,
                ..CancelArgs::default()
            },
        )
        .unwrap();
        let _ = child2.wait();

        let cancelled2 = store.read_receipt(run2_id).unwrap();
        assert_eq!(cancelled2.status, RunStatus::Cancelled);
        assert_eq!(cancelled2.paused_stash_sha, None);
        let worktrees = list_worktrees(&git).unwrap();
        let merlot = worktrees.iter().find(|w| w.short_name == "merlot").unwrap();
        assert!(merlot.locked.is_some());
        assert!(is_worktree_dirty(&git, &merlot_dir).unwrap());
        assert_eq!(
            get_agent_marker(&git, "merlot").as_deref(),
            Some(AGENT_WARNING_SYMBOL)
        );
    }
}
