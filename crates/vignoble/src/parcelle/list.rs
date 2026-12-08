use crate::ui::{
    collect_app_state_with_current_root, dispatch_parcelle_rpc_with_ssh, AppStateResponse,
    ParcelleRpcError, WorktreeView,
};
use anyhow::Result;
use cep::commands::list::{
    format_worktree_row, format_worktree_row_line, sync_status_from_label, FormattedWorktreeRow,
    WorktreeColumnWidths, WorktreeRowInput,
};
pub use cep::parcelle::{discover_target_parcelles, ResolvedParcelle as TargetParcelle};
use clap::{Args, ValueEnum};
use cli_core::{
    config::PathExpandContext,
    parcelle::{load_registered_parcelles, RepoKey},
    repo_url::normalize_repo_url,
    ui::{color_str, AGENT_WORKING_SYMBOL},
    version::API_VERSION,
};
use git_core::GitRunner;
pub use saisonnier::commands::list::StatusFilter;
use saisonnier::{
    commands::ExecutionContext as SaisonnierContext,
    store::{Labels, RunStatus},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
    thread,
};

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum ListGroupBy {
    Host,
    Repo,
}

#[derive(Args, Debug, Clone)]
pub struct ListArgs {
    /// Optional parcelle filter (name, short name, local path, or '[user@]host:path')
    pub parcelle: Option<String>,

    /// Group parcelles by host or repository key
    #[arg(long = "by", value_enum, value_name = "GROUP")]
    pub by: Option<ListGroupBy>,

    /// Filter parcelles by host key (e.g. 'devbox' or 'local')
    #[arg(long = "host", value_name = "HOST")]
    pub host: Option<String>,

    /// Filter parcelles by repository key or remote URL (e.g. 'github.com/owner/repo')
    #[arg(long = "repo", value_name = "REPO")]
    pub repo: Option<String>,

    /// Output machine-readable JSON
    #[arg(long = "json")]
    pub json: bool,

    /// Continuously refresh the output in-place until Ctrl+C
    #[arg(short = 'w', long = "watch", conflicts_with = "json")]
    pub watch: bool,

    /// Refresh interval in seconds for --watch (default: 10, implies --watch)
    #[arg(
        long = "watch-interval",
        value_name = "SECS",
        value_parser = clap::value_parser!(u64).range(1..),
        conflicts_with = "json"
    )]
    pub watch_interval: Option<u64>,

    /// Filter displayed items by status (comma-separated or repeated)
    #[arg(
        long = "status",
        value_name = "STATUS",
        value_delimiter = ',',
        ignore_case = true
    )]
    pub status: Vec<StatusFilter>,

    /// Show only items that need user attention or action
    #[arg(long = "attention", visible_alias = "needs-attention")]
    pub attention: bool,

    /// Show only finished runs marked unread
    #[arg(short = 'u', long = "unread")]
    pub unread: bool,

    /// Compact summary view
    #[arg(short = 's', long = "short", conflicts_with = "json")]
    pub short: bool,

    /// Filter tasks and runs by label (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(
        short = 'f',
        long = "filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

    /// Maximum number of recent runs to display per parcelle
    #[arg(short = 'n', long = "limit", default_value_t = 20)]
    pub limit: usize,

    /// Show all recent runs per parcelle (ignores --limit)
    #[arg(short = 'a', long = "all")]
    pub all: bool,
}

impl Default for ListArgs {
    fn default() -> Self {
        Self {
            parcelle: None,
            by: None,
            host: None,
            repo: None,
            json: false,
            watch: false,
            watch_interval: None,
            status: Vec::new(),
            attention: false,
            unread: false,
            short: false,
            filter: Vec::new(),
            limit: 20,
            all: false,
        }
    }
}

impl ListArgs {
    pub fn is_watching(&self) -> bool {
        self.watch || self.watch_interval.is_some()
    }

    pub fn effective_watch_interval_secs(&self) -> u64 {
        self.watch_interval.unwrap_or(10).max(1)
    }

    pub fn has_item_filters(&self) -> bool {
        !self.status.is_empty() || self.attention || self.unread || !self.filter.is_empty()
    }

    pub fn validate(&self) -> Result<()> {
        if self.json && self.watch {
            anyhow::bail!("'--watch' cannot be used with '--json'");
        }
        if self.json && self.watch_interval.is_some() {
            anyhow::bail!("'--watch-interval' cannot be used with '--json'");
        }
        if self.json && self.short {
            anyhow::bail!("'--short' cannot be used with '--json'");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParcelleListResponse {
    pub version: String,
    pub api_version: u32,
    pub parcelles: Vec<ParcelleInventory>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParcelleInventory {
    pub name: String,
    pub host: Option<String>,
    pub path: String,
    #[serde(default)]
    pub host_key: String,
    #[serde(default)]
    pub repo_key: String,
    #[serde(default)]
    pub repo_key_is_dirname_fallback: bool,
    pub planted: bool,
    pub is_current: bool,
    pub version: Option<String>,
    pub api_version: Option<u32>,
    pub version_drift: Option<String>,
    pub auth_required: bool,
    pub error: Option<String>,
    pub active_count: usize,
    pub queued_count: usize,
    pub worktrees: Vec<CepView>,
    pub active: Vec<ActiveRunSummary>,
    pub queued: Vec<QueuedTaskSummary>,
    #[serde(default)]
    pub recent: Vec<RecentRunSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CepView {
    pub target: String,
    pub short_name: String,
    pub path: String,
    pub head_sha: String,
    pub branch: Option<String>,
    pub sync_status: Option<String>,
    pub is_detached: bool,
    pub is_main: bool,
    #[serde(default)]
    pub is_main_pooled: bool,
    pub is_current: bool,
    pub locked: Option<String>,
    pub marker: Option<String>,
    pub dirty: bool,
    pub attached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_run: Option<ActiveRunSummary>,
}

fn default_recent_run_status() -> RunStatus {
    RunStatus::Completed
}

fn normalize_duration_label(label: Option<String>) -> Option<String> {
    label
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty() && d != "-")
}

fn deserialize_duration_label<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    Ok(normalize_duration_label(opt))
}

fn deserialize_active_pending_task<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<QueuedTaskSummary>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut opt = Option::<QueuedTaskSummary>::deserialize(deserializer)?;
    if let Some(ref mut task) = opt {
        task.blocked_reason = None;
    }
    Ok(opt)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActiveRunSummary {
    #[serde(default)]
    pub run_id: String,
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub prompt_preview: Option<String>,
    #[serde(default)]
    pub cep: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub tmux_session: String,
    #[serde(default)]
    pub marker: Option<String>,
    #[serde(default)]
    pub elapsed_secs: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_duration_label")]
    pub duration_label: Option<String>,
    #[serde(default)]
    pub attached: bool,
    #[serde(default)]
    pub labels: Labels,
    #[serde(default, deserialize_with = "deserialize_active_pending_task")]
    pub pending_task: Option<QueuedTaskSummary>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueuedTaskSummary {
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub hold: bool,
    #[serde(default)]
    pub effective_profile: Option<String>,
    #[serde(default)]
    pub effective_model: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub blocked_reason: Option<String>,
    #[serde(default)]
    pub labels: Labels,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecentRunSummary {
    #[serde(default)]
    pub run_id: String,
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub prompt_preview: Option<String>,
    #[serde(default)]
    pub cep: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_recent_run_status")]
    pub status: RunStatus,
    #[serde(default)]
    pub seen: bool,
    #[serde(default)]
    pub start_sha: String,
    #[serde(default)]
    pub end_sha: Option<String>,
    #[serde(default, deserialize_with = "deserialize_duration_label")]
    pub duration_label: Option<String>,
    #[serde(default)]
    pub turn_count: usize,
    #[serde(default)]
    pub labels: Labels,
    #[serde(default)]
    pub pending_task: Option<QueuedTaskSummary>,
}

impl Default for RecentRunSummary {
    fn default() -> Self {
        Self {
            run_id: String::new(),
            task_id: String::new(),
            title: None,
            prompt_preview: None,
            cep: String::new(),
            branch: String::new(),
            profile: String::new(),
            model: None,
            status: default_recent_run_status(),
            seen: false,
            start_sha: String::new(),
            end_sha: None,
            duration_label: None,
            turn_count: 0,
            labels: Labels::new(),
            pending_task: None,
        }
    }
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct StateConfigPayload {
    #[serde(default)]
    pub use_main_worktree: bool,
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct StateInventoryPayload {
    #[serde(default)]
    pub main_repo_root: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub api_version: Option<u32>,
    #[serde(default)]
    pub config: StateConfigPayload,
    #[serde(default)]
    pub worktrees: Vec<WorktreeView>,
    #[serde(default)]
    pub active: Vec<ActiveRunSummary>,
    #[serde(default)]
    pub queued: Vec<QueuedTaskSummary>,
    #[serde(default)]
    pub recent: Vec<RecentRunSummary>,
}

impl From<AppStateResponse> for StateInventoryPayload {
    fn from(state: AppStateResponse) -> Self {
        let active = state
            .active
            .into_iter()
            .map(|r| ActiveRunSummary {
                run_id: r.receipt.run_id,
                task_id: r.receipt.task_id,
                title: r.receipt.title,
                prompt_preview: r.prompt_preview,
                cep: r.receipt.cep,
                branch: r.receipt.branch,
                profile: r.receipt.profile,
                model: r.receipt.model,
                tmux_session: r.receipt.tmux_session,
                marker: r.marker,
                elapsed_secs: r.elapsed_secs,
                duration_label: normalize_duration_label(Some(r.duration_label)),
                attached: r.attached,
                labels: r.receipt.labels,
                pending_task: r.pending_task.map(|q| QueuedTaskSummary {
                    task_id: q.task.task_id,
                    title: q.task.title,
                    prompt: q.task.prompt,
                    branch: q.task.branch,
                    hold: q.task.hold,
                    effective_profile: q.effective_profile,
                    effective_model: q.effective_model,
                    last_error: q.task.last_error,
                    blocked_reason: None,
                    labels: q.task.labels,
                }),
            })
            .collect();

        let queued = state
            .queued
            .into_iter()
            .map(|q| QueuedTaskSummary {
                task_id: q.task.task_id,
                title: q.task.title,
                prompt: q.task.prompt,
                branch: q.task.branch,
                hold: q.task.hold,
                effective_profile: q.effective_profile,
                effective_model: q.effective_model,
                last_error: q.task.last_error,
                blocked_reason: q.blocked_reason,
                labels: q.task.labels,
            })
            .collect();

        let recent = state
            .recent
            .into_iter()
            .map(|r| RecentRunSummary {
                run_id: r.receipt.run_id,
                task_id: r.receipt.task_id,
                title: r.receipt.title,
                prompt_preview: r.prompt_preview,
                cep: r.receipt.cep,
                branch: r.receipt.branch,
                profile: r.receipt.profile,
                model: r.receipt.model,
                status: r.receipt.status,
                seen: r.receipt.seen,
                start_sha: r.receipt.start_sha,
                end_sha: r.receipt.end_sha,
                duration_label: normalize_duration_label(Some(r.duration_label)),
                turn_count: r.turn_count,
                labels: r.receipt.labels,
                pending_task: r.pending_task.map(|q| QueuedTaskSummary {
                    task_id: q.task.task_id,
                    title: q.task.title,
                    prompt: q.task.prompt,
                    branch: q.task.branch,
                    hold: q.task.hold,
                    effective_profile: q.effective_profile,
                    effective_model: q.effective_model,
                    last_error: q.task.last_error,
                    blocked_reason: q.blocked_reason,
                    labels: q.task.labels,
                }),
            })
            .collect();

        Self {
            main_repo_root: state.main_repo_root,
            version: Some(state.version),
            api_version: Some(state.api_version),
            config: StateConfigPayload {
                use_main_worktree: state.config.use_main_worktree,
            },
            worktrees: state.worktrees,
            active,
            queued,
            recent,
        }
    }
}

fn canonicalize_or_keep(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

/// Filter target parcelles by static host key and repository key before collection.
pub fn filter_target_parcelles(
    targets: Vec<TargetParcelle>,
    host: Option<&str>,
    repo: Option<&str>,
) -> Vec<TargetParcelle> {
    let host_filter = host.map(str::trim).filter(|h| !h.is_empty());
    let repo_filter = repo
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(|r| normalize_repo_url(r).unwrap_or_else(|| RepoKey::new(r)));

    if host_filter.is_none() && repo_filter.is_none() {
        return targets;
    }

    targets
        .into_iter()
        .filter(|target| {
            if let Some(h) = host_filter {
                if target.config.host_key().as_str() != h {
                    return false;
                }
            }
            if let Some(ref r) = repo_filter {
                if &target.config.repo_key() != r {
                    return false;
                }
            }
            true
        })
        .collect()
}

/// Collect inventory across all target parcelles in parallel while preserving target order.
pub fn collect_parcelles_inventory(
    targets: &[TargetParcelle],
    process_cwd: &Path,
    debug: bool,
) -> Vec<ParcelleInventory> {
    collect_parcelles_inventory_with_ssh(targets, process_cwd, debug, None, None)
}

/// Collect inventory across target parcelles with optional SSH binary and control directory overrides.
pub fn collect_parcelles_inventory_with_ssh(
    targets: &[TargetParcelle],
    process_cwd: &Path,
    debug: bool,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> Vec<ParcelleInventory> {
    let current_worktree_root = GitRunner::new(process_cwd, false)
        .ensure_git_repository()
        .ok()
        .map(|p| canonicalize_or_keep(&p));

    thread::scope(|s| {
        let handles: Vec<_> = targets
            .iter()
            .map(|target| {
                let current_wt = current_worktree_root.as_deref();
                s.spawn(move || {
                    collect_single_parcelle(target, current_wt, debug, ssh_program, control_dir)
                })
            })
            .collect();

        handles
            .into_iter()
            .zip(targets.iter())
            .map(|(handle, target)| match handle.join() {
                Ok(inv) => inv,
                Err(_) => error_inventory(
                    target,
                    false,
                    format!(
                        "Internal error while collecting parcelle '{}'.",
                        target.name
                    ),
                ),
            })
            .collect()
    })
}

fn error_inventory(
    target: &TargetParcelle,
    auth_required: bool,
    error_msg: String,
) -> ParcelleInventory {
    let host_key = target.config.host_key().0;
    let repo_key = target.config.repo_key();
    let repo_key_is_dirname_fallback = repo_key.is_dirname_fallback();
    ParcelleInventory {
        name: target.name.clone(),
        host: target.config.host.clone(),
        path: target.config.path.clone(),
        host_key,
        repo_key: repo_key.0,
        repo_key_is_dirname_fallback,
        planted: target.planted,
        is_current: target.is_current,
        version: None,
        api_version: None,
        version_drift: None,
        auth_required,
        error: Some(error_msg),
        active_count: 0,
        queued_count: 0,
        worktrees: Vec::new(),
        active: Vec::new(),
        queued: Vec::new(),
        recent: Vec::new(),
    }
}

fn project_state_to_inventory(
    target: &TargetParcelle,
    state: StateInventoryPayload,
    version_drift: Option<String>,
    is_local: bool,
) -> ParcelleInventory {
    let mut active = state.active;
    for run in &mut active {
        run.duration_label = normalize_duration_label(run.duration_label.take());
        if let Some(ref mut pending) = run.pending_task {
            pending.blocked_reason = None;
        }
    }
    let queued = state.queued;
    let mut recent = state.recent;
    for run in &mut recent {
        run.duration_label = normalize_duration_label(run.duration_label.take());
    }
    let is_main_pooled = state.config.use_main_worktree;
    let worktrees: Vec<CepView> = state
        .worktrees
        .into_iter()
        .map(|wt| {
            let active_run = active.iter().find(|r| r.cep == wt.short_name).cloned();
            let marker = wt
                .marker
                .or_else(|| active_run.as_ref().and_then(|r| r.marker.clone()));
            let attached = wt.attached || active_run.as_ref().is_some_and(|r| r.attached);
            CepView {
                target: format!("{}:{}", target.name, wt.short_name),
                short_name: wt.short_name,
                path: wt.path,
                head_sha: wt.head_sha,
                branch: wt.branch,
                sync_status: wt.sync_status,
                is_detached: wt.is_detached,
                is_main: wt.is_main,
                is_main_pooled: wt.is_main && is_main_pooled,
                is_current: is_local && wt.is_current,
                locked: wt.locked,
                marker,
                dirty: wt.dirty,
                attached,
                active_run,
            }
        })
        .collect();

    let resolved_path = if is_local && !state.main_repo_root.trim().is_empty() {
        state.main_repo_root
    } else {
        target.config.path.trim().to_string()
    };
    let host_key = target.config.host_key().0;
    let repo_key = target.config.repo_key();
    let repo_key_is_dirname_fallback = repo_key.is_dirname_fallback();

    ParcelleInventory {
        name: target.name.clone(),
        host: target.config.host.clone(),
        path: resolved_path,
        host_key,
        repo_key: repo_key.0,
        repo_key_is_dirname_fallback,
        planted: target.planted,
        is_current: is_local && target.is_current,
        version: state.version.or_else(|| Some(crate::VERSION.to_string())),
        api_version: state.api_version.or(Some(API_VERSION)),
        version_drift,
        auth_required: false,
        error: None,
        active_count: active.len(),
        queued_count: queued.len(),
        worktrees,
        active,
        queued,
        recent,
    }
}

fn collect_single_parcelle(
    target: &TargetParcelle,
    current_worktree_root: Option<&Path>,
    debug: bool,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> ParcelleInventory {
    if target.config.is_remote() {
        collect_remote_parcelle(target, debug, ssh_program, control_dir)
    } else {
        match collect_local_parcelle(target, current_worktree_root, debug) {
            Ok(inv) => inv,
            Err(err) => error_inventory(target, false, err.to_string()),
        }
    }
}

fn collect_local_parcelle(
    target: &TargetParcelle,
    current_worktree_root: Option<&Path>,
    debug: bool,
) -> Result<ParcelleInventory> {
    let raw_path = target.config.path.trim();
    let expand_ctx = PathExpandContext::from_env().ok();
    let local_path = expand_ctx
        .as_ref()
        .map(|ctx| ctx.expand_path(raw_path))
        .unwrap_or_else(|| PathBuf::from(raw_path));
    let ctx = SaisonnierContext::load_with_context(
        &local_path,
        target.planted.then_some(target.name.as_str()),
        expand_ctx.as_ref(),
        debug,
    )?;

    let app_state =
        collect_app_state_with_current_root(&ctx, OsStr::new("tmux"), current_worktree_root)?;
    Ok(project_state_to_inventory(
        target,
        StateInventoryPayload::from(app_state),
        None,
        true,
    ))
}

fn collect_remote_parcelle(
    target: &TargetParcelle,
    debug: bool,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> ParcelleInventory {
    let rpc = match dispatch_parcelle_rpc_with_ssh(
        &target.config,
        &target.name,
        "GET",
        "/api/state",
        &[],
        debug,
        ssh_program,
        control_dir,
    ) {
        Ok(resp) => resp,
        Err(ParcelleRpcError::AuthRequired(msg)) => {
            return error_inventory(target, true, msg);
        }
        Err(ParcelleRpcError::IncompatibleApi {
            remote_version,
            remote_api,
            message,
        }) => {
            let mut inv = error_inventory(target, false, message);
            inv.version = remote_version;
            inv.api_version = remote_api;
            return inv;
        }
        Err(ParcelleRpcError::Other(err)) => {
            return error_inventory(target, false, err.to_string());
        }
    };

    let mut parsed: StateInventoryPayload = match serde_json::from_value(rpc.payload) {
        Ok(p) => p,
        Err(e) => {
            return error_inventory(
                target,
                false,
                format!(
                    "Failed to decode state payload from remote parcelle '{}': {}",
                    target.name, e
                ),
            );
        }
    };
    if parsed.version.is_none() {
        parsed.version = rpc.version;
    }
    if parsed.api_version.is_none() {
        parsed.api_version = rpc.api_version;
    }

    project_state_to_inventory(target, parsed, rpc.version_drift, false)
}

fn format_cep_row(cep: &CepView) -> FormattedWorktreeRow {
    let effective_marker = cep
        .marker
        .as_deref()
        .or_else(|| cep.active_run.as_ref().and_then(|r| r.marker.as_deref()))
        .or_else(|| cep.active_run.as_ref().map(|_| AGENT_WORKING_SYMBOL));

    let profile_label = cep
        .active_run
        .as_ref()
        .map(|run| match run.model.as_deref() {
            Some(model) if !model.is_empty() => format!("{}:{}", run.profile, model),
            _ => run.profile.clone(),
        });

    format_worktree_row(&WorktreeRowInput {
        is_current: cep.is_current,
        name: &cep.target,
        head_sha: &cep.head_sha,
        branch: cep.branch.as_deref(),
        sync_status: sync_status_from_label(cep.sync_status.as_deref()),
        is_detached: cep.is_detached,
        is_main: cep.is_main,
        is_main_pooled: cep.is_main_pooled,
        locked: cep.locked.as_deref(),
        marker: effective_marker,
        attached: cep.attached || cep.active_run.as_ref().is_some_and(|r| r.attached),
        has_active_run: cep.active_run.is_some(),
        run_profile_label: profile_label.as_deref(),
        run_in_tmux: cep
            .active_run
            .as_ref()
            .is_some_and(|r| !r.tmux_session.is_empty()),
        run_duration_label: cep
            .active_run
            .as_ref()
            .and_then(|r| r.duration_label.as_deref()),
        path: &cep.path,
    })
}

fn format_parcelle_header_with_options(
    parcelle: &ParcelleInventory,
    show_version_drift: bool,
    show_fallback_hint: bool,
) -> String {
    let prefix = if parcelle.is_current {
        color_str("@", "green")
    } else {
        color_str("•", "cyan")
    };
    let name = color_str(&parcelle.name, "bold");
    let location = match &parcelle.host {
        Some(host) => color_str(&format!("{}:{}", host, parcelle.path), "grey"),
        None => color_str(&parcelle.path, "grey"),
    };

    let mut header = format!("{} {}  {}", prefix, name, location);

    if show_fallback_hint && parcelle.repo_key_is_dirname_fallback {
        header.push_str(&format!(
            "  {}",
            color_str(
                &format!("{} (derived from directory name)", parcelle.repo_key),
                "grey"
            )
        ));
    }

    if parcelle.is_current && !parcelle.planted {
        header.push_str(&format!(
            "  {}",
            color_str("(current, unplanted)", "yellow")
        ));
    } else if parcelle.is_current {
        header.push_str(&format!("  {}", color_str("(current)", "green")));
    }

    if parcelle.active_count > 0 || parcelle.queued_count > 0 {
        header.push_str(&format!(
            "  {}",
            color_str(
                &format!(
                    "[{} active, {} queued]",
                    parcelle.active_count, parcelle.queued_count
                ),
                "cyan"
            )
        ));
    }

    if show_version_drift {
        if let Some(badge) = &parcelle.version_drift {
            header.push_str(&format!(
                "  {}",
                color_str(&format!("({})", badge), "orange")
            ));
        }
    }

    header
}

fn format_host_group_header(host_key: &str, group_parcelles: &[&ParcelleInventory]) -> String {
    let mut header = color_str(host_key, "bold");

    let mut literal_hosts: Vec<&str> = Vec::new();
    for parcelle in group_parcelles {
        if let Some(host) = parcelle
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
        {
            if !literal_hosts.contains(&host) {
                literal_hosts.push(host);
            }
        }
    }
    if !literal_hosts.is_empty() {
        header.push_str(&format!(
            "  {}",
            color_str(&format!("[{}]", literal_hosts.join(", ")), "grey")
        ));
    }

    let host_version = group_parcelles.iter().find_map(|p| {
        p.version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
    });
    let host_drift = group_parcelles.iter().find_map(|p| {
        p.version_drift
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
    });

    match (host_version, host_drift) {
        (Some(ver), Some(drift)) => {
            let clean_ver = ver.trim_start_matches('v');
            if !drift.contains(clean_ver) {
                header.push_str(&format!(
                    "  {}",
                    color_str(&format!("v{clean_ver}"), "grey")
                ));
            }
            header.push_str(&format!("  {}", color_str(&format!("({drift})"), "orange")));
        }
        (None, Some(drift)) => {
            header.push_str(&format!("  {}", color_str(&format!("({drift})"), "orange")));
        }
        (Some(ver), None) => {
            let clean_ver = ver.trim_start_matches('v');
            header.push_str(&format!(
                "  {}",
                color_str(&format!("v{clean_ver}"), "grey")
            ));
        }
        (None, None) => {}
    }

    header
}

fn format_repo_group_header(repo_key: &str, is_dirname_fallback: bool) -> String {
    let mut header = color_str(repo_key, "bold");
    if is_dirname_fallback {
        header.push_str(&format!(
            "  {}",
            color_str("(derived from directory name)", "grey")
        ));
    }
    header
}

fn render_parcelle_block(
    out: &mut String,
    parcelle: &ParcelleInventory,
    rows: &[FormattedWorktreeRow],
    widths: &WorktreeColumnWidths,
    show_version_drift: bool,
    show_fallback_hint: bool,
) {
    out.push_str(&format_parcelle_header_with_options(
        parcelle,
        show_version_drift,
        show_fallback_hint,
    ));
    out.push('\n');

    if let Some(err) = &parcelle.error {
        let colored_err = if parcelle.auth_required {
            color_str(err, "orange")
        } else {
            color_str(err, "red")
        };
        out.push_str(&format!("  {}\n", colored_err));
        return;
    }

    for row in rows {
        out.push_str(&format!(
            "{}\n",
            format_worktree_row_line(row, widths, "  ")
        ));
    }
}

/// Render the collected parcelle inventory as human-readable terminal text.
pub fn render_inventory_human(parcelles: &[ParcelleInventory]) -> String {
    render_inventory_human_grouped(parcelles, None)
}

/// Render the collected parcelle inventory with optional host or repository grouping.
pub fn render_inventory_human_grouped(
    parcelles: &[ParcelleInventory],
    by: Option<ListGroupBy>,
) -> String {
    if parcelles.is_empty() {
        return "No parcelles registered. Run 'vignoble plant .' inside a Git repository to register one.\n".to_string();
    }

    let all_rows: Vec<Vec<FormattedWorktreeRow>> = parcelles
        .iter()
        .map(|p| p.worktrees.iter().map(format_cep_row).collect())
        .collect();

    let widths = WorktreeColumnWidths::from_rows(all_rows.iter().flatten());

    let mut out = String::new();
    match by {
        None => {
            let mut seen_drift_hosts: HashSet<&str> = HashSet::new();
            for (idx, (parcelle, rows)) in parcelles.iter().zip(all_rows.iter()).enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                let show_drift = parcelle.version_drift.is_some()
                    && seen_drift_hosts.insert(parcelle.host_key.as_str());
                render_parcelle_block(&mut out, parcelle, rows, &widths, show_drift, true);
            }
        }
        Some(ListGroupBy::Host) => {
            let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
            for (idx, parcelle) in parcelles.iter().enumerate() {
                let key = parcelle.host_key.as_str();
                if let Some((_, indices)) = groups.iter_mut().find(|(k, _)| *k == key) {
                    indices.push(idx);
                } else {
                    groups.push((key, vec![idx]));
                }
            }

            for (group_idx, (host_key, indices)) in groups.into_iter().enumerate() {
                if group_idx > 0 {
                    out.push('\n');
                }
                let group_parcelles: Vec<&ParcelleInventory> =
                    indices.iter().map(|&i| &parcelles[i]).collect();
                out.push_str(&format_host_group_header(host_key, &group_parcelles));
                out.push('\n');
                for idx in indices {
                    render_parcelle_block(
                        &mut out,
                        &parcelles[idx],
                        &all_rows[idx],
                        &widths,
                        false,
                        true,
                    );
                }
            }
        }
        Some(ListGroupBy::Repo) => {
            let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
            for (idx, parcelle) in parcelles.iter().enumerate() {
                let key = parcelle.repo_key.as_str();
                if let Some((_, indices)) = groups.iter_mut().find(|(k, _)| *k == key) {
                    indices.push(idx);
                } else {
                    groups.push((key, vec![idx]));
                }
            }

            let mut seen_drift_hosts: HashSet<&str> = HashSet::new();
            for (group_idx, (repo_key, indices)) in groups.into_iter().enumerate() {
                if group_idx > 0 {
                    out.push('\n');
                }
                let is_fallback = indices
                    .iter()
                    .any(|&i| parcelles[i].repo_key_is_dirname_fallback);
                out.push_str(&format_repo_group_header(repo_key, is_fallback));
                out.push('\n');
                for idx in indices {
                    let parcelle = &parcelles[idx];
                    let show_drift = parcelle.version_drift.is_some()
                        && seen_drift_hosts.insert(parcelle.host_key.as_str());
                    render_parcelle_block(
                        &mut out,
                        parcelle,
                        &all_rows[idx],
                        &widths,
                        show_drift,
                        false,
                    );
                }
            }
        }
    }

    out
}

pub fn execute(args: &ListArgs, debug: bool) -> Result<()> {
    let cwd = env::current_dir()?;
    let expand_ctx = PathExpandContext::from_env()?;
    let registered = load_registered_parcelles(&expand_ctx)?;
    let targets = discover_target_parcelles(
        &cwd,
        &expand_ctx,
        &registered,
        args.parcelle.as_deref(),
        debug,
    )?;
    let targets = filter_target_parcelles(targets, args.host.as_deref(), args.repo.as_deref());
    let parcelles = collect_parcelles_inventory(&targets, &cwd, debug);

    if args.json {
        let envelope = ParcelleListResponse {
            version: crate::VERSION.to_string(),
            api_version: API_VERSION,
            parcelles,
        };
        println!("{}", serde_json::to_string_pretty(&envelope)?);
        return Ok(());
    }

    print!("{}", render_inventory_human_grouped(&parcelles, args.by));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_state::tests::init_repo as init_git_repo;
    use cli_core::parcelle::ParcelleConfig;
    use std::collections::BTreeMap;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_discover_target_parcelles_includes_unplanted_current_repo_first() {
        let tmp = tempdir().unwrap();
        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let unplanted_repo = tmp.path().join("unplanted-repo");
        let planted_repo = tmp.path().join("planted-repo");
        init_git_repo(&unplanted_repo);
        init_git_repo(&planted_repo);

        let mut registered = BTreeMap::new();
        registered.insert(
            "planted-repo".to_string(),
            ParcelleConfig::local(planted_repo.to_string_lossy().into_owned()),
        );
        registered.insert(
            "devbox/api".to_string(),
            ParcelleConfig::remote("user@devbox", "/srv/api"),
        );

        let targets =
            discover_target_parcelles(&unplanted_repo, &expand_ctx, &registered, None, false)
                .unwrap();
        assert_eq!(targets.len(), 3);
        assert_eq!(targets[0].name, "unplanted-repo");
        assert!(!targets[0].planted);
        assert!(targets[0].is_current);

        assert_eq!(targets[1].name, "devbox/api");
        assert!(targets[1].planted);
        assert!(!targets[1].is_current);

        assert_eq!(targets[2].name, "planted-repo");
        assert!(targets[2].planted);
        assert!(!targets[2].is_current);
    }

    #[test]
    fn test_discover_target_parcelles_deduplicates_planted_current_repo_and_filters_by_short_name()
    {
        let tmp = tempdir().unwrap();
        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let planted_repo = tmp.path().join("web-ui");
        init_git_repo(&planted_repo);

        let mut registered = BTreeMap::new();
        registered.insert(
            "devbox/api".to_string(),
            ParcelleConfig::remote("user@devbox", "/srv/api"),
        );
        registered.insert(
            "web-ui".to_string(),
            ParcelleConfig::local(planted_repo.to_string_lossy().into_owned()),
        );

        let targets =
            discover_target_parcelles(&planted_repo, &expand_ctx, &registered, None, false)
                .unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].name, "web-ui");
        assert!(targets[0].planted);
        assert!(targets[0].is_current);
        assert_eq!(targets[1].name, "devbox/api");
        assert!(!targets[1].is_current);

        let filtered =
            discover_target_parcelles(&planted_repo, &expand_ctx, &registered, Some("api"), false)
                .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "devbox/api");

        let dot_planted =
            discover_target_parcelles(&planted_repo, &expand_ctx, &registered, Some("."), false)
                .unwrap();
        assert_eq!(dot_planted.len(), 1);
        assert_eq!(dot_planted[0].name, "web-ui");
        assert!(dot_planted[0].planted);
        assert!(dot_planted[0].is_current);
    }

    #[test]
    fn test_discover_target_parcelles_exact_implicit_name_precedes_remote_suffix_and_dot_outside_repo_errors(
    ) {
        let tmp = tempdir().unwrap();
        let expand_ctx = PathExpandContext::for_home(tmp.path());
        let unplanted_web_ui = tmp.path().join("web-ui");
        let non_git_dir = tmp.path().join("not-a-repo");
        init_git_repo(&unplanted_web_ui);
        fs::create_dir_all(&non_git_dir).unwrap();

        let mut registered = BTreeMap::new();
        registered.insert(
            "devbox/web-ui".to_string(),
            ParcelleConfig::remote("user@devbox", "/srv/web-ui"),
        );

        let exact_implicit = discover_target_parcelles(
            &unplanted_web_ui,
            &expand_ctx,
            &registered,
            Some("web-ui"),
            false,
        )
        .unwrap();
        assert_eq!(exact_implicit.len(), 1);
        assert_eq!(exact_implicit[0].name, "web-ui");
        assert!(!exact_implicit[0].planted);
        assert!(exact_implicit[0].is_current);

        let dot_unplanted = discover_target_parcelles(
            &unplanted_web_ui,
            &expand_ctx,
            &registered,
            Some("."),
            false,
        )
        .unwrap();
        assert_eq!(dot_unplanted.len(), 1);
        assert_eq!(dot_unplanted[0].name, "web-ui");
        assert!(!dot_unplanted[0].planted);
        assert!(dot_unplanted[0].is_current);

        let dot_outside_err =
            discover_target_parcelles(&non_git_dir, &expand_ctx, &registered, Some("."), false)
                .unwrap_err();
        assert!(dot_outside_err
            .to_string()
            .contains("is not inside a Git repository"));

        assert_eq!(
            render_inventory_human(&[]),
            "No parcelles registered. Run 'vignoble plant .' inside a Git repository to register one.\n"
        );
    }

    fn build_four_parcelle_targets(local_web_ui_path: &Path) -> Vec<TargetParcelle> {
        vec![
            TargetParcelle {
                name: "devbox/web-ui".to_string(),
                config: ParcelleConfig {
                    host: Some("user@devbox.corp".to_string()),
                    path: "/srv/web-ui".to_string(),
                    repo: Some("github.com/DataDog/web-ui".to_string()),
                    host_alias: None,
                },
                planted: true,
                is_current: false,
            },
            TargetParcelle {
                name: "devbox/api".to_string(),
                config: ParcelleConfig {
                    host: Some("devbox".to_string()),
                    path: "/srv/api".to_string(),
                    repo: Some("github.com/DataDog/api".to_string()),
                    host_alias: None,
                },
                planted: true,
                is_current: false,
            },
            TargetParcelle {
                name: "box/svc".to_string(),
                config: ParcelleConfig {
                    host: Some("user@prod-box.internal".to_string()),
                    path: "/srv/svc".to_string(),
                    repo: Some("github.com/DataDog/svc".to_string()),
                    host_alias: Some("box".to_string()),
                },
                planted: true,
                is_current: false,
            },
            TargetParcelle {
                name: "web-ui".to_string(),
                config: ParcelleConfig::local(local_web_ui_path.to_string_lossy().into_owned()),
                planted: true,
                is_current: true,
            },
        ]
    }

    fn build_four_parcelle_inventory() -> Vec<ParcelleInventory> {
        let targets = build_four_parcelle_targets(Path::new("/Users/dev/web-ui"));
        let make_state = |short_name: &str, path: &str, version: &str| StateInventoryPayload {
            main_repo_root: path.to_string(),
            version: Some(version.to_string()),
            api_version: Some(API_VERSION),
            config: StateConfigPayload::default(),
            worktrees: vec![WorktreeView {
                short_name: short_name.to_string(),
                path: path.to_string(),
                head_sha: "1111111".to_string(),
                branch: Some("main".to_string()),
                sync_status: Some("up_to_date".to_string()),
                is_detached: false,
                is_main: true,
                is_current: false,
                locked: None,
                marker: None,
                dirty: false,
                attached: false,
            }],
            active: Vec::new(),
            queued: Vec::new(),
            recent: Vec::new(),
        };

        let drift = Some("v0.3.0 → v0.6.2 available".to_string());
        vec![
            project_state_to_inventory(
                &targets[0],
                make_state("web-ui", "/srv/web-ui", "0.3.0"),
                drift.clone(),
                false,
            ),
            project_state_to_inventory(
                &targets[1],
                make_state("api", "/srv/api", "0.3.0"),
                drift,
                false,
            ),
            project_state_to_inventory(
                &targets[2],
                make_state("svc", "/srv/svc", "0.6.2"),
                None,
                false,
            ),
            project_state_to_inventory(
                &targets[3],
                make_state("web-ui", "/Users/dev/web-ui", "0.6.2"),
                None,
                true,
            ),
        ]
    }

    #[test]
    fn test_parcelle_inventory_json_keys_and_fallback_flags() {
        let parcelles = build_four_parcelle_inventory();
        let envelope = ParcelleListResponse {
            version: crate::VERSION.to_string(),
            api_version: API_VERSION,
            parcelles,
        };
        let json_val = serde_json::to_value(&envelope).unwrap();
        let items = json_val["parcelles"].as_array().unwrap();
        assert_eq!(items.len(), 4);

        let expected = [
            (
                "devbox/web-ui",
                "devbox",
                "github.com/DataDog/web-ui",
                false,
            ),
            ("devbox/api", "devbox", "github.com/DataDog/api", false),
            ("box/svc", "box", "github.com/DataDog/svc", false),
            ("web-ui", "local", "web-ui", true),
        ];
        for (item, (name, host_key, repo_key, is_fallback)) in items.iter().zip(expected.iter()) {
            assert_eq!(item["name"], *name);
            assert_eq!(item["host_key"], *host_key);
            assert_eq!(item["repo_key"], *repo_key);
            assert_eq!(item["repo_key_is_dirname_fallback"], *is_fallback);
        }

        let targets = build_four_parcelle_targets(Path::new("/Users/dev/web-ui"));
        let err_inv = error_inventory(&targets[2], true, "auth required".to_string());
        assert_eq!(err_inv.host_key, "box");
        assert_eq!(err_inv.repo_key, "github.com/DataDog/svc");
        assert!(!err_inv.repo_key_is_dirname_fallback);
        assert!(err_inv.auth_required);

        // Verify human output across the default, `--by host`, and `--by repo` layouts.
        // Version drift appears once per host key.
        // Fallback repository keys show `(derived from directory name)`.
        // The `--by host` header lists all merged SSH host strings.
        let default_out = render_inventory_human(&envelope.parcelles);
        assert_eq!(
            default_out.matches("v0.3.0 → v0.6.2 available").count(),
            1,
            "default layout must deduplicate version drift per host_key:\n{default_out}"
        );
        assert!(default_out.contains("web-ui (derived from directory name)"));
        assert_eq!(
            default_out.matches("derived from directory name").count(),
            1
        );

        let by_host_out =
            render_inventory_human_grouped(&envelope.parcelles, Some(ListGroupBy::Host));
        assert_eq!(
            by_host_out.matches("v0.3.0 → v0.6.2 available").count(),
            1,
            "--by host layout must print version/drift once on the host header:\n{by_host_out}"
        );
        assert_eq!(by_host_out.matches("0.3.0").count(), 1);
        assert!(
            by_host_out.contains("[user@devbox.corp, devbox]"),
            "--by host header for devbox must list both merged SSH host strings:\n{by_host_out}"
        );
        assert!(by_host_out.contains("[user@prod-box.internal]"));
        assert!(by_host_out.contains("web-ui (derived from directory name)"));
        assert_eq!(
            by_host_out.matches("derived from directory name").count(),
            1
        );
        let host_first_line = by_host_out.lines().next().unwrap();
        assert!(host_first_line.contains("devbox"));
        assert!(host_first_line.contains("user@devbox.corp"));
        assert!(host_first_line.contains("v0.3.0 → v0.6.2 available"));

        let by_repo_out =
            render_inventory_human_grouped(&envelope.parcelles, Some(ListGroupBy::Repo));
        assert_eq!(
            by_repo_out.matches("v0.3.0 → v0.6.2 available").count(),
            1,
            "--by repo layout must deduplicate version drift per host_key:\n{by_repo_out}"
        );
        assert!(by_repo_out.contains("github.com/DataDog/web-ui"));
        assert!(by_repo_out.contains("github.com/DataDog/api"));
        assert!(by_repo_out.contains("github.com/DataDog/svc"));
        assert!(
            by_repo_out
                .lines()
                .any(|l| l.contains("web-ui") && l.contains("(derived from directory name)")),
            "--by repo header for local fallback key must include hint:\n{by_repo_out}"
        );
        assert_eq!(
            by_repo_out.matches("derived from directory name").count(),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_static_host_and_repo_filters_skip_ssh_for_filtered_out_parcelles() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let local_web_ui = tmp.path().join("web-ui");
        init_git_repo(&local_web_ui);

        let ssh_log = tmp.path().join("ssh.log");
        let control_dir = tmp.path().join("ssh-ctrl");
        fs::create_dir_all(&control_dir).unwrap();
        let fake_ssh = tmp.path().join("fake-ssh.sh");
        fs::write(
            &fake_ssh,
            format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> \"{}\"\n\
                 printf '{{\"repo_name\":\"remote\",\"main_repo_root\":\"/srv/remote\",\"version\":\"0.3.0\",\"api_version\":1,\"worktrees\":[]}}\\n'\n",
                ssh_log.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_ssh, perms).unwrap();

        let all_targets = build_four_parcelle_targets(&local_web_ui);

        // 1. `--host devbox` probes only `devbox/web-ui` and `devbox/api`.
        let devbox_targets = filter_target_parcelles(all_targets.clone(), Some("devbox"), None);
        assert_eq!(devbox_targets.len(), 2);
        let devbox_inv = collect_parcelles_inventory_with_ssh(
            &devbox_targets,
            &local_web_ui,
            false,
            Some(&fake_ssh),
            Some(&control_dir),
        );
        assert_eq!(devbox_inv.len(), 2);
        assert_eq!(devbox_inv[0].name, "devbox/web-ui");
        assert_eq!(devbox_inv[1].name, "devbox/api");
        let logged = fs::read_to_string(&ssh_log).unwrap();
        assert!(logged.contains("user@devbox.corp"));
        assert!(logged.contains("devbox"));
        assert!(!logged.contains("prod-box"));
        assert_eq!(logged.lines().count(), 2);

        // 2. `--repo` probes only `devbox/web-ui` for both canonical keys and remote URLs.
        fs::write(&ssh_log, "").unwrap();
        for repo_query in [
            "github.com/DataDog/web-ui",
            "https://github.com/DataDog/web-ui.git",
        ] {
            let repo_targets = filter_target_parcelles(all_targets.clone(), None, Some(repo_query));
            assert_eq!(repo_targets.len(), 1);
            assert_eq!(repo_targets[0].name, "devbox/web-ui");
        }
        let repo_targets =
            filter_target_parcelles(all_targets.clone(), None, Some("github.com/DataDog/web-ui"));
        let repo_inv = collect_parcelles_inventory_with_ssh(
            &repo_targets,
            &local_web_ui,
            false,
            Some(&fake_ssh),
            Some(&control_dir),
        );
        assert_eq!(repo_inv.len(), 1);
        assert_eq!(repo_inv[0].name, "devbox/web-ui");
        let repo_logged = fs::read_to_string(&ssh_log).unwrap();
        assert!(repo_logged.contains("user@devbox.corp"));
        assert!(!repo_logged.contains("prod-box"));
        assert_eq!(repo_logged.lines().count(), 1);

        // 3. `--host local --repo web-ui` matches only the local parcelle without SSH calls.
        fs::write(&ssh_log, "").unwrap();
        let local_targets = filter_target_parcelles(all_targets, Some("local"), Some("web-ui"));
        assert_eq!(local_targets.len(), 1);
        assert_eq!(local_targets[0].name, "web-ui");
        let local_inv = collect_parcelles_inventory_with_ssh(
            &local_targets,
            &local_web_ui,
            false,
            Some(&fake_ssh),
            Some(&control_dir),
        );
        assert_eq!(local_inv.len(), 1);
        assert_eq!(local_inv[0].host_key, "local");
        assert_eq!(local_inv[0].repo_key, "web-ui");
        assert!(local_inv[0].repo_key_is_dirname_fallback);
        assert!(fs::read_to_string(&ssh_log).unwrap().is_empty());
    }
}
