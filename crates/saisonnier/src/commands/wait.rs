use crate::{
    commands::{
        is_worktree_owned_by_run, reconcile_running_receipts, resolve_run_target, ExecutionContext,
    },
    parcelle,
    store::{RunReceipt, RunStatus},
};
use anyhow::{bail, Result};
use clap::{Args, ValueEnum};
use cli_core::ui::{color_str, AgentMarker};
use git_core::worktree::{list_agent_markers, list_worktrees};
use serde::Serialize;
use std::collections::HashMap;
use std::thread;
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
    /// Target cep, branch, or run ID to wait for (waits for any active run when omitted)
    pub target: Option<String>,

    /// Condition(s) to wait for: blocked (❓), waiting (💬), or finished
    #[arg(long = "until", value_enum, value_delimiter = ',')]
    pub until: Vec<WaitUntil>,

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

pub fn execute(ctx: &ExecutionContext, args: &WaitArgs) -> Result<()> {
    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["wait".to_string()];
        if let Some(ref target) = args.target {
            forwarded.push(target.clone());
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
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    let outcome = wait_for_target(ctx, args, Duration::from_millis(100))?;
    print_outcome(&outcome, args.json)?;
    Ok(())
}

pub fn wait_for_target(
    ctx: &ExecutionContext,
    args: &WaitArgs,
    poll_interval: Duration,
) -> Result<WaitOutcome> {
    let start = Instant::now();

    if let Some(ref target_str) = args.target {
        let initial_receipt = {
            let _lock = ctx.store.acquire_tick_lock()?;
            reconcile_running_receipts(ctx)?;
            resolve_run_target(ctx, target_str)?
        };

        loop {
            if let Ok(_lock) = ctx.store.acquire_tick_lock() {
                let _ = reconcile_running_receipts(ctx);
            }

            let receipt = ctx.store.read_receipt(&initial_receipt.run_id)?;
            let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
            let markers = list_agent_markers(&ctx.git);
            let marker = resolve_receipt_marker(&receipt, &worktrees, &markers);

            if let Some(outcome) =
                evaluate_receipt_wait_state(&receipt, marker.as_deref(), &args.until)
            {
                return Ok(outcome);
            }

            if receipt.status != RunStatus::Running {
                bail!(
                    "Run '{}' finished with status '{}' before reaching requested --until condition.",
                    receipt.run_id,
                    receipt.status.as_str()
                );
            }

            if let Some(timeout_secs) = args.timeout {
                if start.elapsed() >= Duration::from_secs(timeout_secs) {
                    bail!(
                        "Timed out after {}s waiting for run '{}'.",
                        timeout_secs,
                        receipt.run_id
                    );
                }
            }

            thread::sleep(poll_interval);
        }
    }

    let mut tracked_ids: Vec<String> = {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;
        ctx.store
            .list_receipts()?
            .into_iter()
            .filter(|r| r.status == RunStatus::Running)
            .map(|r| r.run_id)
            .collect()
    };

    if tracked_ids.is_empty() {
        bail!("No active saisonnier runs found.");
    }

    loop {
        if let Ok(_lock) = ctx.store.acquire_tick_lock() {
            let _ = reconcile_running_receipts(ctx);
        }

        let receipts = ctx.store.list_receipts()?;
        for r in &receipts {
            if r.status == RunStatus::Running && !tracked_ids.contains(&r.run_id) {
                tracked_ids.push(r.run_id.clone());
            }
        }

        let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
        let markers = list_agent_markers(&ctx.git);

        let mut any_still_running = false;
        for run_id in &tracked_ids {
            let Some(receipt) = receipts.iter().find(|r| &r.run_id == run_id) else {
                continue;
            };
            if receipt.status == RunStatus::Running {
                any_still_running = true;
            }
            let marker = resolve_receipt_marker(receipt, &worktrees, &markers);
            if let Some(outcome) =
                evaluate_receipt_wait_state(receipt, marker.as_deref(), &args.until)
            {
                return Ok(outcome);
            }
        }

        if !any_still_running {
            bail!(
                "All active saisonnier runs finished before reaching requested --until condition."
            );
        }

        if let Some(timeout_secs) = args.timeout {
            if start.elapsed() >= Duration::from_secs(timeout_secs) {
                bail!(
                    "Timed out after {}s waiting for saisonnier runs.",
                    timeout_secs
                );
            }
        }

        thread::sleep(poll_interval);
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
    use crate::store::SCHEMA_VERSION;
    use cli_core::ui::{AGENT_BLOCKED_SYMBOL, AGENT_WAITING_SYMBOL, AGENT_WORKING_SYMBOL};
    use std::path::PathBuf;

    fn sample_receipt(status: RunStatus) -> RunReceipt {
        RunReceipt {
            schema_version: SCHEMA_VERSION,
            run_id: "20261130-0001-a1b2c3".to_string(),
            task_id: "20261130-0001-task".to_string(),
            title: None,
            cep: "syrah".to_string(),
            branch: "feat/wait-test".to_string(),
            base: Some("origin/main".to_string()),
            start_sha: "1111111".to_string(),
            end_sha: None,
            profile: "pi".to_string(),
            model: None,
            prompt_file: PathBuf::from("/tmp/prompt.md"),
            log_path: PathBuf::from("/tmp/run.log"),
            session_path: PathBuf::from("/tmp/session.jsonl"),
            session_id: "00000000-0000-4000-8000-000000000001".to_string(),
            tmux_session: "saisonnier-20261130-0001-a1b2c3".to_string(),
            pid: None,
            started_at: "2026-11-30T00:00:00Z".to_string(),
            finished_at: None,
            exit_code: None,
            status,
            summary: None,
            seen: false,
            labels: Default::default(),
            interactive: true,
            continue_from: None,
            pr_urls: Vec::new(),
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
}
