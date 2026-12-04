use crate::{
    commands::{
        extract_saisonnier_run_id, is_same_session_continuation, is_worktree_owned_by_run,
        match_queued_tasks_by_target, push_unique_run, push_unique_task,
        reconcile_running_receipts, resolve_same_session_parent, ExecutionContext, ResolvedTargets,
    },
    parcelle,
    store::{
        find_receipt_in, matches_label_filters, parse_label_filters,
        select_most_recent_branch_receipt, LabelFilter, Labels, QueuedTask, RunReceipt, RunStatus,
        VignobleStore,
    },
};
use anyhow::{bail, Result};
use clap::{Args, ValueEnum};
use cli_core::{
    ssh::SigintGuard,
    ui::{color_str, AgentMarker},
};
use git_core::worktree::{list_agent_markers, list_worktrees};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io::IsTerminal;
use std::time::{Duration, Instant};

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum WaitUntil {
    Blocked,
    Waiting,
    Finished,
}

impl WaitUntil {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Waiting => "waiting",
            Self::Finished => "finished",
        }
    }
}

#[derive(Args, Debug, Clone, Default)]
pub struct WaitArgs {
    /// Target cep, branch, queued task ID, or run ID to wait for (waits for active and queued tasks when omitted)
    #[arg(value_name = "TARGET")]
    pub targets: Vec<String>,

    /// Filter queued tasks and runs by label (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(
        short = 'f',
        visible_short_alias = 'l',
        long = "filter",
        visible_alias = "label",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

    /// Condition(s) to wait for: blocked (❓), waiting (💬), or finished
    #[arg(long = "until", value_enum, value_delimiter = ',')]
    pub until: Vec<WaitUntil>,

    /// Return as soon as the first matching run finishes (instead of waiting for all matched tasks/runs to finish)
    #[arg(long = "first", visible_alias = "any")]
    pub first: bool,

    /// Maximum time in seconds to wait before failing
    #[arg(long = "timeout")]
    pub timeout: Option<u64>,

    /// Output machine-readable JSON
    #[arg(long = "json")]
    pub json: bool,

    /// Target local or remote parcelle configured in parcelles.toml or [parcelle.<name>]
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WaitOutcome {
    #[serde(flatten)]
    pub receipt: RunReceipt,
    pub state: String,
    pub badge: String,
    #[serde(skip)]
    pub color: &'static str,
    pub marker: Option<String>,
}

fn until_accepts_finished(until: &[WaitUntil]) -> bool {
    until.is_empty() || until.contains(&WaitUntil::Finished)
}

fn build_forwarded_wait_args(args: &WaitArgs) -> Vec<String> {
    let mut forwarded = vec!["wait".to_string()];
    for filter in &args.filter {
        forwarded.push("--filter".to_string());
        forwarded.push(filter.clone());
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
    if args.first {
        forwarded.push("--first".to_string());
    }
    if let Some(timeout) = args.timeout {
        forwarded.push("--timeout".to_string());
        forwarded.push(timeout.to_string());
    }
    if args.json {
        forwarded.push("--json".to_string());
    }
    if !args.targets.is_empty() {
        forwarded.push("--".to_string());
        forwarded.extend(args.targets.iter().cloned());
    }
    forwarded
}

pub fn execute(ctx: &ExecutionContext, args: &WaitArgs) -> Result<()> {
    let _ = parse_label_filters(&args.filter)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let forwarded = build_forwarded_wait_args(args);
        return parcelle::relay_command(
            &ctx.config,
            parcelle_name,
            &forwarded,
            None,
            std::io::stdin().is_terminal(),
        );
    }

    match wait_for_target(ctx, args, Duration::from_millis(100))? {
        Some(outcome) => print_outcome(&outcome, args.json)?,
        None => {
            if std::io::stderr().is_terminal() {
                eprintln!("Stopped waiting (workers are still running).");
            }
        }
    }
    Ok(())
}

pub fn resolve_wait_targets_in(
    store: &VignobleStore,
    worktrees: &[git_core::WorktreeInfo],
    targets: &[String],
    label_filters: &[LabelFilter],
    until: &[WaitUntil],
) -> Result<ResolvedTargets> {
    let all_tasks = store.list_tasks()?;
    let all_receipts = store.list_receipts()?;
    resolve_wait_targets_from_snapshot(
        store,
        worktrees,
        &all_tasks,
        &all_receipts,
        targets,
        label_filters,
        until,
    )
}

fn resolve_wait_targets_from_snapshot(
    store: &VignobleStore,
    worktrees: &[git_core::WorktreeInfo],
    all_tasks: &[QueuedTask],
    all_receipts: &[RunReceipt],
    targets: &[String],
    label_filters: &[LabelFilter],
    until: &[WaitUntil],
) -> Result<ResolvedTargets> {
    let matches_filters =
        |labels: &Labels| label_filters.is_empty() || matches_label_filters(labels, label_filters);

    if targets.is_empty() {
        let tasks: Vec<QueuedTask> = all_tasks
            .iter()
            .filter(|t| matches_filters(&t.labels))
            .cloned()
            .collect();
        let mut runs: Vec<RunReceipt> = all_receipts
            .iter()
            .filter(|r| r.status == RunStatus::Running && matches_filters(&r.labels))
            .cloned()
            .collect();

        if tasks.is_empty() && runs.is_empty() {
            if !label_filters.is_empty() {
                if until_accepts_finished(until) {
                    let finished_matches: Vec<RunReceipt> = all_receipts
                        .iter()
                        .filter(|r| r.status != RunStatus::Running && matches_filters(&r.labels))
                        .cloned()
                        .collect();
                    if let Some(latest) =
                        select_last_finished_receipt(&finished_matches, &HashMap::new())
                    {
                        runs.push(latest.clone());
                        return Ok(ResolvedTargets { tasks, runs });
                    }
                }
                bail!("No queued tasks or active saisonnier runs found matching label filter");
            }
            bail!("No active saisonnier runs found.");
        }

        return Ok(ResolvedTargets { tasks, runs });
    }

    let running_receipts: Vec<RunReceipt> = all_receipts
        .iter()
        .filter(|r| r.status == RunStatus::Running)
        .cloned()
        .collect();
    let mut tasks = Vec::new();
    let mut runs = Vec::new();
    let push_receipt_and_continuations =
        |runs: &mut Vec<RunReceipt>, tasks: &mut Vec<QueuedTask>, receipt: RunReceipt| {
            for task in all_tasks
                .iter()
                .filter(|t| is_same_session_continuation(t, &receipt))
            {
                if matches_filters(&task.labels) {
                    push_unique_task(tasks, task.clone());
                }
            }
            if matches_filters(&receipt.labels) {
                push_unique_run(runs, receipt);
            }
        };

    for target in targets {
        if target.is_empty() {
            bail!("No run or queued task found matching ''");
        }

        let pool_wt = worktrees
            .iter()
            .find(|wt| wt.short_name == *target || (wt.is_main && target == "main"));

        if let Some(wt) = pool_wt {
            if let Some(run_id) = wt.locked.as_deref().and_then(extract_saisonnier_run_id) {
                if let Ok(receipt) = store.read_receipt(run_id) {
                    push_receipt_and_continuations(&mut runs, &mut tasks, receipt);
                    continue;
                }
            }
        }

        let branch_receipt = select_most_recent_branch_receipt(all_receipts, target);
        let running_branch_receipt = branch_receipt
            .as_ref()
            .filter(|r| r.status == RunStatus::Running)
            .cloned();

        // When a branch has both a running receipt and queued tasks, track both.
        if let Some(receipt) = running_branch_receipt {
            push_receipt_and_continuations(&mut runs, &mut tasks, receipt);
            for task in all_tasks
                .iter()
                .filter(|t| t.branch.as_deref() == Some(target.as_str()))
            {
                if matches_filters(&task.labels) {
                    push_unique_task(&mut tasks, task.clone());
                }
            }
            continue;
        }

        if let Some(receipt) = find_receipt_in(&running_receipts, target)? {
            push_receipt_and_continuations(&mut runs, &mut tasks, receipt);
            continue;
        }

        // Prefer a queued task over a finished receipt on the same branch; when the queued task
        // is a same-session continuation, also track its parent session receipt.
        let matched_tasks = match_queued_tasks_by_target(all_tasks, target)?;
        if !matched_tasks.is_empty() {
            for task in matched_tasks {
                if let Some(parent) = resolve_same_session_parent(&task, all_receipts) {
                    if matches_filters(&parent.labels) {
                        push_unique_run(&mut runs, parent.clone());
                    }
                }
                if matches_filters(&task.labels) {
                    push_unique_task(&mut tasks, task);
                }
            }
            continue;
        }

        if let Some(receipt) = branch_receipt {
            push_receipt_and_continuations(&mut runs, &mut tasks, receipt);
            continue;
        }

        if let Some(receipt) = find_receipt_in(all_receipts, target)? {
            push_receipt_and_continuations(&mut runs, &mut tasks, receipt);
            continue;
        }

        if let Some(wt) = pool_wt {
            if wt.locked.is_none() {
                if let Some(receipt) = all_receipts
                    .iter()
                    .find(|r| r.cep == wt.short_name || (wt.is_main && r.cep == "main"))
                {
                    push_receipt_and_continuations(&mut runs, &mut tasks, receipt.clone());
                    continue;
                }
            }
            bail!(
                "Worktree '{}' is not currently claimed by any saisonnier run.",
                target
            );
        }

        bail!("No run or queued task found matching '{}'", target);
    }

    if tasks.is_empty() && runs.is_empty() {
        bail!("No queued tasks or runs found matching targets and label filter");
    }

    Ok(ResolvedTargets { tasks, runs })
}

fn select_last_finished_receipt<'a>(
    receipts: &'a [RunReceipt],
    finished_epochs: &HashMap<String, usize>,
) -> Option<&'a RunReceipt> {
    receipts
        .iter()
        .filter(|r| r.status != RunStatus::Running)
        .max_by(|a, b| {
            let a_epoch = finished_epochs.get(&a.run_id).copied().unwrap_or(0);
            let b_epoch = finished_epochs.get(&b.run_id).copied().unwrap_or(0);
            let a_finished = a.finished_at.as_deref().unwrap_or(&a.started_at);
            let b_finished = b.finished_at.as_deref().unwrap_or(&b.started_at);
            a_epoch
                .cmp(&b_epoch)
                .then_with(|| a_finished.cmp(b_finished))
                .then_with(|| a.started_at.cmp(&b.started_at))
                .then_with(|| a.run_id.cmp(&b.run_id))
        })
}

pub fn wait_for_target(
    ctx: &ExecutionContext,
    args: &WaitArgs,
    poll_interval: Duration,
) -> Result<Option<WaitOutcome>> {
    wait_for_target_with_hook(ctx, args, poll_interval, |_, _| {})
}

fn wait_for_target_with_hook<F>(
    ctx: &ExecutionContext,
    args: &WaitArgs,
    poll_interval: Duration,
    mut on_poll: F,
) -> Result<Option<WaitOutcome>>
where
    F: FnMut(usize, &SigintGuard),
{
    let label_filters = parse_label_filters(&args.filter)?;
    let sigint = SigintGuard::install();
    let start = Instant::now();

    let (mut tracked_task_ids, mut tracked_run_ids, initial_receipt_ids) = {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;
        let all_tasks = ctx.store.list_tasks()?;
        let all_receipts = ctx.store.list_receipts()?;
        let initial_receipt_ids: HashSet<String> =
            all_receipts.iter().map(|r| r.run_id.clone()).collect();
        let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
        let resolved = resolve_wait_targets_from_snapshot(
            &ctx.store,
            &worktrees,
            &all_tasks,
            &all_receipts,
            &args.targets,
            &label_filters,
            &args.until,
        )?;
        let task_ids: Vec<String> = resolved.tasks.into_iter().map(|t| t.task_id).collect();
        let run_ids: Vec<String> = resolved.runs.into_iter().map(|r| r.run_id).collect();
        (task_ids, run_ids, initial_receipt_ids)
    };

    let mut poll_epoch: usize = 0;
    let mut finished_epochs: HashMap<String, usize> = HashMap::new();

    loop {
        on_poll(poll_epoch, &sigint);
        if sigint.is_interrupted() {
            return Ok(None);
        }
        let (tracked_receipts, remaining_task_objects) = {
            let _lock = ctx.store.acquire_tick_lock().ok();
            let _ = reconcile_running_receipts(ctx);

            let mut remaining_tasks = Vec::with_capacity(tracked_task_ids.len());
            for task_id in &tracked_task_ids {
                if ctx.store.task_path(task_id).is_file() {
                    remaining_tasks.push(task_id.clone());
                } else if let Some(receipt) = ctx.store.find_receipt_by_task_id(task_id)? {
                    if !tracked_run_ids.contains(&receipt.run_id) {
                        tracked_run_ids.push(receipt.run_id);
                    }
                } else {
                    bail!("Queued task '{}' was cancelled before starting.", task_id);
                }
            }
            tracked_task_ids = remaining_tasks;

            let current_tasks = ctx.store.list_tasks()?;
            if args.targets.is_empty() {
                let matches_filters = |labels: &Labels| {
                    label_filters.is_empty() || matches_label_filters(labels, &label_filters)
                };
                let all_receipts = ctx.store.list_receipts()?;
                for r in &all_receipts {
                    if (r.status == RunStatus::Running || !initial_receipt_ids.contains(&r.run_id))
                        && matches_filters(&r.labels)
                        && !tracked_run_ids.contains(&r.run_id)
                    {
                        tracked_run_ids.push(r.run_id.clone());
                        tracked_task_ids.retain(|tid| tid != &r.task_id);
                    }
                }
                for t in &current_tasks {
                    let already_promoted = all_receipts.iter().any(|r| {
                        r.task_id == t.task_id
                            || r.turns.iter().any(|turn| turn.task_id == t.task_id)
                    });
                    if matches_filters(&t.labels)
                        && !already_promoted
                        && !tracked_task_ids.contains(&t.task_id)
                    {
                        tracked_task_ids.push(t.task_id.clone());
                    }
                }
            }

            let remaining_task_objects: Vec<QueuedTask> = current_tasks
                .into_iter()
                .filter(|t| tracked_task_ids.contains(&t.task_id))
                .collect();

            let mut receipts = Vec::with_capacity(tracked_run_ids.len());
            for run_id in &tracked_run_ids {
                receipts.push(ctx.store.read_receipt(run_id)?);
            }
            (receipts, remaining_task_objects)
        };

        for receipt in &tracked_receipts {
            let has_pending_continuation = remaining_task_objects
                .iter()
                .any(|t| is_same_session_continuation(t, receipt));
            if receipt.status == RunStatus::Running || has_pending_continuation {
                finished_epochs.remove(&receipt.run_id);
            } else {
                finished_epochs
                    .entry(receipt.run_id.clone())
                    .or_insert(poll_epoch);
            }
        }

        let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
        let markers = list_agent_markers(&ctx.git);

        for receipt in &tracked_receipts {
            if receipt.status == RunStatus::Running {
                let marker = resolve_receipt_marker(receipt, &worktrees, &markers);
                if let Some(outcome) =
                    evaluate_receipt_wait_state(receipt, marker.as_deref(), &args.until)
                {
                    return Ok(Some(outcome));
                }
            }
        }

        if args.first && until_accepts_finished(&args.until) {
            for receipt in &tracked_receipts {
                let has_pending_continuation = remaining_task_objects
                    .iter()
                    .any(|t| is_same_session_continuation(t, receipt));
                if receipt.status != RunStatus::Running && !has_pending_continuation {
                    let marker = resolve_receipt_marker(receipt, &worktrees, &markers);
                    if let Some(outcome) =
                        evaluate_receipt_wait_state(receipt, marker.as_deref(), &args.until)
                    {
                        return Ok(Some(outcome));
                    }
                }
            }
        }

        let all_done = tracked_task_ids.is_empty()
            && !tracked_receipts.is_empty()
            && tracked_receipts
                .iter()
                .all(|r| r.status != RunStatus::Running);

        if all_done {
            if until_accepts_finished(&args.until) {
                if let Some(last_receipt) =
                    select_last_finished_receipt(&tracked_receipts, &finished_epochs)
                {
                    let marker = resolve_receipt_marker(last_receipt, &worktrees, &markers);
                    if let Some(outcome) =
                        evaluate_receipt_wait_state(last_receipt, marker.as_deref(), &args.until)
                    {
                        return Ok(Some(outcome));
                    }
                }
            }

            if let [only] = tracked_receipts.as_slice() {
                bail!(
                    "Run '{}' finished with status '{}' before reaching requested --until condition.",
                    only.run_id,
                    only.status.as_str()
                );
            }
            bail!(
                "All matching saisonnier runs finished before reaching requested --until condition."
            );
        }

        if let Some(timeout_secs) = args.timeout {
            if start.elapsed() >= Duration::from_secs(timeout_secs) {
                match (tracked_task_ids.as_slice(), tracked_run_ids.as_slice()) {
                    ([], [run_id]) => {
                        bail!(
                            "Timed out after {}s waiting for run '{}'.",
                            timeout_secs,
                            run_id
                        );
                    }
                    ([task_id], []) => {
                        bail!(
                            "Timed out after {}s waiting for task '{}'.",
                            timeout_secs,
                            task_id
                        );
                    }
                    ([task_id], [run_id]) => {
                        if args
                            .targets
                            .first()
                            .is_some_and(|t| !t.is_empty() && task_id.starts_with(t))
                        {
                            bail!(
                                "Timed out after {}s waiting for task '{}'.",
                                timeout_secs,
                                task_id
                            );
                        }
                        bail!(
                            "Timed out after {}s waiting for run '{}'.",
                            timeout_secs,
                            run_id
                        );
                    }
                    _ => {
                        bail!(
                            "Timed out after {}s waiting for saisonnier runs.",
                            timeout_secs
                        );
                    }
                }
            }
        }

        poll_epoch += 1;
        if sigint.sleep(poll_interval) {
            return Ok(None);
        }
    }
}

pub fn resolve_receipt_marker(
    receipt: &RunReceipt,
    worktrees: &[git_core::WorktreeInfo],
    markers: &HashMap<String, String>,
) -> Option<String> {
    worktrees
        .iter()
        .find(|wt| is_worktree_owned_by_run(wt, &receipt.run_id))
        .and_then(|wt| markers.get(&wt.short_name))
        .or_else(|| markers.get(&receipt.cep))
        .cloned()
}

pub fn evaluate_receipt_wait_state(
    receipt: &RunReceipt,
    marker: Option<&str>,
    until: &[WaitUntil],
) -> Option<WaitOutcome> {
    if receipt.status != RunStatus::Running {
        if until.is_empty() || until.contains(&WaitUntil::Finished) {
            return Some(WaitOutcome {
                receipt: receipt.clone(),
                state: receipt.status.as_str().to_string(),
                badge: receipt.status.badge().to_string(),
                color: receipt.status.color(),
                marker: marker.map(str::to_string),
            });
        }
        return None;
    }

    match marker.map(AgentMarker::from_raw) {
        Some(m @ AgentMarker::Blocked) => {
            if until.is_empty() || until.contains(&WaitUntil::Blocked) {
                Some(WaitOutcome {
                    receipt: receipt.clone(),
                    state: "blocked".to_string(),
                    badge: m.as_str().to_string(),
                    color: "yellow",
                    marker: marker.map(str::to_string),
                })
            } else {
                None
            }
        }
        Some(m @ AgentMarker::Waiting) => {
            if until.is_empty() || until.contains(&WaitUntil::Waiting) {
                Some(WaitOutcome {
                    receipt: receipt.clone(),
                    state: "waiting".to_string(),
                    badge: m.as_str().to_string(),
                    color: "cyan",
                    marker: marker.map(str::to_string),
                })
            } else {
                None
            }
        }
        _ => None,
    }
}

pub fn print_outcome(outcome: &WaitOutcome, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(outcome)?);
        return Ok(());
    }

    let r = &outcome.receipt;
    println!(
        "{} {}  {}  {}  {}",
        color_str(&outcome.badge, outcome.color),
        color_str(&r.run_id, "cyan"),
        color_str(&outcome.state, outcome.color),
        color_str(&r.cep, "green"),
        r.branch,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use cli_core::ui::{AGENT_BLOCKED_SYMBOL, AGENT_WAITING_SYMBOL, AGENT_WORKING_SYMBOL};

    fn sample_receipt(status: RunStatus) -> RunReceipt {
        RunReceipt {
            tmux_session: "saisonnier-20261130-0001-a1b2c3".to_string(),
            interactive: true,
            ..RunReceipt::sample_for_test("20261130-0001-a1b2c3", "syrah", "feat/wait-test", status)
        }
    }

    #[test]
    fn test_evaluate_receipt_wait_state_handles_markers_and_until_filters() {
        let running = sample_receipt(RunStatus::Running);

        // Working marker (🤖) or None never completes wait while Running.
        assert!(evaluate_receipt_wait_state(&running, Some(AGENT_WORKING_SYMBOL), &[]).is_none());
        assert!(evaluate_receipt_wait_state(&running, None, &[]).is_none());

        // Blocked marker (❓) matches default and --until blocked, but not --until waiting/finished.
        let blocked =
            evaluate_receipt_wait_state(&running, Some(AGENT_BLOCKED_SYMBOL), &[]).unwrap();
        assert_eq!(blocked.state, "blocked");
        assert!(evaluate_receipt_wait_state(
            &running,
            Some(AGENT_BLOCKED_SYMBOL),
            &[WaitUntil::Blocked]
        )
        .is_some());
        assert!(evaluate_receipt_wait_state(
            &running,
            Some(AGENT_BLOCKED_SYMBOL),
            &[WaitUntil::Waiting]
        )
        .is_none());

        // Waiting marker (💬) matches default and --until waiting, but not --until finished.
        let waiting =
            evaluate_receipt_wait_state(&running, Some(AGENT_WAITING_SYMBOL), &[]).unwrap();
        assert_eq!(waiting.state, "waiting");
        assert!(evaluate_receipt_wait_state(
            &running,
            Some(AGENT_WAITING_SYMBOL),
            &[WaitUntil::Waiting]
        )
        .is_some());
        assert!(evaluate_receipt_wait_state(
            &running,
            Some(AGENT_WAITING_SYMBOL),
            &[WaitUntil::Finished]
        )
        .is_none());

        // Finished status matches default and --until finished.
        for status in [
            RunStatus::Completed,
            RunStatus::NoChanges,
            RunStatus::Dirty,
            RunStatus::Failed,
            RunStatus::Crashed,
            RunStatus::Cancelled,
        ] {
            let finished = sample_receipt(status);
            let outcome = evaluate_receipt_wait_state(&finished, None, &[]).unwrap();
            assert_eq!(outcome.state, status.as_str());
            assert!(evaluate_receipt_wait_state(&finished, None, &[WaitUntil::Finished]).is_some());
            assert!(evaluate_receipt_wait_state(&finished, None, &[WaitUntil::Waiting]).is_none());
        }
    }

    #[test]
    fn test_resolve_wait_targets_precedence_and_label_filters() {
        use crate::store::{apply_label_spec, generate_sortable_id};
        use git_core::{WorktreeHead, WorktreeInfo};
        use std::fs;
        use std::path::PathBuf;

        let dir = std::env::temp_dir().join(format!(
            "saisonnier-wait-resolve-test-{}",
            generate_sortable_id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let store = VignobleStore::from_git_common_dir(&dir);
        store.ensure_dirs().unwrap();

        let make_labels = |pairs: &[(&str, &str)]| -> Labels {
            let mut labels = Labels::new();
            for (k, v) in pairs {
                apply_label_spec(&mut labels, &format!("{}:{}", k, v)).unwrap();
            }
            labels
        };

        // Historical finished receipt on branch `feat/requeued` with label `feature:stack`.
        let mut r_old = RunReceipt::sample_for_test(
            "20261201-0001-old",
            "syrah",
            "feat/requeued",
            RunStatus::Completed,
        );
        r_old.task_id = "20261201-0000-old-task".to_string();
        r_old.started_at = "2026-12-01T00:01:00Z".to_string();
        r_old.finished_at = Some("2026-12-01T00:02:00Z".to_string());
        r_old.labels = make_labels(&[("feature", "stack")]);
        store.write_receipt(&r_old).unwrap();

        // Running receipt on branch `feat/active` with a queued follow-up on the same branch.
        let mut r_active = RunReceipt::sample_for_test(
            "20261201-0002-active",
            "syrah",
            "feat/active",
            RunStatus::Running,
        );
        r_active.task_id = "20261201-0002-active-task".to_string();
        r_active.started_at = "2026-12-01T00:03:00Z".to_string();
        r_active.labels = make_labels(&[("feature", "stack")]);
        store.write_receipt(&r_active).unwrap();

        // Queued task on `feat/requeued` (should win over `r_old` when targeting `feat/requeued`).
        let t_requeued = QueuedTask {
            created_at: "2026-12-01T00:04:00Z".to_string(),
            branch: Some("feat/requeued".to_string()),
            labels: make_labels(&[("feature", "stack")]),
            hold: true,
            ..QueuedTask::sample_for_test("20261201-0004-requeued", "Requeued task")
        };
        store.write_task(&t_requeued).unwrap();

        // Queued follow-up task on `feat/active` (should be tracked alongside `r_active`).
        let t_active_followup = QueuedTask {
            created_at: "2026-12-01T00:05:00Z".to_string(),
            branch: Some("feat/active".to_string()),
            labels: make_labels(&[("feature", "stack")]),
            hold: true,
            ..QueuedTask::sample_for_test("20261201-0005-followup", "Followup on active branch")
        };
        store.write_task(&t_active_followup).unwrap();

        let worktrees = vec![
            WorktreeInfo {
                path: PathBuf::from("/tmp/syrah"),
                short_name: "syrah".to_string(),
                head_sha: "1111111".to_string(),
                head: WorktreeHead::Detached,
                is_current: false,
                is_main: false,
                locked: Some("saisonnier:20261201-0002-active (feat/active)".to_string()),
                prunable: None,
            },
            WorktreeInfo {
                path: PathBuf::from("/tmp/merlot"),
                short_name: "merlot".to_string(),
                head_sha: "1111111".to_string(),
                head: WorktreeHead::Detached,
                is_current: false,
                is_main: false,
                locked: None,
                prunable: None,
            },
        ];

        // 1. Branch with both a historical finished receipt and a queued task resolves to the queued task.
        let by_requeued_branch = resolve_wait_targets_in(
            &store,
            &worktrees,
            &["feat/requeued".to_string()],
            &[],
            &[WaitUntil::Finished],
        )
        .unwrap();
        assert_eq!(by_requeued_branch.tasks, vec![t_requeued.clone()]);
        assert!(by_requeued_branch.runs.is_empty());

        // 2. Branch with both a Running receipt and a queued task tracks both.
        let by_active_branch = resolve_wait_targets_in(
            &store,
            &worktrees,
            &["feat/active".to_string()],
            &[],
            &[WaitUntil::Finished],
        )
        .unwrap();
        assert_eq!(by_active_branch.runs, vec![r_active.clone()]);
        assert_eq!(by_active_branch.tasks, vec![t_active_followup.clone()]);

        // 3. Passing task_id of a task that already started or finished resolves to its RunReceipt.
        let by_started_task_id = resolve_wait_targets_in(
            &store,
            &worktrees,
            &["20261201-0002-active-task".to_string()],
            &[],
            &[],
        )
        .unwrap();
        assert!(by_started_task_id.tasks.is_empty());
        assert_eq!(by_started_task_id.runs, vec![r_active.clone()]);

        let by_finished_task_id = resolve_wait_targets_in(
            &store,
            &worktrees,
            &["20261201-0000-old".to_string()],
            &[],
            &[],
        )
        .unwrap();
        assert!(by_finished_task_id.tasks.is_empty());
        assert_eq!(by_finished_task_id.runs, vec![r_old.clone()]);

        // 4. Label filter without explicit targets ignores historical finished receipts when queued/running exist.
        let stack_filter = parse_label_filters(["feature:stack"]).unwrap();
        let by_filter = resolve_wait_targets_in(
            &store,
            &worktrees,
            &[],
            &stack_filter,
            &[WaitUntil::Finished],
        )
        .unwrap();
        assert_eq!(by_filter.tasks.len(), 2);
        assert_eq!(by_filter.runs, vec![r_active]);

        // 5. Unclaimed pool worktree preserves the clear error message.
        let unclaimed_err =
            resolve_wait_targets_in(&store, &worktrees, &["merlot".to_string()], &[], &[])
                .unwrap_err();
        assert_eq!(
            unclaimed_err.to_string(),
            "Worktree 'merlot' is not currently claimed by any saisonnier run."
        );

        // 6. When no queued or running items match a label filter, fallback returns the latest finished receipt if until accepts Finished.
        store.remove_task(&t_requeued.task_id).unwrap();
        store.remove_task(&t_active_followup.task_id).unwrap();
        store.remove_receipt("20261201-0002-active").unwrap();

        let fallback_finished = resolve_wait_targets_in(
            &store,
            &worktrees,
            &[],
            &stack_filter,
            &[WaitUntil::Finished],
        )
        .unwrap();
        assert_eq!(fallback_finished.runs, vec![r_old.clone()]);

        // 7. Unlocked pool worktree with a historical receipt resolves to the latest receipt on that worktree.
        let mut unlocked_worktrees = worktrees.clone();
        unlocked_worktrees[0].locked = None;
        let by_unlocked_cep = resolve_wait_targets_in(
            &store,
            &unlocked_worktrees,
            &["syrah".to_string()],
            &[],
            &[WaitUntil::Finished],
        )
        .unwrap();
        assert!(by_unlocked_cep.tasks.is_empty());
        assert_eq!(by_unlocked_cep.runs, vec![r_old]);

        // If until does not accept Finished, bail with the filter error.
        let waiting_only_err = resolve_wait_targets_in(
            &store,
            &worktrees,
            &[],
            &stack_filter,
            &[WaitUntil::Waiting],
        )
        .unwrap_err();
        assert_eq!(
            waiting_only_err.to_string(),
            "No queued tasks or active saisonnier runs found matching label filter"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_wait_for_target_queued_promotion_first_all_cancel_and_timeout() {
        use crate::config::EffectiveConfig;
        use crate::store::{apply_label_spec, generate_sortable_id};
        use git_core::GitRunner;
        use std::fs;

        let dir = std::env::temp_dir().join(format!(
            "saisonnier-wait-loop-test-{}",
            generate_sortable_id()
        ));
        let repo_dir = dir.join("repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        fs::write(repo_dir.join("README.md"), "init\n").unwrap();
        git.git(&["add", "README.md"]).unwrap();
        git.git(&["commit", "-m", "init"]).unwrap();

        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();
        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir.clone(),
            repo_name: "repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::default(),
        };

        let mut stack_labels = Labels::new();
        apply_label_spec(&mut stack_labels, "feature:xxx").unwrap();

        // 1. Timeout while a single queued task is on hold formats task timeout cleanly.
        let held_task = QueuedTask {
            branch: Some("feat/held-1".to_string()),
            labels: stack_labels.clone(),
            hold: true,
            ..QueuedTask::sample_for_test("20261201-0100-held", "Held task")
        };
        store.write_task(&held_task).unwrap();

        let timeout_err = wait_for_target(
            &ctx,
            &WaitArgs {
                targets: vec![held_task.task_id.clone()],
                timeout: Some(0),
                ..WaitArgs::default()
            },
            Duration::from_millis(5),
        )
        .unwrap_err();
        assert_eq!(
            timeout_err.to_string(),
            format!(
                "Timed out after 0s waiting for task '{}'.",
                held_task.task_id
            )
        );

        // 2. Cancelling a queued task before starting fails cleanly.
        let store_for_cancel = store.clone();
        let task_id_for_cancel = held_task.task_id.clone();
        let cancel_err = wait_for_target_with_hook(
            &ctx,
            &WaitArgs {
                targets: vec![held_task.task_id.clone()],
                until: vec![WaitUntil::Finished],
                timeout: Some(5),
                ..WaitArgs::default()
            },
            Duration::from_millis(5),
            move |epoch, _| {
                if epoch == 1 {
                    store_for_cancel.remove_task(&task_id_for_cancel).unwrap();
                }
            },
        )
        .unwrap_err();
        assert_eq!(
            cancel_err.to_string(),
            format!(
                "Queued task '{}' was cancelled before starting.",
                held_task.task_id
            )
        );

        // 3. Queued task promoted into a RunReceipt and completed resolves wait <task-id> --until finished.
        store.write_task(&held_task).unwrap();
        let store_for_promote = store.clone();
        let task_id_for_promote = held_task.task_id.clone();
        let labels_for_promote = stack_labels.clone();
        let promoted_outcome = wait_for_target_with_hook(
            &ctx,
            &WaitArgs {
                targets: vec![held_task.task_id.clone()],
                until: vec![WaitUntil::Finished],
                timeout: Some(5),
                ..WaitArgs::default()
            },
            Duration::from_millis(5),
            move |epoch, _| {
                if epoch == 1 {
                    let mut receipt = RunReceipt::sample_for_test(
                        "20261201-0101-run1",
                        "syrah",
                        "feat/held-1",
                        RunStatus::Completed,
                    );
                    receipt.task_id = task_id_for_promote.clone();
                    receipt.started_at = "2026-12-01T00:01:00Z".to_string();
                    receipt.finished_at = Some("2026-12-01T00:01:10Z".to_string());
                    receipt.labels = labels_for_promote.clone();
                    store_for_promote.write_receipt(&receipt).unwrap();
                    store_for_promote.remove_task(&task_id_for_promote).unwrap();
                }
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(promoted_outcome.receipt.run_id, "20261201-0101-run1");
        assert_eq!(promoted_outcome.state, "completed");

        // 4. Filtered wait (--first vs default all) with dynamic discovery of newly enqueued tasks.
        let t_first = QueuedTask {
            branch: Some("feat/stack-1".to_string()),
            labels: stack_labels.clone(),
            hold: true,
            ..QueuedTask::sample_for_test("20261201-0201-t1", "Stack task 1")
        };
        let t_second = QueuedTask {
            branch: Some("feat/stack-2".to_string()),
            labels: stack_labels.clone(),
            hold: true,
            ..QueuedTask::sample_for_test("20261201-0202-t2", "Stack task 2")
        };
        store.write_task(&t_first).unwrap();
        store.write_task(&t_second).unwrap();

        let store_for_first = store.clone();
        let t1_id = t_first.task_id.clone();
        let labels_for_first = stack_labels.clone();
        // With --first, wait returns as soon as r1 finishes even though t_second is still queued.
        let first_outcome = wait_for_target_with_hook(
            &ctx,
            &WaitArgs {
                filter: vec!["feature:xxx".to_string()],
                until: vec![WaitUntil::Finished],
                first: true,
                timeout: Some(5),
                ..WaitArgs::default()
            },
            Duration::from_millis(5),
            move |epoch, _| {
                if epoch == 1 {
                    let mut r1 = RunReceipt::sample_for_test(
                        "20261201-0211-r1",
                        "syrah",
                        "feat/stack-1",
                        RunStatus::Completed,
                    );
                    r1.task_id = t1_id.clone();
                    r1.started_at = "2026-12-01T00:02:00Z".to_string();
                    r1.finished_at = Some("2026-12-01T00:02:10Z".to_string());
                    r1.labels = labels_for_first.clone();
                    store_for_first.write_receipt(&r1).unwrap();
                    store_for_first.remove_task(&t1_id).unwrap();
                }
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(first_outcome.receipt.run_id, "20261201-0211-r1");
        assert!(store.task_path(&t_second.task_id).is_file());

        // Without --first, wait tracks t_second AND dynamically discovers newly enqueued t_third,
        // returning the last-finished receipt (r3).
        let store_for_all = store.clone();
        let t2_id = t_second.task_id.clone();
        let labels_for_all = stack_labels.clone();
        let all_outcome = wait_for_target_with_hook(
            &ctx,
            &WaitArgs {
                filter: vec!["feature:xxx".to_string()],
                until: vec![WaitUntil::Finished],
                first: false,
                timeout: Some(5),
                ..WaitArgs::default()
            },
            Duration::from_millis(5),
            move |epoch, _| match epoch {
                1 => {
                    let t_third = QueuedTask {
                        branch: Some("feat/stack-3".to_string()),
                        labels: labels_for_all.clone(),
                        hold: false,
                        ..QueuedTask::sample_for_test("20261201-0203-t3", "Stack task 3")
                    };
                    store_for_all.write_task(&t_third).unwrap();
                }
                2 => {
                    let mut r2 = RunReceipt::sample_for_test(
                        "20261201-0212-r2",
                        "syrah",
                        "feat/stack-2",
                        RunStatus::Completed,
                    );
                    r2.task_id = t2_id.clone();
                    r2.started_at = "2026-12-01T00:03:00Z".to_string();
                    r2.finished_at = Some("2026-12-01T00:03:10Z".to_string());
                    r2.labels = labels_for_all.clone();
                    store_for_all.write_receipt(&r2).unwrap();
                    store_for_all.remove_task(&t2_id).unwrap();
                }
                3 => {
                    let mut r3 = RunReceipt::sample_for_test(
                        "20261201-0213-r3",
                        "syrah",
                        "feat/stack-3",
                        RunStatus::Completed,
                    );
                    r3.task_id = "20261201-0203-t3".to_string();
                    r3.started_at = "2026-12-01T00:04:00Z".to_string();
                    r3.finished_at = Some("2026-12-01T00:04:10Z".to_string());
                    r3.labels = labels_for_all.clone();
                    store_for_all.write_receipt(&r3).unwrap();
                    store_for_all.remove_task("20261201-0203-t3").unwrap();
                }
                _ => {}
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(all_outcome.receipt.run_id, "20261201-0213-r3");

        // 5. SIGINT interruption returns Ok(None) while leaving the Running receipt and queued tasks untouched.
        let mut r_sigint = RunReceipt::sample_for_test(
            "20261201-0300-running",
            "syrah",
            "feat/sigint-wait",
            RunStatus::Running,
        );
        r_sigint.pid = Some(std::process::id());
        r_sigint.tmux_session = String::new();
        store.write_receipt(&r_sigint).unwrap();
        let t_sigint = QueuedTask {
            branch: Some("feat/sigint-queued".to_string()),
            hold: true,
            ..QueuedTask::sample_for_test("20261201-0301-queued", "Queued during sigint")
        };
        store.write_task(&t_sigint).unwrap();

        let interrupted_outcome = wait_for_target_with_hook(
            &ctx,
            &WaitArgs {
                targets: vec![r_sigint.run_id.clone(), t_sigint.task_id.clone()],
                until: vec![WaitUntil::Finished],
                timeout: Some(5),
                ..WaitArgs::default()
            },
            Duration::from_millis(5),
            |epoch, sigint| {
                if epoch == 1 {
                    sigint.trigger();
                }
            },
        )
        .unwrap();
        assert!(interrupted_outcome.is_none());
        assert_eq!(
            store.read_receipt(&r_sigint.run_id).unwrap().status,
            RunStatus::Running
        );
        assert!(store.task_path(&t_sigint.task_id).is_file());
        store.remove_task(&t_sigint.task_id).unwrap();
        store.remove_receipt(&r_sigint.run_id).unwrap();

        // 6. Waiting on a stopped session that has a queued same-session continuation task
        //    does not return Turn 1 prematurely (even with --first), and waits until Turn 2
        //    reopens the session in place and finishes.
        let mut r_session = RunReceipt::sample_for_test(
            "20261201-0400-session",
            "syrah",
            "feat/session-wait",
            RunStatus::Completed,
        );
        r_session.started_at = "2026-12-01T00:05:00Z".to_string();
        r_session.finished_at = Some("2026-12-01T00:05:10Z".to_string());
        r_session.summary = Some("Turn 1 summary".to_string());
        r_session.ensure_initial_turn_recorded();
        store.write_receipt(&r_session).unwrap();

        let t_cont = QueuedTask {
            branch: Some("feat/session-wait".to_string()),
            continue_from: Some(r_session.run_id.clone()),
            ..QueuedTask::sample_for_test("20261201-0401-cont", "Turn 2 continuation")
        };
        store.write_task(&t_cont).unwrap();

        let resolved_cont = resolve_wait_targets_in(
            &store,
            &[],
            &[r_session.run_id.clone()],
            &[],
            &[WaitUntil::Finished],
        )
        .unwrap();
        assert_eq!(resolved_cont.tasks, vec![t_cont.clone()]);
        assert_eq!(resolved_cont.runs, vec![r_session.clone()]);

        let store_for_cont = store.clone();
        let session_id_for_cont = r_session.run_id.clone();
        let cont_task_id = t_cont.task_id.clone();
        let session_outcome = wait_for_target_with_hook(
            &ctx,
            &WaitArgs {
                targets: vec![r_session.run_id.clone()],
                until: vec![WaitUntil::Finished],
                first: true,
                timeout: Some(5),
                ..WaitArgs::default()
            },
            Duration::from_millis(5),
            move |epoch, _| match epoch {
                1 => {
                    let mut reopened = store_for_cont.read_receipt(&session_id_for_cont).unwrap();
                    reopened.task_id = cont_task_id.clone();
                    reopened.status = RunStatus::Running;
                    reopened.finished_at = None;
                    reopened.pid = Some(std::process::id());
                    let mut turn2 = reopened.turns[0].clone();
                    turn2.turn_id = "20261201-0402-turn2".to_string();
                    turn2.task_id = cont_task_id.clone();
                    turn2.status = RunStatus::Running;
                    turn2.finished_at = None;
                    reopened.turns.push(turn2);
                    store_for_cont.write_receipt(&reopened).unwrap();
                    store_for_cont.remove_task(&cont_task_id).unwrap();
                }
                2 => {
                    let mut done = store_for_cont.read_receipt(&session_id_for_cont).unwrap();
                    done.status = RunStatus::Completed;
                    done.finished_at = Some("2026-12-01T00:05:30Z".to_string());
                    done.summary = Some("Turn 2 summary".to_string());
                    done.pid = None;
                    done.finalize_active_turn(
                        RunStatus::Completed,
                        done.end_sha.clone(),
                        Some("2026-12-01T00:05:30Z".to_string()),
                        Some(0),
                        Some("Turn 2 summary".to_string()),
                    );
                    store_for_cont.write_receipt(&done).unwrap();
                }
                _ => {}
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(session_outcome.receipt.run_id, r_session.run_id);
        assert_eq!(session_outcome.receipt.turns.len(), 2);
        assert_eq!(
            session_outcome.receipt.summary.as_deref(),
            Some("Turn 2 summary")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_build_forwarded_wait_args_serializes_filters_first_and_targets() {
        let forwarded = build_forwarded_wait_args(&WaitArgs {
            targets: vec!["20261201-0001".to_string(), "feat/stack".to_string()],
            filter: vec!["feature:xxx".to_string(), "-env:prod".to_string()],
            until: vec![WaitUntil::Waiting, WaitUntil::Finished],
            first: true,
            timeout: Some(30),
            json: true,
            parcelle: Some("remote".to_string()),
        });

        assert_eq!(
            forwarded,
            vec![
                "wait",
                "--filter",
                "feature:xxx",
                "--filter",
                "-env:prod",
                "--until",
                "waiting,finished",
                "--first",
                "--timeout",
                "30",
                "--json",
                "--",
                "20261201-0001",
                "feat/stack",
            ]
        );
    }
}
