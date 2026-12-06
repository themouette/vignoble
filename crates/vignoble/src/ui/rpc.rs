use super::{
    dispatch_api,
    http::{parse_query_string, percent_decode, HttpRequest},
    ServerState, MAX_REQUEST_BODY_BYTES,
};
use anyhow::{bail, Context, Result};
use clap::Args;
use cli_core::{
    config::PathExpandContext,
    parcelle::ParcelleConfig,
    ssh::{
        format_ssh_auth_required, quote_remote_target_dir, run_ssh_background,
        run_ssh_background_with_builder, shell_quote, SshCommandBuilder, SshError, SshMode,
        SshOutput,
    },
    version::{compare_remote_version, is_legacy_api_stderr, VersionDrift, API_VERSION},
};
use serde_json::{json, Value};
#[cfg(unix)]
use std::io::Write;
use std::{
    collections::HashMap,
    env,
    io::{IsTerminal, Read},
    path::{Path, PathBuf},
};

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
                fn fcntl(fd: i32, cmd: i32, ...) -> i32;
                fn close(fd: i32) -> i32;
            }
            const F_GETFD: i32 = 1;
            const F_SETFD: i32 = 2;
            const FD_CLOEXEC: i32 = 1;

            let _ = std::io::stdout().flush();
            unsafe {
                let saved = dup(1);
                if saved >= 0 {
                    // Set FD_CLOEXEC so background child processes do not inherit the saved stdout pipe.
                    let flags = fcntl(saved, F_GETFD);
                    if flags >= 0
                        && fcntl(saved, F_SETFD, flags | FD_CLOEXEC) >= 0
                        && dup2(2, 1) >= 0
                    {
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

        let host_key = parcelle.host_key();
        let mut remote_cmd = format!(
            "VIGNOBLE_PARCELLE={} VIGNOBLE_HOST_KEY={} vignoble api",
            shell_quote(parcelle_name),
            shell_quote(host_key.as_str())
        );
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

pub(super) fn reject_remote_inline_body(body: &[u8], parcelle_name: &str) -> Result<()> {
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
