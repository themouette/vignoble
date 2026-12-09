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
    ui::{color_str, middle_ellipsis_preview, sanitize_single_line_preview, AGENT_WORKING_SYMBOL},
    version::API_VERSION,
};
use git_core::GitRunner;
pub use saisonnier::commands::list::StatusFilter;
use saisonnier::{
    commands::{
        list::{
            format_followup_line, format_profile_label, format_queued_line, format_recent_line,
            format_short_subrow, queued_needs_attention, render_short_rows, resolve_active_marker,
            truncate_pinned, ShortRow, ShortSummaryCounts, TopLevelListFlags,
            SHORT_PREVIEW_MAX_WIDTH,
        },
        ExecutionContext as SaisonnierContext,
    },
    store::{format_duration, parse_label_filters, LabelFilter, Labels, RunStatus},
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
    #[arg(long = "json", conflicts_with_all = ["watch", "watch_interval", "short"])]
    pub json: bool,

    #[command(flatten)]
    pub flags: TopLevelListFlags,

    /// Filter tasks and runs by label (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(short = 'f', long, value_name = "FILTER", allow_hyphen_values = true)]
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
            flags: TopLevelListFlags::default(),
            filter: Vec::new(),
            limit: 20,
            all: false,
        }
    }
}

impl std::ops::Deref for ListArgs {
    type Target = TopLevelListFlags;
    fn deref(&self) -> &Self::Target {
        &self.flags
    }
}

impl std::ops::DerefMut for ListArgs {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.flags
    }
}

impl ListArgs {
    pub fn has_item_filters(&self) -> bool {
        self.has_status_or_attention_filters() || !self.filter.is_empty()
    }

    pub fn merge_top_level(
        &mut self,
        top: TopLevelListFlags,
        mut filter: Vec<String>,
        limit: Option<usize>,
        all: bool,
    ) {
        self.flags.merge_from(top);
        if !filter.is_empty() {
            filter.append(&mut self.filter);
            self.filter = filter;
        }
        if let Some(n) = limit {
            self.limit = n;
        }
        self.all |= all;
    }

    pub fn validate(&self) -> Result<()> {
        self.flags.validate_with_json(self.json)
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

fn deserialize_duration_label<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    Option::<String>::deserialize(d).map(normalize_duration_label)
}

fn deserialize_active_pending_task<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<QueuedTaskSummary>, D::Error> {
    Option::<QueuedTaskSummary>::deserialize(d).map(|mut opt| {
        if let Some(ref mut task) = opt {
            task.blocked_reason = None;
        }
        opt
    })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActiveRunSummary {
    pub run_id: String,
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub prompt_preview: Option<String>,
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
        serde_json::to_value(state)
            .and_then(serde_json::from_value)
            .unwrap_or_default()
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
    let active = state.active;
    let queued = state.queued;
    let recent = state.recent;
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

fn clean_opt(raw: Option<&str>) -> Option<String> {
    raw.map(sanitize_single_line_preview)
        .filter(|s| !s.is_empty())
}

fn format_cep_row(cep: &CepView) -> FormattedWorktreeRow {
    let clean_marker = clean_opt(cep.marker.as_deref())
        .or_else(|| clean_opt(cep.active_run.as_ref().and_then(|r| r.marker.as_deref())))
        .or_else(|| {
            cep.active_run
                .as_ref()
                .map(|_| AGENT_WORKING_SYMBOL.to_string())
        });
    let profile_label = cep
        .active_run
        .as_ref()
        .map(|r| format_profile_label(&r.profile, r.model.as_deref()));
    let clean_duration = clean_opt(
        cep.active_run
            .as_ref()
            .and_then(|r| r.duration_label.as_deref()),
    )
    .filter(|s| s != "-");
    let clean_target = sanitize_single_line_preview(&cep.target);
    let clean_head_sha = sanitize_single_line_preview(&cep.head_sha);
    let clean_branch = clean_opt(cep.branch.as_deref());
    let clean_locked = clean_opt(cep.locked.as_deref());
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
        if let Some(clean_badge) = clean_opt(parcelle.version_drift.as_deref()) {
            header.push_str(&format!(
                "  {}",
                color_str(&format!("({clean_badge})"), "orange")
            ));
        }
    }

    header
}

fn format_host_group_header(host_key: &str, group_parcelles: &[&ParcelleInventory]) -> String {
    let mut header = color_str(&sanitize_single_line_preview(host_key), "bold");

    let mut literal_hosts: Vec<String> = Vec::new();
    for parcelle in group_parcelles {
        if let Some(host) = clean_opt(parcelle.host.as_deref()) {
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

    let host_version = group_parcelles
        .iter()
        .find_map(|p| clean_opt(p.version.as_deref()));
    let host_drift = group_parcelles
        .iter()
        .find_map(|p| clean_opt(p.version_drift.as_deref()));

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

fn task_summary_matches(
    t: &QueuedTaskSummary,
    args: &ListArgs,
    lf: &[LabelFilter],
    allow_blocked: bool,
) -> bool {
    let blocked = allow_blocked
        .then_some(t.blocked_reason.as_deref())
        .flatten();
    args.matches_task(t.hold, t.last_error.as_deref(), blocked, &t.labels, lf)
}

pub fn filter_and_limit_parcelles_with_labels(
    parcelles: &mut [ParcelleInventory],
    args: &ListArgs,
    label_filters: &[LabelFilter],
) {
    let has_filters = args.has_status_or_attention_filters() || !label_filters.is_empty();

    for parcelle in parcelles.iter_mut() {
        if has_filters {
            parcelle.active.retain(|item| {
                args.matches_active(item.marker.as_deref(), &item.labels, label_filters)
                    || item
                        .pending_task
                        .as_ref()
                        .is_some_and(|t| task_summary_matches(t, args, label_filters, false))
            });
            parcelle.recent.retain(|item| {
                args.matches_stopped(item.status, item.seen, &item.labels, label_filters)
                    || item
                        .pending_task
                        .as_ref()
                        .is_some_and(|t| task_summary_matches(t, args, label_filters, true))
            });
            parcelle
                .queued
                .retain(|t| task_summary_matches(t, args, label_filters, true));
        }

        if !args.all {
            truncate_pinned(&mut parcelle.recent, args.limit, |r| {
                r.pending_task.is_some()
            });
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

fn format_queued_profile_label(task: &QueuedTaskSummary) -> String {
    format_profile_label(
        task.effective_profile.as_deref().unwrap_or("(unset)"),
        task.effective_model.as_deref(),
    )
}

fn resolve_run_summary_preview(
    title: Option<&str>,
    prompt_preview: Option<&str>,
) -> Option<String> {
    title
        .into_iter()
        .chain(prompt_preview.into_iter().flat_map(str::lines))
        .map(sanitize_single_line_preview)
        .find(|s| !s.is_empty())
        .map(|s| middle_ellipsis_preview(&s, SHORT_PREVIEW_MAX_WIDTH))
}

fn render_parcelle_error_line(out: &mut String, err: &str, auth_required: bool) {
    let clean_err = sanitize_single_line_preview(err);
    let color = if auth_required { "orange" } else { "red" };
    out.push_str(&format!("  {}\n", color_str(&clean_err, color)));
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
        render_parcelle_error_line(out, err, parcelle.auth_required);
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
            if let Some(t) = cep
                .active_run
                .as_ref()
                .and_then(|r| r.pending_task.as_ref())
            {
                let line = format_followup_line(
                    &t.task_id,
                    t.title.as_deref(),
                    &t.prompt,
                    t.hold,
                    t.last_error.as_deref(),
                    None,
                );
                out.push_str(&line);
                out.push('\n');
            }
        }
    }

    if show_saisonnier_items {
        for t in &parcelle.queued {
            let line = format_queued_line(
                (&t.task_id, t.branch.as_deref(), t.hold),
                &format_queued_profile_label(t),
                &t.labels,
                (t.title.as_deref(), &t.prompt),
                (t.last_error.as_deref(), t.blocked_reason.as_deref()),
            );
            out.push_str(&line);
            out.push('\n');
        }
        let clean_p = sanitize_single_line_preview(&parcelle.name);
        for r in &parcelle.recent {
            let target = match clean_opt(Some(&r.cep)) {
                Some(c) => format!("{clean_p}:{c}"),
                None => clean_p.clone(),
            };
            let dur = r.duration_label.as_deref().unwrap_or("-");
            let line = format_recent_line(
                (r.seen, r.status),
                (&r.run_id, &target, &r.branch),
                (&r.start_sha, r.end_sha.as_deref()),
                (r.turn_count, dur),
                &r.labels,
            );
            out.push_str(&line);
            out.push('\n');
            if let Some(ref t) = r.pending_task {
                let line = format_followup_line(
                    &t.task_id,
                    t.title.as_deref(),
                    &t.prompt,
                    t.hold,
                    t.last_error.as_deref(),
                    t.blocked_reason.as_deref(),
                );
                out.push_str(&line);
                out.push('\n');
            }
        }
    }
}

fn group_indices_by<'a>(
    visible: &[&'a ParcelleInventory],
    key_fn: impl Fn(&'a ParcelleInventory) -> &'a str,
) -> Vec<(&'a str, Vec<usize>)> {
    let mut groups: Vec<(&'a str, Vec<usize>)> = Vec::new();
    for (idx, p) in visible.iter().enumerate() {
        let key = key_fn(p);
        if let Some((_, indices)) = groups.iter_mut().find(|(k, _)| *k == key) {
            indices.push(idx);
        } else {
            groups.push((key, vec![idx]));
        }
    }
    groups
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
    let name = color_str(&sanitize_single_line_preview(&parcelle.name), "bold");

    let mut counts = ShortSummaryCounts::default();
    let mut rows =
        Vec::with_capacity(parcelle.active.len() + parcelle.queued.len() + parcelle.recent.len());

    if parcelle.error.is_none() {
        let mut active_refs: Vec<&ActiveRunSummary> = parcelle.active.iter().collect();
        active_refs.sort_by_key(|a| {
            (
                resolve_active_marker(a.marker.as_deref()).attention_priority(),
                std::cmp::Reverse(&a.run_id),
            )
        });
        let mut queued_refs: Vec<&QueuedTaskSummary> = parcelle.queued.iter().collect();
        queued_refs.sort_by_key(|t| {
            if queued_needs_attention(t.hold, t.last_error.as_deref(), t.blocked_reason.as_deref())
            {
                0u8
            } else {
                1 + u8::from(t.hold)
            }
        });

        let make_sub = |c: &mut ShortSummaryCounts,
                        task: Option<&QueuedTaskSummary>,
                        allow_blk: bool|
         -> Vec<String> {
            task.into_iter()
                .map(|t| {
                    let blk = allow_blk.then_some(t.blocked_reason.as_deref()).flatten();
                    c.record_followup(t.hold, t.last_error.as_deref(), blk);
                    format_short_subrow(
                        t.title.as_deref(),
                        &t.prompt,
                        t.hold,
                        t.last_error.as_deref(),
                        blk,
                    )
                })
                .collect()
        };

        for item in active_refs {
            counts.record_active(item.marker.as_deref());
            let sub_rows = make_sub(&mut counts, item.pending_task.as_ref(), false);
            let prev =
                resolve_run_summary_preview(item.title.as_deref(), item.prompt_preview.as_deref());
            let el = clean_opt(item.duration_label.as_deref())
                .filter(|s| s != "-")
                .or_else(|| item.elapsed_secs.map(format_duration))
                .unwrap_or_else(|| "-".to_string());
            rows.push(ShortRow::for_active(
                item.marker.as_deref(),
                (&item.cep, &item.branch),
                (&item.profile, item.model.as_deref()),
                (prev.as_deref(), &el, item.attached),
                sub_rows,
            ));
        }
        for t in queued_refs {
            counts.record_queued(t.hold, t.last_error.as_deref(), t.blocked_reason.as_deref());
            rows.push(ShortRow::for_queued(
                (&t.task_id, t.branch.as_deref(), t.hold),
                &format_queued_profile_label(t),
                (t.title.as_deref(), &t.prompt),
                (t.last_error.as_deref(), t.blocked_reason.as_deref()),
            ));
        }
        for item in &parcelle.recent {
            counts.record_recent(item.status, item.seen);
            let sub_rows = make_sub(&mut counts, item.pending_task.as_ref(), true);
            let prev =
                resolve_run_summary_preview(item.title.as_deref(), item.prompt_preview.as_deref());
            let dur = item.duration_label.as_deref().unwrap_or("-");
            rows.push(ShortRow::for_recent(
                (item.status, item.seen),
                (&item.cep, &item.branch),
                (&item.start_sha, item.end_sha.as_deref()),
                (prev.as_deref(), dur),
                sub_rows,
            ));
        }
    }

    let summary_label = if parcelle.error.is_some() {
        let (lbl, col) = if parcelle.auth_required {
            ("auth required", "orange")
        } else {
            ("error", "red")
        };
        color_str(lbl, col)
    } else {
        counts.format_summary()
    };

    let mut header = format!("{prefix} {name} ({summary_label})");
    if let Some(badge) = clean_opt(parcelle.version_drift.as_deref()).filter(|_| show_version_drift)
    {
        header.push_str(&format!("  {}", color_str(&format!("({badge})"), "orange")));
    }
    out.push_str(&header);
    out.push('\n');

    if let Some(ref err) = parcelle.error {
        render_parcelle_error_line(out, err, parcelle.auth_required);
    } else {
        out.push_str(&render_short_rows(&rows, "  "));
    }
}

/// Render filtered parcelle inventory according to `args` (`--short`, `--by`, and zero-match suppression).
pub fn render_inventory_with_args(parcelles: &[ParcelleInventory], args: &ListArgs) -> String {
    if parcelles.is_empty() {
        return "No parcelles registered. Run 'vignoble plant .' inside a Git repository to register one.\n".to_string();
    }
    let has_filters = args.has_item_filters();
    let visible: Vec<&ParcelleInventory> = parcelles
        .iter()
        .filter(|p| {
            !has_filters
                || p.error.is_some()
                || !p.active.is_empty()
                || !p.queued.is_empty()
                || !p.recent.is_empty()
        })
        .collect();
    if visible.is_empty() {
        return "No matching saisonniers across registered parcelles.\n".to_string();
    }

    let all_rows: Vec<Vec<FormattedWorktreeRow>> = if args.short {
        Vec::new()
    } else {
        visible
            .iter()
            .map(|p| p.worktrees.iter().map(format_cep_row).collect())
            .collect()
    };

    let widths = WorktreeColumnWidths::from_rows(all_rows.iter().flatten());
    let render_one = |out: &mut String, idx: usize, show_drift: bool, show_fallback: bool| {
        if args.short {
            render_short_parcelle_block(out, visible[idx], show_drift);
        } else {
            render_parcelle_block(
                out,
                visible[idx],
                &all_rows[idx],
                &widths,
                show_drift,
                show_fallback,
                has_filters,
            );
        }
    };

    let mut out = String::new();
    let mut seen_drift_hosts: HashSet<&str> = HashSet::new();
    match args.by {
        None => {
            for (idx, parcelle) in visible.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                let show_drift = parcelle.version_drift.is_some()
                    && seen_drift_hosts.insert(parcelle.host_key.as_str());
                render_one(&mut out, idx, show_drift, true);
            }
        }
        Some(group_by) => {
            let groups = match group_by {
                ListGroupBy::Host => group_indices_by(&visible, |p| p.host_key.as_str()),
                ListGroupBy::Repo => group_indices_by(&visible, |p| p.repo_key.as_str()),
            };
            for (group_idx, (key, indices)) in groups.into_iter().enumerate() {
                if group_idx > 0 {
                    out.push('\n');
                }
                match group_by {
                    ListGroupBy::Host => {
                        let gp: Vec<&ParcelleInventory> =
                            indices.iter().map(|&i| visible[i]).collect();
                        out.push_str(&format_host_group_header(key, &gp));
                    }
                    ListGroupBy::Repo => {
                        let fb = indices
                            .iter()
                            .any(|&i| visible[i].repo_key_is_dirname_fallback);
                        out.push_str(&format_repo_group_header(key, fb));
                    }
                }
                out.push('\n');
                for idx in indices {
                    let p = visible[idx];
                    let show_drift = group_by == ListGroupBy::Repo
                        && p.version_drift.is_some()
                        && seen_drift_hosts.insert(p.host_key.as_str());
                    render_one(&mut out, idx, show_drift, group_by == ListGroupBy::Host);
                }
            }
        }
    }
    out
}

fn format_watch_command_label(args: &ListArgs) -> String {
    let mut label = String::from("vignoble list");
    if let Some(ref p) = args.parcelle {
        label.push_str(&format!(" {p}"));
    }
    for (cond, flag) in [
        (args.short, " --short"),
        (args.attention, " --attention"),
        (args.unread, " --unread"),
        (args.all, " --all"),
    ] {
        if cond {
            label.push_str(flag);
        }
    }
    if !args.status.is_empty() {
        let joined = args
            .status
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(",");
        label.push_str(&format!(" --status {joined}"));
    }
    for f in &args.filter {
        label.push_str(&format!(" --filter {f}"));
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
            collect_filtered_parcelles(args, &label_filters, debug)
                .map(|p| render_inventory_with_args(&p, args))
        })?;
        return Ok(());
    }

    let parcelles = collect_filtered_parcelles(args, &label_filters, debug)?;
    let frame = render_inventory_with_args(&parcelles, args);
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
                marker_pid: None,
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

    fn filter_and_limit_parcelles(
        parcelles: &mut [ParcelleInventory],
        args: &ListArgs,
    ) -> Result<()> {
        let label_filters = parse_label_filters(&args.filter)?;
        filter_and_limit_parcelles_with_labels(parcelles, args, &label_filters);
        Ok(())
    }

    fn args_with(f: impl FnOnce(&mut ListArgs)) -> ListArgs {
        let mut a = ListArgs::default();
        f(&mut a);
        a
    }

    fn r_ids(p: &ParcelleInventory) -> Vec<&str> {
        p.recent.iter().map(|r| r.run_id.as_str()).collect()
    }

    fn filtered_p0(p0: &ParcelleInventory, f: impl FnOnce(&mut ListArgs)) -> ParcelleInventory {
        let mut v = vec![p0.clone()];
        filter_and_limit_parcelles(&mut v, &args_with(f)).unwrap();
        v.remove(0)
    }

    fn render_plain(ps: &[ParcelleInventory], f: impl FnOnce(&mut ListArgs)) -> String {
        console::strip_ansi_codes(&render_inventory_with_args(ps, &args_with(f))).into_owned()
    }

    #[test]
    fn test_state_inventory_projection_and_legacy_deserialization() {
        let tmp = tempdir().unwrap();
        let repo = tmp.path().join("web-ui");
        init_git_repo(&repo);
        let ctx = SaisonnierContext::load(&repo, Some("web-ui"), false).unwrap();
        ctx.store.ensure_dirs().unwrap();

        let (sha1, sha2) = ("1".repeat(40), "2".repeat(40));
        let (sid, ts) = (
            "00000000-0000-4000-8000-000000000001",
            "2026-01-01T00:00:00Z",
        );
        for r_json in [
            serde_json::json!({"schema_version": 1, "run_id": "20261208-0100-act", "task_id": "20261208-0100-act", "title": "Active worker task", "cep": "syrah", "branch": "feat/active-branch", "start_sha": sha1, "profile": "pi", "prompt_file": "/tmp/p.md", "log_path": "/tmp/r.log", "session_path": "/tmp/s.jsonl", "session_id": sid, "tmux_session": "", "started_at": ts, "status": "running", "labels": {"feature": ["auth"]}}),
            serde_json::json!({"schema_version": 1, "run_id": "20261208-0050-rec", "task_id": "20261208-0050-rec", "title": "Failed migration run", "cep": "merlot", "branch": "feat/recent-branch", "start_sha": sha1, "end_sha": sha2, "profile": "pi", "prompt_file": "/tmp/p.md", "log_path": "/tmp/r.log", "session_path": "/tmp/s.jsonl", "session_id": sid, "tmux_session": "", "started_at": ts, "status": "failed", "seen": false, "labels": {"env": ["staging"]}}),
        ] {
            let r = serde_json::from_value(r_json).unwrap();
            ctx.store.write_receipt(&r).unwrap();
        }
        for q_json in [
            serde_json::json!({"schema_version": 1, "task_id": "20261208-0101-act-followup", "created_at": ts, "prompt": "Follow-up on active branch", "branch": "feat/active-branch", "continue_from": "20261208-0100-act"}),
            serde_json::json!({"schema_version": 1, "task_id": "20261208-0051-rec-followup", "created_at": ts, "prompt": "Retry failed migration", "branch": "feat/recent-branch", "continue_from": "20261208-0050-rec", "hold": true, "last_error": "Base ref missing"}),
            serde_json::json!({"schema_version": 1, "task_id": "20261208-0200-standalone", "created_at": ts, "prompt": "Standalone queued work", "branch": "main", "labels": {"priority": ["high"]}}),
        ] {
            let q = serde_json::from_value(q_json).unwrap();
            ctx.store.write_task(&q).unwrap();
        }

        let mut app_state =
            collect_app_state_with_current_root(&ctx, OsStr::new("nonexistent-tmux"), None)
                .unwrap();
        let mut active_view = app_state.recent.remove(0);
        active_view.receipt.status = RunStatus::Running;
        active_view.duration_label = "-".to_string();
        if let Some(ref mut pending) = active_view.pending_task {
            pending.blocked_reason = Some("branch is checked out in running parent".to_string());
        }
        app_state.active.push(active_view);
        if let Some(first_recent) = app_state.recent.first_mut() {
            first_recent.duration_label = "-".to_string();
        }

        let remote_json = serde_json::to_value(&app_state).unwrap();
        let projected_local = StateInventoryPayload::from(app_state);
        let projected_remote: StateInventoryPayload = serde_json::from_value(remote_json).unwrap();

        for payload in [&projected_local, &projected_remote] {
            let (act, rec, q) = (&payload.active[0], &payload.recent[0], &payload.queued[0]);
            assert!(act.duration_label.is_none() && rec.duration_label.is_none());
            assert!(act.pending_task.as_ref().unwrap().blocked_reason.is_none());
            assert_eq!(rec.labels.get("env"), Some(&vec!["staging".to_string()]));
            let rec_err = rec.pending_task.as_ref().unwrap().last_error.as_deref();
            assert_eq!(rec_err, Some("Base ref missing"));
            assert!(q.blocked_reason.as_deref().unwrap().contains("main"));
            assert_eq!(q.labels.get("priority"), Some(&vec!["high".to_string()]));
        }

        let legacy_val = serde_json::json!({"main_repo_root": "/srv/legacy", "version": "0.3.0", "api_version": 1, "worktrees": [{"short_name": "syrah", "path": "/srv/legacy-syrah", "head_sha": "abc1234", "branch": "feat/legacy"}], "active": [{"run_id": "20261101-0001-act", "cep": "syrah", "duration_label": "-"}], "queued": [{"task_id": "20261101-0002-q", "prompt": "Legacy prompt"}]});
        let legacy: StateInventoryPayload = serde_json::from_value(legacy_val).unwrap();
        assert!(legacy.recent.is_empty() && legacy.active[0].duration_label.is_none());
        assert!(legacy.active[0].labels.is_empty() && legacy.active[0].pending_task.is_none());
        assert!(legacy.queued[0].labels.is_empty() && legacy.queued[0].last_error.is_none());
        assert!(legacy.queued[0].blocked_reason.is_none());

        let min_val = serde_json::json!({"run_id": "r1", "duration_label": ""});
        let min_rec: RecentRunSummary = serde_json::from_value(min_val).unwrap();
        assert!(min_rec.status == RunStatus::Completed && min_rec.duration_label.is_none());
    }

    #[test]
    fn test_cross_parcelle_filtering_limit_zero_match_suppression_and_short_rendering() {
        use StatusFilter::{Failed as SFailed, NeedsFix, Ready};
        let targets = build_four_parcelle_targets(Path::new("/Users/dev/web-ui"));
        let mut p0_recent: Vec<serde_json::Value> = (3..=7)
            .rev()
            .map(|i| serde_json::json!({"run_id": format!("r{i}-comp"), "cep": "syrah", "branch": format!("feat/comp-{i}"), "profile": "pi", "status": "completed", "seen": true, "start_sha": "1111111", "end_sha": "2222222", "duration_label": "1m00s"}))
            .collect();
        p0_recent.extend([
            serde_json::json!({"run_id": "r2-fail", "cep": "merlot", "branch": "feat/fail-2", "profile": "pi", "status": "failed", "seen": false, "title": "Fix OAuth2 token refresh race", "start_sha": "1111111", "end_sha": "1111111", "duration_label": "2m10s", "labels": {"feature": ["auth"]}}),
            serde_json::json!({"run_id": "r1-fail", "cep": "pinot", "branch": "feat/fail-1", "profile": "pi", "status": "failed", "seen": true, "title": "Earlier failed attempt", "start_sha": "1111111", "end_sha": "1111111", "duration_label": "45s", "labels": {"feature": ["auth"]}}),
            serde_json::json!({"run_id": "r0-pinned", "cep": "gamay", "branch": "feat/pinned-parent", "profile": "pi", "status": "completed", "seen": true, "title": "Completed parent with broken follow-up", "start_sha": "1111111", "end_sha": "3333333", "duration_label": "3m00s", "pending_task": {"task_id": "f-err", "prompt": "Follow-up needing fix", "hold": true, "effective_profile": "pi", "last_error": "Base ref 'origin/missing' does not resolve"}}),
        ]);

        let p0_state: StateInventoryPayload = serde_json::from_value(serde_json::json!({"main_repo_root": "/srv/web-ui", "version": "0.7.0", "api_version": API_VERSION, "worktrees": [{"short_name": "syrah", "path": "/srv/web-ui-syrah", "head_sha": "1111111", "branch": "feat/active-block", "sync_status": "up_to_date", "locked": "saisonnier:20261208-0100-act", "marker": "❓", "attached": true}, {"short_name": "idle-cep", "path": "/srv/web-ui-idle", "head_sha": "1111111", "is_detached": true}], "active": [{"run_id": "20261208-0100-act", "cep": "syrah", "branch": "feat/active-block", "profile": "pi", "model": "opus", "tmux_session": "saisonnier-syrah", "marker": "❓", "duration_label": "4m12s", "attached": true, "title": "Implement OAuth2 PKCE authentication flow for日本語 enterprise callback handler...", "labels": {"feature": ["auth"]}}, {"run_id": "act-work", "cep": "merlot", "branch": "feat/working", "profile": "claude", "marker": "🤖", "duration_label": "1m05s", "title": "Routine task", "pending_task": {"task_id": "f-col", "prompt": "Normal follow-up", "blocked_reason": "false positive collision"}}], "queued": [{"task_id": "20261208-0200-q-ready", "prompt": "Ready auto-branch task", "effective_profile": "pi", "effective_model": "sonnet"}, {"task_id": "q-err", "title": "\x1b[31mBroken\r\nqueued task...\x1b[0m", "prompt": "Fallback", "branch": "feat/broken-q", "hold": true, "effective_profile": "pi", "last_error": "\x1b[31mHook error\r\nline 2\x07\x1b[0m", "labels": {"feature": ["auth"]}}], "recent": p0_recent})).unwrap();
        let p0 = project_state_to_inventory(&targets[0], p0_state, None, false);

        let p1_state: StateInventoryPayload = serde_json::from_value(serde_json::json!({"main_repo_root": "/srv/api", "version": "0.7.0", "api_version": API_VERSION, "worktrees": [{"short_name": "api", "path": "/srv/api", "head_sha": "1111111", "branch": "main", "is_main": true}]})).unwrap();
        let p1_idle = project_state_to_inventory(&targets[1], p1_state, None, false);
        let err_msg = "\x1b[33mSSH authentication required\r\nfor box\x07\x1b[0m".to_string();
        let p2_err = error_inventory(&targets[2], true, err_msg);

        // 1. Filter-before-limit (`--status failed -n 2`), `--all`, and pinning during `--limit`.
        let pf = filtered_p0(&p0, |a| (a.status, a.limit) = (vec![SFailed], 2));
        assert_eq!(r_ids(&pf), vec!["r2-fail", "r1-fail"]);
        assert!(pf.active_count == 0 && pf.queued_count == 0 && pf.worktrees.is_empty());
        let pa = filtered_p0(&p0, |a| (a.limit, a.all) = (2, true));
        assert_eq!(pa.recent.len(), 8);
        let pl = filtered_p0(&p0, |a| a.limit = 2);
        assert_eq!(r_ids(&pl), vec!["r7-comp", "r0-pinned"]);

        // 2. `--attention` filtering, parent retention, zero-match suppression, and error retention.
        let mut p_attn = vec![p0.clone(), p1_idle.clone(), p2_err.clone()];
        filter_and_limit_parcelles(&mut p_attn, &args_with(|a| a.attention = true)).unwrap();
        let a0 = &p_attn[0];
        assert!(a0.active.len() == 1 && a0.worktrees.len() == 1 && a0.queued.len() == 1);
        assert!(a0.active[0].cep == "syrah" && a0.queued[0].task_id == "q-err");
        assert_eq!(r_ids(a0), vec!["r2-fail", "r1-fail", "r0-pinned"]);

        let mut p_fp = p0.clone();
        p_fp.active[1].pending_task.as_mut().unwrap().last_error = Some("Launch err".to_string());
        let blk_parent = serde_json::json!({"run_id": "r-blk-parent", "cep": "chenin", "branch": "feat/blocked-followup", "profile": "pi", "status": "completed", "seen": true, "labels": {"feature": ["auth"]}, "pending_task": {"task_id": "f-blocked", "prompt": "Blocked follow-up", "blocked_reason": "branch checked out in dirty worktree", "labels": {"feature": ["billing"]}}});
        p_fp.recent
            .push(serde_json::from_value(blk_parent).unwrap());
        let fp0 = filtered_p0(&p_fp, |a| a.attention = true);
        assert!(fp0.active.len() == 2 && r_ids(&fp0).contains(&"r-blk-parent"));

        // 3. Category intersection and cross-entity false-positive guard.
        let pi = filtered_p0(&p_fp, |a| {
            (a.status, a.attention, a.unread) = (vec![SFailed, NeedsFix], true, true);
            a.filter = vec!["feature:auth".to_string()];
        });
        assert!(pi.active.is_empty() && pi.queued.is_empty() && r_ids(&pi) == ["r2-fail"]);
        let pc = filtered_p0(&p_fp, |a| {
            (a.status, a.filter) = (vec![Ready], vec!["feature:auth".into()])
        });
        assert!(pc.recent.is_empty());

        let std_attn_plain = render_plain(&p_attn, |a| a.attention = true);
        for s in "devbox/web-ui|q-err|↳ Hook error line 2|r2-fail|r0-pinned|↳ Base ref 'origin/missing'|box/svc|SSH authentication required".split('|') {
            assert!(std_attn_plain.contains(s), "missing {s:?}");
        }
        assert!(!std_attn_plain.contains("devbox/api") && !std_attn_plain.contains("idle-cep"));
        assert!(!std_attn_plain.chars().any(|c| c != '\n' && c.is_control()));

        // 4. `--short` rendering and column alignment.
        let all_three = [p0, p1_idle.clone(), p2_err];
        let short_plain = render_plain(&all_three, |a| a.short = true);
        for s in "• devbox/web-ui (❓ 1  🤖 1  ⚠️ 2  • 1  ✨ 1  ✖ 2)\n|• devbox/api (idle)\n|• box/svc (auth required)\n|(auto #eady)|…|callback handler".split('|') {
            assert!(short_plain.contains(s), "missing {s:?}");
        }
        assert!(!short_plain.contains("....") && !short_plain.contains("20261208-0100-act"));
        assert!(!short_plain.contains("20261208-0200-q-ready"));
        assert!(!short_plain.chars().any(|c| c != '\n' && c.is_control()));

        let p0_short_block = short_plain.split("\n\n").next().unwrap();
        let p0_main_rows: Vec<&str> = p0_short_block
            .lines()
            .skip(1)
            .filter(|l| !l.starts_with("    ↳") && !l.starts_with("      ↳"))
            .collect();
        let expected_p0_cols = "syrah|feat/active-block|running;merlot|feat/working|running;-|feat/broken-q|needs fix;-|(auto #eady)|queued;syrah|feat/comp-7|completed;syrah|feat/comp-6|completed;syrah|feat/comp-5|completed;syrah|feat/comp-4|completed;syrah|feat/comp-3|completed;merlot|feat/fail-2|failed;pinot|feat/fail-1|failed;gamay|feat/pinned-parent|completed";
        assert_eq!(p0_main_rows.len(), 12);
        let mut expected_col_widths: Option<(usize, usize, usize)> = None;
        for (row, spec) in p0_main_rows.iter().zip(expected_p0_cols.split(';')) {
            let v: Vec<&str> = spec.split('|').collect();
            let (cep, branch, status) = (v[0], v[1], v[2]);
            let cep_b = row.find(cep).unwrap();
            let br_b = cep_b + cep.len() + row[cep_b + cep.len()..].find(branch).unwrap();
            let st_b = br_b + branch.len() + row[br_b + branch.len()..].find(status).unwrap();
            let w = (
                console::measure_text_width(&row[..cep_b]),
                console::measure_text_width(&row[..br_b]),
                console::measure_text_width(&row[..st_b]),
            );
            assert_eq!(w, *expected_col_widths.get_or_insert(w), "row: {row:?}");
        }

        let sr = render_plain(&p_attn, |a| {
            (a.short, a.attention, a.by) = (true, true, Some(ListGroupBy::Repo))
        });
        assert!(
            sr.contains("github.com/DataDog/web-ui\n") && sr.contains("github.com/DataDog/svc\n")
        );
        assert!(!sr.contains("github.com/DataDog/api"));

        let sh = render_plain(&all_three, |a| {
            (a.short, a.by) = (true, Some(ListGroupBy::Host))
        });
        assert!(sh.contains("devbox  [user@devbox.corp, devbox]  v0.7.0\n"));
        assert!(sh.contains("box  [user@prod-box.internal]\n"));

        // 5. All parcelles suppressed as 0-match.
        let mut only_idle = vec![p1_idle];
        let unread_args = args_with(|a| a.unread = true);
        filter_and_limit_parcelles(&mut only_idle, &unread_args).unwrap();
        let empty_out = render_inventory_with_args(&only_idle, &unread_args);
        assert_eq!(
            empty_out,
            "No matching saisonniers across registered parcelles.\n"
        );
    }
}
