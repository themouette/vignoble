mod handlers;
mod http;
mod rpc;
mod state;
#[cfg(test)]
mod tests;

pub use self::rpc::{
    dispatch_api_oneshot, dispatch_parcelle_api, dispatch_parcelle_api_with_ssh,
    dispatch_parcelle_rpc_with_ssh, execute_api, ApiArgs, ParcelleRpcError, ParcelleRpcResponse,
};
pub(crate) use self::state::{collect_app_state_with_current_root, AppStateResponse, WorktreeView};

use self::{
    handlers::dispatch_api,
    http::{parse_request, verify_local_api_auth, write_error, write_json, write_response},
};
use anyhow::{Context, Result};
use clap::Args;
use cli_core::{config::PathExpandContext, ui::color_str};
use saisonnier::{commands::ExecutionContext as SaisonnierContext, store::generate_uuid_v4};
use std::{
    collections::HashSet,
    env,
    ffi::OsStr,
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
};

const INDEX_HTML: &str = include_str!("../../ui/dist/index.html");
const APP_CSS: &str = include_str!("../../ui/dist/app.css");
const APP_JS: &str = include_str!("../../ui/dist/app.js");

const MAX_REQUEST_BODY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Args, Debug, Clone, Default)]
pub struct UiArgs {
    /// Port to bind the loopback web UI server to (0 picks a random available port)
    #[arg(short = 'p', long = "port", default_value_t = 0)]
    pub port: u16,

    /// Do not open the browser automatically after starting the server
    #[arg(long = "no-open")]
    pub no_open: bool,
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
    updating_hosts: Arc<Mutex<HashSet<String>>>,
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
            updating_hosts: Arc::new(Mutex::new(HashSet::new())),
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
        let expand_ctx = self.path_expand_context().ok();
        SaisonnierContext::load_with_context(
            &self.cwd,
            self.parcelle_name.as_deref(),
            expand_ctx.as_ref(),
            self.debug,
        )
    }

    fn build_cep_context(&self) -> Result<cep::commands::ExecutionContext> {
        let expand_ctx = self.path_expand_context().ok();
        cep::commands::ExecutionContext::load_with_context(
            &self.cwd,
            self.parcelle_name.as_deref(),
            expand_ctx.as_ref(),
            self.debug,
        )
    }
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
