use anyhow::Result;
use clap::Args;
use cli_core::{
    config::{resolve_repo_name, PathExpandContext},
    parcelle::{
        derive_local_parcelle_name, load_registered_parcelles, resolve_parcelle, ParcelleConfig,
    },
    ssh::{format_ssh_auth_required, run_ssh_background, shell_quote, SshError},
    ui::{
        color_str, AGENT_WORKING_SYMBOL, DIVERGED_SYMBOL, NEED_PULL_SYMBOL, NEED_PUSH_SYMBOL,
        UNKNOWN_UPSTREAM_SYMBOL, UPSTREAM_ONLY_SYMBOL, UP_TO_DATE_SYMBOL,
    },
    version::{compare_remote_version, is_legacy_api_stderr, VersionDrift, API_VERSION},
};
use console::{measure_text_width, pad_str, Alignment};
use git_core::{
    refs::collect_branches_status_for,
    worktree::{list_agent_markers, parse_porcelain_worktrees},
    GitRunner, SyncStatus, WorktreeHead,
};
use saisonnier::{
    commands::{reconcile_running_receipts, ExecutionContext as SaisonnierContext},
    config::EffectiveConfig as SaisonnierConfig,
    store::{format_duration, now_unix_secs, parse_iso8601_utc_secs, RunStatus, VignobleStore},
    tmux,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    thread,
};

#[derive(Args, Debug, Clone, Default)]
pub struct ListArgs {
    /// Optional parcelle name or short-name filter
    pub parcelle: Option<String>,

    /// Output machine-readable JSON
    #[arg(long = "json")]
    pub json: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetParcelle {
    pub name: String,
    pub config: ParcelleConfig,
    pub planted: bool,
    pub is_current: bool,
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
    pub is_current: bool,
    pub locked: Option<String>,
    pub marker: Option<String>,
    pub dirty: bool,
    pub attached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_run: Option<ActiveRunSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveRunSummary {
    pub run_id: String,
    #[serde(default)]
    pub task_id: String,
    #[serde(default)]
    pub title: Option<String>,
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
    #[serde(default)]
    pub duration_label: Option<String>,
    #[serde(default)]
    pub attached: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

#[derive(Debug, Deserialize, Default)]
struct RemoteStatePayload {
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    api_version: Option<u32>,
    #[serde(default)]
    worktrees: Vec<RemoteWorktreePayload>,
    #[serde(default)]
    active: Vec<ActiveRunSummary>,
    #[serde(default)]
    queued: Vec<QueuedTaskSummary>,
}

#[derive(Debug, Deserialize)]
struct RemoteWorktreePayload {
    short_name: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    head_sha: String,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    sync_status: Option<String>,
    #[serde(default)]
    is_detached: bool,
    #[serde(default)]
    is_main: bool,
    #[serde(default)]
    locked: Option<String>,
    #[serde(default)]
    marker: Option<String>,
    #[serde(default)]
    dirty: bool,
    #[serde(default)]
    attached: bool,
}

fn canonicalize_or_keep(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

fn normalize_registered_local_paths(
    parcelles: &BTreeMap<String, ParcelleConfig>,
) -> BTreeMap<String, ParcelleConfig> {
    let expand_ctx = PathExpandContext::from_env().ok();
    parcelles
        .iter()
        .map(|(name, cfg)| {
            let mut normalized = cfg.clone();
            if normalized.is_local() {
                let expanded = expand_ctx
                    .as_ref()
                    .map(|ctx| ctx.expand_path(&normalized.path))
                    .unwrap_or_else(|| PathBuf::from(&normalized.path));
                let canonical = canonicalize_or_keep(&expanded);
                normalized.path = canonical.to_string_lossy().into_owned();
            }
            (name.clone(), normalized)
        })
        .collect()
}

fn derive_implicit_current_name(
    canonical_root: &Path,
    normalized_registered: &BTreeMap<String, ParcelleConfig>,
) -> String {
    derive_local_parcelle_name(canonical_root, normalized_registered).unwrap_or_else(|_| {
        canonical_root
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("current")
            .to_string()
    })
}

/// Resolve the ordered list of parcelles to inspect from the current directory and registry.
pub fn discover_target_parcelles(
    cwd: &Path,
    registered: &BTreeMap<String, ParcelleConfig>,
    filter: Option<&str>,
    debug: bool,
) -> Result<Vec<TargetParcelle>> {
    let normalized_registered = normalize_registered_local_paths(registered);
    let cwd_git = GitRunner::new(cwd, debug);
    let cwd_main_root = cwd_git
        .main_repo_root()
        .ok()
        .map(|p| canonicalize_or_keep(&p));

    let planted_current_name = cwd_main_root.as_ref().and_then(|cur_root| {
        normalized_registered
            .iter()
            .find(|(_, cfg)| cfg.is_local() && Path::new(&cfg.path) == cur_root)
            .map(|(name, _)| name.clone())
    });

    let implicit_current = match (&cwd_main_root, &planted_current_name) {
        (Some(cur_root), None) => {
            let name = derive_implicit_current_name(cur_root, &normalized_registered);
            Some(TargetParcelle {
                name,
                config: ParcelleConfig::local(cur_root.to_string_lossy().into_owned()),
                planted: false,
                is_current: true,
            })
        }
        _ => None,
    };

    if let Some(raw_filter) = filter.map(str::trim).filter(|f| !f.is_empty()) {
        if raw_filter == "." {
            if let Some(ref cur_name) = planted_current_name {
                if let Some(cfg) = registered.get(cur_name) {
                    return Ok(vec![TargetParcelle {
                        name: cur_name.clone(),
                        config: cfg.clone(),
                        planted: true,
                        is_current: true,
                    }]);
                }
            }
            if let Some(implicit) = implicit_current {
                return Ok(vec![implicit]);
            }
            anyhow::bail!(
                "Current directory '{}' is not inside a Git repository.",
                cwd.display()
            );
        }

        if !registered.contains_key(raw_filter) {
            if let Some(implicit) = implicit_current {
                if implicit.name == raw_filter {
                    return Ok(vec![implicit]);
                }
            }
        }

        match resolve_parcelle(registered, raw_filter) {
            Ok((resolved_name, cfg)) => {
                let is_current = planted_current_name.as_deref() == Some(resolved_name);
                return Ok(vec![TargetParcelle {
                    name: resolved_name.to_string(),
                    config: cfg.clone(),
                    planted: true,
                    is_current,
                }]);
            }
            Err(err) => {
                return Err(err.into());
            }
        }
    }

    let mut targets = Vec::new();
    if let Some(implicit) = implicit_current {
        targets.push(implicit);
    } else if let Some(ref cur_name) = planted_current_name {
        if let Some(cfg) = registered.get(cur_name) {
            targets.push(TargetParcelle {
                name: cur_name.clone(),
                config: cfg.clone(),
                planted: true,
                is_current: true,
            });
        }
    }

    for (name, cfg) in registered {
        if planted_current_name.as_deref() == Some(name.as_str()) {
            continue;
        }
        targets.push(TargetParcelle {
            name: name.clone(),
            config: cfg.clone(),
            planted: true,
            is_current: false,
        });
    }

    Ok(targets)
}

/// Collect inventory across all target parcelles in parallel while preserving target order.
pub fn collect_parcelles_inventory(
    targets: &[TargetParcelle],
    process_cwd: &Path,
    debug: bool,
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
                s.spawn(move || collect_single_parcelle(target, current_wt, debug))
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
    ParcelleInventory {
        name: target.name.clone(),
        host: target.config.host.clone(),
        path: target.config.path.clone(),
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
    }
}

fn collect_single_parcelle(
    target: &TargetParcelle,
    current_worktree_root: Option<&Path>,
    debug: bool,
) -> ParcelleInventory {
    if let Some(host) = target
        .config
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        collect_remote_parcelle(target, host, debug)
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
    let local_path = PathExpandContext::from_env()
        .map(|ctx| ctx.expand_path(raw_path))
        .unwrap_or_else(|_| PathBuf::from(raw_path));

    let git = GitRunner::new(&local_path, debug);
    let main_repo_root = git.main_repo_root()?;
    let canonical_main = canonicalize_or_keep(&main_repo_root);
    let common_dir = git.git_common_dir()?;
    let config = SaisonnierConfig::load_with_parcelle(
        &canonical_main,
        Some(&canonical_main),
        target.planted.then_some(target.name.as_str()),
    )?;
    let repo_name = resolve_repo_name(&canonical_main, Some(&canonical_main))
        .unwrap_or_else(|| "repo".to_string());
    let store = VignobleStore::from_git_common_dir(&common_dir);

    let ctx = SaisonnierContext {
        git,
        main_repo_root: canonical_main.clone(),
        repo_name,
        store,
        config,
    };

    if let Ok(_lock) = ctx.store.acquire_tick_lock() {
        let _ = reconcile_running_receipts(&ctx);
    }

    let raw_porcelain = ctx.git.git(&["worktree", "list", "--porcelain"])?;
    let worktrees = parse_porcelain_worktrees(&raw_porcelain, current_worktree_root);
    let markers = list_agent_markers(&ctx.git);
    let raw_tasks = ctx.store.list_tasks().unwrap_or_default();
    let receipts = ctx.store.list_receipts().unwrap_or_default();
    let session_attachments = tmux::list_session_attachments();
    let now = now_unix_secs();

    let checked_out_branches: Vec<&str> =
        worktrees.iter().filter_map(|wt| wt.branch_name()).collect();
    let branch_statuses =
        collect_branches_status_for(&ctx.git, "origin", &checked_out_branches).unwrap_or_default();

    let queued: Vec<QueuedTaskSummary> = raw_tasks
        .into_iter()
        .map(|task| {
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
            QueuedTaskSummary {
                task_id: task.task_id,
                title: task.title,
                prompt: task.prompt,
                branch: task.branch,
                hold: task.hold,
                effective_profile,
                effective_model,
            }
        })
        .collect();

    let mut active = Vec::new();
    for receipt in receipts {
        if receipt.status != RunStatus::Running {
            continue;
        }
        let marker = markers.get(&receipt.cep).cloned();
        let elapsed_secs =
            parse_iso8601_utc_secs(&receipt.started_at).map(|s| now.saturating_sub(s));
        let duration_label = elapsed_secs.map(format_duration);
        let attached = !receipt.tmux_session.is_empty()
            && session_attachments
                .get(&receipt.tmux_session)
                .copied()
                .unwrap_or(false);
        active.push(ActiveRunSummary {
            run_id: receipt.run_id,
            task_id: receipt.task_id,
            title: receipt.title,
            cep: receipt.cep,
            branch: receipt.branch,
            profile: receipt.profile,
            model: receipt.model,
            tmux_session: receipt.tmux_session,
            marker,
            elapsed_secs,
            duration_label,
            attached,
        });
    }

    let cep_views: Vec<CepView> = worktrees
        .into_iter()
        .map(|wt| {
            let branch = wt.branch_name().map(String::from);
            let sync_status = branch
                .as_deref()
                .and_then(|b| branch_statuses.get(b))
                .map(|info| match info.status {
                    SyncStatus::UpToDate => "up_to_date".to_string(),
                    SyncStatus::NeedPush => "need_push".to_string(),
                    SyncStatus::NeedPull => "need_pull".to_string(),
                    SyncStatus::Diverged => "diverged".to_string(),
                    SyncStatus::RemoteBranch => "remote_only".to_string(),
                    SyncStatus::NoRemote => "no_remote".to_string(),
                });
            let is_detached = matches!(wt.head, WorktreeHead::Detached);
            let active_run = active.iter().find(|r| r.cep == wt.short_name).cloned();
            let marker = markers
                .get(&wt.short_name)
                .cloned()
                .or_else(|| active_run.as_ref().and_then(|r| r.marker.clone()));
            let dirty = git_core::worktree::is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(false);
            let wt_session = tmux::session_name(&ctx.repo_name, &wt.short_name);
            let attached = active_run.as_ref().is_some_and(|r| r.attached)
                || session_attachments
                    .get(&wt_session)
                    .copied()
                    .unwrap_or(false);

            CepView {
                target: format!("{}:{}", target.name, wt.short_name),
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
                dirty,
                attached,
                active_run,
            }
        })
        .collect();

    Ok(ParcelleInventory {
        name: target.name.clone(),
        host: None,
        path: canonical_main.display().to_string(),
        planted: target.planted,
        is_current: target.is_current,
        version: Some(env!("PARCELLE_VERSION").to_string()),
        api_version: Some(API_VERSION),
        version_drift: None,
        auth_required: false,
        error: None,
        active_count: active.len(),
        queued_count: queued.len(),
        worktrees: cep_views,
        active,
        queued,
    })
}

fn collect_remote_parcelle(target: &TargetParcelle, host: &str, debug: bool) -> ParcelleInventory {
    let remote_path = target.config.path.trim();
    if remote_path.is_empty() {
        return error_inventory(
            target,
            false,
            format!("Parcelle '{}' has an empty remote path.", target.name),
        );
    }

    let mut remote_cmd = String::from("vignoble api");
    if debug {
        remote_cmd.push_str(" --debug");
    }
    remote_cmd.push_str(" --cwd ");
    remote_cmd.push_str(&shell_quote(remote_path));
    remote_cmd.push_str(" -- 'GET' '/api/state'");

    let output = match run_ssh_background(host, Some(&target.name), &remote_cmd, None) {
        Ok(out) => out,
        Err(SshError::AuthRequired { .. }) => {
            return error_inventory(target, true, format_ssh_auth_required(&target.name));
        }
        Err(err) => {
            return error_inventory(target, false, err.to_string());
        }
    };

    if !output.status.success() {
        let stderr = output.stderr_lossy();
        let stdout = output.stdout_lossy();
        if is_legacy_api_stderr(&stderr) || is_legacy_api_stderr(&stdout) {
            let msg = VersionDrift::LegacyRemote
                .error_message(&target.name)
                .unwrap_or_else(|| {
                    format!(
                        "Remote vignoble is outdated — run 'vignoble update --parcelle {}'",
                        target.name
                    )
                });
            return error_inventory(target, false, msg);
        }
        for candidate in [stdout.trim(), stderr.trim()] {
            if let Ok(err_json) = serde_json::from_str::<Value>(candidate) {
                if let Some(err_msg) = err_json.get("error").and_then(Value::as_str) {
                    if !err_msg.trim().is_empty() {
                        return error_inventory(target, false, err_msg.trim().to_string());
                    }
                }
            }
        }
        let detail = if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        };
        let cmd_err = SshError::CommandFailed {
            host: host.to_string(),
            exit_code: output.status.code(),
            stderr: detail,
        };
        return error_inventory(target, false, cmd_err.to_string());
    }

    let raw_value: Value = match serde_json::from_slice(&output.stdout) {
        Ok(v) => v,
        Err(e) => {
            return error_inventory(
                target,
                false,
                format!(
                    "Invalid JSON response from remote parcelle '{}' on host '{}': {}",
                    target.name, host, e
                ),
            );
        }
    };

    let remote_version = raw_value
        .get("version")
        .and_then(Value::as_str)
        .map(str::to_string);
    let remote_api = raw_value
        .get("api_version")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok());

    let drift = compare_remote_version(
        env!("PARCELLE_VERSION"),
        API_VERSION,
        remote_version.as_deref(),
        remote_api,
    );

    if !drift.is_compatible() {
        let msg = drift.error_message(&target.name).unwrap_or_else(|| {
            format!(
                "Incompatible remote vignoble version on parcelle '{}'",
                target.name
            )
        });
        let mut inv = error_inventory(target, false, msg);
        inv.version = remote_version;
        inv.api_version = remote_api;
        return inv;
    }

    let version_drift = drift.drift_badge();
    let parsed: RemoteStatePayload = match serde_json::from_value(raw_value) {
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

    let active = parsed.active;
    let queued = parsed.queued;
    let cep_views: Vec<CepView> = parsed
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
                // Remote worktrees are never the local process working directory.
                is_current: false,
                locked: wt.locked,
                marker,
                dirty: wt.dirty,
                attached,
                active_run,
            }
        })
        .collect();

    ParcelleInventory {
        name: target.name.clone(),
        host: Some(host.to_string()),
        path: remote_path.to_string(),
        planted: target.planted,
        is_current: false,
        version: parsed.version.or(remote_version),
        api_version: parsed.api_version.or(remote_api),
        version_drift,
        auth_required: false,
        error: None,
        active_count: active.len(),
        queued_count: queued.len(),
        worktrees: cep_views,
        active,
        queued,
    }
}

struct FormattedCepRow {
    current: String,
    target: String,
    head: String,
    claim: String,
    path: String,
}

fn format_cep_row(cep: &CepView) -> FormattedCepRow {
    let current = if cep.is_current {
        color_str("@", "green")
    } else {
        " ".to_string()
    };

    let target = color_str(&cep.target, "cyan");

    let head = if let Some(branch) = &cep.branch {
        let sym = match cep.sync_status.as_deref() {
            Some("up_to_date") => color_str(UP_TO_DATE_SYMBOL.trim(), "green"),
            Some("need_push") => color_str(NEED_PUSH_SYMBOL.trim(), "orange"),
            Some("need_pull") => color_str(NEED_PULL_SYMBOL.trim(), "orange"),
            Some("diverged") => color_str(DIVERGED_SYMBOL.trim(), "red"),
            Some("remote_only") => color_str(UPSTREAM_ONLY_SYMBOL.trim(), "green"),
            Some("no_remote") | None | Some(_) => color_str(UNKNOWN_UPSTREAM_SYMBOL.trim(), "red"),
        };
        format!("{} {}", color_str(branch, "bold"), sym)
    } else if cep.is_detached {
        let short_sha = &cep.head_sha[..cep.head_sha.len().min(7)];
        color_str(&format!("(detached @ {})", short_sha), "grey")
    } else {
        color_str("(bare)", "grey")
    };

    let mut claim = if cep.is_main {
        color_str("(main)", "grey")
    } else if let Some(reason) = &cep.locked {
        if reason.is_empty() || reason == "claimed" {
            color_str("🔒 claimed", "orange")
        } else {
            color_str(&format!("🔒 claimed ({})", reason), "orange")
        }
    } else {
        color_str("available", "green")
    };

    let effective_marker = cep
        .marker
        .as_deref()
        .or_else(|| cep.active_run.as_ref().and_then(|r| r.marker.as_deref()))
        .or_else(|| cep.active_run.as_ref().map(|_| AGENT_WORKING_SYMBOL));
    if let Some(marker) = effective_marker {
        claim = format!("{} {}", claim, marker);
    }

    if let Some(run) = &cep.active_run {
        let profile_label = match run.model.as_deref() {
            Some(model) if !model.is_empty() => format!("{}:{}", run.profile, model),
            _ => run.profile.clone(),
        };
        if !profile_label.is_empty() {
            claim = format!("{} [{}]", claim, profile_label);
        }
        let attachment = if run.attached || cep.attached {
            color_str("👀 attached", "cyan")
        } else if !run.tmux_session.is_empty() {
            color_str("tmux", "grey")
        } else {
            color_str("inline", "grey")
        };
        claim = format!("{} {}", claim, attachment);
        if let Some(duration) = run
            .duration_label
            .as_deref()
            .filter(|d| !d.is_empty() && *d != "-")
        {
            claim = format!("{} {}", claim, color_str(duration, "grey"));
        }
    } else if cep.attached {
        claim = format!("{} {}", claim, color_str("👀 attached", "cyan"));
    }

    let path = color_str(&cep.path, "grey");

    FormattedCepRow {
        current,
        target,
        head,
        claim,
        path,
    }
}

fn format_parcelle_header(parcelle: &ParcelleInventory) -> String {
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

    if let Some(badge) = &parcelle.version_drift {
        header.push_str(&format!(
            "  {}",
            color_str(&format!("({})", badge), "orange")
        ));
    }

    header
}

/// Render the collected parcelle inventory as human-readable terminal text.
pub fn render_inventory_human(parcelles: &[ParcelleInventory]) -> String {
    if parcelles.is_empty() {
        return "No parcelles registered. Run 'parcelle plant .' inside a Git repository to register one.\n".to_string();
    }

    let all_rows: Vec<Vec<FormattedCepRow>> = parcelles
        .iter()
        .map(|p| p.worktrees.iter().map(format_cep_row).collect())
        .collect();

    let target_width = all_rows
        .iter()
        .flatten()
        .map(|r| measure_text_width(&r.target))
        .max()
        .unwrap_or(0);
    let head_width = all_rows
        .iter()
        .flatten()
        .map(|r| measure_text_width(&r.head))
        .max()
        .unwrap_or(0);
    let claim_width = all_rows
        .iter()
        .flatten()
        .map(|r| measure_text_width(&r.claim))
        .max()
        .unwrap_or(0);

    let mut out = String::new();
    for (idx, (parcelle, rows)) in parcelles.iter().zip(all_rows.iter()).enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format_parcelle_header(parcelle));
        out.push('\n');

        if let Some(err) = &parcelle.error {
            let colored_err = if parcelle.auth_required {
                color_str(err, "orange")
            } else {
                color_str(err, "red")
            };
            out.push_str(&format!("  {}\n", colored_err));
            continue;
        }

        for row in rows {
            out.push_str(&format!(
                "  {} {}  {}  {}  {}\n",
                row.current,
                pad_str(&row.target, target_width, Alignment::Left, None),
                pad_str(&row.head, head_width, Alignment::Left, None),
                pad_str(&row.claim, claim_width, Alignment::Left, None),
                row.path,
            ));
        }
    }

    out
}

pub fn execute(args: &ListArgs, debug: bool) -> Result<()> {
    let cwd = env::current_dir()?;
    let expand_ctx = PathExpandContext::from_env()?;
    let registered = load_registered_parcelles(&expand_ctx)?;
    let targets = discover_target_parcelles(&cwd, &registered, args.parcelle.as_deref(), debug)?;
    let parcelles = collect_parcelles_inventory(&targets, &cwd, debug);

    if args.json {
        let envelope = ParcelleListResponse {
            version: env!("PARCELLE_VERSION").to_string(),
            api_version: API_VERSION,
            parcelles,
        };
        println!("{}", serde_json::to_string_pretty(&envelope)?);
        return Ok(());
    }

    print!("{}", render_inventory_human(&parcelles));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command as StdCommand;
    use tempfile::tempdir;

    fn init_git_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        let run_git = |args: &[&str]| {
            let out = StdCommand::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(out.status.success());
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.email", "test@example.com"]);
        run_git(&["config", "user.name", "Test User"]);
        run_git(&["commit", "--allow-empty", "-m", "initial"]);
    }

    #[test]
    fn test_discover_target_parcelles_includes_unplanted_current_repo_first() {
        let tmp = tempdir().unwrap();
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

        let targets = discover_target_parcelles(&unplanted_repo, &registered, None, false).unwrap();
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

        let targets = discover_target_parcelles(&planted_repo, &registered, None, false).unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].name, "web-ui");
        assert!(targets[0].planted);
        assert!(targets[0].is_current);
        assert_eq!(targets[1].name, "devbox/api");
        assert!(!targets[1].is_current);

        let filtered =
            discover_target_parcelles(&planted_repo, &registered, Some("api"), false).unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "devbox/api");

        let dot_planted =
            discover_target_parcelles(&planted_repo, &registered, Some("."), false).unwrap();
        assert_eq!(dot_planted.len(), 1);
        assert_eq!(dot_planted[0].name, "web-ui");
        assert!(dot_planted[0].planted);
        assert!(dot_planted[0].is_current);
    }

    #[test]
    fn test_discover_target_parcelles_exact_implicit_name_precedes_remote_suffix_and_dot_outside_repo_errors(
    ) {
        let tmp = tempdir().unwrap();
        let unplanted_web_ui = tmp.path().join("web-ui");
        let non_git_dir = tmp.path().join("not-a-repo");
        init_git_repo(&unplanted_web_ui);
        fs::create_dir_all(&non_git_dir).unwrap();

        let mut registered = BTreeMap::new();
        registered.insert(
            "devbox/web-ui".to_string(),
            ParcelleConfig::remote("user@devbox", "/srv/web-ui"),
        );

        let exact_implicit =
            discover_target_parcelles(&unplanted_web_ui, &registered, Some("web-ui"), false)
                .unwrap();
        assert_eq!(exact_implicit.len(), 1);
        assert_eq!(exact_implicit[0].name, "web-ui");
        assert!(!exact_implicit[0].planted);
        assert!(exact_implicit[0].is_current);

        let dot_unplanted =
            discover_target_parcelles(&unplanted_web_ui, &registered, Some("."), false).unwrap();
        assert_eq!(dot_unplanted.len(), 1);
        assert_eq!(dot_unplanted[0].name, "web-ui");
        assert!(!dot_unplanted[0].planted);
        assert!(dot_unplanted[0].is_current);

        let dot_outside_err =
            discover_target_parcelles(&non_git_dir, &registered, Some("."), false).unwrap_err();
        assert!(dot_outside_err
            .to_string()
            .contains("is not inside a Git repository"));

        assert_eq!(
            render_inventory_human(&[]),
            "No parcelles registered. Run 'parcelle plant .' inside a Git repository to register one.\n"
        );
    }
}
