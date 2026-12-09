use super::{
    dispatch_parcelle_api_with_ssh,
    http::{build_remote_api_endpoint, HttpRequest},
    rpc::reject_remote_inline_body,
    state::{
        collect_app_state, collect_parcelles_response, collect_run_detail,
        resolve_request_parcelle, ParcelleEntryView, ResolvedParcelleTarget,
    },
    ServerState,
};
use anyhow::{bail, Context, Result};
use cli_core::{
    parcelle::{
        derive_local_parcelle_name, find_local_parcelle_name, load_registered_parcelles,
        normalize_registered_local_paths, upsert_parcelle_in_toml_file, validate_parcelle_name,
        writable_parcelles_toml_path, ParcelleConfig,
    },
    repo_url::normalize_repo_url,
    ssh::{format_ssh_auth_required, SshError},
    update::UpdateArgs,
    version::API_VERSION,
};
use git_core::GitRunner;
use saisonnier::{
    commands::{
        cancel::{self, CancelArgs},
        clean::{self, CleanArgs},
        edit::{self, EditArgs},
        enqueue::{self, EnqueueArgs},
        hold::{self, HoldArgs, UnholdArgs},
        label::{self, LabelArgs},
        reconcile_running_receipts,
        resume::{self, ResumeArgs},
        tick::{self, TickArgs},
        ExecutionContext as SaisonnierContext,
    },
    store::{
        format_unix_millis_iso8601_utc, now_unix_secs, parse_iso8601_utc_secs, parse_label_spec,
        validate_label_map, Labels, RunStatus,
    },
    tmux,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    ffi::OsStr,
    sync::{Arc, Mutex},
};

#[derive(Debug, Deserialize, Default)]
struct PlantParcelleRequest {
    name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct EnqueueRequest {
    title: Option<String>,
    prompt: String,
    branch: Option<String>,
    base: Option<String>,
    profile: Option<String>,
    model: Option<String>,
    #[serde(default)]
    labels: Option<Labels>,
    #[serde(default)]
    label: Vec<String>,
    #[serde(default)]
    specs: Vec<String>,
    #[serde(default)]
    hold: bool,
    #[serde(default)]
    no_tick: bool,
    #[serde(default)]
    inline: bool,
}

#[derive(Debug, Deserialize)]
struct UpdateTaskRequest {
    title: Option<String>,
    prompt: Option<String>,
    branch: Option<String>,
    base: Option<String>,
    profile: Option<String>,
    model: Option<String>,
    hold: Option<bool>,
    #[serde(default)]
    labels: Option<Labels>,
    #[serde(default)]
    label: Vec<String>,
    #[serde(default)]
    specs: Vec<String>,
    #[serde(default)]
    no_tick: bool,
    #[serde(default)]
    tick: bool,
    #[serde(default)]
    inline: bool,
}

#[derive(Debug, Deserialize, Default)]
struct UpdateRunRequest {
    title: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct HoldTaskRequest {
    #[serde(default)]
    no_tick: bool,
    #[serde(default)]
    inline: bool,
}

#[derive(Debug, Deserialize, Default)]
struct HoldRunRequest {
    #[serde(default)]
    now: bool,
    timeout: Option<u64>,
    #[serde(default)]
    no_tick: bool,
    #[serde(default)]
    inline: bool,
}

#[derive(Debug, Deserialize, Default)]
struct UpdateLabelsRequest {
    #[serde(default)]
    labels: Option<Labels>,
    #[serde(default)]
    specs: Vec<String>,
    #[serde(default)]
    label: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
struct CancelRequest {
    #[serde(default)]
    release: bool,
    #[serde(default, alias = "keep_cep")]
    no_release: bool,
    #[serde(default)]
    no_tick: bool,
}

#[derive(Debug, Deserialize, Default)]
struct CleanRequest {
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    all: bool,
    #[serde(default)]
    force: bool,
    #[serde(default, alias = "label")]
    filter: Vec<String>,
}

#[derive(Debug, Deserialize, Default)]
struct TickRequest {
    model: Option<String>,
    #[serde(default)]
    inline: bool,
}

#[derive(Debug, Deserialize, Default)]
struct ResumeRequest {
    title: Option<String>,
    model: Option<String>,
    follow_up_prompt: Option<String>,
    mode: Option<String>,
    branch_action: Option<String>,
    new_branch: Option<String>,
    #[serde(default)]
    no_tick: bool,
    #[serde(default)]
    inline: bool,
}

#[derive(Debug, Deserialize, Default)]
struct CreateWorktreeRequest {
    name: Option<String>,
    branch: Option<String>,
    base: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct ReleaseWorktreeRequest {
    #[serde(default)]
    force: bool,
    #[serde(default)]
    keep_branch: bool,
    #[serde(default)]
    no_tick: bool,
}

#[derive(Debug, Deserialize)]
struct MainWorktreePoolRequest {
    enabled: bool,
    #[serde(default)]
    inline: bool,
}

fn handle_plant_current_parcelle(req: &HttpRequest, state: &ServerState) -> Result<Value> {
    let body: PlantParcelleRequest = if req.body.is_empty() {
        PlantParcelleRequest::default()
    } else {
        serde_json::from_slice(&req.body).context("Invalid JSON body for parcelle plant")?
    };

    let git = GitRunner::new(&state.cwd, state.debug);
    let main_root = git
        .main_repo_root()
        .context("Current working directory is not inside a Git repository")?;
    let repo_root = main_root.canonicalize().unwrap_or(main_root);

    let expand_ctx = state.path_expand_context()?;
    let registered = load_registered_parcelles(&expand_ctx)?;
    let normalized_registered = normalize_registered_local_paths(&registered, &expand_ctx);

    let name = match clean_opt(body.name) {
        Some(custom_name) => {
            validate_parcelle_name(&custom_name)?;
            custom_name
        }
        None => {
            if let Some(existing_name) =
                find_local_parcelle_name(&normalized_registered, &repo_root)
            {
                existing_name
            } else {
                derive_local_parcelle_name(&repo_root, &normalized_registered)?
            }
        }
    };

    let existing_cfg = registered.get(&name);
    let has_existing_repo = existing_cfg
        .and_then(|c| c.repo.as_deref())
        .is_some_and(|r| !r.trim().is_empty());
    let repo = if has_existing_repo {
        None
    } else {
        git.git(&["remote", "get-url", "origin"])
            .ok()
            .and_then(|url| normalize_repo_url(&url))
            .map(|k| k.0)
    };

    let parcelles_path = writable_parcelles_toml_path(&expand_ctx);
    let mut cfg = ParcelleConfig::local(repo_root.to_string_lossy().into_owned());
    cfg.repo = repo.clone();
    upsert_parcelle_in_toml_file(&parcelles_path, &name, &cfg)?;

    let updated = collect_parcelles_response(state)?;
    let planted_entry = updated
        .parcelles
        .iter()
        .find(|p| p.id == name)
        .cloned()
        .unwrap_or_else(|| {
            let mut merged_cfg = existing_cfg.cloned().unwrap_or_else(|| cfg.clone());
            if merged_cfg.repo.is_none() {
                merged_cfg.repo = repo;
            }
            let host_key = merged_cfg.host_key().0;
            let repo_key = merged_cfg.repo_key();
            let repo_key_is_dirname_fallback = repo_key.is_dirname_fallback();
            ParcelleEntryView {
                id: name.clone(),
                name: name.clone(),
                host: None,
                path: repo_root.display().to_string(),
                host_key,
                repo_key: repo_key.0,
                repo_key_is_dirname_fallback,
                is_current: true,
                planted: true,
                is_remote: false,
                version: Some(crate::VERSION.to_string()),
                api_version: Some(API_VERSION),
                version_drift: None,
            }
        });

    Ok(json!({
        "ok": true,
        "name": name,
        "parcelle": planted_entry,
        "parcelles": updated.parcelles,
        "default_parcelle": updated.default_parcelle,
        "message": format!("Planted parcelle '{}' at {}", name, repo_root.display()),
    }))
}

struct HostUpdateGuard {
    updating_hosts: Arc<Mutex<HashSet<String>>>,
    host_key: String,
}

impl HostUpdateGuard {
    fn acquire(updating_hosts: &Arc<Mutex<HashSet<String>>>, host_key: &str) -> Result<Self> {
        let mut active = updating_hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !active.insert(host_key.to_string()) {
            bail!("An update for host '{}' is already in progress.", host_key);
        }
        Ok(Self {
            updating_hosts: Arc::clone(updating_hosts),
            host_key: host_key.to_string(),
        })
    }
}

impl Drop for HostUpdateGuard {
    fn drop(&mut self) {
        let mut active = self
            .updating_hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        active.remove(&self.host_key);
    }
}

fn handle_update_host(raw_host_key: &str, state: &ServerState) -> Result<Value> {
    let requested_host = raw_host_key.trim();
    if requested_host.is_empty() {
        bail!("Invalid host key: value cannot be empty.");
    }
    if requested_host == "local" {
        bail!("Unknown remote host 'local': run 'vignoble update' locally.");
    }

    let expand_ctx = state
        .path_expand_context()
        .map_err(|_| anyhow::anyhow!("Could not load registered hosts"))?;
    let registered = load_registered_parcelles(&expand_ctx)
        .map_err(|_| anyhow::anyhow!("Could not load registered hosts"))?;
    let targets = crate::collect_unique_remote_hosts(&registered);
    let Some(target) = targets.iter().find(|t| t.host_key == requested_host) else {
        bail!("Unknown host '{}'.", requested_host);
    };

    let _guard = HostUpdateGuard::acquire(&state.updating_hosts, &target.host_key)?;
    let update_args = UpdateArgs {
        yes: true,
        ..Default::default()
    };
    let output = match crate::update_remote_host_with_ssh(
        target,
        &update_args,
        state.ssh_program.as_deref(),
        state.ssh_control_dir.as_deref(),
    ) {
        Ok(out) => out,
        Err(SshError::AuthRequired { .. }) => {
            let first_parcelle = target
                .parcelles
                .first()
                .map(String::as_str)
                .unwrap_or(&target.host_key);
            bail!("{}", format_ssh_auth_required(first_parcelle));
        }
        Err(err) => return Err(err.into()),
    };

    let stdout = output.stdout_lossy().trim().to_string();
    let stderr = output.stderr_lossy().trim().to_string();
    let detail = if !stdout.is_empty() {
        stdout.lines().last().unwrap_or(&stdout).trim().to_string()
    } else if !stderr.is_empty() {
        stderr.lines().last().unwrap_or(&stderr).trim().to_string()
    } else {
        String::new()
    };
    let message = if detail.is_empty() {
        format!("Updated host '{}'", target.host_key)
    } else {
        format!("Updated host '{}': {}", target.host_key, detail)
    };

    Ok(json!({
        "ok": true,
        "host_key": target.host_key,
        "host": target.host,
        "parcelles": target.parcelles,
        "version": crate::VERSION,
        "output": stdout,
        "message": message,
    }))
}

pub(super) fn dispatch_api(
    req: &HttpRequest,
    api_segments: &[&str],
    state: &ServerState,
) -> Result<Value> {
    match (req.method.as_str(), api_segments) {
        ("GET", ["parcelles"]) => {
            return Ok(serde_json::to_value(collect_parcelles_response(state)?)?)
        }
        ("POST", ["parcelles", "plant"]) => return handle_plant_current_parcelle(req, state),
        ("POST", ["hosts", host_key, "update"]) => return handle_update_host(host_key, state),
        _ => {}
    }

    match resolve_request_parcelle(req, state)? {
        ResolvedParcelleTarget::Local(local_state) => {
            dispatch_local_api(req, api_segments, &local_state)
        }
        ResolvedParcelleTarget::Remote { name, config } => {
            reject_remote_inline_body(&req.body, &name)?;
            let remote_endpoint = build_remote_api_endpoint(api_segments, &req.query);
            dispatch_parcelle_api_with_ssh(
                &config,
                &name,
                &req.method,
                &remote_endpoint,
                &req.body,
                state.debug,
                state.ssh_program.as_deref(),
                state.ssh_control_dir.as_deref(),
            )
        }
    }
}

fn dispatch_local_api(
    req: &HttpRequest,
    api_segments: &[&str],
    state: &ServerState,
) -> Result<Value> {
    let tmux_bin = state.tmux_bin();
    match (req.method.as_str(), api_segments) {
        ("GET", ["state"]) => {
            let ctx = state.build_saisonnier_context()?;
            Ok(serde_json::to_value(collect_app_state(&ctx, tmux_bin)?)?)
        }
        ("POST", ["tasks"]) => {
            let body: EnqueueRequest =
                serde_json::from_slice(&req.body).context("Invalid JSON body for enqueue")?;
            let mut ctx = state.build_saisonnier_context()?;
            handle_enqueue(&mut ctx, body, tmux_bin)
        }
        ("PUT", ["tasks", task_id]) | ("PATCH", ["tasks", task_id]) => {
            let body: UpdateTaskRequest =
                serde_json::from_slice(&req.body).context("Invalid JSON body for task edit")?;
            let ctx = state.build_saisonnier_context()?;
            handle_edit_task(&ctx, task_id, body, tmux_bin)
        }
        ("POST", ["tasks", task_id, "labels"])
        | ("PATCH", ["tasks", task_id, "labels"])
        | ("PUT", ["tasks", task_id, "labels"]) => {
            let body: UpdateLabelsRequest =
                serde_json::from_slice(&req.body).context("Invalid JSON body for task labels")?;
            let ctx = state.build_saisonnier_context()?;
            handle_update_task_labels(&ctx, task_id, body, tmux_bin)
        }
        ("POST", ["tasks", task_id, "hold"]) => {
            let ctx = state.build_saisonnier_context()?;
            hold::execute_hold(
                &ctx,
                &HoldArgs {
                    targets: vec![(*task_id).to_string()],
                    ..Default::default()
                },
            )?;
            Ok(json!({
                "ok": true,
                "message": format!("Held task {}", task_id),
                "state": collect_app_state(&ctx, tmux_bin)?,
            }))
        }
        ("POST", ["tasks", task_id, "unhold"]) => {
            let body: HoldTaskRequest = if req.body.is_empty() {
                HoldTaskRequest::default()
            } else {
                serde_json::from_slice(&req.body).unwrap_or_default()
            };
            let ctx = state.build_saisonnier_context()?;
            let inline = body.inline || !tmux::is_tmux_program_available(tmux_bin);
            hold::execute_unhold(
                &ctx,
                &UnholdArgs {
                    targets: vec![(*task_id).to_string()],
                    filter: Vec::new(),
                    no_tick: true,
                    inline,
                    parcelle: None,
                },
            )?;
            let outcome = if !body.no_tick {
                Some(tick::execute_with_outcome(
                    &ctx,
                    &TickArgs {
                        model: None,
                        parcelle: None,
                        inline,
                    },
                )?)
            } else {
                None
            };
            let app_state = collect_app_state(&ctx, tmux_bin)?;
            let message = match (!body.no_tick)
                .then(|| find_task_skip_reason(task_id, outcome.as_ref(), &app_state))
                .flatten()
            {
                Some((id, reason)) => {
                    format!(
                        "Unheld task {} (Task {} could not start: {})",
                        id, id, reason
                    )
                }
                None => format!("Unheld task {}", task_id),
            };
            Ok(json!({
                "ok": true,
                "message": message,
                "state": app_state,
            }))
        }
        ("DELETE", ["tasks", task_id]) => {
            let ctx = state.build_saisonnier_context()?;
            cancel::execute(
                &ctx,
                &CancelArgs {
                    targets: vec![(*task_id).to_string()],
                    ..Default::default()
                },
            )?;
            Ok(json!({
                "ok": true,
                "message": format!("Removed queued task {}", task_id),
                "state": collect_app_state(&ctx, tmux_bin)?,
            }))
        }
        ("POST", ["tasks", task_id, "run-now"]) | ("POST", ["tasks", task_id, "run"]) => {
            let ctx = state.build_saisonnier_context()?;
            handle_run_task_now(&ctx, task_id, tmux_bin)
        }
        ("GET", ["runs", run_id]) => {
            let ctx = state.build_saisonnier_context()?;
            let mark_seen = req
                .query
                .get("mark_seen")
                .map(|v| v != "false" && v != "0")
                .unwrap_or(true);
            let detail = collect_run_detail(&ctx, run_id, mark_seen, tmux_bin)?;
            Ok(serde_json::to_value(detail)?)
        }
        ("POST", ["runs", run_id, "seen"]) => {
            let ctx = state.build_saisonnier_context()?;
            let mut receipt = ctx
                .store
                .find_receipt(run_id)?
                .ok_or_else(|| anyhow::anyhow!("No run receipt found matching '{}'", run_id))?;
            let seen = req
                .query
                .get("seen")
                .map(|v| v != "false" && v != "0")
                .unwrap_or(true);
            receipt.seen = seen;
            ctx.store.write_receipt(&receipt)?;
            Ok(json!({
                "ok": true,
                "receipt": receipt,
                "state": collect_app_state(&ctx, tmux_bin)?,
            }))
        }
        ("PATCH", ["runs", run_id])
        | ("PUT", ["runs", run_id])
        | ("POST", ["runs", run_id, "title"])
        | ("PATCH", ["runs", run_id, "title"])
        | ("PUT", ["runs", run_id, "title"]) => {
            let body: UpdateRunRequest =
                serde_json::from_slice(&req.body).context("Invalid JSON body for run edit")?;
            let ctx = state.build_saisonnier_context()?;
            handle_edit_run(&ctx, run_id, body, tmux_bin)
        }
        ("POST", ["runs", run_id, "labels"])
        | ("PATCH", ["runs", run_id, "labels"])
        | ("PUT", ["runs", run_id, "labels"]) => {
            let body: UpdateLabelsRequest =
                serde_json::from_slice(&req.body).context("Invalid JSON body for run labels")?;
            let ctx = state.build_saisonnier_context()?;
            handle_update_run_labels(&ctx, run_id, body, tmux_bin)
        }
        ("POST", ["runs", run_id, "hold"]) | ("POST", ["runs", run_id, "pause"]) => {
            let body: HoldRunRequest = if req.body.is_empty() {
                HoldRunRequest::default()
            } else {
                serde_json::from_slice(&req.body).context("Invalid JSON body for run hold")?
            };
            let ctx = state.build_saisonnier_context()?;
            let mut hold_args = HoldArgs {
                targets: vec![(*run_id).to_string()],
                now: body.now,
                no_tick: true,
                ..Default::default()
            };
            if let Some(timeout) = body.timeout {
                hold_args.timeout = timeout;
            }
            hold::execute_hold(&ctx, &hold_args)?;
            if !body.no_tick {
                tick::execute(
                    &ctx,
                    &TickArgs {
                        model: None,
                        parcelle: None,
                        inline: body.inline || !tmux::is_tmux_program_available(tmux_bin),
                    },
                )?;
            }
            Ok(json!({
                "ok": true,
                "message": format!("Paused run {}", run_id),
                "state": collect_app_state(&ctx, tmux_bin)?,
            }))
        }
        ("POST", ["runs", run_id, "cancel"]) => {
            let body: CancelRequest = if req.body.is_empty() {
                CancelRequest::default()
            } else {
                serde_json::from_slice(&req.body).unwrap_or_default()
            };
            let ctx = state.build_saisonnier_context()?;
            cancel::execute(
                &ctx,
                &CancelArgs {
                    targets: vec![(*run_id).to_string()],
                    filter: Vec::new(),
                    no_release: body.no_release,
                    release: body.release,
                    no_tick: body.no_tick,
                    parcelle: None,
                },
            )?;
            Ok(json!({
                "ok": true,
                "message": format!("Cancelled run {}", run_id),
                "state": collect_app_state(&ctx, tmux_bin)?,
            }))
        }
        ("POST", ["runs", run_id, "resume"]) => {
            let body: ResumeRequest = if req.body.is_empty() {
                ResumeRequest::default()
            } else {
                serde_json::from_slice(&req.body).unwrap_or_default()
            };
            let mut ctx = state.build_saisonnier_context()?;
            handle_resume_run(&mut ctx, run_id, body, tmux_bin)
        }
        ("POST", ["clean"]) => {
            let body: CleanRequest = if req.body.is_empty() {
                CleanRequest::default()
            } else {
                serde_json::from_slice(&req.body)
                    .context("Invalid JSON body for POST /api/clean")?
            };
            let ctx = state.build_saisonnier_context()?;
            clean::execute(
                &ctx,
                &CleanArgs {
                    ids: body.ids.clone(),
                    completed: body.ids.is_empty() && !body.all,
                    all: body.all,
                    force: body.force,
                    filter: body.filter.clone(),
                    parcelle: None,
                },
            )?;
            Ok(json!({
                "ok": true,
                "message": "Cleaned finished run receipts",
                "state": collect_app_state(&ctx, tmux_bin)?,
            }))
        }
        ("POST", ["tick"]) => {
            let body: TickRequest = if req.body.is_empty() {
                TickRequest::default()
            } else {
                serde_json::from_slice(&req.body).unwrap_or_default()
            };
            let model = validate_safe_token_opt("model", body.model)?;
            let ctx = state.build_saisonnier_context()?;
            let outcome = tick::execute_with_outcome(
                &ctx,
                &TickArgs {
                    model,
                    parcelle: None,
                    inline: body.inline || !tmux::is_tmux_program_available(tmux_bin),
                },
            )?;
            let app_state = collect_app_state(&ctx, tmux_bin)?;
            let message = format_tick_message(&outcome, &app_state);
            Ok(json!({
                "ok": true,
                "message": message,
                "state": app_state,
            }))
        }
        ("POST", ["worktrees"]) => {
            let body: CreateWorktreeRequest = if req.body.is_empty() {
                CreateWorktreeRequest::default()
            } else {
                serde_json::from_slice(&req.body).unwrap_or_default()
            };
            let name = clean_opt(body.name);
            if let Some(ref explicit_name) = name {
                cep::commands::create::validate_worktree_name(explicit_name)?;
            }
            let branch = validate_safe_token_opt("branch", body.branch)?;
            let base = validate_safe_token_opt("base", body.base)?;
            let cep_ctx = state.build_cep_context()?;
            cep::commands::create::execute(
                &cep_ctx,
                &cep::commands::create::CreateArgs {
                    name,
                    parcelle: None,
                    branch,
                    base,
                    claim: false,
                    reason: None,
                },
            )?;
            let ctx = state.build_saisonnier_context()?;
            Ok(json!({
                "ok": true,
                "message": "Created new cep worktree",
                "state": collect_app_state(&ctx, tmux_bin)?,
            }))
        }
        ("POST", ["worktrees", "main-pool"]) => {
            let body: MainWorktreePoolRequest = serde_json::from_slice(&req.body)
                .context("Invalid JSON body for POST /api/worktrees/main-pool")?;
            let ctx = state.build_saisonnier_context()?;
            git_core::worktree::set_use_main_worktree_config(&ctx.git, body.enabled)?;
            if body.enabled {
                let _ = tick::execute(
                    &ctx,
                    &TickArgs {
                        model: None,
                        parcelle: None,
                        inline: body.inline || !tmux::is_tmux_program_available(tmux_bin),
                    },
                );
            }
            let message = if body.enabled {
                "Enabled main worktree pool fallback (cep.use-main-worktree = true)"
            } else {
                "Disabled main worktree pool fallback (cep.use-main-worktree = false)"
            };
            Ok(json!({
                "ok": true,
                "message": message,
                "state": collect_app_state(&ctx, tmux_bin)?,
            }))
        }
        ("POST", ["worktrees", name, "release"]) => {
            let body: ReleaseWorktreeRequest = if req.body.is_empty() {
                ReleaseWorktreeRequest::default()
            } else {
                serde_json::from_slice(&req.body).unwrap_or_default()
            };
            let cep_ctx = state.build_cep_context()?;
            cep::commands::release::execute(
                &cep_ctx,
                &cep::commands::release::ReleaseArgs {
                    target: Some((*name).to_string()),
                    parcelle: None,
                    keep_branch: body.keep_branch,
                    no_tick: body.no_tick,
                    force: body.force,
                },
            )?;
            let ctx = state.build_saisonnier_context()?;
            Ok(json!({
                "ok": true,
                "message": format!("Released worktree {}", name),
                "state": collect_app_state(&ctx, tmux_bin)?,
            }))
        }
        _ => bail!("Unknown API endpoint: {} {}", req.method, req.path),
    }
}

fn handle_enqueue(
    ctx: &mut SaisonnierContext,
    body: EnqueueRequest,
    tmux_bin: &OsStr,
) -> Result<Value> {
    let branch = validate_safe_token_opt("branch", body.branch)?;
    let base = validate_safe_token_opt("base", body.base)?;
    let profile = validate_safe_token_opt("profile", body.profile)?;
    let model = validate_safe_token_opt("model", body.model)?;

    if profile.is_none() {
        ctx.config.default_profile_or_err()?;
    }

    let replace_labels = body.labels.as_ref().map(validate_label_map).transpose()?;
    let mut label_specs = Vec::new();
    for spec in body.label.iter().chain(body.specs.iter()) {
        parse_label_spec(spec)?;
        label_specs.push(spec.clone());
    }

    let inline = body.inline || !tmux::is_tmux_program_available(tmux_bin);
    enqueue::execute(
        ctx,
        &EnqueueArgs {
            prompt_arg: None,
            prompt: Some(body.prompt),
            file: None,
            title: body.title,
            branch,
            base,
            profile,
            model,
            continue_from: None,
            replace_labels,
            label: label_specs,
            hold: body.hold,
            parcelle: None,
            no_tick: true,
            inline,
        },
    )?;

    let message = if !body.no_tick && !body.hold {
        match tick::execute(
            ctx,
            &TickArgs {
                parcelle: None,
                inline,
                model: None,
            },
        ) {
            Ok(()) => "Enqueued task".to_string(),
            Err(err) => format!("Enqueued task (tick warning: {})", err),
        }
    } else {
        "Enqueued task".to_string()
    };

    Ok(json!({
        "ok": true,
        "message": message,
        "state": collect_app_state(ctx, tmux_bin)?,
    }))
}

fn handle_edit_task(
    ctx: &SaisonnierContext,
    task_id: &str,
    body: UpdateTaskRequest,
    tmux_bin: &OsStr,
) -> Result<Value> {
    let branch = validate_edit_token_opt("branch", body.branch)?;
    let base = validate_edit_token_opt("base", body.base)?;
    let profile = validate_edit_token_opt("profile", body.profile)?;
    let model = validate_edit_token_opt("model", body.model)?;

    let validated_labels = body.labels.as_ref().map(validate_label_map).transpose()?;
    let mut extra_specs = Vec::new();
    for spec in body.label.iter().chain(body.specs.iter()) {
        parse_label_spec(spec)?;
        extra_specs.push(spec.clone());
    }

    let has_field_edits = body.title.is_some()
        || body.prompt.is_some()
        || branch.is_some()
        || base.is_some()
        || profile.is_some()
        || model.is_some()
        || body.hold.is_some();
    let has_label_edits = validated_labels.is_some() || !extra_specs.is_empty();

    if !has_field_edits && !has_label_edits {
        bail!(
            "Provide at least one field or label to update task '{}'",
            task_id
        );
    }

    let inline = body.inline || !tmux::is_tmux_program_available(tmux_bin);
    edit::execute(
        ctx,
        &EditArgs {
            id: Some(task_id.to_string()),
            filter: Vec::new(),
            title: body.title,
            prompt: body.prompt,
            file: None,
            branch,
            base,
            profile,
            model,
            replace_labels: validated_labels,
            label: extra_specs,
            hold: body.hold == Some(true),
            unhold: body.hold == Some(false),
            no_tick: body.no_tick,
            inline,
            parcelle: None,
        },
    )?;

    if body.tick {
        tick::execute(
            ctx,
            &TickArgs {
                model: None,
                parcelle: None,
                inline,
            },
        )?;
    }

    Ok(json!({
        "ok": true,
        "message": format!("Updated task {}", task_id),
        "state": collect_app_state(ctx, tmux_bin)?,
    }))
}

fn handle_edit_run(
    ctx: &SaisonnierContext,
    run_id: &str,
    body: UpdateRunRequest,
    tmux_bin: &OsStr,
) -> Result<Value> {
    if body.title.is_none() {
        bail!("Provide 'title' to update run '{}'", run_id);
    }

    let target = ctx
        .store
        .find_receipt(run_id)?
        .ok_or_else(|| anyhow::anyhow!("No run receipt found matching '{}'", run_id))?;

    edit::execute(
        ctx,
        &EditArgs {
            id: Some(target.run_id.clone()),
            title: body.title,
            ..Default::default()
        },
    )?;

    let receipt = ctx
        .store
        .find_receipt(&target.run_id)?
        .ok_or_else(|| anyhow::anyhow!("No run receipt found matching '{}'", target.run_id))?;

    Ok(json!({
        "ok": true,
        "message": format!("Updated title on run {}", receipt.run_id),
        "receipt": receipt,
        "state": collect_app_state(ctx, tmux_bin)?,
    }))
}

fn handle_update_task_labels(
    ctx: &SaisonnierContext,
    task_id: &str,
    body: UpdateLabelsRequest,
    tmux_bin: &OsStr,
) -> Result<Value> {
    let validated_labels = body.labels.as_ref().map(validate_label_map).transpose()?;
    let mut specs = Vec::new();
    for spec in body.specs.iter().chain(body.label.iter()) {
        parse_label_spec(spec)?;
        specs.push(spec.clone());
    }
    if validated_labels.is_none() && specs.is_empty() {
        bail!("Provide 'labels' or 'specs' to update task labels");
    }

    let target = ctx
        .store
        .find_task(task_id)?
        .ok_or_else(|| anyhow::anyhow!("No queued task found matching '{}'", task_id))?;

    label::execute(
        ctx,
        &LabelArgs {
            targets: vec![target.task_id.clone()],
            filter: Vec::new(),
            replace_labels: validated_labels,
            label: specs,
            parcelle: None,
            specs: Vec::new(),
        },
    )?;

    let task = ctx
        .store
        .find_task(&target.task_id)?
        .ok_or_else(|| anyhow::anyhow!("No queued task found matching '{}'", target.task_id))?;

    Ok(json!({
        "ok": true,
        "message": format!("Updated labels on task {}", task.task_id),
        "task": task,
        "state": collect_app_state(ctx, tmux_bin)?,
    }))
}

fn handle_update_run_labels(
    ctx: &SaisonnierContext,
    run_id: &str,
    body: UpdateLabelsRequest,
    tmux_bin: &OsStr,
) -> Result<Value> {
    let validated_labels = body.labels.as_ref().map(validate_label_map).transpose()?;
    let mut specs = Vec::new();
    for spec in body.specs.iter().chain(body.label.iter()) {
        parse_label_spec(spec)?;
        specs.push(spec.clone());
    }
    if validated_labels.is_none() && specs.is_empty() {
        bail!("Provide 'labels' or 'specs' to update run labels");
    }

    let target = ctx
        .store
        .find_receipt(run_id)?
        .ok_or_else(|| anyhow::anyhow!("No run receipt found matching '{}'", run_id))?;

    label::execute(
        ctx,
        &LabelArgs {
            targets: vec![target.run_id.clone()],
            filter: Vec::new(),
            replace_labels: validated_labels,
            label: specs,
            parcelle: None,
            specs: Vec::new(),
        },
    )?;

    let receipt = ctx
        .store
        .find_receipt(&target.run_id)?
        .ok_or_else(|| anyhow::anyhow!("No run receipt found matching '{}'", target.run_id))?;

    Ok(json!({
        "ok": true,
        "message": format!("Updated labels on run {}", receipt.run_id),
        "receipt": receipt,
        "state": collect_app_state(ctx, tmux_bin)?,
    }))
}

fn handle_run_task_now(ctx: &SaisonnierContext, task_id: &str, tmux_bin: &OsStr) -> Result<Value> {
    let target_task_id = {
        let _lock = ctx.store.acquire_tick_lock()?;
        let Some(mut task) = ctx.store.find_task(task_id)? else {
            bail!("No queued task found matching '{}'", task_id);
        };

        let existing = ctx.store.list_tasks()?;
        let earliest_secs = existing
            .iter()
            .filter_map(|t| parse_iso8601_utc_secs(&t.created_at))
            .min()
            .unwrap_or_else(now_unix_secs);

        // Set `created_at` 1 second before the current queue head so `list_tasks` orders this task first.
        task.created_at = format_unix_millis_iso8601_utc(earliest_secs.saturating_sub(1), 0);
        task.hold = false;
        task.last_error = None;
        ctx.store.write_task(&task)?;
        task.task_id
    };

    let outcome = tick::execute_with_outcome(
        ctx,
        &TickArgs {
            model: None,
            parcelle: None,
            inline: !tmux::is_tmux_program_available(tmux_bin),
        },
    )?;
    let app_state = collect_app_state(ctx, tmux_bin)?;
    let message = match find_task_skip_reason(&target_task_id, Some(&outcome), &app_state) {
        Some((id, reason)) => format!("Task {} could not start: {}", id, reason),
        None => format!("Triggered tick for task {}", target_task_id),
    };

    Ok(json!({
        "ok": true,
        "message": message,
        "state": app_state,
    }))
}

fn find_task_skip_reason(
    task_id: &str,
    outcome: Option<&tick::TickOutcome>,
    app_state: &super::state::AppStateResponse,
) -> Option<(String, String)> {
    if let Some(outcome) = outcome {
        if let Some((id, reason)) = outcome
            .skipped_tasks
            .iter()
            .find(|(id, _)| id == task_id || id.starts_with(task_id))
        {
            return Some((id.clone(), reason.clone()));
        }
    }
    let matched_view = app_state
        .queued
        .iter()
        .find(|v| v.task.task_id == task_id || v.task.task_id.starts_with(task_id))
        .or_else(|| {
            app_state
                .active
                .iter()
                .chain(app_state.recent.iter())
                .filter_map(|r| r.pending_task.as_ref())
                .find(|v| v.task.task_id == task_id || v.task.task_id.starts_with(task_id))
        })?;
    if let Some(ref reason) = matched_view.blocked_reason {
        return Some((matched_view.task.task_id.clone(), reason.clone()));
    }
    if let Some(ref err) = matched_view.task.last_error {
        let trimmed = err.trim();
        if !trimmed.is_empty() {
            return Some((matched_view.task.task_id.clone(), trimmed.to_string()));
        }
    }
    if !matched_view.task.hold {
        if let Some(pool_reason) = describe_app_state_pool_unavailability(app_state) {
            return Some((
                matched_view.task.task_id.clone(),
                format!("no free cep ({})", pool_reason),
            ));
        }
    }
    None
}

fn describe_app_state_pool_unavailability(
    app_state: &super::state::AppStateResponse,
) -> Option<String> {
    let mut linked_claimed: Vec<(&str, &str)> = Vec::new();
    let mut linked_dirty: Vec<&str> = Vec::new();
    let mut main_wt = None;

    for wt in &app_state.worktrees {
        if wt.is_main {
            main_wt = Some(wt);
            continue;
        }
        if let Some(ref reason) = wt.locked {
            linked_claimed.push((wt.short_name.as_str(), reason.trim()));
        } else if wt.dirty {
            linked_dirty.push(wt.short_name.as_str());
        } else {
            return None;
        }
    }

    let mut parts: Vec<String> = Vec::new();
    if linked_claimed.len() == 1 {
        let (name, reason) = linked_claimed[0];
        if reason.is_empty() || reason == "claimed" {
            parts.push(format!("'{}' is claimed", name));
        } else {
            parts.push(format!("'{}' is claimed ({})", name, reason));
        }
    } else if linked_claimed.len() > 1 {
        let names: Vec<&str> = linked_claimed.iter().map(|(n, _)| *n).collect();
        parts.push(format!(
            "{} linked worktrees claimed ({})",
            linked_claimed.len(),
            names.join(", ")
        ));
    }

    if linked_dirty.len() == 1 {
        parts.push(format!("'{}' has uncommitted changes", linked_dirty[0]));
    } else if linked_dirty.len() > 1 {
        parts.push(format!(
            "{} linked worktrees have uncommitted changes ({})",
            linked_dirty.len(),
            linked_dirty.join(", ")
        ));
    }

    if let Some(wt) = main_wt {
        if !app_state.config.use_main_worktree {
            parts.push(format!(
                "main '{}' is not pooled (enable with 'cep main --enable')",
                wt.short_name
            ));
        } else if let Some(ref reason) = wt.locked {
            let trimmed = reason.trim();
            if trimmed.is_empty() || trimmed == "claimed" {
                parts.push(format!("main '{}' is claimed", wt.short_name));
            } else {
                parts.push(format!("main '{}' is claimed ({})", wt.short_name, trimmed));
            }
        } else if wt.dirty {
            parts.push(format!("main '{}' has uncommitted changes", wt.short_name));
        } else {
            let marker = wt.marker.as_ref()?;
            if let Some(pid) = wt.marker_pid {
                parts.push(format!(
                    "main '{}' has active agent {} (pid {})",
                    wt.short_name, marker, pid
                ));
            } else {
                parts.push(format!(
                    "main '{}' has active agent {}",
                    wt.short_name, marker
                ));
            }
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

fn format_tick_message(
    outcome: &tick::TickOutcome,
    app_state: &super::state::AppStateResponse,
) -> String {
    let mut skipped_notes: Vec<String> = outcome
        .skipped_tasks
        .iter()
        .map(|(id, reason)| format!("Task {} could not start: {}", id, reason))
        .collect();
    if skipped_notes.is_empty() {
        for view in app_state.queued.iter().chain(
            app_state
                .active
                .iter()
                .chain(app_state.recent.iter())
                .filter_map(|r| r.pending_task.as_ref()),
        ) {
            if !view.task.hold {
                if let Some(ref reason) = view.blocked_reason {
                    skipped_notes.push(format!(
                        "Task {} could not start: {}",
                        view.task.task_id, reason
                    ));
                }
            }
        }
    }
    if skipped_notes.is_empty() {
        let has_ready_queued = app_state
            .queued
            .iter()
            .chain(
                app_state
                    .active
                    .iter()
                    .chain(app_state.recent.iter())
                    .filter_map(|r| r.pending_task.as_ref()),
            )
            .any(|v| !v.task.hold);
        if outcome.started_runs.is_empty() && has_ready_queued {
            if let Some(pool_reason) = describe_app_state_pool_unavailability(app_state) {
                return format!("Triggered saisonnier tick (no free cep: {})", pool_reason);
            }
        }
        "Triggered saisonnier tick".to_string()
    } else if outcome.started_runs.is_empty() {
        skipped_notes.join("; ")
    } else {
        format!("Triggered saisonnier tick ({})", skipped_notes.join("; "))
    }
}

fn handle_resume_run(
    ctx: &mut SaisonnierContext,
    run_id: &str,
    body: ResumeRequest,
    tmux_bin: &OsStr,
) -> Result<Value> {
    let mode = body.mode.as_deref().unwrap_or("auto");
    let model_override = validate_safe_token_opt("model", body.model)?;

    {
        let _lock = ctx.store.acquire_tick_lock()?;
        reconcile_running_receipts(ctx)?;
    }

    let mut receipt = ctx
        .store
        .find_receipt(run_id)?
        .ok_or_else(|| anyhow::anyhow!("No run receipt found matching '{}'", run_id))?;
    if receipt.status == RunStatus::Running {
        bail!("Run '{}' is still running.", receipt.run_id);
    }
    ctx.store.mark_receipt_seen(&mut receipt);

    if mode == "followup"
        || body
            .follow_up_prompt
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    {
        let follow_up_prompt = body
            .follow_up_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("Provide a follow-up prompt to continue the run autonomously")
            })?
            .to_string();

        let inline = body.inline || !tmux::is_tmux_program_available(tmux_bin);
        enqueue::execute(
            ctx,
            &EnqueueArgs {
                prompt_arg: None,
                prompt: Some(follow_up_prompt),
                file: None,
                title: body.title.or_else(|| receipt.title.clone()),
                branch: Some(receipt.branch.clone()),
                base: receipt.base.clone(),
                profile: Some(receipt.profile.clone()),
                model: model_override,
                continue_from: Some(receipt.run_id.clone()),
                replace_labels: None,
                label: Vec::new(),
                hold: false,
                parcelle: None,
                no_tick: true,
                inline,
            },
        )?;

        let message = if !body.no_tick {
            match tick::execute(
                ctx,
                &TickArgs {
                    parcelle: None,
                    inline,
                    model: None,
                },
            ) {
                Ok(()) => format!("Enqueued follow-up task on branch '{}'", receipt.branch),
                Err(err) => format!(
                    "Enqueued follow-up task on branch '{}' (tick warning: {})",
                    receipt.branch, err
                ),
            }
        } else {
            format!("Enqueued follow-up task on branch '{}'", receipt.branch)
        };

        return Ok(json!({
            "ok": true,
            "mode": "followup",
            "message": message,
            "state": collect_app_state(ctx, tmux_bin)?,
        }));
    }

    let new_branch = validate_safe_token_opt("new_branch", body.new_branch)?;
    let branch_action = clean_opt(body.branch_action);
    let branch_opts = match branch_action.as_deref() {
        Some("recreate") => resume::ResumeBranchOptions {
            recreate_branch: true,
            ..Default::default()
        },
        Some("detach") => resume::ResumeBranchOptions {
            detach: true,
            ..Default::default()
        },
        Some("detach_holder") => resume::ResumeBranchOptions {
            detach_holder: true,
            ..Default::default()
        },
        Some("new_branch") => {
            let target = new_branch.ok_or_else(|| {
                anyhow::anyhow!("Provide 'new_branch' when branch_action is 'new_branch'")
            })?;
            resume::ResumeBranchOptions {
                branch: Some(target),
                ..Default::default()
            }
        }
        None => resume::ResumeBranchOptions {
            branch: new_branch,
            ..Default::default()
        },
        Some(other) => {
            bail!(
                "Invalid branch_action '{}': expected 'recreate', 'detach', 'detach_holder', or 'new_branch'",
                other
            );
        }
    };

    let use_tmux = tmux::is_tmux_program_available(tmux_bin) && mode != "inline";
    resume::execute_with_options_and_program(
        ctx,
        &ResumeArgs {
            run_id: Some(receipt.run_id.clone()),
            model: model_override,
            branch: branch_opts.branch.clone(),
            recreate_branch: branch_opts.recreate_branch,
            detach_holder: branch_opts.detach_holder,
            detach: branch_opts.detach,
            tmux: use_tmux,
            inline: !use_tmux,
            no_attach: true,
            parcelle: None,
        },
        &branch_opts,
        tmux_bin,
    )?;

    let updated = ctx.store.read_receipt(&receipt.run_id)?;
    if use_tmux {
        let session = if updated.tmux_session.is_empty() {
            tmux::run_session_name(&updated.run_id)
        } else {
            updated.tmux_session.clone()
        };
        return Ok(json!({
            "ok": true,
            "mode": "tmux",
            "tmux_session": session,
            "attach_command": format!("saisonnier resume {}", updated.cep),
            "cep": updated.cep,
            "branch": updated.branch,
            "message": format!(
                "Resumed run {} in tmux session '{}' (worktree '{}')",
                updated.run_id, session, updated.cep
            ),
            "state": collect_app_state(ctx, tmux_bin)?,
        }));
    }

    Ok(json!({
        "ok": true,
        "mode": "inline",
        "cep": updated.cep,
        "branch": updated.branch,
        "message": format!("Resumed run {} in worktree '{}'", updated.run_id, updated.cep),
        "state": collect_app_state(ctx, tmux_bin)?,
    }))
}

fn validate_safe_token(field: &str, val: &str) -> Result<()> {
    if val.starts_with('-') || val.contains("..") {
        bail!(
            "Invalid {} '{}': cannot start with '-' or contain '..'",
            field,
            val
        );
    }
    if !val
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@'))
    {
        bail!(
            "Invalid {} '{}': contains unsupported or unsafe characters",
            field,
            val
        );
    }
    Ok(())
}

fn validate_safe_token_opt(field: &str, opt: Option<String>) -> Result<Option<String>> {
    let cleaned = clean_opt(opt);
    if let Some(ref val) = cleaned {
        validate_safe_token(field, val)?;
    }
    Ok(cleaned)
}

fn validate_edit_token_opt(field: &str, opt: Option<String>) -> Result<Option<String>> {
    match opt {
        Some(raw) => {
            let trimmed = raw.trim().to_string();
            if !trimmed.is_empty() {
                validate_safe_token(field, &trimmed)?;
            }
            Ok(Some(trimmed))
        }
        None => Ok(None),
    }
}

fn clean_opt(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}
