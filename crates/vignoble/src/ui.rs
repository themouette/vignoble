use anyhow::{bail, Context, Result};
use clap::Args;
use cli_core::{
    config::{resolve_repo_name, PathExpandContext},
    parcelle::{
        default_parcelles_toml_path, derive_local_parcelle_name, discover_parcelles_toml_paths,
        load_registered_parcelles, resolve_parcelle, upsert_parcelle_in_toml_file,
        validate_parcelle_name, ParcelleConfig,
    },
    ssh::{
        format_ssh_auth_required, quote_remote_target_dir, run_ssh_background,
        run_ssh_background_with_builder, shell_quote, SshCommandBuilder, SshError, SshMode,
        SshOutput,
    },
    ui::color_str,
    version::{compare_remote_version, is_legacy_api_stderr, VersionDrift, API_VERSION},
};
use git_core::{
    refs::collect_branches_status_for,
    worktree::{list_agent_markers, list_worktrees, list_worktrees_with_current_root},
    GitRunner, WorktreeHead,
};
use saisonnier::{
    commands::{
        cancel::{self, CancelArgs},
        clean::{self, CleanArgs},
        edit::{self, EditArgs},
        enqueue::{self, EnqueueArgs},
        hold::{self, HoldArgs, UnholdArgs},
        is_worktree_owned_by_run,
        label::{self, LabelArgs},
        logs, reconcile_running_receipts,
        resume::{self, ResumeArgs},
        tick::{self, TickArgs},
        ExecutionContext as SaisonnierContext,
    },
    config::EffectiveConfig as SaisonnierConfig,
    store::{
        format_duration, format_unix_millis_iso8601_utc, generate_uuid_v4, now_unix_secs,
        parse_iso8601_utc_secs, parse_label_spec, validate_label_map, Labels, QueuedTask,
        RunReceipt, RunStatus, VignobleStore,
    },
    tmux,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    env,
    ffi::OsStr,
    fs,
    io::{BufRead, BufReader, IsTerminal, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::Duration,
};

const INDEX_HTML: &str = include_str!("../ui/dist/index.html");
const APP_CSS: &str = include_str!("../ui/dist/app.css");
const APP_JS: &str = include_str!("../ui/dist/app.js");

const MAX_REQUEST_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_DIFF_BYTES: usize = 200_000;

#[derive(Args, Debug, Clone, Default)]
pub struct UiArgs {
    /// Port to bind the loopback web UI server to (0 picks a random available port)
    #[arg(short = 'p', long = "port", default_value_t = 0)]
    pub port: u16,

    /// Do not open the browser automatically after starting the server
    #[arg(long = "no-open")]
    pub no_open: bool,
}

#[derive(Args, Debug, Clone)]
pub struct ApiArgs {
    /// Target repository path (defaults to current working directory)
    #[arg(long = "cwd")]
    pub cwd: Option<PathBuf>,

    /// HTTP method (GET, POST, PUT, PATCH, DELETE)
    pub method: String,

    /// API endpoint path (for example /api/state or state)
    pub endpoint: String,
}

#[derive(Clone)]
struct ServerState {
    cwd: PathBuf,
    debug: bool,
    auth_token: String,
    port: u16,
    tmux_program: PathBuf,
    parcelle_name: Option<String>,
    expand_ctx: Option<PathExpandContext>,
    ssh_program: Option<PathBuf>,
    ssh_control_dir: Option<PathBuf>,
}

impl ServerState {
    fn new(cwd: PathBuf, debug: bool, auth_token: String, port: u16) -> Self {
        Self {
            cwd,
            debug,
            auth_token,
            port,
            tmux_program: PathBuf::from("tmux"),
            parcelle_name: None,
            expand_ctx: None,
            ssh_program: None,
            ssh_control_dir: None,
        }
    }

    fn tmux_bin(&self) -> &OsStr {
        self.tmux_program.as_os_str()
    }

    fn path_expand_context(&self) -> Result<PathExpandContext> {
        match &self.expand_ctx {
            Some(ctx) => Ok(ctx.clone()),
            None => Ok(PathExpandContext::from_env()?),
        }
    }

    fn build_saisonnier_context(&self) -> Result<SaisonnierContext> {
        let git = GitRunner::new(&self.cwd, self.debug);
        let main_repo_root = git.main_repo_root()?;
        let common_dir = git.git_common_dir()?;
        let expand_ctx = self.path_expand_context().ok();
        let config = SaisonnierConfig::load_with_context(
            &self.cwd,
            Some(&main_repo_root),
            self.parcelle_name.as_deref(),
            expand_ctx.as_ref(),
        )?;
        let repo_name = resolve_repo_name(&self.cwd, Some(&main_repo_root))
            .unwrap_or_else(|| "repo".to_string());
        let store = VignobleStore::from_git_common_dir(&common_dir);
        Ok(SaisonnierContext {
            git,
            main_repo_root,
            repo_name,
            store,
            config,
        })
    }

    fn build_cep_context(&self) -> Result<cep::commands::ExecutionContext> {
        let git = GitRunner::new(&self.cwd, self.debug);
        let main_repo_root = git.main_repo_root()?;
        let expand_ctx = self.path_expand_context().ok();
        let config = cep::config::EffectiveConfig::load_with_context(
            &self.cwd,
            Some(&main_repo_root),
            self.parcelle_name.as_deref(),
            expand_ctx.as_ref(),
        )?;
        Ok(cep::commands::ExecutionContext {
            git,
            main_repo_root,
            config,
        })
    }
}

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

#[derive(Debug, Serialize)]
pub(crate) struct QueuedTaskView {
    #[serde(flatten)]
    pub task: QueuedTask,
    pub effective_profile: Option<String>,
    pub effective_model: Option<String>,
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
    #[serde(default)]
    pub dirty: bool,
    #[serde(default)]
    pub attached: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ParcelleEntryView {
    id: String,
    name: String,
    host: Option<String>,
    path: String,
    is_current: bool,
    planted: bool,
    is_remote: bool,
    version: Option<String>,
    api_version: Option<u32>,
    version_drift: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ParcellesResponse {
    parcelles: Vec<ParcelleEntryView>,
    default_parcelle: Option<String>,
    version: String,
    api_version: u32,
}

#[derive(Debug, Deserialize, Default)]
struct PlantParcelleRequest {
    name: Option<String>,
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

#[derive(Debug, Serialize)]
struct CommitEntry {
    sha: String,
    short_sha: String,
    subject: String,
    author: String,
    relative_time: String,
}

#[derive(Debug, Serialize)]
struct RunDetailResponse {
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

pub fn execute(args: &UiArgs, debug: bool) -> Result<()> {
    let cwd = env::current_dir().context("Could not determine current working directory")?;
    let auth_token = generate_uuid_v4();

    // Bind to 127.0.0.1 only so external network interfaces cannot reach the UI server.
    let bind_addr = format!("127.0.0.1:{}", args.port);
    let listener = TcpListener::bind(&bind_addr)
        .with_context(|| format!("Failed to bind local UI server on {}", bind_addr))?;
    serve_with_listener(listener, cwd, auth_token, debug, !args.no_open)
}

/// Execute the `vignoble api` subcommand and print the JSON response to stdout.
pub fn execute_api(args: &ApiArgs, debug: bool) -> Result<()> {
    match execute_api_inner(args, debug) {
        Ok(payload) => {
            println!("{}", serde_json::to_string(&payload)?);
            Ok(())
        }
        Err(err) => {
            let err_payload = json!({
                "error": err.to_string(),
                "version": crate::VERSION,
                "api_version": API_VERSION,
            });
            if let Ok(serialized) = serde_json::to_string(&err_payload) {
                println!("{}", serialized);
            }
            Err(err)
        }
    }
}

fn execute_api_inner(args: &ApiArgs, debug: bool) -> Result<Value> {
    let cwd = match &args.cwd {
        Some(path) => {
            let raw = path.to_string_lossy();
            PathExpandContext::from_env()
                .map(|ctx| ctx.expand_path(&raw))
                .unwrap_or_else(|_| path.clone())
        }
        None => env::current_dir().context("Could not determine current working directory")?,
    };
    let method_upper = args.method.trim().to_ascii_uppercase();
    let body = if !std::io::stdin().is_terminal()
        && !matches!(method_upper.as_str(), "GET" | "HEAD" | "DELETE")
    {
        read_stdin_bounded(MAX_REQUEST_BODY_BYTES)?
    } else {
        Vec::new()
    };
    let _guard = StdoutToStderrGuard::redirect();
    dispatch_api_oneshot(&cwd, debug, &args.method, &args.endpoint, &body)
}

struct StdoutToStderrGuard {
    #[cfg(unix)]
    saved_stdout_fd: Option<i32>,
}

impl StdoutToStderrGuard {
    fn redirect() -> Self {
        #[cfg(unix)]
        {
            extern "C" {
                fn dup(oldfd: i32) -> i32;
                fn dup2(oldfd: i32, newfd: i32) -> i32;
                fn close(fd: i32) -> i32;
            }
            let _ = std::io::stdout().flush();
            unsafe {
                let saved = dup(1);
                if saved >= 0 {
                    if dup2(2, 1) >= 0 {
                        return Self {
                            saved_stdout_fd: Some(saved),
                        };
                    }
                    let _ = close(saved);
                }
            }
            Self {
                saved_stdout_fd: None,
            }
        }
        #[cfg(not(unix))]
        {
            Self {}
        }
    }
}

impl Drop for StdoutToStderrGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(saved) = self.saved_stdout_fd.take() {
            extern "C" {
                fn dup2(oldfd: i32, newfd: i32) -> i32;
                fn close(fd: i32) -> i32;
            }
            let _ = std::io::stdout().flush();
            unsafe {
                let _ = dup2(saved, 1);
                let _ = close(saved);
            }
        }
    }
}

/// Execute one API request against `cwd` and attach `version` and `api_version` fields.
pub fn dispatch_api_oneshot(
    cwd: &Path,
    debug: bool,
    method: &str,
    endpoint: &str,
    body: &[u8],
) -> Result<Value> {
    let state = ServerState::new(cwd.to_path_buf(), debug, String::new(), 0);
    dispatch_api_oneshot_with_state(&state, method, endpoint, body)
}

#[derive(Debug, Clone)]
pub struct ParcelleRpcResponse {
    pub payload: Value,
    pub version: Option<String>,
    pub api_version: Option<u32>,
    pub version_drift: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ParcelleRpcError {
    #[error("{0}")]
    AuthRequired(String),

    #[error("{message}")]
    IncompatibleApi {
        remote_version: Option<String>,
        remote_api: Option<u32>,
        message: String,
    },

    #[error("{0}")]
    Other(#[from] anyhow::Error),
}

/// Execute an API request in-process for a local parcelle or over SSH for a remote parcelle.
pub fn dispatch_parcelle_api(
    parcelle: &ParcelleConfig,
    parcelle_name: &str,
    method: &str,
    endpoint: &str,
    body: &[u8],
    debug: bool,
) -> Result<Value> {
    dispatch_parcelle_api_with_ssh(
        parcelle,
        parcelle_name,
        method,
        endpoint,
        body,
        debug,
        None,
        None,
    )
}

/// Execute a parcelle API request with optional SSH binary and control directory overrides.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_parcelle_api_with_ssh(
    parcelle: &ParcelleConfig,
    parcelle_name: &str,
    method: &str,
    endpoint: &str,
    body: &[u8],
    debug: bool,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> Result<Value> {
    dispatch_parcelle_rpc_with_ssh(
        parcelle,
        parcelle_name,
        method,
        endpoint,
        body,
        debug,
        ssh_program,
        control_dir,
    )
    .map(|resp| resp.payload)
    .map_err(|err| anyhow::anyhow!("{}", err))
}

/// Execute a parcelle RPC request and return structured version and auth error details.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_parcelle_rpc_with_ssh(
    parcelle: &ParcelleConfig,
    parcelle_name: &str,
    method: &str,
    endpoint: &str,
    body: &[u8],
    debug: bool,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> std::result::Result<ParcelleRpcResponse, ParcelleRpcError> {
    if let Some(host) = parcelle
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        if body.len() > MAX_REQUEST_BODY_BYTES {
            return Err(ParcelleRpcError::Other(anyhow::anyhow!(
                "Request body too large ({} bytes exceeds {} byte limit)",
                body.len(),
                MAX_REQUEST_BODY_BYTES
            )));
        }
        reject_remote_inline_body(body, parcelle_name)?;
        let remote_path = parcelle.path.trim();
        if remote_path.is_empty() {
            return Err(ParcelleRpcError::Other(anyhow::anyhow!(
                "Parcelle '{}' has an empty remote path",
                parcelle_name
            )));
        }
        let normalized_method = method.trim().to_ascii_uppercase();
        if normalized_method.is_empty() {
            return Err(ParcelleRpcError::Other(anyhow::anyhow!(
                "API method cannot be empty"
            )));
        }
        let trimmed_endpoint = endpoint.trim();
        let _ = parse_oneshot_endpoint(trimmed_endpoint)?;

        let mut remote_cmd = String::from("vignoble api");
        if debug {
            remote_cmd.push_str(" --debug");
        }
        remote_cmd.push_str(" --cwd ");
        remote_cmd.push_str(&quote_remote_target_dir(remote_path));
        remote_cmd.push_str(" -- ");
        remote_cmd.push_str(&shell_quote(&normalized_method));
        remote_cmd.push(' ');
        remote_cmd.push_str(&shell_quote(trimmed_endpoint));

        let stdin_data = if body.is_empty() { None } else { Some(body) };
        let output = match run_parcelle_ssh_background(
            host,
            parcelle_name,
            &remote_cmd,
            stdin_data,
            ssh_program,
            control_dir,
        ) {
            Ok(out) => out,
            Err(SshError::AuthRequired { .. }) => {
                return Err(ParcelleRpcError::AuthRequired(format_ssh_auth_required(
                    parcelle_name,
                )));
            }
            Err(err) => return Err(ParcelleRpcError::Other(err.into())),
        };

        if !output.status.success() {
            let stderr = output.stderr_lossy();
            let stdout = output.stdout_lossy();
            if is_legacy_api_stderr(&stderr) || is_legacy_api_stderr(&stdout) {
                if let Some(msg) = VersionDrift::LegacyRemote.error_message(parcelle_name) {
                    return Err(ParcelleRpcError::Other(anyhow::anyhow!("{}", msg)));
                }
            }
            for candidate in [stdout.trim(), stderr.trim()] {
                if let Ok(err_json) = serde_json::from_str::<Value>(candidate) {
                    if let Some(err_msg) = err_json.get("error").and_then(Value::as_str) {
                        if !err_msg.trim().is_empty() {
                            return Err(ParcelleRpcError::Other(anyhow::anyhow!(
                                "{}",
                                err_msg.trim()
                            )));
                        }
                    }
                }
            }
            let detail = if stderr.trim().is_empty() {
                stdout
            } else {
                stderr
            };
            return Err(ParcelleRpcError::Other(
                SshError::CommandFailed {
                    host: host.to_string(),
                    exit_code: output.status.code(),
                    stderr: detail,
                }
                .into(),
            ));
        }

        let mut payload: Value = serde_json::from_slice(&output.stdout).with_context(|| {
            format!(
                "Invalid JSON response from remote parcelle '{}' on host '{}'",
                parcelle_name, host
            )
        })?;
        let remote_version = payload
            .get("version")
            .and_then(Value::as_str)
            .map(str::to_string);
        let remote_api = payload
            .get("api_version")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let drift = compare_remote_version(
            crate::VERSION,
            API_VERSION,
            remote_version.as_deref(),
            remote_api,
        );
        if !drift.is_compatible() {
            let message = drift.error_message(parcelle_name).unwrap_or_else(|| {
                format!(
                    "Incompatible remote vignoble version on parcelle '{}'",
                    parcelle_name
                )
            });
            return Err(ParcelleRpcError::IncompatibleApi {
                remote_version,
                remote_api,
                message,
            });
        }
        let version_drift = drift.drift_badge();
        if let Some(ref badge) = version_drift {
            if let Value::Object(ref mut map) = payload {
                map.insert("version_drift".to_string(), json!(badge.clone()));
                if let Some(Value::Object(ref mut state_map)) = map.get_mut("state") {
                    state_map.insert("version_drift".to_string(), json!(badge.clone()));
                }
            }
        }
        return Ok(ParcelleRpcResponse {
            payload,
            version: remote_version,
            api_version: remote_api,
            version_drift,
        });
    }

    let raw_path = parcelle.path.trim();
    if raw_path.is_empty() {
        return Err(ParcelleRpcError::Other(anyhow::anyhow!(
            "Parcelle '{}' has an empty repository path",
            parcelle_name
        )));
    }
    let local_path = PathExpandContext::from_env()
        .map(|ctx| ctx.expand_path(raw_path))
        .unwrap_or_else(|_| PathBuf::from(raw_path));
    let mut state = ServerState::new(local_path, debug, String::new(), 0);
    if !parcelle_name.trim().is_empty() {
        state.parcelle_name = Some(parcelle_name.trim().to_string());
    }
    let payload = dispatch_api_oneshot_with_state(&state, method, endpoint, body)?;
    Ok(ParcelleRpcResponse {
        payload,
        version: Some(crate::VERSION.to_string()),
        api_version: Some(API_VERSION),
        version_drift: None,
    })
}

fn run_parcelle_ssh_background(
    host: &str,
    parcelle_name: &str,
    remote_cmd: &str,
    stdin_data: Option<&[u8]>,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> std::result::Result<SshOutput, SshError> {
    if ssh_program.is_none() && control_dir.is_none() {
        return run_ssh_background(host, Some(parcelle_name), remote_cmd, stdin_data);
    }

    let mut builder = SshCommandBuilder::new(host, remote_cmd).mode(SshMode::Background);
    if let Some(prog) = ssh_program {
        builder = builder.ssh_program(prog);
    }
    if let Some(dir) = control_dir {
        builder = builder.control_dir(dir);
    }

    run_ssh_background_with_builder(&builder, Some(parcelle_name), stdin_data)
}

fn dispatch_api_oneshot_with_state(
    state: &ServerState,
    method: &str,
    endpoint: &str,
    body: &[u8],
) -> Result<Value> {
    if body.len() > MAX_REQUEST_BODY_BYTES {
        bail!(
            "Request body too large ({} bytes exceeds {} byte limit)",
            body.len(),
            MAX_REQUEST_BODY_BYTES
        );
    }
    let normalized_method = method.trim().to_ascii_uppercase();
    if normalized_method.is_empty() {
        bail!("API method cannot be empty");
    }
    let (canonical_path, owned_segments, query) = parse_oneshot_endpoint(endpoint)?;
    let segment_refs: Vec<&str> = owned_segments.iter().map(String::as_str).collect();
    let req = HttpRequest {
        method: normalized_method,
        path: canonical_path,
        query,
        headers: HashMap::new(),
        body: body.to_vec(),
    };
    let mut payload = dispatch_api(&req, &segment_refs, state)?;
    inject_version_envelope(&mut payload);
    Ok(payload)
}

fn parse_oneshot_endpoint(
    endpoint: &str,
) -> Result<(String, Vec<String>, HashMap<String, String>)> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        bail!("API endpoint cannot be empty");
    }
    let (raw_path, raw_query) = match trimmed.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (trimmed, None),
    };
    let decoded_path = percent_decode(raw_path);
    let query = raw_query.map(parse_query_string).unwrap_or_default();

    let mut segments: Vec<String> = decoded_path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if segments.first().map(String::as_str) == Some("api") {
        segments.remove(0);
    }
    let canonical_path = if segments.is_empty() {
        "/api".to_string()
    } else {
        format!("/api/{}", segments.join("/"))
    };
    Ok((canonical_path, segments, query))
}

fn inject_version_envelope(payload: &mut Value) {
    if let Value::Object(ref mut map) = payload {
        map.insert("version".to_string(), json!(crate::VERSION));
        map.insert("api_version".to_string(), json!(API_VERSION));
    }
}

fn read_stdin_bounded(max_bytes: usize) -> Result<Vec<u8>> {
    let limit = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    std::io::stdin()
        .lock()
        .take(limit)
        .read_to_end(&mut buf)
        .context("Failed to read request body from stdin")?;
    if buf.len() > max_bytes {
        bail!(
            "Request body too large ({} bytes exceeds {} byte limit)",
            buf.len(),
            max_bytes
        );
    }
    if buf.iter().all(|b| b.is_ascii_whitespace()) {
        buf.clear();
    }
    Ok(buf)
}

pub fn serve_with_listener(
    listener: TcpListener,
    cwd: PathBuf,
    auth_token: String,
    debug: bool,
    open: bool,
) -> Result<()> {
    let local_addr = listener.local_addr()?;
    let port = local_addr.port();

    let state = Arc::new(ServerState::new(cwd, debug, auth_token.clone(), port));
    let initial_ctx = state.build_saisonnier_context().ok();

    let url = format!("http://127.0.0.1:{}/?token={}", port, auth_token);

    println!(
        "{} {}",
        color_str("🍇 Vignoble UI running at", "bold"),
        color_str(&url, "cyan")
    );
    if let Some(ctx) = initial_ctx {
        println!(
            "   Repository: {} ({})",
            color_str(&ctx.repo_name, "green"),
            ctx.main_repo_root.display()
        );
    } else {
        println!(
            "   Directory: {} (outside a Git repository)",
            state.cwd.display()
        );
    }
    println!("   Press Ctrl+C to stop the server.");

    if open {
        open_browser(&url);
    }

    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let state_clone = Arc::clone(&state);
                thread::spawn(move || {
                    let _ = handle_connection(stream, &state_clone);
                });
            }
            Err(err) => {
                eprintln!("Warning: incoming connection failed: {}", err);
            }
        }
    }

    Ok(())
}

pub fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let _ = Command::new("cmd")
            .args(["/C", "start", "", url])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn parse_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);

    let mut request_line = String::new();
    let bytes_read = reader.read_line(&mut request_line)?;
    if bytes_read == 0 {
        return Ok(None);
    }

    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(None);
    }
    let method = parts[0].to_uppercase();
    let raw_target = parts[1];

    let (raw_path, raw_query) = match raw_target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_target, None),
    };
    let path = percent_decode(raw_path);
    let query = raw_query.map(parse_query_string).unwrap_or_default();

    let mut headers = HashMap::new();
    let mut content_length: usize = 0;
    loop {
        let mut header_line = String::new();
        let n = reader.read_line(&mut header_line)?;
        if n == 0 || header_line == "\r\n" || header_line == "\n" {
            break;
        }
        if let Some((k, v)) = header_line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().context("Invalid Content-Length header")?;
                if content_length > MAX_REQUEST_BODY_BYTES {
                    bail!(
                        "Request body too large ({} bytes exceeds {} byte limit)",
                        content_length,
                        MAX_REQUEST_BODY_BYTES
                    );
                }
            }
            headers.insert(key, val);
        }
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }

    Ok(Some(HttpRequest {
        method,
        path,
        query,
        headers,
        body,
    }))
}

fn verify_local_api_auth(req: &HttpRequest, state: &ServerState) -> Result<()> {
    // Reject missing or non-loopback Host headers to prevent DNS rebinding.
    let Some(host) = req.headers.get("host") else {
        bail!("Forbidden: missing Host header");
    };
    let expected_host_1 = format!("127.0.0.1:{}", state.port);
    let expected_host_2 = format!("localhost:{}", state.port);
    if host != &expected_host_1
        && host != &expected_host_2
        && host != "127.0.0.1"
        && host != "localhost"
    {
        bail!("Forbidden host header");
    }

    if let Some(origin) = req.headers.get("origin") {
        let allowed_1 = format!("http://127.0.0.1:{}", state.port);
        let allowed_2 = format!("http://localhost:{}", state.port);
        if origin != &allowed_1 && origin != &allowed_2 {
            bail!("Forbidden cross-origin request");
        }
    }

    let provided = req
        .headers
        .get("x-vignoble-token")
        .or_else(|| req.query.get("token"));
    let Some(token) = provided else {
        bail!("Unauthorized: missing or invalid session token");
    };
    if !constant_time_eq(token.as_bytes(), state.auth_token.as_bytes()) {
        bail!("Unauthorized: missing or invalid session token");
    }

    Ok(())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn parse_query_string(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        match pair.split_once('=') {
            Some((k, v)) => {
                map.insert(percent_decode(k), percent_decode(v));
            }
            None => {
                map.insert(percent_decode(pair), String::new());
            }
        }
    }
    map
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn write_response(
    stream: &mut TcpStream,
    status_code: u16,
    status_text: &str,
    content_type: &str,
    body: &[u8],
) -> Result<()> {
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n",
        status_code,
        status_text,
        content_type,
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    Ok(())
}

fn write_json(stream: &mut TcpStream, status_code: u16, payload: &Value) -> Result<()> {
    let status_text = match status_code {
        200 => "OK",
        201 => "Created",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let bytes = serde_json::to_vec(payload)?;
    write_response(
        stream,
        status_code,
        status_text,
        "application/json; charset=utf-8",
        &bytes,
    )
}

fn write_error(stream: &mut TcpStream, status_code: u16, message: &str) -> Result<()> {
    write_json(stream, status_code, &json!({ "error": message }))
}

fn handle_connection(mut stream: TcpStream, state: &ServerState) -> Result<()> {
    let req = match parse_request(&mut stream) {
        Ok(Some(req)) => req,
        Ok(None) => return Ok(()),
        Err(err) => return write_error(&mut stream, 400, &err.to_string()),
    };

    let segments: Vec<&str> = req
        .path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();

    match (req.method.as_str(), segments.as_slice()) {
        ("GET", []) | ("GET", ["index.html"]) => write_response(
            &mut stream,
            200,
            "OK",
            "text/html; charset=utf-8",
            INDEX_HTML.as_bytes(),
        ),
        ("GET", ["assets", "app.css"]) | ("GET", ["app.css"]) => write_response(
            &mut stream,
            200,
            "OK",
            "text/css; charset=utf-8",
            APP_CSS.as_bytes(),
        ),
        ("GET", ["assets", "app.js"]) | ("GET", ["app.js"]) => write_response(
            &mut stream,
            200,
            "OK",
            "application/javascript; charset=utf-8",
            APP_JS.as_bytes(),
        ),
        (_, ["api", ..]) => {
            if let Err(auth_err) = verify_local_api_auth(&req, state) {
                return write_error(&mut stream, 403, &auth_err.to_string());
            }
            match dispatch_api(&req, &segments[1..], state) {
                Ok(payload) => write_json(&mut stream, 200, &payload),
                Err(err) => write_error(&mut stream, 400, &err.to_string()),
            }
        }
        ("GET", _) => write_response(
            &mut stream,
            200,
            "OK",
            "text/html; charset=utf-8",
            INDEX_HTML.as_bytes(),
        ),
        _ => write_error(&mut stream, 404, "Not found"),
    }
}

enum ResolvedParcelleTarget {
    Local(ServerState),
    Remote {
        name: String,
        config: ParcelleConfig,
    },
}

fn reject_remote_inline_body(body: &[u8], parcelle_name: &str) -> Result<()> {
    if body.is_empty() {
        return Ok(());
    }
    if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) {
        if map.get("inline").and_then(Value::as_bool) == Some(true)
            || map.get("mode").and_then(Value::as_str) == Some("inline")
        {
            bail!(
                "Inline execution ('inline: true') is not supported on remote parcelle '{}'",
                parcelle_name
            );
        }
    }
    Ok(())
}

fn requested_parcelle_id(req: &HttpRequest) -> Option<String> {
    req.query
        .get("parcelle")
        .or_else(|| req.headers.get("x-vignoble-parcelle"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn resolve_request_parcelle(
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
            if let Ok(registered) = load_registered_parcelles(&expand_ctx) {
                if let Some((planted_name, _)) = registered.into_iter().find(|(_, cfg)| {
                    if !cfg.is_local() {
                        return false;
                    }
                    let expanded = expand_ctx.expand_path(cfg.path.trim());
                    expanded.canonicalize().unwrap_or(expanded) == canon_root
                }) {
                    local_state.parcelle_name = Some(planted_name);
                }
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
    let (resolved_name, cfg) = resolve_parcelle(&registered, &raw_id)?;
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

fn percent_encode_query_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn build_remote_api_endpoint(api_segments: &[&str], query: &HashMap<String, String>) -> String {
    let base_path = if api_segments.is_empty() {
        "/api".to_string()
    } else {
        let encoded_segments: Vec<String> = api_segments
            .iter()
            .map(|seg| percent_encode_query_component(seg))
            .collect();
        format!("/api/{}", encoded_segments.join("/"))
    };
    let mut forwarded: Vec<(&String, &String)> = query
        .iter()
        .filter(|(k, _)| !matches!(k.as_str(), "parcelle" | "token"))
        .collect();
    if forwarded.is_empty() {
        return base_path;
    }
    forwarded.sort_by_key(|(a, _)| *a);
    let qs: Vec<String> = forwarded
        .into_iter()
        .map(|(k, v)| {
            if v.is_empty() {
                percent_encode_query_component(k)
            } else {
                format!(
                    "{}={}",
                    percent_encode_query_component(k),
                    percent_encode_query_component(v)
                )
            }
        })
        .collect();
    format!("{}?{}", base_path, qs.join("&"))
}

fn collect_parcelles_response(state: &ServerState) -> Result<ParcellesResponse> {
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
            let display_path = if is_remote {
                target.config.path.trim().to_string()
            } else {
                let expanded = expand_ctx.expand_path(target.config.path.trim());
                expanded
                    .canonicalize()
                    .unwrap_or(expanded)
                    .display()
                    .to_string()
            };
            ParcelleEntryView {
                id,
                name,
                host: target.config.host,
                path: display_path,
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
    let normalized_registered: BTreeMap<String, ParcelleConfig> = registered
        .into_iter()
        .map(|(k, mut cfg)| {
            if cfg.is_local() {
                let expanded = expand_ctx.expand_path(cfg.path.trim());
                let canon = expanded.canonicalize().unwrap_or(expanded);
                cfg.path = canon.to_string_lossy().into_owned();
            }
            (k, cfg)
        })
        .collect();

    let name = match clean_opt(body.name) {
        Some(custom_name) => {
            validate_parcelle_name(&custom_name)?;
            custom_name
        }
        None => {
            if let Some((existing_name, _)) = normalized_registered
                .iter()
                .find(|(_, cfg)| cfg.is_local() && Path::new(&cfg.path) == repo_root)
            {
                existing_name.clone()
            } else {
                derive_local_parcelle_name(&repo_root, &normalized_registered)?
            }
        }
    };

    let parcelles_path = discover_parcelles_toml_paths(&expand_ctx)
        .into_iter()
        .last()
        .unwrap_or_else(|| default_parcelles_toml_path(&expand_ctx));
    let cfg = ParcelleConfig::local(repo_root.to_string_lossy().into_owned());
    upsert_parcelle_in_toml_file(&parcelles_path, &name, &cfg)?;

    let updated = collect_parcelles_response(state)?;
    let planted_entry = updated
        .parcelles
        .iter()
        .find(|p| p.id == name)
        .cloned()
        .unwrap_or(ParcelleEntryView {
            id: name.clone(),
            name: name.clone(),
            host: None,
            path: repo_root.display().to_string(),
            is_current: true,
            planted: true,
            is_remote: false,
            version: Some(crate::VERSION.to_string()),
            api_version: Some(API_VERSION),
            version_drift: None,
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

fn dispatch_api(req: &HttpRequest, api_segments: &[&str], state: &ServerState) -> Result<Value> {
    match (req.method.as_str(), api_segments) {
        ("GET", ["parcelles"]) => {
            return Ok(serde_json::to_value(collect_parcelles_response(state)?)?)
        }
        ("POST", ["parcelles", "plant"]) => return handle_plant_current_parcelle(req, state),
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
                    filter: Vec::new(),
                    parcelle: None,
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
            hold::execute_unhold(
                &ctx,
                &UnholdArgs {
                    targets: vec![(*task_id).to_string()],
                    filter: Vec::new(),
                    no_tick: body.no_tick,
                    inline: body.inline || !tmux::is_tmux_program_available(tmux_bin),
                    parcelle: None,
                },
            )?;
            Ok(json!({
                "ok": true,
                "message": format!("Unheld task {}", task_id),
                "state": collect_app_state(&ctx, tmux_bin)?,
            }))
        }
        ("DELETE", ["tasks", task_id]) => {
            let ctx = state.build_saisonnier_context()?;
            cancel::execute(
                &ctx,
                &CancelArgs {
                    targets: vec![(*task_id).to_string()],
                    filter: Vec::new(),
                    release: false,
                    parcelle: None,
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
                    release: body.release,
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
                serde_json::from_slice(&req.body).unwrap_or_default()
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
            tick::execute(
                &ctx,
                &TickArgs {
                    model,
                    parcelle: None,
                    inline: body.inline || !tmux::is_tmux_program_available(tmux_bin),
                },
            )?;
            Ok(json!({
                "ok": true,
                "message": "Triggered saisonnier tick",
                "state": collect_app_state(&ctx, tmux_bin)?,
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

fn collect_app_state(ctx: &SaisonnierContext, tmux_bin: &OsStr) -> Result<AppStateResponse> {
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

    let queued: Vec<QueuedTaskView> = raw_tasks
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
            QueuedTaskView {
                task,
                effective_profile,
                effective_model,
            }
        })
        .collect();

    let mut active = Vec::new();
    let mut recent = Vec::new();

    for receipt in receipts {
        let marker = markers.get(&receipt.cep).cloned();
        let start_secs = parse_iso8601_utc_secs(&receipt.started_at);
        let end_secs = receipt
            .finished_at
            .as_deref()
            .and_then(parse_iso8601_utc_secs);
        let elapsed_secs = match (start_secs, end_secs) {
            (Some(s), Some(e)) => Some(e.saturating_sub(s)),
            (Some(s), None) if receipt.status == RunStatus::Running => Some(now.saturating_sub(s)),
            _ => None,
        };
        let duration_label = elapsed_secs
            .map(format_duration)
            .unwrap_or_else(|| "-".to_string());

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

        let view = RunView {
            receipt: receipt.clone(),
            marker,
            elapsed_secs,
            duration_label,
            prompt_preview,
            cep_held,
            attached,
        };

        if receipt.status == RunStatus::Running {
            active.push(view);
        } else {
            recent.push(view);
        }
    }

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

fn collect_run_detail(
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
    let start_secs = parse_iso8601_utc_secs(&receipt.started_at);
    let end_secs = receipt
        .finished_at
        .as_deref()
        .and_then(parse_iso8601_utc_secs);
    let elapsed_secs = match (start_secs, end_secs) {
        (Some(s), Some(e)) => Some(e.saturating_sub(s)),
        (Some(s), None) if receipt.status == RunStatus::Running => Some(now.saturating_sub(s)),
        _ => None,
    };
    let duration_label = elapsed_secs
        .map(format_duration)
        .unwrap_or_else(|| "-".to_string());

    let prompt = fs::read_to_string(&receipt.prompt_file).unwrap_or_default();
    let log = logs::read_effective_log_content(&ctx.config, &receipt).unwrap_or_default();

    let held_wt = worktrees
        .iter()
        .find(|w| is_worktree_owned_by_run(w, &receipt.run_id));
    let cep_held = held_wt.is_some();
    let attached = receipt.status == RunStatus::Running
        && !receipt.tmux_session.is_empty()
        && tmux::is_session_attached_with_program(tmux_bin, &receipt.tmux_session);

    let (commits, diff_stat, diff, worktree_status) =
        collect_git_review_info(ctx, &receipt, held_wt.map(|w| w.path.as_path()));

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
    })
}

fn collect_git_review_info(
    ctx: &SaisonnierContext,
    receipt: &RunReceipt,
    held_wt_path: Option<&std::path::Path>,
) -> (Vec<CommitEntry>, String, String, String) {
    let target_ref = if ctx.git.branch_exists(&receipt.branch, None) {
        Some(format!("refs/heads/{}", receipt.branch))
    } else {
        receipt.end_sha.clone()
    };

    let mut commits = Vec::new();
    let mut diff_stat = String::new();
    let mut diff = String::new();
    let mut worktree_status = String::new();

    if let Some(ref end_ref) = target_ref {
        let range = format!("{}..{}", receipt.start_sha, end_ref);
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

        if end_ref != &receipt.start_sha {
            diff_stat = ctx
                .git
                .git(&["diff", "--stat", &receipt.start_sha, end_ref])
                .unwrap_or_default();
            diff = ctx
                .git
                .git(&["diff", &receipt.start_sha, end_ref])
                .unwrap_or_default();
            truncate_diff_utf8(&mut diff, MAX_DIFF_BYTES);
        }
    }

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
    }

    (commits, diff_stat, diff, worktree_status)
}

fn truncate_diff_utf8(diff: &mut String, max_bytes: usize) {
    if diff.len() > max_bytes {
        let mut boundary = max_bytes;
        while boundary > 0 && !diff.is_char_boundary(boundary) {
            boundary -= 1;
        }
        diff.truncate(boundary);
        diff.push_str("\n\n... (diff truncated at 200 KB) ...");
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
            no_tick: body.no_tick,
            inline: body.inline || !tmux::is_tmux_program_available(tmux_bin),
        },
    )?;

    Ok(json!({
        "ok": true,
        "message": "Enqueued task",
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
        ctx.store.write_task(&task)?;
        task.task_id
    };

    tick::execute(
        ctx,
        &TickArgs {
            model: None,
            parcelle: None,
            inline: !tmux::is_tmux_program_available(tmux_bin),
        },
    )?;

    Ok(json!({
        "ok": true,
        "message": format!("Triggered tick for task {}", target_task_id),
        "state": collect_app_state(ctx, tmux_bin)?,
    }))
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

        // Release a clean worktree held by this finished run so the follow-up task can claim it.
        if let Ok(worktrees) = list_worktrees(&ctx.git) {
            if let Some(wt) = worktrees
                .iter()
                .find(|w| is_worktree_owned_by_run(w, &receipt.run_id))
            {
                let dirty =
                    git_core::worktree::is_worktree_dirty(&ctx.git, &wt.path).unwrap_or(true);
                if !dirty {
                    let _ = git_core::worktree::detach_worktree_head(&ctx.git, &wt.path);
                    let _ = git_core::worktree::unlock_worktree(&ctx.git, &wt.path);
                    let _ = git_core::worktree::clear_agent_marker(&ctx.git, &wt.short_name);
                }
            }
        }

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
                model: model_override.or_else(|| receipt.model.clone()),
                continue_from: Some(receipt.run_id.clone()),
                replace_labels: None,
                label: Vec::new(),
                hold: false,
                parcelle: None,
                no_tick: body.no_tick,
                inline: body.inline || !tmux::is_tmux_program_available(tmux_bin),
            },
        )?;

        return Ok(json!({
            "ok": true,
            "mode": "followup",
            "message": format!("Enqueued follow-up task on branch '{}'", receipt.branch),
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

fn first_line_preview(text: &str, max_chars: usize) -> String {
    let first_line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut out: String = first_line.chars().take(max_chars).collect();
    if first_line.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;
    use tempfile::tempdir;

    fn run_git(cwd: &std::path::Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn http_call(
        port: u16,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&Value>,
    ) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let body_bytes = body
            .map(|b| serde_json::to_vec(b).unwrap())
            .unwrap_or_default();
        let mut raw_req = format!(
            "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: {}\r\n",
            method,
            path,
            port,
            body_bytes.len()
        );
        if let Some(t) = token {
            raw_req.push_str(&format!("X-Vignoble-Token: {}\r\n", t));
        }
        if !body_bytes.is_empty() {
            raw_req.push_str("Content-Type: application/json\r\n");
        }
        raw_req.push_str("\r\n");
        stream.write_all(raw_req.as_bytes()).unwrap();
        if !body_bytes.is_empty() {
            stream.write_all(&body_bytes).unwrap();
        }
        stream.flush().unwrap();

        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        let (headers, resp_body) = resp.split_once("\r\n\r\n").unwrap();
        let status_line = headers.lines().next().unwrap();
        let status_code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status_code, resp_body.to_string())
    }

    #[test]
    fn test_tmux_spawn_or_reuse_args_always_spawns_detached_new_session() {
        let workdir = std::path::Path::new("/wt/syrah");
        let cmd = "'/usr/local/bin/vignoble' saisonnier exec --resume 'run-123'";
        let session = tmux::run_session_name("run-123");

        for alive in [false, true] {
            let args = tmux::tmux_spawn_or_reuse_args(&session, alive, workdir, cmd);
            assert_eq!(
                args,
                vec![
                    "new-session",
                    "-d",
                    "-s",
                    "saisonnier-run-123",
                    "-c",
                    "/wt/syrah",
                    cmd,
                ]
            );
        }
    }

    #[test]
    fn test_truncate_diff_utf8_respects_multibyte_boundaries() {
        // Place a 4-byte emoji ('🍇', 0xF0 0x9F 0x8D 0x87) across byte offset 200_000.
        let mut diff = "a".repeat(199_999);
        diff.push('🍇');
        diff.push_str("trailing");

        truncate_diff_utf8(&mut diff, MAX_DIFF_BYTES);
        assert!(diff.starts_with(&"a".repeat(199_999)));
        assert!(!diff.contains('🍇'));
        assert!(diff.ends_with("... (diff truncated at 200 KB) ..."));
    }

    #[test]
    fn test_ui_server_lifecycle_tasks_review_and_resume() {
        std::env::remove_var("VIGNOBLE_SAISONNIER");
        let tmp = tempdir().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        fs::create_dir_all(&repo_dir).unwrap();

        run_git(&repo_dir, &["init", "--initial-branch=main"]);
        run_git(&repo_dir, &["config", "user.name", "Test User"]);
        run_git(&repo_dir, &["config", "user.email", "test@example.com"]);
        run_git(&repo_dir, &["config", "commit.gpgsign", "false"]);
        fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "Initial commit"]);

        let resume_marker = tmp.path().join("resumed.txt");
        let cfg = format!(
            r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = '''
echo "ran $SAISONNIER_PROMPT" >> README.md
git add README.md
git commit -q -m "Worker commit"
printf 'Worker summary header:\n- Added README update\n- Committed on branch\n'
'''
resume = "printf '%s|%s|%s|%s|%s\n' '{{cep}}' '{{branch}}' \"$SAISONNIER_SESSION_PATH\" \"$SAISONNIER_SESSION_ID\" \"${{SAISONNIER_MODEL:-none}}\" > '{}'"
"#,
            resume_marker.display()
        );
        fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();

        let fake_bin_dir = tmp.path().join("fake-bin");
        fs::create_dir_all(&fake_bin_dir).unwrap();
        let tmux_args_log = tmp.path().join("tmux-args.txt");
        let fake_tmux = fake_bin_dir.join("tmux");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let fake_tmux_script = format!(
                "#!/bin/sh\nif [ \"$1\" = \"-V\" ]; then echo 'tmux 3.4'; exit 0; fi\nif [ \"$1\" = \"-L\" ]; then shift 2; fi\ncase \"$1\" in\n  has-session) exit 1 ;;\n  list-sessions|set-option|bind-key) exit 0 ;;\nesac\nprintf '%s\\n' \"$@\" > '{}'\nfor last; do :; done\nexec /bin/sh -c \"$last\"\n",
                tmux_args_log.display()
            );
            fs::write(&fake_tmux, fake_tmux_script).unwrap();
            let mut perms = fs::metadata(&fake_tmux).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_tmux, perms).unwrap();
        }

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut state = ServerState::new(
            repo_dir.clone(),
            false,
            "test-secret-token".to_string(),
            port,
        );
        #[cfg(unix)]
        {
            state.tmux_program = fake_tmux;
        }
        let server_state = Arc::new(state);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = handle_connection(stream, &server_state);
            }
        });

        // 1. Static HTML, CSS, and JS bundle load without a token and include foldable summary card UI.
        let (code, html) = http_call(port, "GET", "/", None, None);
        assert_eq!(code, 200);
        assert!(html.contains("<div id=\"root\"></div>"));
        let (js_code, js_bundle) = http_call(port, "GET", "/app.js", None, None);
        assert_eq!(js_code, 200);
        assert!(js_bundle.contains("summary-toggle"));
        assert!(js_bundle.contains("summary-body"));
        assert!(js_bundle.contains("detail-title-edit-form"));
        assert!(js_bundle.contains("Optional short title (defaults to first line of prompt)"));
        let (css_code, css_bundle) = http_call(port, "GET", "/app.css", None, None);
        assert_eq!(css_code, 200);
        assert!(css_bundle.contains(".summary-toggle"));
        assert!(css_bundle.contains(".detail-title-edit-form"));
        assert!(css_bundle.contains("white-space: pre-wrap"));

        // 2. Unauthenticated, bad Host, and cross-origin API requests fail with 403.
        let (unauth_code, _) = http_call(port, "GET", "/api/state", None, None);
        assert_eq!(unauth_code, 403);

        let mut bad_host_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        bad_host_stream
            .write_all(
                b"GET /api/state HTTP/1.1\r\nHost: evil.example.com\r\nX-Vignoble-Token: test-secret-token\r\n\r\n",
            )
            .unwrap();
        let mut bad_host_resp = String::new();
        bad_host_stream.read_to_string(&mut bad_host_resp).unwrap();
        assert!(bad_host_resp.starts_with("HTTP/1.1 403"));

        let mut no_host_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        no_host_stream
            .write_all(b"GET /api/state HTTP/1.1\r\nX-Vignoble-Token: test-secret-token\r\n\r\n")
            .unwrap();
        let mut no_host_resp = String::new();
        no_host_stream.read_to_string(&mut no_host_resp).unwrap();
        assert!(no_host_resp.starts_with("HTTP/1.1 403"));

        let mut bad_origin_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        bad_origin_stream
            .write_all(
                format!(
                    "POST /api/tick HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nOrigin: https://evil.example.com\r\nX-Vignoble-Token: test-secret-token\r\nContent-Length: 2\r\n\r\n{{}}",
                    port
                )
                .as_bytes(),
            )
            .unwrap();
        let mut bad_origin_resp = String::new();
        bad_origin_stream
            .read_to_string(&mut bad_origin_resp)
            .unwrap();
        assert!(bad_origin_resp.starts_with("HTTP/1.1 403"));

        // Reject oversized Content-Length before allocating the request buffer.
        let mut huge_body_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        huge_body_stream
            .write_all(
                format!(
                    "POST /api/tasks HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Vignoble-Token: test-secret-token\r\nContent-Length: 99999999\r\n\r\n",
                    port
                )
                .as_bytes(),
            )
            .unwrap();
        let mut huge_body_resp = String::new();
        huge_body_stream
            .read_to_string(&mut huge_body_resp)
            .unwrap();
        assert!(huge_body_resp.starts_with("HTTP/1.1 400"));

        // 3. Reject path traversal in worktree names, then create a valid cep worktree.
        let (bad_wt_code, _) = http_call(
            port,
            "POST",
            "/api/worktrees",
            Some("test-secret-token"),
            Some(&json!({ "name": "../outside" })),
        );
        assert_eq!(bad_wt_code, 400);

        let (wt_code, wt_body) = http_call(
            port,
            "POST",
            "/api/worktrees",
            Some("test-secret-token"),
            Some(&json!({ "name": "syrah" })),
        );
        assert_eq!(wt_code, 200, "body: {}", wt_body);

        // 4. Enqueue two tasks with --no-tick, edit the first, prioritize the second, then delete the second.
        let (enq_code, enq_body) = http_call(
            port,
            "POST",
            "/api/tasks",
            Some("test-secret-token"),
            Some(&json!({
                "prompt": "Initial prompt",
                "branch": "feat/ui-task",
                "no_tick": true
            })),
        );
        assert_eq!(enq_code, 200);
        let enq_json: Value = serde_json::from_str(&enq_body).unwrap();
        let task_id = enq_json["state"]["queued"][0]["task_id"]
            .as_str()
            .unwrap()
            .to_string();

        let (enq2_code, enq2_body) = http_call(
            port,
            "POST",
            "/api/tasks",
            Some("test-secret-token"),
            Some(&json!({
                "prompt": "Second task to delete",
                "branch": "feat/to-delete",
                "no_tick": true
            })),
        );
        assert_eq!(enq2_code, 200);
        let enq2_json: Value = serde_json::from_str(&enq2_body).unwrap();
        let task2_id = enq2_json["state"]["queued"][1]["task_id"]
            .as_str()
            .unwrap()
            .to_string();

        let (del_code, del_body) = http_call(
            port,
            "DELETE",
            &format!("/api/tasks/{}", task2_id),
            Some("test-secret-token"),
            None,
        );
        assert_eq!(del_code, 200);
        let del_json: Value = serde_json::from_str(&del_body).unwrap();
        assert_eq!(del_json["state"]["queued"].as_array().unwrap().len(), 1);

        // Reject shell metacharacters in model override.
        let (bad_edit_code, _) = http_call(
            port,
            "PUT",
            &format!("/api/tasks/{}", task_id),
            Some("test-secret-token"),
            Some(&json!({
                "model": "sonnet; touch /tmp/pwn"
            })),
        );
        assert_eq!(bad_edit_code, 400);

        let (edit_code, edit_body) = http_call(
            port,
            "PUT",
            &format!("/api/tasks/{}", task_id),
            Some("test-secret-token"),
            Some(&json!({
                "prompt": "Edited prompt from UI",
                "branch": "feat/ui-edited"
            })),
        );
        assert_eq!(edit_code, 200);
        let edit_json: Value = serde_json::from_str(&edit_body).unwrap();
        assert_eq!(
            edit_json["state"]["queued"][0]["prompt"],
            "Edited prompt from UI"
        );
        assert_eq!(edit_json["state"]["queued"][0]["branch"], "feat/ui-edited");

        // 5. Run tick inline to execute the queued task on syrah.
        let (tick_code, tick_body) = http_call(
            port,
            "POST",
            "/api/tick",
            Some("test-secret-token"),
            Some(&json!({ "inline": true })),
        );
        assert_eq!(tick_code, 200, "tick failed: {}", tick_body);
        let tick_json: Value = serde_json::from_str(&tick_body).unwrap();
        assert_eq!(tick_json["state"]["queued"].as_array().unwrap().len(), 0);
        assert_eq!(tick_json["state"]["recent"].as_array().unwrap().len(), 1);
        let run_id = tick_json["state"]["recent"][0]["run_id"]
            .as_str()
            .unwrap()
            .to_string();

        // 6. Inspect run detail and toggle `seen` state.
        let (detail_code, detail_body) = http_call(
            port,
            "GET",
            &format!("/api/runs/{}", run_id),
            Some("test-secret-token"),
            None,
        );
        assert_eq!(detail_code, 200);
        let detail_json: Value = serde_json::from_str(&detail_body).unwrap();
        assert_eq!(detail_json["receipt"]["seen"], true);
        assert_eq!(
            detail_json["receipt"]["summary"],
            "Worker summary header:\n- Added README update\n- Committed on branch"
        );
        assert_eq!(detail_json["cep_held"], false);
        assert_eq!(detail_json["branch_exists"], true);
        assert!(detail_json["branch_checked_out_in"].is_null());
        assert_eq!(
            detail_json["resume_cli_command"],
            "saisonnier resume feat/ui-edited"
        );
        assert_eq!(detail_json["commits"].as_array().unwrap().len(), 1);
        assert!(detail_json["diff"]
            .as_str()
            .unwrap()
            .contains("ran Edited prompt from UI"));

        let (seen_code, seen_body) = http_call(
            port,
            "POST",
            &format!("/api/runs/{}/seen?seen=0", run_id),
            Some("test-secret-token"),
            None,
        );
        assert_eq!(seen_code, 200);
        let seen_json: Value = serde_json::from_str(&seen_body).unwrap();
        assert_eq!(seen_json["receipt"]["seen"], false);

        // Lock syrah under this run to verify `resume_cli_command` uses `<cep>` while held.
        let git = GitRunner::new(&repo_dir, false);
        let syrah_wt = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        git_core::worktree::lock_worktree(
            &git,
            &syrah_wt.path,
            Some(&format!("saisonnier:{} (feat/ui-edited)", run_id)),
        )
        .unwrap();
        let (held_detail_code, held_detail_body) = http_call(
            port,
            "GET",
            &format!("/api/runs/{}", run_id),
            Some("test-secret-token"),
            None,
        );
        assert_eq!(held_detail_code, 200);
        let held_detail_json: Value = serde_json::from_str(&held_detail_body).unwrap();
        assert_eq!(held_detail_json["cep_held"], true);
        assert_eq!(
            held_detail_json["resume_cli_command"],
            "saisonnier resume syrah"
        );
        git_core::worktree::unlock_worktree(&git, &syrah_wt.path).unwrap();

        // 7. Trigger resume on the finished run (inline mode).
        let expected_session_path = detail_json["receipt"]["session_path"]
            .as_str()
            .unwrap()
            .to_string();
        let expected_session_id = detail_json["receipt"]["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(!expected_session_path.is_empty());
        assert!(!expected_session_id.is_empty());

        let (res_code, res_body) = http_call(
            port,
            "POST",
            &format!("/api/runs/{}/resume", run_id),
            Some("test-secret-token"),
            Some(&json!({ "mode": "inline", "model": "sonnet:high" })),
        );
        assert_eq!(res_code, 200, "resume failed: {}", res_body);
        assert_eq!(
            fs::read_to_string(&resume_marker).unwrap().trim(),
            format!(
                "syrah|feat/ui-edited|{}|{}|sonnet:high",
                expected_session_path, expected_session_id
            )
        );

        // 7b. Verify branch recovery in UI: deleted branch (`branch_exists: false`, `branch_action: "recreate"`)
        //     and branch checked out in main worktree (`branch_checked_out_in: "my-repo"`, `branch_action: "detach_holder"`).
        run_git(&repo_dir, &["branch", "-D", "feat/ui-edited"]);
        let (_, deleted_detail_body) = http_call(
            port,
            "GET",
            &format!("/api/runs/{}", run_id),
            Some("test-secret-token"),
            None,
        );
        let deleted_detail_json: Value = serde_json::from_str(&deleted_detail_body).unwrap();
        assert_eq!(deleted_detail_json["branch_exists"], false);

        let (no_action_code, _) = http_call(
            port,
            "POST",
            &format!("/api/runs/{}/resume", run_id),
            Some("test-secret-token"),
            Some(&json!({ "mode": "inline" })),
        );
        assert_eq!(no_action_code, 400);

        let (recreate_code, recreate_body) = http_call(
            port,
            "POST",
            &format!("/api/runs/{}/resume", run_id),
            Some("test-secret-token"),
            Some(&json!({ "mode": "inline", "branch_action": "recreate" })),
        );
        assert_eq!(
            recreate_code, 200,
            "recreate resume failed: {}",
            recreate_body
        );
        assert!(git.branch_exists("feat/ui-edited", None));

        run_git(&repo_dir, &["checkout", "feat/ui-edited"]);
        let (_, holder_detail_body) = http_call(
            port,
            "GET",
            &format!("/api/runs/{}", run_id),
            Some("test-secret-token"),
            None,
        );
        let holder_detail_json: Value = serde_json::from_str(&holder_detail_body).unwrap();
        assert_eq!(holder_detail_json["branch_exists"], true);
        assert_eq!(holder_detail_json["branch_checked_out_in"], "my-repo");
        // Because `.vignoble.toml` is untracked in `my-repo`, `branch_holder_can_detach` is false until excluded/cleaned.
        assert_eq!(holder_detail_json["branch_holder_can_detach"], false);

        let (detach_code, detach_body) = http_call(
            port,
            "POST",
            &format!("/api/runs/{}/resume", run_id),
            Some("test-secret-token"),
            Some(&json!({ "mode": "inline", "branch_action": "detach" })),
        );
        assert_eq!(detach_code, 200, "detach resume failed: {}", detach_body);

        fs::write(repo_dir.join(".git/info/exclude"), ".vignoble.toml\n").unwrap();
        let (_, clean_holder_body) = http_call(
            port,
            "GET",
            &format!("/api/runs/{}", run_id),
            Some("test-secret-token"),
            None,
        );
        let clean_holder_json: Value = serde_json::from_str(&clean_holder_body).unwrap();
        assert_eq!(clean_holder_json["branch_holder_can_detach"], true);

        let (detach_holder_code, detach_holder_body) = http_call(
            port,
            "POST",
            &format!("/api/runs/{}/resume", run_id),
            Some("test-secret-token"),
            Some(&json!({ "mode": "inline", "branch_action": "detach_holder" })),
        );
        assert_eq!(
            detach_holder_code, 200,
            "detach_holder resume failed: {}",
            detach_holder_body
        );
        run_git(&repo_dir, &["checkout", "main"]);

        // 7c. Trigger resume in tmux mode using the server's configured fake tmux binary.
        #[cfg(unix)]
        {
            fs::write(&resume_marker, "").unwrap();
            let (tmux_res_code, tmux_res_body) = http_call(
                port,
                "POST",
                &format!("/api/runs/{}/resume", run_id),
                Some("test-secret-token"),
                Some(&json!({ "mode": "tmux", "model": "opus:high" })),
            );

            assert_eq!(tmux_res_code, 200, "tmux resume failed: {}", tmux_res_body);
            let tmux_res_json: Value = serde_json::from_str(&tmux_res_body).unwrap();
            assert_eq!(tmux_res_json["mode"], "tmux");
            assert_eq!(tmux_res_json["attach_command"], "saisonnier resume syrah");
            assert_eq!(
                tmux_res_json["tmux_session"],
                format!("saisonnier-{}", run_id)
            );
            assert_eq!(
                fs::read_to_string(&resume_marker).unwrap().trim(),
                format!(
                    "syrah|feat/ui-edited|{}|{}|opus:high",
                    expected_session_path, expected_session_id
                )
            );
            let logged_tmux_args: Vec<String> = fs::read_to_string(&tmux_args_log)
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect();
            assert_eq!(
                &logged_tmux_args[..4],
                &[
                    "new-session".to_string(),
                    "-d".to_string(),
                    "-s".to_string(),
                    format!("saisonnier-{}", run_id),
                ]
            );
        }

        // 7c. Enqueue a follow-up task while syrah is claimed, verify run-now ordering, then release syrah.
        let (fu_code, fu_body) = http_call(
            port,
            "POST",
            &format!("/api/runs/{}/resume", run_id),
            Some("test-secret-token"),
            Some(&json!({
                "mode": "followup",
                "follow_up_prompt": "Follow up on branch",
                "no_tick": true
            })),
        );
        assert_eq!(fu_code, 200, "followup resume failed: {}", fu_body);

        // Because syrah is claimed by the earlier resume, enqueueing while busy keeps the follow-up in queue
        // if no free cep exists, or starts it if syrah was released. Ensure queue is drained cleanly.
        let (rel_code, rel_body) = http_call(
            port,
            "POST",
            "/api/worktrees/syrah/release",
            Some("test-secret-token"),
            Some(&json!({ "no_tick": true })),
        );
        assert_eq!(rel_code, 200, "release failed: {}", rel_body);

        let (drain_code, _) = http_call(
            port,
            "POST",
            "/api/tick",
            Some("test-secret-token"),
            Some(&json!({ "inline": true })),
        );
        assert_eq!(drain_code, 200);

        // 8. Clean finished runs.
        let (clean_code, clean_body) = http_call(
            port,
            "POST",
            "/api/clean",
            Some("test-secret-token"),
            Some(&json!({ "all": true })),
        );
        assert_eq!(clean_code, 200);
        let clean_json: Value = serde_json::from_str(&clean_body).unwrap();
        assert_eq!(clean_json["state"]["recent"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn test_ui_server_labels_lifecycle() {
        let tmp = tempdir().unwrap();
        let repo_dir = tmp.path().join("labeled-repo");
        fs::create_dir_all(&repo_dir).unwrap();

        run_git(&repo_dir, &["init", "--initial-branch=main"]);
        run_git(&repo_dir, &["config", "user.name", "Test User"]);
        run_git(&repo_dir, &["config", "user.email", "test@example.com"]);
        run_git(&repo_dir, &["config", "commit.gpgsign", "false"]);
        fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "Initial commit"]);

        let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = '''
if [ ! -f "$SAISONNIER_SESSION_PATH" ]; then
  printf '{"type":"session","id":"00000000-0000-4000-8000-000000000555"}\n' > "$SAISONNIER_SESSION_PATH"
fi
printf '{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Handled: %s"}]}}\n' "$SAISONNIER_PROMPT" >> "$SAISONNIER_SESSION_PATH"
echo "labels=$SAISONNIER_LABELS" >> README.md
git add README.md
git commit -m "Labeled worker commit"
'''
"#;
        fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_state = Arc::new(ServerState::new(
            repo_dir.clone(),
            false,
            "label-test-token".to_string(),
            port,
        ));

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = handle_connection(stream, &server_state);
            }
        });

        let (wt_code, _) = http_call(
            port,
            "POST",
            "/api/worktrees",
            Some("label-test-token"),
            Some(&json!({ "name": "merlot" })),
        );
        assert_eq!(wt_code, 200);

        // 1. Enqueue a task with initial title, labels map (including multi-value), and spec list.
        let (enq_code, enq_body) = http_call(
            port,
            "POST",
            "/api/tasks",
            Some("label-test-token"),
            Some(&json!({
                "title": "  Auth Feature v1  ",
                "prompt": "Build auth feature",
                "branch": "feat/auth",
                "labels": {
                    "feature": ["auth"],
                    "env": "staging",
                    "depends-on": ["3", "5"]
                },
                "label": ["+priority=high"],
                "no_tick": true
            })),
        );
        assert_eq!(enq_code, 200, "enqueue failed: {}", enq_body);
        let enq_json: Value = serde_json::from_str(&enq_body).unwrap();
        let queued = &enq_json["state"]["queued"][0];
        let task_id = queued["task_id"].as_str().unwrap().to_string();
        assert_eq!(queued["title"], "Auth Feature v1");
        assert_eq!(
            queued["labels"],
            json!({
                "depends-on": ["3", "5"],
                "env": ["staging"],
                "feature": ["auth"],
                "priority": ["high"]
            })
        );

        // Reject invalid label keys when enqueuing.
        let (bad_enq_code, _) = http_call(
            port,
            "POST",
            "/api/tasks",
            Some("label-test-token"),
            Some(&json!({
                "prompt": "Bad label",
                "labels": { "bad key": "val" },
                "no_tick": true
            })),
        );
        assert_eq!(bad_enq_code, 400);

        // 2. Edit queued task title and labels via PATCH /api/tasks/:id (without prompt).
        let (patch_code, patch_body) = http_call(
            port,
            "PATCH",
            &format!("/api/tasks/{}", task_id),
            Some("label-test-token"),
            Some(&json!({
                "title": "Auth Feature v2",
                "labels": {
                    "feature": ["auth"],
                    "team": ["identity"],
                    "depends-on": ["3", "5"]
                }
            })),
        );
        assert_eq!(patch_code, 200, "patch task failed: {}", patch_body);
        let patch_json: Value = serde_json::from_str(&patch_body).unwrap();
        assert_eq!(patch_json["state"]["queued"][0]["title"], "Auth Feature v2");
        assert_eq!(
            patch_json["state"]["queued"][0]["labels"],
            json!({
                "depends-on": ["3", "5"],
                "feature": ["auth"],
                "team": ["identity"]
            })
        );

        // 3. Execute tick inline so the task becomes a finished run with inherited title and labels.
        let (tick_code, tick_body) = http_call(
            port,
            "POST",
            "/api/tick",
            Some("label-test-token"),
            Some(&json!({ "inline": true })),
        );
        assert_eq!(tick_code, 200, "tick failed: {}", tick_body);
        let tick_json: Value = serde_json::from_str(&tick_body).unwrap();
        let run_summary = &tick_json["state"]["recent"][0];
        let run_id = run_summary["run_id"].as_str().unwrap().to_string();
        assert_eq!(run_summary["title"], "Auth Feature v2");
        assert_eq!(
            run_summary["labels"],
            json!({
                "depends-on": ["3", "5"],
                "feature": ["auth"],
                "team": ["identity"]
            })
        );

        // 4. Update RunReceipt title via PATCH /api/runs/:id (and verify clearing with "" then setting again)
        //    and update RunReceipt labels via PATCH /api/runs/:id/labels using specs (+key:val, -key).
        let (clear_title_code, clear_title_body) = http_call(
            port,
            "PATCH",
            &format!("/api/runs/{}", run_id),
            Some("label-test-token"),
            Some(&json!({ "title": "   " })),
        );
        assert_eq!(
            clear_title_code, 200,
            "clear title failed: {}",
            clear_title_body
        );
        let clear_title_json: Value = serde_json::from_str(&clear_title_body).unwrap();
        assert!(clear_title_json["receipt"]["title"].is_null());

        let (set_title_code, set_title_body) = http_call(
            port,
            "POST",
            &format!("/api/runs/{}/title", run_id),
            Some("label-test-token"),
            Some(&json!({ "title": "OAuth PKCE Flow" })),
        );
        assert_eq!(set_title_code, 200, "set title failed: {}", set_title_body);
        let set_title_json: Value = serde_json::from_str(&set_title_body).unwrap();
        assert_eq!(set_title_json["receipt"]["title"], "OAuth PKCE Flow");
        assert_eq!(
            set_title_json["state"]["recent"][0]["title"],
            "OAuth PKCE Flow"
        );
        let (run_lbl_code, run_lbl_body) = http_call(
            port,
            "PATCH",
            &format!("/api/runs/{}/labels", run_id),
            Some("label-test-token"),
            Some(&json!({
                "specs": ["+stage:review", "-team:identity", "-feature:auth", "feature=oauth,pkce"]
            })),
        );
        assert_eq!(
            run_lbl_code, 200,
            "run label update failed: {}",
            run_lbl_body
        );
        let run_lbl_json: Value = serde_json::from_str(&run_lbl_body).unwrap();
        assert_eq!(
            run_lbl_json["receipt"]["labels"],
            json!({
                "depends-on": ["3", "5"],
                "feature": ["oauth", "pkce"],
                "stage": ["review"]
            })
        );
        assert_eq!(
            run_lbl_json["state"]["recent"][0]["labels"],
            json!({
                "depends-on": ["3", "5"],
                "feature": ["oauth", "pkce"],
                "stage": ["review"]
            })
        );

        // 5. Enqueue follow-up run with no_tick=true and verify it inherits the receipt's updated multi-value labels.
        let (fu_code, fu_body) = http_call(
            port,
            "POST",
            &format!("/api/runs/{}/resume", run_id),
            Some("label-test-token"),
            Some(&json!({
                "mode": "followup",
                "follow_up_prompt": "Add OAuth PKCE test coverage",
                "no_tick": true
            })),
        );
        assert_eq!(fu_code, 200, "followup failed: {}", fu_body);
        let fu_json: Value = serde_json::from_str(&fu_body).unwrap();
        let followup_task = &fu_json["state"]["queued"][0];
        assert_eq!(followup_task["branch"], "feat/auth");
        assert_eq!(followup_task["title"], "OAuth PKCE Flow");
        assert_eq!(followup_task["continue_from"], json!(run_id));
        assert_eq!(
            followup_task["labels"],
            json!({
                "depends-on": ["3", "5"],
                "feature": ["oauth", "pkce"],
                "stage": ["review"]
            })
        );

        // 6. Execute tick inline for the follow-up task and verify its session file continues the parent session.
        let (fu_tick_code, fu_tick_body) = http_call(
            port,
            "POST",
            "/api/tick",
            Some("label-test-token"),
            Some(&json!({ "inline": true })),
        );
        assert_eq!(fu_tick_code, 200, "followup tick failed: {}", fu_tick_body);
        let fu_tick_json: Value = serde_json::from_str(&fu_tick_body).unwrap();
        let recent_runs = fu_tick_json["state"]["recent"].as_array().unwrap();
        assert_eq!(recent_runs.len(), 2);
        let child_run = recent_runs
            .iter()
            .find(|r| r["run_id"].as_str() != Some(run_id.as_str()))
            .unwrap();
        let parent_run = recent_runs
            .iter()
            .find(|r| r["run_id"].as_str() == Some(run_id.as_str()))
            .unwrap();
        assert_eq!(child_run["continue_from"], json!(run_id));
        assert_eq!(child_run["session_id"], parent_run["session_id"]);

        let parent_session_path = PathBuf::from(parent_run["session_path"].as_str().unwrap());
        let child_session_path = PathBuf::from(child_run["session_path"].as_str().unwrap());
        let parent_session = fs::read_to_string(&parent_session_path).unwrap();
        let child_session = fs::read_to_string(&child_session_path).unwrap();
        assert_eq!(parent_session.lines().count(), 2);
        assert!(parent_session.contains("Handled: Build auth feature"));
        assert!(!parent_session.contains("Handled: Add OAuth PKCE test coverage"));
        assert_eq!(child_session.lines().count(), 3);
        assert!(child_session.starts_with(&parent_session));
        assert!(child_session.contains("Handled: Add OAuth PKCE test coverage"));
    }

    #[test]
    fn test_ui_server_hold_creation_toggling_and_run_task_now() {
        let tmp = tempdir().unwrap();
        let repo_dir = tmp.path().join("hold-repo");
        fs::create_dir_all(&repo_dir).unwrap();

        run_git(&repo_dir, &["init", "--initial-branch=main"]);
        run_git(&repo_dir, &["config", "user.name", "Test User"]);
        run_git(&repo_dir, &["config", "user.email", "test@example.com"]);
        run_git(&repo_dir, &["config", "commit.gpgsign", "false"]);
        fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "Initial commit"]);

        let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = '''
echo "ran $SAISONNIER_PROMPT" >> README.md
git add README.md
git commit -m "Held worker commit"
'''
"#;
        fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut state =
            ServerState::new(repo_dir.clone(), false, "hold-test-token".to_string(), port);
        state.tmux_program = PathBuf::from("/nonexistent/tmux");
        let server_state = Arc::new(state);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = handle_connection(stream, &server_state);
            }
        });

        let (wt_code, _) = http_call(
            port,
            "POST",
            "/api/worktrees",
            Some("hold-test-token"),
            Some(&json!({ "name": "pinot" })),
        );
        assert_eq!(wt_code, 200);

        // 1. Enqueue a task with `hold: true` while a free cep (`pinot`) is available.
        let (enq_code, enq_body) = http_call(
            port,
            "POST",
            "/api/tasks",
            Some("hold-test-token"),
            Some(&json!({
                "prompt": "Held UI task",
                "branch": "feat/ui-held",
                "hold": true
            })),
        );
        assert_eq!(enq_code, 200, "enqueue failed: {}", enq_body);
        let enq_json: Value = serde_json::from_str(&enq_body).unwrap();
        assert_eq!(enq_json["state"]["queued"].as_array().unwrap().len(), 1);
        assert_eq!(enq_json["state"]["recent"].as_array().unwrap().len(), 0);
        assert_eq!(enq_json["state"]["queued"][0]["hold"], true);
        let task_id = enq_json["state"]["queued"][0]["task_id"]
            .as_str()
            .unwrap()
            .to_string();

        // 2. Toggle `hold` off with `no_tick: true` and back on via PATCH /api/tasks/:id and POST /api/tasks/:id/{hold,unhold}.
        let (unhold_code, unhold_body) = http_call(
            port,
            "PATCH",
            &format!("/api/tasks/{}", task_id),
            Some("hold-test-token"),
            Some(&json!({ "hold": false, "no_tick": true })),
        );
        assert_eq!(unhold_code, 200);
        let unhold_json: Value = serde_json::from_str(&unhold_body).unwrap();
        assert_eq!(unhold_json["state"]["queued"][0]["hold"], false);
        assert_eq!(unhold_json["state"]["recent"].as_array().unwrap().len(), 0);

        let (rehold_code, rehold_body) = http_call(
            port,
            "POST",
            &format!("/api/tasks/{}/hold", task_id),
            Some("hold-test-token"),
            None,
        );
        assert_eq!(rehold_code, 200);
        let rehold_json: Value = serde_json::from_str(&rehold_body).unwrap();
        assert_eq!(rehold_json["state"]["queued"][0]["hold"], true);

        let (unhold_ep_code, unhold_ep_body) = http_call(
            port,
            "POST",
            &format!("/api/tasks/{}/unhold", task_id),
            Some("hold-test-token"),
            Some(&json!({ "no_tick": true })),
        );
        assert_eq!(unhold_ep_code, 200);
        let unhold_ep_json: Value = serde_json::from_str(&unhold_ep_body).unwrap();
        assert_eq!(unhold_ep_json["state"]["queued"][0]["hold"], false);
        assert_eq!(
            unhold_ep_json["state"]["recent"].as_array().unwrap().len(),
            0
        );

        let (patch_rehold_code, patch_rehold_body) = http_call(
            port,
            "PATCH",
            &format!("/api/tasks/{}", task_id),
            Some("hold-test-token"),
            Some(&json!({ "hold": true })),
        );
        assert_eq!(patch_rehold_code, 200);
        let patch_rehold_json: Value = serde_json::from_str(&patch_rehold_body).unwrap();
        assert_eq!(patch_rehold_json["state"]["queued"][0]["hold"], true);

        // 3. Enqueue a second held task, then unhold the first task without `no_tick`:
        //    since `pinot` is free, unholding automatically runs tick and completes the first task.
        let (enq2_code, enq2_body) = http_call(
            port,
            "POST",
            "/api/tasks",
            Some("hold-test-token"),
            Some(&json!({
                "prompt": "Second held UI task",
                "branch": "feat/ui-held-2",
                "hold": true
            })),
        );
        assert_eq!(enq2_code, 200);
        let enq2_json: Value = serde_json::from_str(&enq2_body).unwrap();
        let task2_id = enq2_json["state"]["queued"][1]["task_id"]
            .as_str()
            .unwrap()
            .to_string();

        let (auto_unhold_code, auto_unhold_body) = http_call(
            port,
            "POST",
            &format!("/api/tasks/{}/unhold", task_id),
            Some("hold-test-token"),
            None,
        );
        assert_eq!(
            auto_unhold_code, 200,
            "unhold auto-tick failed: {}",
            auto_unhold_body
        );
        let auto_unhold_json: Value = serde_json::from_str(&auto_unhold_body).unwrap();
        assert_eq!(
            auto_unhold_json["state"]["queued"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            auto_unhold_json["state"]["queued"][0]["task_id"],
            json!(task2_id)
        );
        assert_eq!(
            auto_unhold_json["state"]["recent"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            auto_unhold_json["state"]["recent"][0]["branch"],
            "feat/ui-held"
        );
        assert_eq!(
            auto_unhold_json["state"]["recent"][0]["status"],
            "completed"
        );

        // 4. Call `POST /api/tasks/:id/run` on the remaining held task: it clears `hold` and runs immediately on `pinot`.
        let (run_code, run_body) = http_call(
            port,
            "POST",
            &format!("/api/tasks/{}/run", task2_id),
            Some("hold-test-token"),
            None,
        );
        assert_eq!(run_code, 200, "run_task_now failed: {}", run_body);
        let run_json: Value = serde_json::from_str(&run_body).unwrap();
        assert_eq!(run_json["state"]["queued"].as_array().unwrap().len(), 0);
        assert_eq!(run_json["state"]["recent"].as_array().unwrap().len(), 2);
        let branches: Vec<&str> = run_json["state"]["recent"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["branch"].as_str().unwrap())
            .collect();
        assert!(branches.contains(&"feat/ui-held"));
        assert!(branches.contains(&"feat/ui-held-2"));
    }

    #[test]
    fn test_dispatch_api_oneshot_state_and_enqueue_with_version_envelope() {
        let tmp = tempdir().unwrap();
        let repo_dir = tmp.path().join("oneshot-repo");
        fs::create_dir_all(&repo_dir).unwrap();

        run_git(&repo_dir, &["init", "--initial-branch=main"]);
        run_git(&repo_dir, &["config", "user.name", "Test User"]);
        run_git(&repo_dir, &["config", "user.email", "test@example.com"]);
        run_git(&repo_dir, &["config", "commit.gpgsign", "false"]);
        fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "Initial commit"]);

        let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = "true"
"#;
        fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();

        let state_payload =
            dispatch_api_oneshot(&repo_dir, false, "GET", "/api/state", &[]).unwrap();
        assert_eq!(state_payload["version"], json!(crate::VERSION));
        assert_eq!(state_payload["api_version"], json!(API_VERSION));
        assert_eq!(state_payload["repo_name"], json!("oneshot-repo"));
        assert!(state_payload["worktrees"].is_array());
        assert_eq!(state_payload["queued"], json!([]));
        assert_eq!(state_payload["active"], json!([]));
        assert_eq!(state_payload["recent"], json!([]));

        let stripped_state = dispatch_api_oneshot(&repo_dir, false, "get", "state", &[]).unwrap();
        assert_eq!(stripped_state["version"], json!(crate::VERSION));
        assert_eq!(stripped_state["api_version"], json!(API_VERSION));
        assert_eq!(stripped_state["repo_name"], json!("oneshot-repo"));

        let body = serde_json::to_vec(&json!({
            "title": "Oneshot Task",
            "prompt": "Implement oneshot test",
            "branch": "feat/oneshot",
            "no_tick": true
        }))
        .unwrap();
        let enq_payload =
            dispatch_api_oneshot(&repo_dir, false, "POST", "/api/tasks", &body).unwrap();
        assert_eq!(enq_payload["ok"], json!(true));
        assert_eq!(enq_payload["version"], json!(crate::VERSION));
        assert_eq!(enq_payload["api_version"], json!(API_VERSION));
        assert_eq!(enq_payload["state"]["version"], json!(crate::VERSION));
        assert_eq!(enq_payload["state"]["api_version"], json!(API_VERSION));
        assert_eq!(enq_payload["state"]["queued"].as_array().unwrap().len(), 1);
        assert_eq!(
            enq_payload["state"]["queued"][0]["title"],
            json!("Oneshot Task")
        );
        assert_eq!(
            enq_payload["state"]["queued"][0]["branch"],
            json!("feat/oneshot")
        );
    }

    #[test]
    fn test_dispatch_parcelle_api_local_executes_in_process() {
        let tmp = tempdir().unwrap();
        let repo_dir = tmp.path().join("local-parcelle-repo");
        fs::create_dir_all(&repo_dir).unwrap();

        run_git(&repo_dir, &["init", "--initial-branch=main"]);
        run_git(&repo_dir, &["config", "user.name", "Test User"]);
        run_git(&repo_dir, &["config", "user.email", "test@example.com"]);
        run_git(&repo_dir, &["config", "commit.gpgsign", "false"]);
        fs::write(repo_dir.join("README.md"), "initial\n").unwrap();
        run_git(&repo_dir, &["add", "README.md"]);
        run_git(&repo_dir, &["commit", "-m", "Initial commit"]);

        let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = "true"
"#;
        fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();

        let parcelle = ParcelleConfig::local(repo_dir.display().to_string());
        let state = dispatch_parcelle_api(
            &parcelle,
            "local-parcelle-repo",
            "GET",
            "/api/state",
            &[],
            false,
        )
        .unwrap();
        assert_eq!(state["version"], json!(crate::VERSION));
        assert_eq!(state["api_version"], json!(API_VERSION));
        assert_eq!(state["repo_name"], json!("local-parcelle-repo"));

        let body = serde_json::to_vec(&json!({
            "title": "Local Parcelle Task",
            "prompt": "Enqueue in-process",
            "branch": "feat/local-parcelle",
            "no_tick": true
        }))
        .unwrap();
        let enq = dispatch_parcelle_api(
            &parcelle,
            "local-parcelle-repo",
            "POST",
            "/api/tasks",
            &body,
            false,
        )
        .unwrap();
        assert_eq!(enq["ok"], json!(true));
        assert_eq!(
            enq["state"]["queued"][0]["branch"],
            json!("feat/local-parcelle")
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_dispatch_parcelle_api_remote_healthy_drift_legacy_and_incompatible_api() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let control_dir = tmp.path().join("ssh-ctrl");
        fs::create_dir_all(&control_dir).unwrap();
        fs::set_permissions(&control_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let ssh_log = tmp.path().join("ssh-calls.txt");
        let write_fake_ssh = |name: &str, body: &str| -> PathBuf {
            let path = tmp.path().join(name);
            fs::write(&path, body).unwrap();
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&path, perms).unwrap();
            path
        };

        // (a) Healthy remote `vignoble api` (plus compatible RemoteBehind version drift badge and stdin forwarding).
        let healthy_ssh = write_fake_ssh(
            "fake-ssh-healthy",
            &format!(
                "#!/bin/sh\nbody=\"$(cat)\"\nprintf 'ARGS=%s|STDIN=%s\\n' \"$*\" \"$body\" >> '{}'\nprintf '{{\"ok\":true,\"version\":\"0.0.1\",\"api_version\":{},\"repo_name\":\"remote-web-ui\",\"state\":{{\"version\":\"0.0.1\",\"api_version\":{},\"repo_name\":\"remote-web-ui\",\"worktrees\":[],\"queued\":[],\"active\":[],\"recent\":[]}}}}\\n'\n",
                ssh_log.display(),
                API_VERSION,
                API_VERSION
            ),
        );

        let parcelle = ParcelleConfig::remote("devbox", "/work/web-ui");
        let payload = dispatch_parcelle_api_with_ssh(
            &parcelle,
            "devbox/web-ui",
            "POST",
            "/api/tasks",
            b"{\"prompt\":\"Remote task\"}",
            false,
            Some(&healthy_ssh),
            Some(&control_dir),
        )
        .unwrap();

        let expected_badge = format!(
            "v0.0.1 → v{} available",
            crate::VERSION.trim_start_matches('v')
        );
        assert_eq!(payload["version"], json!("0.0.1"));
        assert_eq!(payload["api_version"], json!(API_VERSION));
        assert_eq!(payload["repo_name"], json!("remote-web-ui"));
        assert_eq!(payload["version_drift"], json!(expected_badge));
        assert_eq!(payload["state"]["version_drift"], json!(expected_badge));

        let logged = fs::read_to_string(&ssh_log).unwrap();
        assert!(logged.contains("-o ControlMaster=auto"));
        assert!(logged.contains("-o BatchMode=yes"));
        assert!(logged.contains("devbox /bin/sh -c "));
        assert!(logged.contains("vignoble api --cwd"));
        assert!(logged.contains("/work/web-ui"));
        assert!(logged.contains(" -- "));
        assert!(logged.contains("POST"));
        assert!(logged.contains("/api/tasks"));
        assert!(logged.contains("|STDIN={\"prompt\":\"Remote task\"}"));

        // (b) Legacy remote binary without `api` subcommand.
        let legacy_ssh = write_fake_ssh(
            "fake-ssh-legacy",
            "#!/bin/sh\necho \"Error: Unknown command 'api'. Available suite tools: sarment, cep, saisonnier\" >&2\nexit 1\n",
        );
        let legacy_err = dispatch_parcelle_api_with_ssh(
            &parcelle,
            "devbox/web-ui",
            "GET",
            "/api/state",
            &[],
            false,
            Some(&legacy_ssh),
            Some(&control_dir),
        )
        .unwrap_err();
        assert_eq!(
            legacy_err.to_string(),
            "Remote vignoble is outdated — run 'vignoble update --parcelle devbox/web-ui'"
        );

        // (c1) Incompatible older remote `api_version`.
        let older_api_ssh = write_fake_ssh(
            "fake-ssh-older-api",
            "#!/bin/sh\nprintf '{\"version\":\"0.1.0\",\"api_version\":0,\"repo_name\":\"remote-web-ui\"}\\n'\n",
        );
        let older_api_err = dispatch_parcelle_api_with_ssh(
            &parcelle,
            "devbox/web-ui",
            "GET",
            "/api/state",
            &[],
            false,
            Some(&older_api_ssh),
            Some(&control_dir),
        )
        .unwrap_err();
        assert_eq!(
            older_api_err.to_string(),
            format!(
                "Incompatible remote vignoble api_version 0 (local: {}) — run 'vignoble update --parcelle devbox/web-ui'",
                API_VERSION
            )
        );

        // (c2) Incompatible newer remote `api_version`.
        let newer_api_ssh = write_fake_ssh(
            "fake-ssh-newer-api",
            &format!(
                "#!/bin/sh\nprintf '{{\"version\":\"99.0.0\",\"api_version\":{},\"repo_name\":\"remote-web-ui\"}}\\n'\n",
                API_VERSION + 1
            ),
        );
        let newer_api_err = dispatch_parcelle_api_with_ssh(
            &parcelle,
            "devbox/web-ui",
            "GET",
            "/api/state",
            &[],
            false,
            Some(&newer_api_ssh),
            Some(&control_dir),
        )
        .unwrap_err();
        assert_eq!(
            newer_api_err.to_string(),
            format!(
                "Remote vignoble api_version {} is newer than local ({}) — run 'vignoble update'",
                API_VERSION + 1,
                API_VERSION
            )
        );

        // (d) SSH BatchMode authentication failure.
        let auth_fail_ssh = write_fake_ssh(
            "fake-ssh-auth-fail",
            "#!/bin/sh\necho 'user@devbox: Permission denied (publickey).' >&2\nexit 255\n",
        );
        let auth_err = dispatch_parcelle_api_with_ssh(
            &parcelle,
            "devbox/web-ui",
            "GET",
            "/api/state",
            &[],
            false,
            Some(&auth_fail_ssh),
            Some(&control_dir),
        )
        .unwrap_err();
        assert_eq!(
            auth_err.to_string(),
            "🔒 SSH auth required — run 'vignoble visit devbox/web-ui'"
        );

        assert!(APP_JS.contains("vignoble visit "));
        assert!(APP_JS.contains("vignoble plant ~/path/to/repo"));
        assert!(!APP_JS.contains("parcelle visit "));
        assert!(!APP_JS.contains("parcelle plant "));

        // (e) Remote JSON error envelope on non-zero exit (matching `execute_api` stdout output).
        let json_err_ssh = write_fake_ssh(
            "fake-ssh-json-err",
            r#"#!/bin/sh
cat <<'EOF'
{"error":"No run receipt found matching 'run-999'","version":"0.4.0","api_version":1}
EOF
echo "Error: No run receipt found matching 'run-999'" >&2
exit 1
"#,
        );
        let json_err = dispatch_parcelle_api_with_ssh(
            &parcelle,
            "devbox/web-ui",
            "GET",
            "/api/runs/run-999",
            &[],
            false,
            Some(&json_err_ssh),
            Some(&control_dir),
        )
        .unwrap_err();
        assert_eq!(
            json_err.to_string(),
            "No run receipt found matching 'run-999'"
        );
    }

    #[test]
    fn test_ui_server_zero_repo_startup_and_get_parcelles() {
        let tmp = tempdir().unwrap();
        let home_dir = tmp.path().join("home");
        let non_git_cwd = tmp.path().join("not-a-git-repo");
        let planted_repo = tmp.path().join("planted-local");
        fs::create_dir_all(&home_dir).unwrap();
        fs::create_dir_all(&non_git_cwd).unwrap();
        fs::create_dir_all(&planted_repo).unwrap();

        run_git(&planted_repo, &["init", "--initial-branch=main"]);
        run_git(&planted_repo, &["config", "user.name", "Test User"]);
        run_git(&planted_repo, &["config", "user.email", "test@example.com"]);
        run_git(&planted_repo, &["config", "commit.gpgsign", "false"]);
        fs::write(planted_repo.join("README.md"), "planted\n").unwrap();
        run_git(&planted_repo, &["add", "README.md"]);
        run_git(&planted_repo, &["commit", "-m", "Initial commit"]);

        let expand_ctx = PathExpandContext::for_home(&home_dir);
        let parcelles_path = default_parcelles_toml_path(&expand_ctx);
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "planted-local",
            &ParcelleConfig::local(planted_repo.display().to_string()),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "devbox/remote-ui",
            &ParcelleConfig::remote("user@devbox", "/srv/remote-ui"),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut state = ServerState::new(
            non_git_cwd.clone(),
            false,
            "zero-repo-token".to_string(),
            port,
        );
        state.expand_ctx = Some(expand_ctx);
        let server_state = Arc::new(state);

        assert!(server_state.build_saisonnier_context().is_err());

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = handle_connection(stream, &server_state);
            }
        });

        let (code, body) = http_call(port, "GET", "/api/parcelles", Some("zero-repo-token"), None);
        assert_eq!(code, 200, "GET /api/parcelles failed: {}", body);
        let json_resp: Value = serde_json::from_str(&body).unwrap();
        let parcelles = json_resp["parcelles"].as_array().unwrap();
        assert_eq!(parcelles.len(), 2);
        assert_eq!(parcelles[0]["id"], json!("devbox/remote-ui"));
        assert_eq!(parcelles[0]["is_current"], json!(false));
        assert_eq!(parcelles[0]["planted"], json!(true));
        assert_eq!(parcelles[0]["is_remote"], json!(true));
        assert_eq!(parcelles[0]["host"], json!("user@devbox"));

        assert_eq!(parcelles[1]["id"], json!("planted-local"));
        assert_eq!(parcelles[1]["is_current"], json!(false));
        assert_eq!(parcelles[1]["planted"], json!(true));
        assert_eq!(parcelles[1]["is_remote"], json!(false));
        assert!(parcelles[1]["host"].is_null());

        let (current_code, current_body) = http_call(
            port,
            "GET",
            "/api/state?parcelle=current",
            Some("zero-repo-token"),
            None,
        );
        assert_eq!(
            current_code, 400,
            "expected 400 for parcelle=current outside git repo, got: {}",
            current_body
        );

        let (state_code, state_body) = http_call(
            port,
            "GET",
            "/api/state?parcelle=planted-local",
            Some("zero-repo-token"),
            None,
        );
        assert_eq!(state_code, 200, "GET /api/state failed: {}", state_body);
        let state_json: Value = serde_json::from_str(&state_body).unwrap();
        assert_eq!(state_json["repo_name"], json!("planted-local"));
    }

    #[test]
    fn test_ui_server_unplanted_current_repo_and_plant_endpoint() {
        let tmp = tempdir().unwrap();
        let home_dir = tmp.path().join("home");
        let current_repo = tmp.path().join("unplanted-repo");
        let other_repo = tmp.path().join("other-repo");
        fs::create_dir_all(&home_dir).unwrap();
        fs::create_dir_all(&current_repo).unwrap();
        fs::create_dir_all(&other_repo).unwrap();

        for repo in [&current_repo, &other_repo] {
            run_git(repo, &["init", "--initial-branch=main"]);
            run_git(repo, &["config", "user.name", "Test User"]);
            run_git(repo, &["config", "user.email", "test@example.com"]);
            run_git(repo, &["config", "commit.gpgsign", "false"]);
            fs::write(repo.join("README.md"), "init\n").unwrap();
            run_git(repo, &["add", "README.md"]);
            run_git(repo, &["commit", "-m", "Initial commit"]);
        }

        let expand_ctx = PathExpandContext::for_home(&home_dir);
        let parcelles_path = default_parcelles_toml_path(&expand_ctx);
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "other-repo",
            &ParcelleConfig::local(other_repo.display().to_string()),
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut state = ServerState::new(
            current_repo.clone(),
            false,
            "plant-test-token".to_string(),
            port,
        );
        state.expand_ctx = Some(expand_ctx.clone());
        let server_state = Arc::new(state);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = handle_connection(stream, &server_state);
            }
        });

        let (code, body) = http_call(
            port,
            "GET",
            "/api/parcelles",
            Some("plant-test-token"),
            None,
        );
        assert_eq!(code, 200);
        let before_json: Value = serde_json::from_str(&body).unwrap();
        let before_list = before_json["parcelles"].as_array().unwrap();
        assert_eq!(before_list.len(), 2);
        assert_eq!(before_list[0]["id"], json!("current"));
        assert_eq!(before_list[0]["name"], json!("unplanted-repo"));
        assert_eq!(before_list[0]["is_current"], json!(true));
        assert_eq!(before_list[0]["planted"], json!(false));
        assert_eq!(before_list[1]["id"], json!("other-repo"));
        assert_eq!(before_list[1]["is_current"], json!(false));
        assert_eq!(before_list[1]["planted"], json!(true));

        let (plant_code, plant_body) = http_call(
            port,
            "POST",
            "/api/parcelles/plant",
            Some("plant-test-token"),
            None,
        );
        assert_eq!(plant_code, 200, "plant failed: {}", plant_body);
        let plant_json: Value = serde_json::from_str(&plant_body).unwrap();
        assert_eq!(plant_json["ok"], json!(true));
        assert_eq!(plant_json["name"], json!("unplanted-repo"));
        assert_eq!(plant_json["parcelle"]["id"], json!("unplanted-repo"));
        assert_eq!(plant_json["parcelle"]["is_current"], json!(true));
        assert_eq!(plant_json["parcelle"]["planted"], json!(true));

        let registered = load_registered_parcelles(&expand_ctx).unwrap();
        assert!(registered.contains_key("unplanted-repo"));

        let (after_code, after_body) = http_call(
            port,
            "GET",
            "/api/parcelles",
            Some("plant-test-token"),
            None,
        );
        assert_eq!(after_code, 200);
        let after_json: Value = serde_json::from_str(&after_body).unwrap();
        let after_list = after_json["parcelles"].as_array().unwrap();
        assert_eq!(after_list.len(), 2);
        assert_eq!(after_list[0]["id"], json!("unplanted-repo"));
        assert_eq!(after_list[0]["is_current"], json!(true));
        assert_eq!(after_list[0]["planted"], json!(true));
    }

    #[cfg(unix)]
    #[test]
    fn test_ui_server_parcelle_routing_local_remote_and_security_boundary() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().unwrap();
        let home_dir = tmp.path().join("home");
        let primary_repo = tmp.path().join("primary-repo");
        let second_local = tmp.path().join("second-local");
        let control_dir = tmp.path().join("ssh-ctrl");
        fs::create_dir_all(&home_dir).unwrap();
        fs::create_dir_all(&primary_repo).unwrap();
        fs::create_dir_all(&second_local).unwrap();
        fs::create_dir_all(&control_dir).unwrap();
        fs::set_permissions(&control_dir, fs::Permissions::from_mode(0o700)).unwrap();

        for repo in [&primary_repo, &second_local] {
            run_git(repo, &["init", "--initial-branch=main"]);
            run_git(repo, &["config", "user.name", "Test User"]);
            run_git(repo, &["config", "user.email", "test@example.com"]);
            run_git(repo, &["config", "commit.gpgsign", "false"]);
            fs::write(repo.join("README.md"), "init\n").unwrap();
            run_git(repo, &["add", "README.md"]);
            run_git(repo, &["commit", "-m", "Initial commit"]);
        }

        let expand_ctx = PathExpandContext::for_home(&home_dir);
        let parcelles_path = default_parcelles_toml_path(&expand_ctx);
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "second-local",
            &ParcelleConfig::local(second_local.display().to_string()),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "devbox/remote-app",
            &ParcelleConfig::remote("devbox", "/srv/remote-app"),
        )
        .unwrap();

        let ssh_log = tmp.path().join("ssh-route.log");
        let fake_ssh = tmp.path().join("fake-ssh-route");
        let fake_ssh_body = format!(
            "#!/bin/sh\nprintf 'SSH=%s\\n' \"$*\" >> '{}'\nprintf '{{\"version\":\"0.0.1\",\"api_version\":{},\"repo_name\":\"remote-app\",\"main_repo_root\":\"/srv/remote-app\",\"config\":{{\"default_profile\":\"pi\",\"default_model\":null,\"branch_template\":\"saisonnier/{{run_id}}\",\"base\":\"main\",\"profiles\":[],\"tmux_available\":true}},\"worktrees\":[],\"queued\":[],\"active\":[],\"recent\":[]}}\\n'\n",
            ssh_log.display(),
            API_VERSION
        );
        fs::write(&fake_ssh, fake_ssh_body).unwrap();
        let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_ssh, perms).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut state = ServerState::new(
            primary_repo.clone(),
            false,
            "route-test-token".to_string(),
            port,
        );
        state.expand_ctx = Some(expand_ctx);
        state.ssh_program = Some(fake_ssh);
        state.ssh_control_dir = Some(control_dir);
        let server_state = Arc::new(state);

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = handle_connection(stream, &server_state);
            }
        });

        // 1. Default and `parcelle=current` route to primary-repo.
        let (c_code, c_body) = http_call(
            port,
            "GET",
            "/api/state?parcelle=current",
            Some("route-test-token"),
            None,
        );
        assert_eq!(c_code, 200);
        let c_json: Value = serde_json::from_str(&c_body).unwrap();
        assert_eq!(c_json["repo_name"], json!("primary-repo"));

        // 2. `parcelle=second-local` routes in-process to second-local.
        let (l_code, l_body) = http_call(
            port,
            "GET",
            "/api/state?parcelle=second-local",
            Some("route-test-token"),
            None,
        );
        assert_eq!(l_code, 200, "second-local failed: {}", l_body);
        let l_json: Value = serde_json::from_str(&l_body).unwrap();
        assert_eq!(l_json["repo_name"], json!("second-local"));

        // 2b. `X-Vignoble-Parcelle: second-local` header routes in-process to second-local.
        let mut hdr_stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        hdr_stream
            .write_all(
                format!(
                    "GET /api/state HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Vignoble-Token: route-test-token\r\nX-Vignoble-Parcelle: second-local\r\nConnection: close\r\n\r\n",
                    port
                )
                .as_bytes(),
            )
            .unwrap();
        let mut hdr_resp = String::new();
        hdr_stream.read_to_string(&mut hdr_resp).unwrap();
        assert!(hdr_resp.starts_with("HTTP/1.1 200"));
        let hdr_body = hdr_resp.split_once("\r\n\r\n").unwrap().1;
        let hdr_json: Value = serde_json::from_str(hdr_body).unwrap();
        assert_eq!(hdr_json["repo_name"], json!("second-local"));

        // 3. `parcelle=devbox/remote-app` routes via SSH `vignoble api --cwd /srv/remote-app`.
        let (r_code, r_body) = http_call(
            port,
            "GET",
            "/api/state?parcelle=devbox%2Fremote-app",
            Some("route-test-token"),
            None,
        );
        assert_eq!(r_code, 200, "remote-app failed: {}", r_body);
        let r_json: Value = serde_json::from_str(&r_body).unwrap();
        assert_eq!(r_json["repo_name"], json!("remote-app"));
        assert!(r_json["version_drift"]
            .as_str()
            .unwrap()
            .contains("v0.0.1 → v"));

        let ssh_logged = fs::read_to_string(&ssh_log).unwrap();
        assert!(ssh_logged.contains("vignoble api --cwd"));
        assert!(ssh_logged.contains("/srv/remote-app"));
        assert!(ssh_logged.contains("/api/state"));

        // 4. Unknown parcelle IDs, raw filesystem paths, and SSH host specs are rejected with HTTP 400.
        for bad_parcelle in [
            "unknown-parcelle",
            "/tmp/second-local",
            "../second-local",
            "~/second-local",
            "user@devbox:/srv/remote-app",
            "-oProxyCommand=evil",
        ] {
            let encoded = percent_encode_query_component(bad_parcelle);
            let (bad_code, bad_body) = http_call(
                port,
                "GET",
                &format!("/api/state?parcelle={}", encoded),
                Some("route-test-token"),
                None,
            );
            assert_eq!(
                bad_code, 400,
                "expected 400 for parcelle '{}', got {}: {}",
                bad_parcelle, bad_code, bad_body
            );
        }

        // 5. `inline: true` on a remote parcelle is rejected with HTTP 400.
        let (inline_code, inline_body) = http_call(
            port,
            "POST",
            "/api/tasks/task-123/unhold?parcelle=devbox%2Fremote-app",
            Some("route-test-token"),
            Some(&json!({ "inline": true })),
        );
        assert_eq!(inline_code, 400, "expected 400, got: {}", inline_body);
        assert!(inline_body.contains("inline: true"));
    }

    #[test]
    fn test_ui_server_main_worktree_pool_toggle() {
        let tmp = tempdir().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        fs::create_dir_all(&repo_dir).unwrap();
        run_git(&repo_dir, &["init", "--initial-branch=main"]);
        run_git(&repo_dir, &["config", "user.name", "Test User"]);
        run_git(&repo_dir, &["config", "user.email", "test@example.com"]);
        run_git(&repo_dir, &["config", "commit.gpgsign", "false"]);
        fs::write(repo_dir.join("README.md"), "init\n").unwrap();
        let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = "true"
"#;
        fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();
        run_git(&repo_dir, &["add", "README.md", ".vignoble.toml"]);
        run_git(&repo_dir, &["commit", "-m", "Initial commit"]);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_state = Arc::new(ServerState::new(
            repo_dir.clone(),
            false,
            "main-pool-token".to_string(),
            port,
        ));

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = handle_connection(stream, &server_state);
            }
        });

        let (init_code, init_body) =
            http_call(port, "GET", "/api/state", Some("main-pool-token"), None);
        assert_eq!(init_code, 200);
        let init_json: Value = serde_json::from_str(&init_body).unwrap();
        assert_eq!(init_json["config"]["use_main_worktree"], json!(false));

        let (enq_code, enq_body) = http_call(
            port,
            "POST",
            "/api/tasks",
            Some("main-pool-token"),
            Some(&json!({
                "prompt": "Run on main once pool fallback is enabled",
                "no_tick": true
            })),
        );
        assert_eq!(enq_code, 200, "enqueue failed: {}", enq_body);
        let enq_json: Value = serde_json::from_str(&enq_body).unwrap();
        assert_eq!(enq_json["state"]["queued"].as_array().unwrap().len(), 1);

        let (en_code, en_body) = http_call(
            port,
            "POST",
            "/api/worktrees/main-pool",
            Some("main-pool-token"),
            Some(&json!({ "enabled": true, "inline": true })),
        );
        assert_eq!(en_code, 200, "enable failed: {}", en_body);
        let en_json: Value = serde_json::from_str(&en_body).unwrap();
        assert_eq!(en_json["ok"], json!(true));
        assert_eq!(en_json["state"]["config"]["use_main_worktree"], json!(true));
        assert_eq!(en_json["state"]["queued"].as_array().unwrap().len(), 0);
        assert_eq!(en_json["state"]["recent"].as_array().unwrap().len(), 1);
        let git = GitRunner::new(&repo_dir, false);
        assert_eq!(
            git_core::worktree::get_use_main_worktree_config(&git),
            Some(true)
        );

        let (dis_code, dis_body) = http_call(
            port,
            "POST",
            "/api/worktrees/main-pool",
            Some("main-pool-token"),
            Some(&json!({ "enabled": false, "inline": true })),
        );
        assert_eq!(dis_code, 200, "disable failed: {}", dis_body);
        let dis_json: Value = serde_json::from_str(&dis_body).unwrap();
        assert_eq!(dis_json["ok"], json!(true));
        assert_eq!(
            dis_json["state"]["config"]["use_main_worktree"],
            json!(false)
        );
        assert_eq!(
            git_core::worktree::get_use_main_worktree_config(&git),
            Some(false)
        );
    }

    #[test]
    fn test_ui_server_run_detail_with_held_dirty_worktree_preserves_index_lock() {
        let tmp = tempdir().unwrap();
        let repo_dir = tmp.path().join("dirty-lock-repo");
        fs::create_dir_all(&repo_dir).unwrap();

        run_git(&repo_dir, &["init", "--initial-branch=main"]);
        run_git(&repo_dir, &["config", "user.name", "Test User"]);
        run_git(&repo_dir, &["config", "user.email", "test@example.com"]);
        run_git(&repo_dir, &["config", "commit.gpgsign", "false"]);
        fs::write(repo_dir.join("README.md"), "initial\n").unwrap();

        let cfg = r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = '''
echo "uncommitted worker edit" >> README.md
'''
"#;
        fs::write(repo_dir.join(".vignoble.toml"), cfg).unwrap();
        run_git(&repo_dir, &["add", "README.md", ".vignoble.toml"]);
        run_git(&repo_dir, &["commit", "-m", "Initial commit"]);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_state = Arc::new(ServerState::new(
            repo_dir.clone(),
            false,
            "lock-test-token".to_string(),
            port,
        ));

        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = handle_connection(stream, &server_state);
            }
        });

        let (wt_code, _) = http_call(
            port,
            "POST",
            "/api/worktrees",
            Some("lock-test-token"),
            Some(&json!({ "name": "syrah" })),
        );
        assert_eq!(wt_code, 200);

        let (enq_code, _) = http_call(
            port,
            "POST",
            "/api/tasks",
            Some("lock-test-token"),
            Some(&json!({
                "prompt": "Leave dirty edit in syrah",
                "branch": "feat/dirty-held",
                "no_tick": true
            })),
        );
        assert_eq!(enq_code, 200);

        let (tick_code, tick_body) = http_call(
            port,
            "POST",
            "/api/tick",
            Some("lock-test-token"),
            Some(&json!({ "inline": true })),
        );
        assert_eq!(tick_code, 200, "tick failed: {}", tick_body);
        let tick_json: Value = serde_json::from_str(&tick_body).unwrap();
        let run_id = tick_json["state"]["recent"][0]["run_id"]
            .as_str()
            .unwrap()
            .to_string();

        let git = GitRunner::new(&repo_dir, false);
        let syrah_wt = list_worktrees(&git)
            .unwrap()
            .into_iter()
            .find(|w| w.short_name == "syrah")
            .unwrap();
        let wt_git_dir = PathBuf::from(
            git.git(&[
                "-C",
                syrah_wt.path.to_string_lossy().as_ref(),
                "rev-parse",
                "--git-dir",
            ])
            .unwrap(),
        );
        let index_lock = if wt_git_dir.is_absolute() {
            wt_git_dir.join("index.lock")
        } else {
            syrah_wt.path.join(wt_git_dir).join("index.lock")
        };
        fs::write(&index_lock, b"active-index-lock").unwrap();

        let (detail_code, detail_body) = http_call(
            port,
            "GET",
            &format!("/api/runs/{}", run_id),
            Some("lock-test-token"),
            None,
        );
        assert_eq!(detail_code, 200, "detail failed: {}", detail_body);
        let detail_json: Value = serde_json::from_str(&detail_body).unwrap();
        assert_eq!(detail_json["cep_held"], json!(true));
        assert!(detail_json["worktree_status"]
            .as_str()
            .unwrap()
            .contains("README.md"));
        assert!(detail_json["diff_stat"]
            .as_str()
            .unwrap()
            .contains("README.md"));
        assert!(detail_json["diff"]
            .as_str()
            .unwrap()
            .contains("uncommitted worker edit"));
        assert_eq!(fs::read(&index_lock).unwrap(), b"active-index-lock");
    }
}
