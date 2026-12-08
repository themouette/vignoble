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
    ui::{
        color_str, middle_ellipsis_preview, sanitize_single_line_preview, AgentMarker,
        AGENT_BLOCKED_SYMBOL, AGENT_WAITING_SYMBOL, AGENT_WARNING_SYMBOL, AGENT_WORKING_SYMBOL,
        RUN_UNREAD_SYMBOL,
    },
    version::API_VERSION,
};
use git_core::GitRunner;
pub use saisonnier::commands::list::StatusFilter;
use saisonnier::{
    commands::{
        list::{
            active_needs_attention, format_short_task_branch, queued_needs_attention,
            resolve_active_marker, resolve_task_preview_source, stopped_needs_attention,
            SHORT_PREVIEW_MAX_WIDTH,
        },
        ExecutionContext as SaisonnierContext,
    },
    store::{
        first_line_preview, format_duration, format_labels_display, matches_label_filters,
        parse_label_filters, short_sha, LabelFilter, Labels, RunStatus,
    },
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
    let clean_marker = cep
        .marker
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cep.active_run
                .as_ref()
                .and_then(|r| r.marker.as_deref())
                .map(sanitize_single_line_preview)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            cep.active_run
                .as_ref()
                .map(|_| AGENT_WORKING_SYMBOL.to_string())
        });

    let profile_label = cep.active_run.as_ref().map(|run| {
        let clean_profile = sanitize_single_line_preview(&run.profile);
        let clean_model = run
            .model
            .as_deref()
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty());
        match clean_model.as_deref() {
            Some(model) => format!("{}:{}", clean_profile, model),
            None => clean_profile,
        }
    });

    let clean_duration = cep
        .active_run
        .as_ref()
        .and_then(|r| r.duration_label.as_deref())
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty() && s != "-");

    let clean_target = sanitize_single_line_preview(&cep.target);
    let clean_head_sha = sanitize_single_line_preview(&cep.head_sha);
    let clean_branch = cep
        .branch
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let clean_locked = cep
        .locked
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let clean_path = sanitize_single_line_preview(&cep.path);

    format_worktree_row(&WorktreeRowInput {
        is_current: cep.is_current,
        name: &clean_target,
        head_sha: &clean_head_sha,
        branch: clean_branch.as_deref(),
        sync_status: sync_status_from_label(cep.sync_status.as_deref()),
        is_detached: cep.is_detached,
        is_main: cep.is_main,
        is_main_pooled: cep.is_main_pooled,
        locked: clean_locked.as_deref(),
        marker: clean_marker.as_deref(),
        attached: cep.attached || cep.active_run.as_ref().is_some_and(|r| r.attached),
        has_active_run: cep.active_run.is_some(),
        run_profile_label: profile_label.as_deref(),
        run_in_tmux: cep
            .active_run
            .as_ref()
            .is_some_and(|r| !r.tmux_session.is_empty()),
        run_duration_label: clean_duration.as_deref(),
        path: &clean_path,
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
    let clean_name = sanitize_single_line_preview(&parcelle.name);
    let clean_path = sanitize_single_line_preview(&parcelle.path);
    let name = color_str(&clean_name, "bold");
    let location = match &parcelle.host {
        Some(host) => {
            let clean_host = sanitize_single_line_preview(host);
            color_str(&format!("{}:{}", clean_host, clean_path), "grey")
        }
        None => color_str(&clean_path, "grey"),
    };

    let mut header = format!("{} {}  {}", prefix, name, location);

    if show_fallback_hint && parcelle.repo_key_is_dirname_fallback {
        let clean_repo_key = sanitize_single_line_preview(&parcelle.repo_key);
        header.push_str(&format!(
            "  {}",
            color_str(
                &format!("{} (derived from directory name)", clean_repo_key),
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
            let clean_badge = sanitize_single_line_preview(badge);
            if !clean_badge.is_empty() {
                header.push_str(&format!(
                    "  {}",
                    color_str(&format!("({})", clean_badge), "orange")
                ));
            }
        }
    }

    header
}

fn format_host_group_header(host_key: &str, group_parcelles: &[&ParcelleInventory]) -> String {
    let clean_host_key = sanitize_single_line_preview(host_key);
    let mut header = color_str(&clean_host_key, "bold");

    let mut literal_hosts: Vec<String> = Vec::new();
    for parcelle in group_parcelles {
        if let Some(host) = parcelle
            .host
            .as_deref()
            .map(sanitize_single_line_preview)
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
            .map(sanitize_single_line_preview)
            .filter(|v| !v.is_empty())
    });
    let host_drift = group_parcelles.iter().find_map(|p| {
        p.version_drift
            .as_deref()
            .map(sanitize_single_line_preview)
            .filter(|d| !d.is_empty())
    });

    match (host_version.as_deref(), host_drift.as_deref()) {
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
    let clean_repo_key = sanitize_single_line_preview(repo_key);
    let mut header = color_str(&clean_repo_key, "bold");
    if is_dirname_fallback {
        header.push_str(&format!(
            "  {}",
            color_str("(derived from directory name)", "grey")
        ));
    }
    header
}

fn active_summary_matches_filters(
    item: &ActiveRunSummary,
    args: &ListArgs,
    label_filters: &[LabelFilter],
) -> bool {
    let self_matches = !args.unread
        && (label_filters.is_empty() || matches_label_filters(&item.labels, label_filters))
        && (!args.attention || active_needs_attention(item.marker.as_deref()))
        && (args.status.is_empty()
            || args
                .status
                .iter()
                .any(|f| f.matches_active(item.marker.as_deref())));
    let followup_matches = item
        .pending_task
        .as_ref()
        .is_some_and(|t| queued_summary_matches_filters_inner(t, args, label_filters, false));
    self_matches || followup_matches
}

fn recent_summary_matches_filters(
    item: &RecentRunSummary,
    args: &ListArgs,
    label_filters: &[LabelFilter],
) -> bool {
    let self_matches = (!args.unread || !item.seen)
        && (label_filters.is_empty() || matches_label_filters(&item.labels, label_filters))
        && (!args.attention || stopped_needs_attention(item.status, item.seen))
        && (args.status.is_empty() || args.status.iter().any(|f| f.matches_stopped(item.status)));
    let followup_matches = item
        .pending_task
        .as_ref()
        .is_some_and(|t| queued_summary_matches_filters_inner(t, args, label_filters, true));
    self_matches || followup_matches
}

fn queued_summary_matches_filters(
    task: &QueuedTaskSummary,
    args: &ListArgs,
    label_filters: &[LabelFilter],
) -> bool {
    queued_summary_matches_filters_inner(task, args, label_filters, true)
}

fn queued_summary_matches_filters_inner(
    task: &QueuedTaskSummary,
    args: &ListArgs,
    label_filters: &[LabelFilter],
    allow_blocked: bool,
) -> bool {
    if args.unread {
        return false;
    }
    if !label_filters.is_empty() && !matches_label_filters(&task.labels, label_filters) {
        return false;
    }
    let blocked = if allow_blocked {
        task.blocked_reason.as_deref()
    } else {
        None
    };
    if args.attention && !queued_needs_attention(task.hold, task.last_error.as_deref(), blocked) {
        return false;
    }
    args.status.is_empty()
        || args
            .status
            .iter()
            .any(|f| f.matches_queued_state(task.hold, task.last_error.as_deref()))
}

fn truncate_recent_summaries(recent: &mut Vec<RecentRunSummary>, limit: usize) {
    if recent.len() <= limit {
        return;
    }
    if limit == 0 {
        recent.clear();
        return;
    }
    let pinned_count = recent.iter().filter(|r| r.pending_task.is_some()).count();
    let mut unpinned_budget = limit.saturating_sub(pinned_count);
    recent.retain(|r| {
        if r.pending_task.is_some() {
            true
        } else if unpinned_budget > 0 {
            unpinned_budget -= 1;
            true
        } else {
            false
        }
    });
}

pub fn filter_and_limit_parcelles_with_labels(
    parcelles: &mut [ParcelleInventory],
    args: &ListArgs,
    label_filters: &[LabelFilter],
) {
    let has_filters =
        !args.status.is_empty() || args.attention || args.unread || !label_filters.is_empty();

    for parcelle in parcelles.iter_mut() {
        for run in &mut parcelle.active {
            run.duration_label = normalize_duration_label(run.duration_label.take());
            if let Some(ref mut pending) = run.pending_task {
                pending.blocked_reason = None;
            }
        }
        for run in &mut parcelle.recent {
            run.duration_label = normalize_duration_label(run.duration_label.take());
        }

        if has_filters {
            parcelle
                .active
                .retain(|item| active_summary_matches_filters(item, args, label_filters));
            parcelle
                .recent
                .retain(|item| recent_summary_matches_filters(item, args, label_filters));
            parcelle
                .queued
                .retain(|task| queued_summary_matches_filters(task, args, label_filters));
        }

        if !args.all {
            truncate_recent_summaries(&mut parcelle.recent, args.limit);
        }

        parcelle.active_count = parcelle.active.len();
        parcelle.queued_count = parcelle.queued.len();

        for wt in &mut parcelle.worktrees {
            wt.active_run = parcelle
                .active
                .iter()
                .find(|r| r.cep == wt.short_name)
                .cloned();
        }
        if has_filters {
            parcelle.worktrees.retain(|wt| wt.active_run.is_some());
        }
    }
}

fn retain_visible_parcelles(
    parcelles: &[ParcelleInventory],
    has_item_filters: bool,
) -> Vec<&ParcelleInventory> {
    parcelles
        .iter()
        .filter(|p| {
            !has_item_filters
                || p.error.is_some()
                || !p.active.is_empty()
                || !p.queued.is_empty()
                || !p.recent.is_empty()
        })
        .collect()
}

fn format_labels_suffix(labels: &Labels) -> String {
    if labels.is_empty() {
        String::new()
    } else {
        let clean = sanitize_single_line_preview(&format_labels_display(labels));
        if clean.is_empty() {
            String::new()
        } else {
            format!("  [{}]", color_str(&clean, "magenta"))
        }
    }
}

fn format_queued_profile_label(task: &QueuedTaskSummary) -> String {
    let profile = task
        .effective_profile
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "(unset)".to_string());
    let model = task
        .effective_model
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    match model.as_deref() {
        Some(m) => format!("{}:{}", profile, m),
        None => profile,
    }
}

fn format_recent_commit_state(r: &RecentRunSummary) -> String {
    let start_clean = sanitize_single_line_preview(&r.start_sha);
    let start_short = short_sha(&start_clean);
    match r
        .end_sha
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty())
    {
        Some(end) if end != start_clean => format!("{}..{}", start_short, short_sha(&end)),
        Some(_) => "no commits".to_string(),
        None => "no end sha".to_string(),
    }
}

fn resolve_run_summary_preview(
    title: Option<&str>,
    prompt_preview: Option<&str>,
    max_width: usize,
) -> Option<String> {
    if let Some(title) = title {
        let sanitized = sanitize_single_line_preview(title);
        if !sanitized.is_empty() {
            return Some(middle_ellipsis_preview(&sanitized, max_width));
        }
    }
    if let Some(prompt) = prompt_preview {
        for line in prompt.lines() {
            let sanitized = sanitize_single_line_preview(line);
            if !sanitized.is_empty() {
                return Some(middle_ellipsis_preview(&sanitized, max_width));
            }
        }
    }
    None
}

fn format_standard_attached_followup_line(task: &QueuedTaskSummary, allow_blocked: bool) -> String {
    let task_id = sanitize_single_line_preview(&task.task_id);
    let last_error = task
        .last_error
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let badge = if last_error.is_some() {
        color_str("⚠ [needs fix]", "orange")
    } else if task.hold {
        color_str("⏸", "yellow")
    } else {
        "•".to_string()
    };
    let status_label = if task.hold {
        format!("queued follow-up  {}", color_str("(on hold)", "yellow"))
    } else {
        "queued follow-up".to_string()
    };
    let preview_source = resolve_task_preview_source(task.title.as_deref(), &task.prompt);
    let preview = first_line_preview(&preview_source, 60);
    let mut out = format!(
        "    ↳ {} {}  {}  {}",
        badge,
        color_str(&task_id, "cyan"),
        status_label,
        color_str(&format!("\"{}\"", preview), "grey"),
    );
    if let Some(err) = last_error {
        out.push_str(&format!(
            "\n      {}",
            color_str(&format!("↳ {}", err), "red")
        ));
    } else if allow_blocked && !task.hold {
        if let Some(reason) = task
            .blocked_reason
            .as_deref()
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty())
        {
            out.push_str(&format!(
                "\n      {}",
                color_str(&format!("↳ waiting: {}", reason), "orange")
            ));
        }
    }
    out
}

fn format_standard_active_run_lines(parcelle_name: &str, item: &ActiveRunSummary) -> String {
    let marker = item
        .marker
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| AGENT_WORKING_SYMBOL.to_string());
    let run_id = sanitize_single_line_preview(&item.run_id);
    let cep = sanitize_single_line_preview(&item.cep);
    let target = if cep.is_empty() {
        sanitize_single_line_preview(parcelle_name)
    } else {
        format!("{}:{}", sanitize_single_line_preview(parcelle_name), cep)
    };
    let branch = sanitize_single_line_preview(&item.branch);
    let clean_profile = sanitize_single_line_preview(&item.profile);
    let clean_model = item
        .model
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let profile_label = match clean_model.as_deref() {
        Some(model) => format!("{}:{}", clean_profile, model),
        None => clean_profile,
    };
    let labels_suffix = format_labels_suffix(&item.labels);
    let attachment_label = if item.attached {
        color_str("👀 attached", "cyan")
    } else {
        color_str("detached", "grey")
    };
    let elapsed = item
        .duration_label
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty() && s != "-")
        .or_else(|| item.elapsed_secs.map(format_duration))
        .unwrap_or_else(|| "-".to_string());
    let mut out = format!(
        "  {} {}  {}  {}  [{}]{}  {}  {}",
        marker,
        color_str(&run_id, "cyan"),
        color_str(&target, "green"),
        branch,
        profile_label,
        labels_suffix,
        attachment_label,
        color_str(&elapsed, "grey"),
    );
    if let Some(ref task) = item.pending_task {
        out.push('\n');
        out.push_str(&format_standard_attached_followup_line(task, false));
    }
    out
}

fn format_standard_queued_task_line(task: &QueuedTaskSummary) -> String {
    let task_id = sanitize_single_line_preview(&task.task_id);
    let branch_clean = task
        .branch
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let branch = branch_clean.as_deref().unwrap_or("(auto)");
    let profile_label = format_queued_profile_label(task);
    let last_error = task
        .last_error
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let badge = if last_error.is_some() {
        color_str("⚠ [needs fix]", "orange")
    } else if task.hold {
        color_str("⏸", "yellow")
    } else {
        "•".to_string()
    };
    let hold_suffix = if task.hold {
        format!("  {}", color_str("(on hold)", "yellow"))
    } else {
        String::new()
    };
    let labels_suffix = format_labels_suffix(&task.labels);
    let preview_source = resolve_task_preview_source(task.title.as_deref(), &task.prompt);
    let preview = first_line_preview(&preview_source, 60);
    let mut out = format!(
        "  {} {}  {}  [{}]{}{}  {}",
        badge,
        color_str(&task_id, "cyan"),
        color_str(branch, "yellow"),
        profile_label,
        hold_suffix,
        labels_suffix,
        color_str(&preview, "grey"),
    );
    if let Some(err) = last_error {
        out.push_str(&format!(
            "\n    {}",
            color_str(&format!("↳ {}", err), "red")
        ));
    } else if !task.hold {
        if let Some(reason) = task
            .blocked_reason
            .as_deref()
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty())
        {
            out.push_str(&format!(
                "\n    {}",
                color_str(&format!("↳ waiting: {}", reason), "orange")
            ));
        }
    }
    out
}

fn format_standard_recent_run_lines(parcelle_name: &str, item: &RecentRunSummary) -> String {
    let run_id = sanitize_single_line_preview(&item.run_id);
    let cep = sanitize_single_line_preview(&item.cep);
    let target = if cep.is_empty() {
        sanitize_single_line_preview(parcelle_name)
    } else {
        format!("{}:{}", sanitize_single_line_preview(parcelle_name), cep)
    };
    let branch = sanitize_single_line_preview(&item.branch);
    let unread = if !item.seen {
        format!("{} ", RUN_UNREAD_SYMBOL)
    } else {
        "  ".to_string()
    };
    let badge = color_str(item.status.badge(), item.status.color());
    let status_label = color_str(
        &format!("{:<10}", item.status.as_str()),
        item.status.color(),
    );
    let commit_state = format_recent_commit_state(item);
    let turns_suffix = if item.turn_count > 1 {
        format!("  ({} turns)", item.turn_count)
    } else {
        String::new()
    };
    let labels_suffix = format_labels_suffix(&item.labels);
    let duration = item
        .duration_label
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty() && s != "-")
        .unwrap_or_else(|| "-".to_string());
    let mut out = format!(
        "  {}{} {}  {}  {}  {}  ({}){}{}  {}",
        unread,
        badge,
        color_str(&run_id, "cyan"),
        status_label,
        color_str(&target, "green"),
        branch,
        commit_state,
        turns_suffix,
        labels_suffix,
        color_str(&duration, "grey"),
    );
    if let Some(ref task) = item.pending_task {
        out.push('\n');
        out.push_str(&format_standard_attached_followup_line(task, true));
    }
    out
}

fn render_parcelle_block(
    out: &mut String,
    parcelle: &ParcelleInventory,
    rows: &[FormattedWorktreeRow],
    widths: &WorktreeColumnWidths,
    show_version_drift: bool,
    show_fallback_hint: bool,
    has_item_filters: bool,
) {
    out.push_str(&format_parcelle_header_with_options(
        parcelle,
        show_version_drift,
        show_fallback_hint,
    ));
    out.push('\n');

    if let Some(err) = &parcelle.error {
        let clean_err = sanitize_single_line_preview(err);
        let colored_err = if parcelle.auth_required {
            color_str(&clean_err, "orange")
        } else {
            color_str(&clean_err, "red")
        };
        out.push_str(&format!("  {}\n", colored_err));
        return;
    }

    let show_saisonnier_items = has_item_filters
        || (parcelle.worktrees.is_empty()
            && (!parcelle.active.is_empty()
                || !parcelle.queued.is_empty()
                || !parcelle.recent.is_empty()));

    for (cep, row) in parcelle.worktrees.iter().zip(rows.iter()) {
        out.push_str(&format!(
            "{}\n",
            format_worktree_row_line(row, widths, "  ")
        ));
        if show_saisonnier_items {
            if let Some(pending) = cep
                .active_run
                .as_ref()
                .and_then(|r| r.pending_task.as_ref())
            {
                out.push_str(&format_standard_attached_followup_line(pending, false));
                out.push('\n');
            }
        }
    }

    if show_saisonnier_items {
        if parcelle.worktrees.is_empty() {
            for active in &parcelle.active {
                out.push_str(&format_standard_active_run_lines(&parcelle.name, active));
                out.push('\n');
            }
        }
        for task in &parcelle.queued {
            out.push_str(&format_standard_queued_task_line(task));
            out.push('\n');
        }
        for recent in &parcelle.recent {
            out.push_str(&format_standard_recent_run_lines(&parcelle.name, recent));
            out.push('\n');
        }
    }
}

struct ShortCell {
    plain_width: usize,
    colored: String,
}

impl ShortCell {
    fn new(plain: &str, color: Option<&str>) -> Self {
        let plain_width = console::measure_text_width(plain);
        let colored = match color {
            Some(c) if !plain.is_empty() => color_str(plain, c),
            _ => plain.to_string(),
        };
        Self {
            plain_width,
            colored,
        }
    }

    fn from_precolored(plain: &str, colored: String) -> Self {
        Self {
            plain_width: console::measure_text_width(plain),
            colored,
        }
    }
}

fn pad_cell_right(cell: &ShortCell, target_width: usize) -> String {
    let pad = target_width.saturating_sub(cell.plain_width);
    if pad == 0 {
        cell.colored.clone()
    } else {
        format!("{}{}", cell.colored, " ".repeat(pad))
    }
}

struct ShortRow {
    icon: ShortCell,
    cep: ShortCell,
    branch: ShortCell,
    status: ShortCell,
    detail: ShortCell,
    preview: ShortCell,
    tail: ShortCell,
    sub_rows: Vec<String>,
}

fn format_short_attached_followup_line(task: &QueuedTaskSummary, allow_blocked: bool) -> String {
    let last_error = task
        .last_error
        .as_deref()
        .map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty());
    let blocked = if !allow_blocked || task.hold {
        None
    } else {
        task.blocked_reason
            .as_deref()
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty())
    };
    let (badge, status_label) = if last_error.is_some() {
        (
            color_str(AGENT_WARNING_SYMBOL, "orange"),
            color_str("needs fix", "orange"),
        )
    } else if blocked.is_some() {
        (
            color_str(AGENT_WARNING_SYMBOL, "orange"),
            color_str("blocked", "orange"),
        )
    } else if task.hold {
        (color_str("⏸", "yellow"), color_str("held", "yellow"))
    } else {
        ("•".to_string(), "queued".to_string())
    };
    let preview_raw = resolve_task_preview_source(task.title.as_deref(), &task.prompt);
    let preview = middle_ellipsis_preview(&preview_raw, SHORT_PREVIEW_MAX_WIDTH);
    let mut out = format!(
        "    ↳ {} follow-up ({})  {}",
        badge,
        status_label,
        color_str(&format!("\"{}\"", preview), "grey"),
    );
    if let Some(err) = last_error {
        out.push_str(&format!(
            "\n      {}",
            color_str(&format!("↳ {}", err), "red")
        ));
    } else if let Some(reason) = blocked {
        out.push_str(&format!(
            "\n      {}",
            color_str(&format!("↳ waiting: {}", reason), "orange")
        ));
    }
    out
}

fn format_short_parcelle_summary_label(parcelle: &ParcelleInventory) -> String {
    let mut blocked_count = 0usize;
    let mut waiting_count = 0usize;
    let mut working_count = 0usize;
    let mut warning_count = 0usize;
    let mut queued_count = 0usize;
    let mut held_count = 0usize;
    let mut unread_count = 0usize;
    let mut failed_count = 0usize;

    for item in &parcelle.active {
        match resolve_active_marker(item.marker.as_deref()) {
            AgentMarker::Blocked => blocked_count += 1,
            AgentMarker::Waiting => waiting_count += 1,
            AgentMarker::Working => working_count += 1,
            AgentMarker::Warning | AgentMarker::Custom(_) => warning_count += 1,
        }
        if let Some(ref task) = item.pending_task {
            if queued_needs_attention(task.hold, task.last_error.as_deref(), None) {
                warning_count += 1;
            }
        }
    }

    for task in &parcelle.queued {
        if queued_needs_attention(
            task.hold,
            task.last_error.as_deref(),
            task.blocked_reason.as_deref(),
        ) {
            warning_count += 1;
        } else if task.hold {
            held_count += 1;
        } else {
            queued_count += 1;
        }
    }

    for item in &parcelle.recent {
        if !item.seen {
            unread_count += 1;
        }
        match item.status {
            RunStatus::Dirty | RunStatus::Crashed => warning_count += 1,
            RunStatus::Paused => held_count += 1,
            RunStatus::Failed => failed_count += 1,
            RunStatus::Running
            | RunStatus::Completed
            | RunStatus::NoChanges
            | RunStatus::Cancelled => {}
        }
        if let Some(ref task) = item.pending_task {
            if queued_needs_attention(
                task.hold,
                task.last_error.as_deref(),
                task.blocked_reason.as_deref(),
            ) {
                warning_count += 1;
            }
        }
    }

    let mut summary_parts = Vec::new();
    if blocked_count > 0 {
        summary_parts.push(format!("{AGENT_BLOCKED_SYMBOL} {blocked_count}"));
    }
    if waiting_count > 0 {
        summary_parts.push(format!("{AGENT_WAITING_SYMBOL} {waiting_count}"));
    }
    if working_count > 0 {
        summary_parts.push(format!("{AGENT_WORKING_SYMBOL} {working_count}"));
    }
    if warning_count > 0 {
        summary_parts.push(format!(
            "{} {warning_count}",
            color_str(AGENT_WARNING_SYMBOL, "orange")
        ));
    }
    if queued_count > 0 {
        summary_parts.push(format!("• {queued_count}"));
    }
    if held_count > 0 {
        summary_parts.push(format!("{} {held_count}", color_str("⏸", "yellow")));
    }
    if unread_count > 0 {
        summary_parts.push(format!("{RUN_UNREAD_SYMBOL} {unread_count}"));
    }
    if failed_count > 0 {
        summary_parts.push(format!("{} {failed_count}", color_str("✖", "red")));
    }

    if summary_parts.is_empty() {
        color_str("idle", "grey")
    } else {
        summary_parts.join("  ")
    }
}

fn render_short_parcelle_block(
    out: &mut String,
    parcelle: &ParcelleInventory,
    show_version_drift: bool,
) {
    let prefix = if parcelle.is_current {
        color_str("@", "green")
    } else {
        color_str("•", "cyan")
    };
    let clean_name = sanitize_single_line_preview(&parcelle.name);
    let name = color_str(&clean_name, "bold");

    let summary_label = if parcelle.error.is_some() {
        if parcelle.auth_required {
            color_str("auth required", "orange")
        } else {
            color_str("error", "red")
        }
    } else {
        format_short_parcelle_summary_label(parcelle)
    };

    let mut header = format!("{} {} ({})", prefix, name, summary_label);
    if show_version_drift {
        if let Some(ref badge) = parcelle.version_drift {
            let clean_badge = sanitize_single_line_preview(badge);
            if !clean_badge.is_empty() {
                header.push_str(&format!(
                    "  {}",
                    color_str(&format!("({clean_badge})"), "orange")
                ));
            }
        }
    }
    out.push_str(&header);
    out.push('\n');

    if let Some(ref err) = parcelle.error {
        let clean_err = sanitize_single_line_preview(err);
        let colored_err = if parcelle.auth_required {
            color_str(&clean_err, "orange")
        } else {
            color_str(&clean_err, "red")
        };
        out.push_str(&format!("  {}\n", colored_err));
        return;
    }

    let mut active_indices: Vec<usize> = (0..parcelle.active.len()).collect();
    active_indices.sort_by(|&a, &b| {
        let prio_a =
            resolve_active_marker(parcelle.active[a].marker.as_deref()).attention_priority();
        let prio_b =
            resolve_active_marker(parcelle.active[b].marker.as_deref()).attention_priority();
        prio_a
            .cmp(&prio_b)
            .then_with(|| parcelle.active[b].run_id.cmp(&parcelle.active[a].run_id))
    });

    let mut queued_indices: Vec<usize> = (0..parcelle.queued.len()).collect();
    queued_indices.sort_by_key(|&idx| {
        let task = &parcelle.queued[idx];
        if queued_needs_attention(
            task.hold,
            task.last_error.as_deref(),
            task.blocked_reason.as_deref(),
        ) {
            0u8
        } else if !task.hold {
            1u8
        } else {
            2u8
        }
    });

    let mut rows: Vec<ShortRow> =
        Vec::with_capacity(parcelle.active.len() + parcelle.queued.len() + parcelle.recent.len());

    for idx in active_indices {
        let item = &parcelle.active[idx];
        let marker_str = item
            .marker
            .as_deref()
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| AGENT_WORKING_SYMBOL.to_string());
        let icon = ShortCell::new(&marker_str, None);
        let cep = ShortCell::new(&sanitize_single_line_preview(&item.cep), Some("green"));
        let branch = ShortCell::new(&sanitize_single_line_preview(&item.branch), None);
        let status = ShortCell::new("running", Some(RunStatus::Running.color()));
        let clean_profile = sanitize_single_line_preview(&item.profile);
        let clean_model = item
            .model
            .as_deref()
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty());
        let profile_label = match clean_model.as_deref() {
            Some(model) => format!("{}:{}", clean_profile, model),
            None => clean_profile,
        };
        let detail = ShortCell::new(&format!("[{}]", profile_label), None);
        let preview_text = resolve_run_summary_preview(
            item.title.as_deref(),
            item.prompt_preview.as_deref(),
            SHORT_PREVIEW_MAX_WIDTH,
        )
        .map(|p| format!("\"{p}\""))
        .unwrap_or_default();
        let preview = ShortCell::new(&preview_text, Some("grey"));
        let elapsed = item
            .duration_label
            .as_deref()
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty() && s != "-")
            .or_else(|| item.elapsed_secs.map(format_duration))
            .unwrap_or_else(|| "-".to_string());
        let tail = if item.attached {
            ShortCell::from_precolored(
                &format!("👀 {elapsed}"),
                format!(
                    "{} {}",
                    color_str("👀", "cyan"),
                    color_str(&elapsed, "grey")
                ),
            )
        } else {
            ShortCell::new(&elapsed, Some("grey"))
        };
        let mut sub_rows = Vec::new();
        if let Some(ref task) = item.pending_task {
            sub_rows.push(format_short_attached_followup_line(task, false));
        }
        rows.push(ShortRow {
            icon,
            cep,
            branch,
            status,
            detail,
            preview,
            tail,
            sub_rows,
        });
    }

    for idx in queued_indices {
        let task = &parcelle.queued[idx];
        let last_error = task
            .last_error
            .as_deref()
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty());
        let blocked = if task.hold {
            None
        } else {
            task.blocked_reason
                .as_deref()
                .map(sanitize_single_line_preview)
                .filter(|s| !s.is_empty())
        };
        let (icon, status) = if last_error.is_some() {
            (
                ShortCell::new(AGENT_WARNING_SYMBOL, Some("orange")),
                ShortCell::new("needs fix", Some("orange")),
            )
        } else if blocked.is_some() {
            (
                ShortCell::new(AGENT_WARNING_SYMBOL, Some("orange")),
                ShortCell::new("blocked", Some("orange")),
            )
        } else if task.hold {
            (
                ShortCell::new("⏸", Some("yellow")),
                ShortCell::new("held", Some("yellow")),
            )
        } else {
            (ShortCell::new("•", None), ShortCell::new("queued", None))
        };
        let cep = ShortCell::new("-", Some("grey"));
        let branch_str = format_short_task_branch(task.branch.as_deref(), &task.task_id);
        let branch = ShortCell::new(&branch_str, Some("yellow"));
        let profile_label = format_queued_profile_label(task);
        let detail = ShortCell::new(&format!("[{}]", profile_label), None);
        let preview_raw = resolve_task_preview_source(task.title.as_deref(), &task.prompt);
        let preview_text = if preview_raw.is_empty() {
            String::new()
        } else {
            format!(
                "\"{}\"",
                middle_ellipsis_preview(&preview_raw, SHORT_PREVIEW_MAX_WIDTH)
            )
        };
        let preview = ShortCell::new(&preview_text, Some("grey"));
        let tail = ShortCell::new("", None);
        let mut sub_rows = Vec::new();
        if let Some(err) = last_error {
            sub_rows.push(format!("    {}", color_str(&format!("↳ {}", err), "red")));
        } else if let Some(reason) = blocked {
            sub_rows.push(format!(
                "    {}",
                color_str(&format!("↳ waiting: {}", reason), "orange")
            ));
        }
        rows.push(ShortRow {
            icon,
            cep,
            branch,
            status,
            detail,
            preview,
            tail,
            sub_rows,
        });
    }

    for item in &parcelle.recent {
        let badge_plain = item.status.badge();
        let badge_colored = color_str(badge_plain, item.status.color());
        let icon = if !item.seen {
            ShortCell::from_precolored(
                &format!("{RUN_UNREAD_SYMBOL} {badge_plain}"),
                format!("{RUN_UNREAD_SYMBOL} {badge_colored}"),
            )
        } else {
            ShortCell::from_precolored(badge_plain, badge_colored)
        };
        let cep = ShortCell::new(&sanitize_single_line_preview(&item.cep), Some("green"));
        let branch = ShortCell::new(&sanitize_single_line_preview(&item.branch), None);
        let status = ShortCell::new(item.status.as_str(), Some(item.status.color()));
        let detail = ShortCell::new(&format!("({})", format_recent_commit_state(item)), None);
        let preview_text = resolve_run_summary_preview(
            item.title.as_deref(),
            item.prompt_preview.as_deref(),
            SHORT_PREVIEW_MAX_WIDTH,
        )
        .map(|p| format!("\"{p}\""))
        .unwrap_or_default();
        let preview = ShortCell::new(&preview_text, Some("grey"));
        let duration = item
            .duration_label
            .as_deref()
            .map(sanitize_single_line_preview)
            .filter(|s| !s.is_empty() && s != "-")
            .unwrap_or_else(|| "-".to_string());
        let tail = ShortCell::new(&duration, Some("grey"));
        let mut sub_rows = Vec::new();
        if let Some(ref task) = item.pending_task {
            sub_rows.push(format_short_attached_followup_line(task, true));
        }
        rows.push(ShortRow {
            icon,
            cep,
            branch,
            status,
            detail,
            preview,
            tail,
            sub_rows,
        });
    }

    let icon_w = rows.iter().map(|r| r.icon.plain_width).max().unwrap_or(0);
    let cep_w = rows.iter().map(|r| r.cep.plain_width).max().unwrap_or(0);
    let branch_w = rows.iter().map(|r| r.branch.plain_width).max().unwrap_or(0);
    let status_w = rows.iter().map(|r| r.status.plain_width).max().unwrap_or(0);
    let detail_w = rows.iter().map(|r| r.detail.plain_width).max().unwrap_or(0);
    let preview_w = rows
        .iter()
        .map(|r| r.preview.plain_width)
        .max()
        .unwrap_or(0);

    for row in &rows {
        let has_tail = row.tail.plain_width > 0;
        let has_preview = row.preview.plain_width > 0;
        let icon_col = pad_cell_right(&row.icon, icon_w);
        let cep_col = pad_cell_right(&row.cep, cep_w);
        let branch_col = pad_cell_right(&row.branch, branch_w);
        let status_col = pad_cell_right(&row.status, status_w);
        let detail_col = if has_preview || has_tail {
            pad_cell_right(&row.detail, detail_w)
        } else {
            row.detail.colored.clone()
        };
        let mut line = format!("  {icon_col} {cep_col}  {branch_col}  {status_col}  {detail_col}");
        if has_preview || has_tail {
            let preview_col = if has_tail {
                pad_cell_right(&row.preview, preview_w)
            } else {
                row.preview.colored.clone()
            };
            line.push_str("  ");
            line.push_str(&preview_col);
        }
        if has_tail {
            line.push_str("  ");
            line.push_str(&row.tail.colored);
        }
        out.push_str(&line);
        out.push('\n');
        for sub in &row.sub_rows {
            out.push_str(sub);
            out.push('\n');
        }
    }
}

fn render_visible_parcelles_standard(
    visible: &[&ParcelleInventory],
    by: Option<ListGroupBy>,
    has_item_filters: bool,
) -> String {
    let all_rows: Vec<Vec<FormattedWorktreeRow>> = visible
        .iter()
        .map(|p| p.worktrees.iter().map(format_cep_row).collect())
        .collect();

    let widths = WorktreeColumnWidths::from_rows(all_rows.iter().flatten());

    let mut out = String::new();
    match by {
        None => {
            let mut seen_drift_hosts: HashSet<&str> = HashSet::new();
            for (idx, (parcelle, rows)) in visible.iter().zip(all_rows.iter()).enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                let show_drift = parcelle.version_drift.is_some()
                    && seen_drift_hosts.insert(parcelle.host_key.as_str());
                render_parcelle_block(
                    &mut out,
                    parcelle,
                    rows,
                    &widths,
                    show_drift,
                    true,
                    has_item_filters,
                );
            }
        }
        Some(ListGroupBy::Host) => {
            let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
            for (idx, parcelle) in visible.iter().enumerate() {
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
                    indices.iter().map(|&i| visible[i]).collect();
                out.push_str(&format_host_group_header(host_key, &group_parcelles));
                out.push('\n');
                for idx in indices {
                    render_parcelle_block(
                        &mut out,
                        visible[idx],
                        &all_rows[idx],
                        &widths,
                        false,
                        true,
                        has_item_filters,
                    );
                }
            }
        }
        Some(ListGroupBy::Repo) => {
            let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
            for (idx, parcelle) in visible.iter().enumerate() {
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
                    .any(|&i| visible[i].repo_key_is_dirname_fallback);
                out.push_str(&format_repo_group_header(repo_key, is_fallback));
                out.push('\n');
                for idx in indices {
                    let parcelle = visible[idx];
                    let show_drift = parcelle.version_drift.is_some()
                        && seen_drift_hosts.insert(parcelle.host_key.as_str());
                    render_parcelle_block(
                        &mut out,
                        parcelle,
                        &all_rows[idx],
                        &widths,
                        show_drift,
                        false,
                        has_item_filters,
                    );
                }
            }
        }
    }

    out
}

fn render_visible_parcelles_short(
    visible: &[&ParcelleInventory],
    by: Option<ListGroupBy>,
) -> String {
    let mut out = String::new();
    match by {
        None => {
            let mut seen_drift_hosts: HashSet<&str> = HashSet::new();
            for (idx, parcelle) in visible.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                let show_drift = parcelle.version_drift.is_some()
                    && seen_drift_hosts.insert(parcelle.host_key.as_str());
                render_short_parcelle_block(&mut out, parcelle, show_drift);
            }
        }
        Some(ListGroupBy::Host) => {
            let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
            for (idx, parcelle) in visible.iter().enumerate() {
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
                    indices.iter().map(|&i| visible[i]).collect();
                out.push_str(&format_host_group_header(host_key, &group_parcelles));
                out.push('\n');
                for idx in indices {
                    render_short_parcelle_block(&mut out, visible[idx], false);
                }
            }
        }
        Some(ListGroupBy::Repo) => {
            let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
            for (idx, parcelle) in visible.iter().enumerate() {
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
                    .any(|&i| visible[i].repo_key_is_dirname_fallback);
                out.push_str(&format_repo_group_header(repo_key, is_fallback));
                out.push('\n');
                for idx in indices {
                    let parcelle = visible[idx];
                    let show_drift = parcelle.version_drift.is_some()
                        && seen_drift_hosts.insert(parcelle.host_key.as_str());
                    render_short_parcelle_block(&mut out, parcelle, show_drift);
                }
            }
        }
    }
    out
}

/// Render filtered parcelle inventory according to `args` (`--short`, `--by`, and zero-match suppression).
pub fn render_inventory_with_args(parcelles: &[ParcelleInventory], args: &ListArgs) -> String {
    if parcelles.is_empty() {
        return "No parcelles registered. Run 'vignoble plant .' inside a Git repository to register one.\n".to_string();
    }
    let has_filters = args.has_item_filters();
    let visible = retain_visible_parcelles(parcelles, has_filters);
    if visible.is_empty() {
        return "No matching saisonniers across registered parcelles.\n".to_string();
    }
    if args.short {
        render_visible_parcelles_short(&visible, args.by)
    } else {
        render_visible_parcelles_standard(&visible, args.by, has_filters)
    }
}

fn format_watch_command_label(args: &ListArgs) -> String {
    let mut label = String::from("vignoble list");
    if let Some(ref parcelle) = args.parcelle {
        label.push(' ');
        label.push_str(parcelle);
    }
    if let Some(by) = args.by {
        label.push_str(" --by ");
        label.push_str(match by {
            ListGroupBy::Host => "host",
            ListGroupBy::Repo => "repo",
        });
    }
    if let Some(ref host) = args.host {
        label.push_str(" --host ");
        label.push_str(host);
    }
    if let Some(ref repo) = args.repo {
        label.push_str(" --repo ");
        label.push_str(repo);
    }
    if args.short {
        label.push_str(" --short");
    }
    if args.attention {
        label.push_str(" --attention");
    }
    if args.unread {
        label.push_str(" --unread");
    }
    if !args.status.is_empty() {
        let joined = args
            .status
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(",");
        label.push_str(" --status ");
        label.push_str(&joined);
    }
    if args.all {
        label.push_str(" --all");
    } else if args.limit != 20 {
        label.push_str(&format!(" --limit {}", args.limit));
    }
    for filter in &args.filter {
        label.push_str(" --filter ");
        label.push_str(filter);
    }
    label
}

fn collect_filtered_parcelles(
    args: &ListArgs,
    label_filters: &[LabelFilter],
    debug: bool,
) -> Result<Vec<ParcelleInventory>> {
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
    let mut parcelles = collect_parcelles_inventory(&targets, &cwd, debug);
    filter_and_limit_parcelles_with_labels(&mut parcelles, args, label_filters);
    Ok(parcelles)
}

fn render_list_frame(
    args: &ListArgs,
    label_filters: &[LabelFilter],
    debug: bool,
) -> Result<String> {
    let parcelles = collect_filtered_parcelles(args, label_filters, debug)?;
    Ok(render_inventory_with_args(&parcelles, args))
}

pub fn execute(args: &ListArgs, debug: bool) -> Result<()> {
    args.validate()?;
    let label_filters = parse_label_filters(&args.filter)?;

    if args.json {
        let parcelles = collect_filtered_parcelles(args, &label_filters, debug)?;
        let envelope = ParcelleListResponse {
            version: crate::VERSION.to_string(),
            api_version: API_VERSION,
            parcelles,
        };
        println!("{}", serde_json::to_string_pretty(&envelope)?);
        return Ok(());
    }

    if args.is_watching() {
        let interval_secs = args.effective_watch_interval_secs();
        let command_label = format_watch_command_label(args);
        cli_core::ui::run_watch_loop(interval_secs, &command_label, || {
            render_list_frame(args, &label_filters, debug)
        })?;
        return Ok(());
    }

    let frame = render_list_frame(args, &label_filters, debug)?;
    print!("{frame}");
    if !frame.is_empty() && !frame.ends_with('\n') {
        println!();
    }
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
            render_inventory_with_args(&[], &ListArgs::default()),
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
        let default_out = render_inventory_with_args(&envelope.parcelles, &ListArgs::default());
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

        let by_host_out = render_inventory_with_args(
            &envelope.parcelles,
            &ListArgs {
                by: Some(ListGroupBy::Host),
                ..ListArgs::default()
            },
        );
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

        let by_repo_out = render_inventory_with_args(
            &envelope.parcelles,
            &ListArgs {
                by: Some(ListGroupBy::Repo),
                ..ListArgs::default()
            },
        );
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
