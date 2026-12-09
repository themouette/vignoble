use super::{http::HttpRequest, ServerState};
use anyhow::{bail, Context, Result};
use cli_core::{
    config::resolve_repo_name,
    parcelle::{
        infer_local_parcelle_name, load_registered_parcelles, resolve_parcelle_with_context,
        validate_parcelle_name, ParcelleConfig,
    },
    repo_url::resolve_origin_repo_key,
    version::API_VERSION,
};
use git_core::{
    refs::collect_branches_status_for,
    worktree::{
        is_legacy_stash_commit, list_agent_markers, list_worktrees,
        list_worktrees_with_current_root,
    },
    GitRunner, WorktreeHead,
};
use saisonnier::{
    commands::{
        is_same_session_continuation, is_worktree_owned_by_run, logs, reconcile_running_receipts,
        ExecutionContext as SaisonnierContext,
    },
    store::{first_line_preview, now_unix_secs, QueuedTask, RunReceipt, RunStatus, RunTurn},
    tmux,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, ffi::OsStr, fs, path::Path, thread};

pub(super) const MAX_DIFF_BYTES: usize = 200_000;

#[derive(Debug, Serialize)]
pub(crate) struct ProfileView {
    pub name: String,
    pub model: Option<String>,
    pub has_run: bool,
    pub has_resume: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct ConfigView {
    pub default_profile: Option<String>,
    pub default_model: Option<String>,
    pub branch_template: String,
    pub base: Option<String>,
    pub use_main_worktree: bool,
    pub profiles: Vec<ProfileView>,
    pub tmux_available: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct QueuedTaskView {
    #[serde(flatten)]
    pub task: QueuedTask,
    pub effective_profile: Option<String>,
    pub effective_model: Option<String>,
    pub blocked_reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct RunView {
    #[serde(flatten)]
    pub receipt: RunReceipt,
    pub marker: Option<String>,
    pub elapsed_secs: Option<u64>,
    pub duration_label: String,
    pub prompt_preview: Option<String>,
    pub cep_held: bool,
    pub attached: bool,
    pub turn_count: usize,
    pub pending_task: Option<QueuedTaskView>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WorktreeView {
    pub short_name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub head_sha: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub sync_status: Option<String>,
    #[serde(default)]
    pub is_detached: bool,
    #[serde(default)]
    pub is_main: bool,
    #[serde(default)]
    pub is_current: bool,
    #[serde(default)]
    pub locked: Option<String>,
    #[serde(default)]
    pub marker: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker_pid: Option<u32>,
    #[serde(default)]
    pub dirty: bool,
    #[serde(default)]
    pub attached: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ParcelleEntryView {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) host: Option<String>,
    pub(super) path: String,
    pub(super) host_key: String,
    pub(super) repo_key: String,
    pub(super) repo_key_is_dirname_fallback: bool,
    pub(super) is_current: bool,
    pub(super) planted: bool,
    pub(super) is_remote: bool,
    pub(super) version: Option<String>,
    pub(super) api_version: Option<u32>,
    pub(super) version_drift: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ParcellesResponse {
    pub(super) parcelles: Vec<ParcelleEntryView>,
    pub(super) default_parcelle: Option<String>,
    pub(super) version: String,
    pub(super) api_version: u32,
}

#[derive(Debug, Serialize)]
pub(crate) struct AppStateResponse {
    pub repo_name: String,
    pub main_repo_root: String,
    pub version: String,
    pub api_version: u32,
    pub config: ConfigView,
    pub queued: Vec<QueuedTaskView>,
    pub active: Vec<RunView>,
    pub recent: Vec<RunView>,
    pub worktrees: Vec<WorktreeView>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct CommitEntry {
    sha: String,
    short_sha: String,
    subject: String,
    author: String,
    relative_time: String,
}

#[derive(Debug, Serialize)]
pub(super) struct TurnDetailView {
    index: usize,
    turn: RunTurn,
    duration_label: String,
    prompt: String,
    log: String,
    commits: Vec<CommitEntry>,
    diff_stat: String,
    diff: String,
}

#[derive(Debug, Serialize)]
pub(super) struct RunDetailResponse {
    receipt: RunReceipt,
    marker: Option<String>,
    elapsed_secs: Option<u64>,
    duration_label: String,
    prompt: String,
    log: String,
    commits: Vec<CommitEntry>,
    diff_stat: String,
    diff: String,
    worktree_status: String,
    cep_held: bool,
    attached: bool,
    can_resume: bool,
    branch_exists: bool,
    branch_checked_out_in: Option<String>,
    branch_holder_can_detach: bool,
    resume_cli_command: String,
    turns: Vec<TurnDetailView>,
    pending_task: Option<QueuedTaskView>,
}

pub(super) enum ResolvedParcelleTarget {
    Local(ServerState),
    Remote {
        name: String,
        config: ParcelleConfig,
    },
}

fn requested_parcelle_id(req: &HttpRequest) -> Option<String> {
    req.query
        .get("parcelle")
        .or_else(|| req.headers.get("x-vignoble-parcelle"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub(super) fn resolve_request_parcelle(
    req: &HttpRequest,
    state: &ServerState,
) -> Result<ResolvedParcelleTarget> {
    let Some(raw_id) = requested_parcelle_id(req) else {
        return Ok(ResolvedParcelleTarget::Local(state.clone()));
    };

    if raw_id == "current" {
        let git = GitRunner::new(&state.cwd, state.debug);
        let main_root = git.main_repo_root().with_context(|| {
            format!(
                "Current working directory '{}' is not inside a Git repository",
                state.cwd.display()
            )
        })?;
        let canon_root = main_root.canonicalize().unwrap_or(main_root);
        let mut local_state = state.clone();
        if let Ok(expand_ctx) = state.path_expand_context() {
            if let Some(planted_name) = infer_local_parcelle_name(&canon_root, &expand_ctx) {
                local_state.parcelle_name = Some(planted_name);
            }
        }
        return Ok(ResolvedParcelleTarget::Local(local_state));
    }

    if raw_id.contains('@') || raw_id.contains('~') {
        bail!(
            "Invalid parcelle ID '{}': raw filesystem paths and SSH host strings are not allowed",
            raw_id
        );
    }
    validate_parcelle_name(&raw_id)?;

    let expand_ctx = state.path_expand_context()?;
    let registered = load_registered_parcelles(&expand_ctx)?;
    let (resolved_name, cfg) =
        resolve_parcelle_with_context(&registered, &raw_id, Some(&state.cwd), Some(&expand_ctx))?;
    if cfg.is_remote() {
        return Ok(ResolvedParcelleTarget::Remote {
            name: resolved_name.to_string(),
            config: cfg.clone(),
        });
    }

    let expanded = expand_ctx.expand_path(cfg.path.trim());
    let mut local_state = state.clone();
    local_state.cwd = expanded;
    local_state.parcelle_name = Some(resolved_name.to_string());
    Ok(ResolvedParcelleTarget::Local(local_state))
}

pub(super) fn collect_parcelles_response(state: &ServerState) -> Result<ParcellesResponse> {
    let expand_ctx = state.path_expand_context()?;
    let registered = load_registered_parcelles(&expand_ctx)?;
    let discovered = crate::parcelle::list::discover_target_parcelles(
        &state.cwd,
        &expand_ctx,
        &registered,
        None,
        state.debug,
    )?;

    let parcelles: Vec<ParcelleEntryView> = discovered
        .into_iter()
        .map(|target| {
            let is_remote = target.config.is_remote();
            let host_key = target.config.host_key().0;
            let repo_key = if target.planted {
                target.config.repo_key()
            } else {
                let target_path = Path::new(target.config.path.trim());
                resolve_origin_repo_key(&GitRunner::new(target_path, false), target_path)
            };
            let repo_key_is_dirname_fallback = repo_key.is_dirname_fallback();
            let repo_key = repo_key.0;
            let id = if target.planted {
                target.name.clone()
            } else {
                "current".to_string()
            };
            let name = if target.planted {
                target.name
            } else {
                resolve_repo_name(&state.cwd, Some(Path::new(&target.config.path)))
                    .unwrap_or(target.name)
            };
            let display_path = target.config.path.trim().to_string();
            ParcelleEntryView {
                id,
                name,
                host: target.config.host,
                path: display_path,
                host_key,
                repo_key,
                repo_key_is_dirname_fallback,
                is_current: target.is_current,
                planted: target.planted,
                is_remote,
                version: if is_remote {
                    None
                } else {
                    Some(crate::VERSION.to_string())
                },
                api_version: if is_remote { None } else { Some(API_VERSION) },
                version_drift: None,
            }
        })
        .collect();

    let default_parcelle = parcelles.first().map(|p| p.id.clone());
    Ok(ParcellesResponse {
        parcelles,
        default_parcelle,
        version: crate::VERSION.to_string(),
        api_version: API_VERSION,
    })
}

fn build_queued_task_view(
    ctx: &SaisonnierContext,
    task: QueuedTask,
    worktrees: &[git_core::WorktreeInfo],
) -> QueuedTaskView {
    let effective_profile = task
        .profile
        .clone()
        .or_else(|| ctx.config.default_profile.clone());
    let effective_model = effective_profile
        .as_deref()
        .and_then(|p| ctx.config.resolve_model(p, task.model.as_deref(), None))
        .or_else(|| {
            task.model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        });
    let blocked_reason =
        saisonnier::commands::tick::describe_task_branch_collision(ctx, &task, worktrees);
    QueuedTaskView {
        task,
        effective_profile,
        effective_model,
        blocked_reason,
    }
}

pub(super) fn collect_app_state(
    ctx: &SaisonnierContext,
    tmux_bin: &OsStr,
) -> Result<AppStateResponse> {
    collect_app_state_with_current_root(ctx, tmux_bin, None)
}

pub(crate) fn collect_app_state_with_current_root(
    ctx: &SaisonnierContext,
    tmux_bin: &OsStr,
    current_worktree_root: Option<&Path>,
) -> Result<AppStateResponse> {
    {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;
    }

    let raw_tasks = ctx.store.list_tasks()?;
    let receipts = ctx.store.list_receipts()?;
    let worktrees = match current_worktree_root {
        Some(cur_root) => {
            list_worktrees_with_current_root(&ctx.git, Some(cur_root)).unwrap_or_default()
        }
        None => list_worktrees(&ctx.git).unwrap_or_default(),
    };
    let markers = list_agent_markers(&ctx.git);
    let marker_pids = git_core::worktree::list_agent_pids(&ctx.git);
    let session_attachments = tmux::list_session_attachments_with_program(tmux_bin);
    let now = now_unix_secs();

    let checked_out_branches: Vec<&str> =
        worktrees.iter().filter_map(|wt| wt.branch_name()).collect();
    let branch_statuses =
        collect_branches_status_for(&ctx.git, "origin", &checked_out_branches).unwrap_or_default();

    let mut profiles: Vec<ProfileView> = ctx
        .config
        .profiles
        .iter()
        .map(|(name, p)| ProfileView {
            name: name.clone(),
            model: p.model.clone(),
            has_run: p.run.is_some(),
            has_resume: p.resume.is_some(),
        })
        .collect();
    profiles.sort_by(|a, b| a.name.cmp(&b.name));

    let config_view = ConfigView {
        default_profile: ctx.config.default_profile.clone(),
        default_model: ctx.config.default_model.clone(),
        branch_template: ctx.config.branch_template.clone(),
        base: ctx.config.resolve_base_ref(&ctx.git, None),
        use_main_worktree: git_core::worktree::is_main_worktree_pooled(&ctx.git),
        profiles,
        tmux_available: tmux::is_tmux_program_available(tmux_bin),
    };

    let mut attached_task_ids = HashSet::new();
    let mut active = Vec::new();
    let mut recent = Vec::new();

    for receipt in receipts {
        let marker = markers.get(&receipt.cep).cloned();
        let elapsed_secs = receipt.elapsed_secs(now);
        let duration_label = receipt.duration_label(now);

        let prompt_preview = fs::read_to_string(&receipt.prompt_file)
            .ok()
            .map(|p| first_line_preview(&p, 100));

        let cep_held = worktrees
            .iter()
            .any(|w| is_worktree_owned_by_run(w, &receipt.run_id));
        let attached = receipt.status == RunStatus::Running
            && !receipt.tmux_session.is_empty()
            && session_attachments
                .get(&receipt.tmux_session)
                .copied()
                .unwrap_or(false);
        let turn_count = receipt.effective_turns().len();
        let pending_task = raw_tasks
            .iter()
            .find(|t| {
                !attached_task_ids.contains(t.task_id.as_str())
                    && is_same_session_continuation(t, &receipt)
            })
            .cloned()
            .map(|t| {
                attached_task_ids.insert(t.task_id.clone());
                build_queued_task_view(ctx, t, &worktrees)
            });

        let view = RunView {
            receipt: receipt.clone(),
            marker,
            elapsed_secs,
            duration_label,
            prompt_preview,
            cep_held,
            attached,
            turn_count,
            pending_task,
        };

        if receipt.status == RunStatus::Running {
            active.push(view);
        } else {
            recent.push(view);
        }
    }

    let queued: Vec<QueuedTaskView> = raw_tasks
        .into_iter()
        .filter(|task| !attached_task_ids.contains(task.task_id.as_str()))
        .map(|task| build_queued_task_view(ctx, task, &worktrees))
        .collect();

    let dirty_flags: Vec<bool> = thread::scope(|s| {
        let handles: Vec<_> = worktrees
            .iter()
            .map(|wt| {
                let git = &ctx.git;
                let path = &wt.path;
                s.spawn(move || git_core::worktree::is_worktree_dirty(git, path).unwrap_or(false))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or(false))
            .collect()
    });

    let worktree_views: Vec<WorktreeView> = worktrees
        .into_iter()
        .zip(dirty_flags)
        .map(|(wt, dirty)| {
            let branch = wt.branch_name().map(String::from);
            let sync_status = branch
                .as_deref()
                .and_then(|b| branch_statuses.get(b))
                .map(|info| cep::commands::list::sync_status_to_label(info.status).to_string());
            let is_detached = matches!(wt.head, WorktreeHead::Detached);
            let marker = markers.get(&wt.short_name).cloned();
            let marker_pid = marker
                .as_ref()
                .and_then(|_| marker_pids.get(&wt.short_name).copied());
            let wt_session = tmux::session_name(&ctx.repo_name, &wt.short_name);
            let attached = active
                .iter()
                .any(|r| r.receipt.cep == wt.short_name && r.attached)
                || session_attachments
                    .get(&wt_session)
                    .copied()
                    .unwrap_or(false);
            WorktreeView {
                short_name: wt.short_name,
                path: wt.path.display().to_string(),
                head_sha: wt.head_sha,
                branch,
                sync_status,
                is_detached,
                is_main: wt.is_main,
                is_current: wt.is_current,
                locked: wt.locked,
                marker,
                marker_pid,
                dirty,
                attached,
            }
        })
        .collect();

    Ok(AppStateResponse {
        repo_name: ctx.repo_name.clone(),
        main_repo_root: ctx.main_repo_root.display().to_string(),
        version: crate::VERSION.to_string(),
        api_version: API_VERSION,
        config: config_view,
        queued,
        active,
        recent,
        worktrees: worktree_views,
    })
}

pub(super) fn collect_run_detail(
    ctx: &SaisonnierContext,
    run_id: &str,
    mark_seen: bool,
    tmux_bin: &OsStr,
) -> Result<RunDetailResponse> {
    let mut receipt = ctx
        .store
        .find_receipt(run_id)?
        .ok_or_else(|| anyhow::anyhow!("No run receipt found matching '{}'", run_id))?;

    if mark_seen {
        ctx.store.mark_receipt_seen(&mut receipt);
    }

    let worktrees = list_worktrees(&ctx.git).unwrap_or_default();
    let markers = list_agent_markers(&ctx.git);
    let marker = markers.get(&receipt.cep).cloned();

    let now = now_unix_secs();
    let elapsed_secs = receipt.elapsed_secs(now);
    let duration_label = receipt.duration_label(now);

    let prompt = fs::read_to_string(&receipt.prompt_file).unwrap_or_default();
    let log = logs::read_effective_log_content(&ctx.config, &receipt).unwrap_or_default();

    let held_wt = worktrees
        .iter()
        .find(|w| is_worktree_owned_by_run(w, &receipt.run_id));
    let cep_held = held_wt.is_some();
    let attached = receipt.status == RunStatus::Running
        && !receipt.tmux_session.is_empty()
        && tmux::is_session_attached_with_program(tmux_bin, &receipt.tmux_session);

    let held_wt_path = held_wt.map(|w| w.path.as_path());
    let (commits, diff_stat, diff, worktree_status) =
        collect_git_review_info(ctx, &receipt, held_wt_path);

    let effective_turns = receipt.effective_turns();
    let total_turns = effective_turns.len();
    let turns: Vec<TurnDetailView> = effective_turns
        .into_iter()
        .enumerate()
        .map(|(turn_idx, turn)| {
            let is_latest_turn = turn_idx + 1 == total_turns;
            let turn_duration_label = turn.duration_label(now);
            let turn_prompt = fs::read_to_string(&turn.prompt_file).unwrap_or_default();
            let turn_log = logs::read_turn_log_content(&ctx.config, &receipt, turn_idx, &turn)
                .unwrap_or_default();
            let (turn_commits, turn_diff_stat, turn_diff) =
                collect_turn_git_review_info(ctx, &receipt, &turn, is_latest_turn, held_wt_path);
            TurnDetailView {
                index: turn_idx + 1,
                turn,
                duration_label: turn_duration_label,
                prompt: turn_prompt,
                log: turn_log,
                commits: turn_commits,
                diff_stat: turn_diff_stat,
                diff: turn_diff,
            }
        })
        .collect();

    let pending_task = ctx
        .store
        .list_tasks()
        .unwrap_or_default()
        .into_iter()
        .find(|t| is_same_session_continuation(t, &receipt))
        .map(|t| build_queued_task_view(ctx, t, &worktrees));

    let can_resume = receipt.status != RunStatus::Running
        && ctx
            .config
            .profiles
            .get(&receipt.profile)
            .and_then(|p| p.resume.as_ref())
            .is_some();

    let branch_exists = ctx.git.branch_exists(&receipt.branch, None);
    let holder_wt = worktrees
        .iter()
        .find(|w| w.short_name != receipt.cep && w.branch_name() == Some(receipt.branch.as_str()));
    let branch_checked_out_in = holder_wt.map(|w| w.short_name.clone());
    let branch_holder_can_detach = holder_wt
        .map(|w| {
            w.locked.is_none()
                && !git_core::worktree::is_worktree_dirty(&ctx.git, &w.path).unwrap_or(true)
        })
        .unwrap_or(false);

    let resume_cli_command = if receipt.status == RunStatus::Running || cep_held {
        format!("saisonnier resume {}", receipt.cep)
    } else {
        format!("saisonnier resume {}", receipt.branch)
    };

    Ok(RunDetailResponse {
        receipt,
        marker,
        elapsed_secs,
        duration_label,
        prompt,
        log,
        commits,
        diff_stat,
        diff,
        worktree_status,
        cep_held,
        attached,
        can_resume,
        branch_exists,
        branch_checked_out_in,
        branch_holder_can_detach,
        resume_cli_command,
        turns,
        pending_task,
    })
}

fn collect_commits_and_diff_for_range(
    ctx: &SaisonnierContext,
    start_sha: &str,
    end_ref: &str,
) -> (Vec<CommitEntry>, String, String) {
    let mut commits = Vec::new();
    let mut diff_stat = String::new();
    let mut diff = String::new();

    if !is_safe_hex_sha(start_sha) {
        return (commits, diff_stat, diff);
    }

    let range = format!("{}..{}", start_sha, end_ref);
    if let Ok(raw_log) = ctx.git.git(&[
        "log",
        "--format=%H%x1f%h%x1f%s%x1f%an%x1f%cr",
        "-n",
        "50",
        &range,
    ]) {
        for line in raw_log.lines() {
            let parts: Vec<&str> = line.split('\x1f').collect();
            if parts.len() >= 5 {
                commits.push(CommitEntry {
                    sha: parts[0].to_string(),
                    short_sha: parts[1].to_string(),
                    subject: parts[2].to_string(),
                    author: parts[3].to_string(),
                    relative_time: parts[4].to_string(),
                });
            }
        }
    }

    if end_ref != start_sha {
        diff_stat = ctx
            .git
            .git(&["diff", "--stat", start_sha, end_ref])
            .unwrap_or_default();
        diff = ctx
            .git
            .git(&["diff", start_sha, end_ref])
            .unwrap_or_default();
        truncate_diff_utf8(&mut diff, MAX_DIFF_BYTES);
    }

    (commits, diff_stat, diff)
}

fn read_paused_stash_diff(ctx: &SaisonnierContext, stash_sha: &str) -> (String, String) {
    if is_legacy_stash_commit(&ctx.git, stash_sha) {
        (
            ctx.git
                .git_no_optional_locks(&[
                    "stash",
                    "show",
                    "--include-untracked",
                    "--stat",
                    stash_sha,
                ])
                .unwrap_or_default(),
            ctx.git
                .git_no_optional_locks(&["stash", "show", "--include-untracked", "-p", stash_sha])
                .unwrap_or_default(),
        )
    } else {
        (
            ctx.git
                .git_no_optional_locks(&["show", "--format=", "--stat", stash_sha])
                .unwrap_or_default(),
            ctx.git
                .git_no_optional_locks(&["show", "--format=", "-p", stash_sha])
                .unwrap_or_default(),
        )
    }
}

fn append_stash_diff(
    diff_stat: &mut String,
    diff: &mut String,
    stash_stat: String,
    stash_diff: String,
) {
    if diff.is_empty() {
        if !stash_stat.is_empty() {
            *diff_stat = stash_stat;
        }
        if !stash_diff.is_empty() {
            *diff = stash_diff;
        }
    } else {
        if !stash_stat.is_empty() {
            if !diff_stat.is_empty() {
                diff_stat.push_str("\n\n");
            }
            diff_stat.push_str(&stash_stat);
        }
        if !stash_diff.is_empty() {
            diff.push_str("\n\n");
            diff.push_str(&stash_diff);
        }
    }
    truncate_diff_utf8(diff, MAX_DIFF_BYTES);
}

fn collect_git_review_info(
    ctx: &SaisonnierContext,
    receipt: &RunReceipt,
    held_wt_path: Option<&std::path::Path>,
) -> (Vec<CommitEntry>, String, String, String) {
    let target_ref = if ctx.git.branch_exists(&receipt.branch, None) {
        Some(format!("refs/heads/{}", receipt.branch))
    } else {
        receipt
            .end_sha
            .as_deref()
            .filter(|sha| is_safe_hex_sha(sha))
            .map(String::from)
    };

    let (commits, mut diff_stat, mut diff) = match target_ref.as_deref() {
        Some(end_ref) => collect_commits_and_diff_for_range(ctx, &receipt.start_sha, end_ref),
        None => (Vec::new(), String::new(), String::new()),
    };
    let mut worktree_status = String::new();

    if let Some(wt_path) = held_wt_path {
        let wt_str = wt_path.to_string_lossy();
        worktree_status = ctx
            .git
            .git_no_optional_locks(&["-C", wt_str.as_ref(), "status", "--short"])
            .unwrap_or_default();
        if diff.is_empty() && !worktree_status.is_empty() {
            diff_stat = ctx
                .git
                .git_no_optional_locks(&["-C", wt_str.as_ref(), "diff", "--stat", "HEAD"])
                .unwrap_or_default();
            diff = ctx
                .git
                .git_no_optional_locks(&["-C", wt_str.as_ref(), "diff", "HEAD"])
                .unwrap_or_default();
            truncate_diff_utf8(&mut diff, MAX_DIFF_BYTES);
        }
    } else if let Some(stash_sha) = resolve_paused_stash_commit(ctx, receipt) {
        let (stash_stat, stash_diff) = read_paused_stash_diff(ctx, &stash_sha);
        if worktree_status.is_empty() && !stash_stat.is_empty() {
            worktree_status = stash_stat.clone();
        }
        append_stash_diff(&mut diff_stat, &mut diff, stash_stat, stash_diff);
    }

    (commits, diff_stat, diff, worktree_status)
}

fn collect_turn_git_review_info(
    ctx: &SaisonnierContext,
    receipt: &RunReceipt,
    turn: &RunTurn,
    is_latest_turn: bool,
    held_wt_path: Option<&std::path::Path>,
) -> (Vec<CommitEntry>, String, String) {
    if !is_safe_hex_sha(&turn.start_sha) {
        return (Vec::new(), String::new(), String::new());
    }

    let target_ref = match turn.end_sha.as_deref() {
        Some(end_sha) => is_safe_hex_sha(end_sha).then(|| end_sha.to_string()),
        None if is_latest_turn => {
            if ctx.git.branch_exists(&receipt.branch, None) {
                Some(format!("refs/heads/{}", receipt.branch))
            } else {
                receipt
                    .end_sha
                    .as_deref()
                    .filter(|sha| is_safe_hex_sha(sha))
                    .map(String::from)
            }
        }
        None => None,
    };

    let (commits, mut diff_stat, mut diff) = match target_ref.as_deref() {
        Some(end_ref) if end_ref != turn.start_sha => {
            collect_commits_and_diff_for_range(ctx, &turn.start_sha, end_ref)
        }
        _ => (Vec::new(), String::new(), String::new()),
    };

    if is_latest_turn {
        if let Some(wt_path) = held_wt_path {
            let wt_str = wt_path.to_string_lossy();
            let wt_status = ctx
                .git
                .git_no_optional_locks(&["-C", wt_str.as_ref(), "status", "--short"])
                .unwrap_or_default();
            if diff.is_empty() && !wt_status.is_empty() {
                diff_stat = ctx
                    .git
                    .git_no_optional_locks(&["-C", wt_str.as_ref(), "diff", "--stat", "HEAD"])
                    .unwrap_or_default();
                diff = ctx
                    .git
                    .git_no_optional_locks(&["-C", wt_str.as_ref(), "diff", "HEAD"])
                    .unwrap_or_default();
                truncate_diff_utf8(&mut diff, MAX_DIFF_BYTES);
            }
        } else if let Some(stash_sha) = resolve_paused_stash_commit(ctx, receipt) {
            let (stash_stat, stash_diff) = read_paused_stash_diff(ctx, &stash_sha);
            append_stash_diff(&mut diff_stat, &mut diff, stash_stat, stash_diff);
        }
    }

    (commits, diff_stat, diff)
}

fn is_safe_hex_sha(sha: &str) -> bool {
    !sha.is_empty() && !sha.starts_with('-') && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

fn resolve_paused_stash_commit(ctx: &SaisonnierContext, receipt: &RunReceipt) -> Option<String> {
    let raw_sha = receipt
        .paused_stash_sha
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if raw_sha.is_none() && receipt.status != RunStatus::Paused {
        return None;
    }

    let is_safe_run_id = !receipt.run_id.is_empty()
        && receipt
            .run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if is_safe_run_id {
        let ref_spec = format!("refs/vignoble/paused/{}^{{commit}}", receipt.run_id);
        if let Ok(resolved) = ctx
            .git
            .git(&["rev-parse", "--verify", "--quiet", &ref_spec])
        {
            let trimmed = resolved.trim();
            if is_safe_hex_sha(trimmed) {
                return Some(trimmed.to_string());
            }
        }
    }

    raw_sha.filter(|sha| is_safe_hex_sha(sha)).map(String::from)
}

pub(super) fn truncate_diff_utf8(diff: &mut String, max_bytes: usize) {
    if diff.len() > max_bytes {
        let mut boundary = max_bytes;
        while boundary > 0 && !diff.is_char_boundary(boundary) {
            boundary -= 1;
        }
        diff.truncate(boundary);
        diff.push_str("\n\n... (diff truncated at 200 KB) ...");
    }
}
