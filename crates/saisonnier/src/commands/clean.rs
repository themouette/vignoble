use crate::{
    commands::{
        is_receipt_process_alive, reconcile_running_receipts, resolve_filtered_targets,
        tick::{self, TickArgs},
        try_release_run_worktree, ExecutionContext, TargetScope,
    },
    parcelle,
    store::{matches_label_filters, parse_label_filters, RunReceipt, RunStatus},
};
use anyhow::Result;
use clap::Args;
use cli_core::ui::{color_str, GREEN_TICK_SYMBOL};
use git_core::worktree::{delete_paused_worktree_ref, resolve_paused_stash_commit};

#[derive(Args, Debug, Clone, Default)]
pub struct CleanArgs {
    /// Specific finished run IDs (or prefixes) to remove
    pub ids: Vec<String>,

    /// Remove all completed and no_changes runs (default when no IDs are specified)
    #[arg(long = "completed")]
    pub completed: bool,

    /// Remove all finished runs (including failed, dirty, crashed, and cancelled)
    #[arg(short = 'a', long = "all")]
    pub all: bool,

    /// Force release of a held worktree even if it has uncommitted changes, and remove runs with unapplied stashed changes
    #[arg(long = "force")]
    pub force: bool,

    /// Filter finished runs by label (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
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

pub fn execute(ctx: &ExecutionContext, args: &CleanArgs) -> Result<()> {
    let label_filters = parse_label_filters(&args.filter)?;

    if let Some(ref parcelle_name) = args.parcelle {
        let mut forwarded = vec!["clean".to_string()];
        if args.completed {
            forwarded.push("--completed".to_string());
        }
        if args.all {
            forwarded.push("--all".to_string());
        }
        if args.force {
            forwarded.push("--force".to_string());
        }
        for filter in &args.filter {
            forwarded.push("--filter".to_string());
            forwarded.push(filter.clone());
        }
        if !args.ids.is_empty() {
            forwarded.push("--".to_string());
            forwarded.extend(args.ids.iter().cloned());
        }
        return parcelle::relay_command(&ctx.config, parcelle_name, &forwarded, None, false);
    }

    let (reconciled, released_any_cep) = {
        let _lock = ctx.store.acquire_tick_lock()?;
        let reconciled = reconcile_running_receipts(ctx)?;

        let targets: Vec<RunReceipt> = resolve_filtered_targets(
            ctx,
            TargetScope::FinishedRuns {
                include_all_statuses: args.all,
            },
            &args.ids,
            &label_filters,
        )?
        .runs
        .into_iter()
        .filter(|r| args.force || !is_receipt_process_alive(r))
        .collect();
        if targets.is_empty() {
            if !label_filters.is_empty() {
                let matching_queued = ctx
                    .store
                    .list_tasks()?
                    .iter()
                    .filter(|t| matches_label_filters(&t.labels, &label_filters))
                    .count();
                if matching_queued > 0 {
                    let filter_args = args
                        .filter
                        .iter()
                        .map(|f| format!("-f {}", f))
                        .collect::<Vec<_>>()
                        .join(" ");
                    println!(
                        "No matching finished runs to clean ({} queued task(s) match. Remove them with 'saisonnier cancel {}').",
                        matching_queued, filter_args
                    );
                    (reconciled, false)
                } else {
                    println!("No matching finished runs to clean.");
                    (reconciled, false)
                }
            } else {
                println!("No matching finished runs to clean.");
                (reconciled, false)
            }
        } else {
            let queued_tasks = ctx.store.list_tasks()?;
            let mut released_any_cep = false;
            for receipt in targets {
                if !args.force {
                    if let Some(referencing_task) = queued_tasks.iter().find(|t| {
                        t.continue_from.as_deref() == Some(receipt.run_id.as_str())
                            || t.paused_from_run.as_deref() == Some(receipt.run_id.as_str())
                    }) {
                        println!(
                            "Skipped run {} (referenced by queued task {}; pass '--force' to remove)",
                            color_str(&receipt.run_id, "cyan"),
                            color_str(&referencing_task.task_id, "cyan")
                        );
                        continue;
                    }

                    let has_unapplied_stash = receipt.paused_stash_sha.is_some()
                        || resolve_paused_stash_commit(&ctx.git, &receipt.run_id).is_some();
                    if has_unapplied_stash
                        && matches!(
                            receipt.status,
                            RunStatus::Cancelled
                                | RunStatus::Dirty
                                | RunStatus::Failed
                                | RunStatus::Crashed
                        )
                    {
                        eprintln!(
                            "Warning: skipped {} run {} (has unapplied stashed changes at refs/vignoble/paused/{}; pass '--force' to remove and discard stash)",
                            receipt.status.as_str(),
                            color_str(&receipt.run_id, "cyan"),
                            receipt.run_id
                        );
                        continue;
                    }
                }
                if let Some(short_name) = try_release_run_worktree(ctx, &receipt, args.force)? {
                    println!(
                        "{}Released worktree {}",
                        color_str(GREEN_TICK_SYMBOL, "green"),
                        color_str(&short_name, "cyan")
                    );
                    released_any_cep = true;
                }
                delete_paused_worktree_ref(&ctx.git, &receipt.run_id);
                ctx.store.remove_receipt(&receipt.run_id)?;
                println!(
                    "{}Removed run {} ({})",
                    color_str(GREEN_TICK_SYMBOL, "green"),
                    color_str(&receipt.run_id, "cyan"),
                    receipt.status.as_str()
                );
            }
            (reconciled, released_any_cep)
        }
    };

    if released_any_cep || reconciled > 0 {
        let _ = tick::execute(ctx, &TickArgs::default());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::EffectiveConfig, store::VignobleStore};
    use git_core::{worktree::resolve_paused_stash_commit, GitRunner};
    use std::fs;

    #[test]
    fn test_clean_all_protects_unapplied_stashes_without_force_and_deletes_with_force() {
        let tmp = tempfile::tempdir().unwrap();
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir).unwrap();

        let git = GitRunner::new(&repo_dir, false);
        git.git(&["init", "-b", "main"]).unwrap();
        git.git(&["config", "user.email", "test@example.com"])
            .unwrap();
        git.git(&["config", "user.name", "Test User"]).unwrap();
        git.git(&["config", "commit.gpgsign", "false"]).unwrap();
        fs::write(repo_dir.join("README.md"), "init\n").unwrap();
        git.git(&["add", "README.md"]).unwrap();
        git.git(&["commit", "-m", "initial"]).unwrap();

        let head_sha = git.git(&["rev-parse", "HEAD"]).unwrap();
        let store = VignobleStore::from_git_common_dir(&git.git_common_dir().unwrap());
        store.ensure_dirs().unwrap();
        let ctx = ExecutionContext {
            git: git.clone(),
            main_repo_root: repo_dir.clone(),
            repo_name: "repo".to_string(),
            store: store.clone(),
            config: EffectiveConfig::default(),
        };

        let stashed_statuses = [
            ("20261201-0001-cancelled", RunStatus::Cancelled),
            ("20261201-0002-dirty", RunStatus::Dirty),
            ("20261201-0003-failed", RunStatus::Failed),
            ("20261201-0004-crashed", RunStatus::Crashed),
        ];

        for (run_id, status) in stashed_statuses {
            let ref_name = format!("refs/vignoble/paused/{}", run_id);
            git.git(&["update-ref", &ref_name, &head_sha]).unwrap();
            let mut receipt = RunReceipt::sample_for_test(run_id, "syrah", "feat/stash", status);
            receipt.paused_stash_sha = Some(head_sha.clone());
            store.write_receipt(&receipt).unwrap();
        }

        let clean_completed_id = "20261201-0005-completed";
        let completed = RunReceipt::sample_for_test(
            clean_completed_id,
            "syrah",
            "feat/done",
            RunStatus::Completed,
        );
        store.write_receipt(&completed).unwrap();

        // `clean --all` without `--force` removes Completed but skips all four stashed runs.
        execute(
            &ctx,
            &CleanArgs {
                all: true,
                force: false,
                ..CleanArgs::default()
            },
        )
        .unwrap();

        assert!(store.read_receipt(clean_completed_id).is_err());
        for (run_id, _) in stashed_statuses {
            assert!(
                store.read_receipt(run_id).is_ok(),
                "expected receipt {} to be preserved without --force",
                run_id
            );
            assert_eq!(
                resolve_paused_stash_commit(&git, run_id).as_deref(),
                Some(head_sha.as_str())
            );
        }

        // `clean --all --force` deletes the stashed receipts and their refs/vignoble/paused/<id> refs.
        execute(
            &ctx,
            &CleanArgs {
                all: true,
                force: true,
                ..CleanArgs::default()
            },
        )
        .unwrap();

        assert!(store.list_receipts().unwrap().is_empty());
        for (run_id, _) in stashed_statuses {
            assert_eq!(resolve_paused_stash_commit(&git, run_id), None);
        }
    }
}
