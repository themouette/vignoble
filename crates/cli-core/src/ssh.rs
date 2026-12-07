use crate::parcelle::validate_ssh_host;
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Condvar, Mutex, OnceLock,
};
use std::time::{Duration, Instant};
use thiserror::Error;

pub type Result<T> = std::result::Result<T, SshError>;

pub const MAX_HOST_CONCURRENCY: usize = 4;
pub const MACOS_SUN_LEN_LIMIT: usize = 104;
pub const OPENSSH_TEMP_SUFFIX_LEN: usize = 17;
pub const OPENSSH_HASH_LEN: usize = 40;
pub const NON_LOGIN_PATH_EXPORT: &str =
    "PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\"; export PATH";
pub const SSH_AUTH_REQUIRED_PREFIX: &str = "🔒 SSH auth required";
pub const TERMINAL_RESET_SEQ: &str =
    "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1015l\x1b[?2004l\x1b[<u\x1b[?1049l\x1b[?25h\x1b[0m";

/// Return the CSI escape sequence that resets mouse, bracketed paste, Kitty keyboard, and alternate screen modes.
pub fn terminal_reset_sequence() -> &'static str {
    TERMINAL_RESET_SEQ
}

/// Reset terminal escape modes and run `stty sane` when `allocate_tty` is active on a terminal.
pub fn reset_terminal_modes_if_tty(allocate_tty: bool) {
    use std::io::IsTerminal;
    if !allocate_tty {
        return;
    }
    if std::io::stdout().is_terminal() {
        let mut stdout = std::io::stdout();
        let _ = stdout.write_all(TERMINAL_RESET_SEQ.as_bytes());
        let _ = stdout.flush();
    }
    #[cfg(unix)]
    if std::io::stdin().is_terminal() {
        let _ = Command::new("stty")
            .arg("sane")
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[derive(Debug, Error)]
pub enum SshError {
    #[error("{0}")]
    InvalidHost(String),

    #[error("{0}")]
    ControlDir(String),

    #[error("{}", format_ssh_auth_required(parcelle_name.as_deref().unwrap_or(host.as_str())))]
    AuthRequired {
        host: String,
        parcelle_name: Option<String>,
        stderr: String,
    },

    #[error(
        "SSH command to '{host}' failed{}: {}",
        exit_code.map(|c| format!(" (exit code {c})")).unwrap_or_default(),
        stderr.trim()
    )]
    CommandFailed {
        host: String,
        exit_code: Option<i32>,
        stderr: String,
    },

    #[error("Failed to execute ssh to '{host}': {source}")]
    Io {
        host: String,
        #[source]
        source: std::io::Error,
    },
}

impl SshError {
    pub fn is_auth_required(&self) -> bool {
        matches!(self, Self::AuthRequired { .. })
    }

    pub fn with_parcelle_name(self, name: impl Into<String>) -> Self {
        match self {
            Self::AuthRequired { host, stderr, .. } => Self::AuthRequired {
                host,
                parcelle_name: Some(name.into()),
                stderr,
            },
            other => other,
        }
    }
}

/// Format the user-facing SSH authentication error for a parcelle.
pub fn format_ssh_auth_required(parcelle_name: &str) -> String {
    format!("{SSH_AUTH_REQUIRED_PREFIX} — run 'vignoble visit {parcelle_name}'")
}

/// Return true when OpenSSH exits with status 255 and stderr reports an authentication or host-key failure.
pub fn is_ssh_auth_failure(exit_code: Option<i32>, stderr: &str) -> bool {
    if exit_code != Some(255) {
        return false;
    }
    let lower = stderr.to_ascii_lowercase();
    const AUTH_MARKERS: &[&str] = &[
        "permission denied",
        "host key verification failed",
        "authentication failed",
        "no more authentication methods",
        "passphrase",
        "verification code",
        "publickey",
    ];
    AUTH_MARKERS.iter().any(|marker| lower.contains(marker))
}

/// Return the numeric user ID of the current process on Unix, or 0 on other platforms.
pub fn current_uid() -> u32 {
    #[cfg(unix)]
    {
        extern "C" {
            fn getuid() -> u32;
        }
        unsafe { getuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Return the SSH control directory path under `base` for `uid`.
pub fn ssh_control_dir_in(base: &Path, uid: u32) -> PathBuf {
    base.join(format!("vignoble-ssh-{uid}"))
}

/// Return `/tmp/vignoble-ssh-<uid>` for the current user.
pub fn ssh_control_dir() -> PathBuf {
    ssh_control_dir_in(Path::new("/tmp"), current_uid())
}

/// Return the maximum byte length of an expanded OpenSSH control socket path in `control_dir`.
pub fn expanded_control_socket_max_len(control_dir: &Path) -> usize {
    control_dir.as_os_str().len() + 1 + OPENSSH_HASH_LEN + OPENSSH_TEMP_SUFFIX_LEN
}

/// Create `vignoble-ssh-<uid>` under `base` and enforce `0700` ownership on Unix.
pub fn ensure_ssh_control_dir_in(base: &Path, uid: u32) -> Result<PathBuf> {
    let dir = ssh_control_dir_in(base, uid);
    match fs::symlink_metadata(&dir) {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
                builder.create(&dir).map_err(|err| {
                    SshError::ControlDir(format!(
                        "Failed to create SSH control directory '{}': {err}",
                        dir.display()
                    ))
                })?;
            }
            #[cfg(not(unix))]
            {
                fs::create_dir_all(&dir).map_err(|err| {
                    SshError::ControlDir(format!(
                        "Failed to create SSH control directory '{}': {err}",
                        dir.display()
                    ))
                })?;
            }
        }
        Err(e) => {
            return Err(SshError::ControlDir(format!(
                "Failed to inspect SSH control directory '{}': {e}",
                dir.display()
            )));
        }
    }

    let metadata = fs::symlink_metadata(&dir).map_err(|e| {
        SshError::ControlDir(format!(
            "Failed to inspect SSH control directory '{}': {e}",
            dir.display()
        ))
    })?;
    if metadata.file_type().is_symlink() {
        return Err(SshError::ControlDir(format!(
            "SSH control path '{}' must not be a symlink.",
            dir.display()
        )));
    }
    if !metadata.file_type().is_dir() {
        return Err(SshError::ControlDir(format!(
            "SSH control path '{}' is not a directory.",
            dir.display()
        )));
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.uid() != uid {
            return Err(SshError::ControlDir(format!(
                "SSH control directory '{}' is owned by uid {}, expected uid {}.",
                dir.display(),
                metadata.uid(),
                uid
            )));
        }
        if (metadata.permissions().mode() & 0o777) != 0o700 {
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
                SshError::ControlDir(format!(
                    "Failed to set 0700 permissions on SSH control directory '{}': {e}",
                    dir.display()
                ))
            })?;
        }
    }

    Ok(dir)
}

/// Ensure `/tmp/vignoble-ssh-<uid>` exists with mode `0700` on Unix.
pub fn ensure_ssh_control_dir() -> Result<PathBuf> {
    ensure_ssh_control_dir_in(Path::new("/tmp"), current_uid())
}

/// Return `/tmp/vignoble-ssh-<uid>/%C` after ensuring the control directory exists.
pub fn ssh_control_path() -> Result<PathBuf> {
    Ok(ensure_ssh_control_dir()?.join("%C"))
}

/// Return the `ControlPath=/tmp/vignoble-ssh-<uid>/%C` option string.
pub fn ssh_control_path_option() -> Result<String> {
    Ok(format!("ControlPath={}", ssh_control_path()?.display()))
}

/// Quote a string for safe single-quoted POSIX shell interpolation.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Quote a remote directory path while allowing leading `~` or `~/` to expand to `$HOME` on the remote host.
pub fn quote_remote_target_dir(remote_path: &str) -> String {
    if remote_path == "~" {
        "\"$HOME\"".to_string()
    } else if let Some(rest) = remote_path.strip_prefix("~/") {
        format!("\"$HOME\"/{}", shell_quote(rest))
    } else {
        shell_quote(remote_path)
    }
}

/// Build the chained `\; set-option ...` arguments that configure the managed `tmux` server
/// (`@continuum-restore`, `@resurrect-dir`, `extended-keys`, `set-clipboard`, `allow-passthrough`,
/// and `terminal-features`).
pub fn build_tmux_server_options_chain() -> String {
    let mut chain = String::new();
    for &(opt, val) in crate::TMUX_SERVER_GLOBAL_OPTIONS {
        chain.push_str(&format!(" \\; set-option -g {opt} {val}"));
    }
    chain.push_str(&format!(
        " \\; set-option -as terminal-features {}",
        shell_quote(crate::TERMINAL_FEATURES_APPEND)
    ));
    chain
}

/// Build the remote `/bin/sh` script that attaches to or creates a `tmux` session in `dir_expr`,
/// or starts a login shell in `dir_expr` when `tmux` is not installed.
pub fn build_remote_tmux_attach_script(dir_expr: &str, session_expr: &str, socket: &str) -> String {
    let quoted_socket = shell_quote(socket);
    let sanitized_session = session_expr.replace(['.', ':'], "_");
    let server_opts = build_tmux_server_options_chain();
    format!(
        "if command -v tmux >/dev/null 2>&1; then case \"${{TERM:-}}\" in ''|dumb|-*|*[!A-Za-z0-9._+-]*) _term_ok=0 ;; *) _term_ok=1 ;; esac; if [ \"$_term_ok\" = 0 ] || {{ command -v infocmp >/dev/null 2>&1 && ! infocmp -- \"$TERM\" >/dev/null 2>&1; }}; then TERM=xterm-256color; export TERM; for _t in xterm-256color tmux-256color screen-256color xterm; do if ! command -v infocmp >/dev/null 2>&1 || infocmp -- \"$_t\" >/dev/null 2>&1; then TERM=\"$_t\"; export TERM; break; fi; done; fi; exec tmux -L {quoted_socket} new-session -A -s {sanitized_session} -c {dir_expr}{server_opts}; else echo \"Warning: tmux not found; starting login shell\" >&2; cd -- {dir_expr} && exec \"${{SHELL:-/bin/sh}}\" -l; fi"
    )
}

/// Wrap a remote command in `/bin/sh -c` with deterministic `PATH` prefixes and a POSIX `INT` trap.
pub fn wrap_remote_command(remote_cmd: &str) -> String {
    let inner = format!("{NON_LOGIN_PATH_EXPORT}; trap : INT; {remote_cmd}");
    format!("/bin/sh -c {}", shell_quote(&inner))
}

static SIGINT_GENERATION: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
const SIGINT_NUM: i32 = 2;
#[cfg(unix)]
const SIG_ERR_VAL: usize = usize::MAX;

#[cfg(unix)]
extern "C" {
    fn signal(sig: i32, handler: usize) -> usize;
}

#[cfg(unix)]
extern "C" fn sigint_handler(_sig: i32) {
    unsafe {
        let _ = signal(SIGINT_NUM, sigint_handler as *const () as usize);
    }
    SIGINT_GENERATION.fetch_add(1, Ordering::SeqCst);
}

#[derive(Default)]
struct SigintHandlerState {
    active_guards: usize,
    #[cfg(unix)]
    previous_handler: Option<usize>,
}

fn sigint_handler_state() -> &'static Mutex<SigintHandlerState> {
    static STATE: OnceLock<Mutex<SigintHandlerState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(SigintHandlerState::default()))
}

/// Catch `SIGINT` while active and restore the previous handler when the last guard drops.
#[derive(Debug)]
pub struct SigintGuard {
    installed_generation: usize,
    local_interrupted: Arc<AtomicBool>,
}

impl SigintGuard {
    /// Install the `SIGINT` handler if not already active and return a guard for the current scope.
    pub fn install() -> Self {
        let mut state = sigint_handler_state()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        #[cfg(unix)]
        if state.active_guards == 0 {
            let prev = unsafe { signal(SIGINT_NUM, sigint_handler as *const () as usize) };
            state.previous_handler = (prev != SIG_ERR_VAL).then_some(prev);
        }
        state.active_guards += 1;
        let installed_generation = SIGINT_GENERATION.load(Ordering::SeqCst);
        drop(state);

        Self {
            installed_generation,
            local_interrupted: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Return true when `SIGINT` or `trigger()` interrupted this guard after installation.
    pub fn is_interrupted(&self) -> bool {
        self.local_interrupted.load(Ordering::SeqCst)
            || SIGINT_GENERATION.load(Ordering::SeqCst) != self.installed_generation
    }

    /// Mark this guard as interrupted without sending a process-wide OS signal.
    pub fn trigger(&self) {
        self.local_interrupted.store(true, Ordering::SeqCst);
    }

    /// Return a clone of the per-guard cancellation flag for cross-thread signalling.
    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.local_interrupted)
    }

    /// Sleep for up to `duration` in bounded slices and return true immediately if interrupted.
    pub fn sleep(&self, duration: Duration) -> bool {
        const MAX_SLICE: Duration = Duration::from_millis(25);
        let start = Instant::now();
        loop {
            if self.is_interrupted() {
                return true;
            }
            let elapsed = start.elapsed();
            if elapsed >= duration {
                return self.is_interrupted();
            }
            let remaining = duration.saturating_sub(elapsed);
            std::thread::sleep(remaining.min(MAX_SLICE));
        }
    }
}

impl Drop for SigintGuard {
    fn drop(&mut self) {
        let mut state = sigint_handler_state()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.active_guards = state.active_guards.saturating_sub(1);
        #[cfg(unix)]
        if state.active_guards == 0 {
            if let Some(prev) = state.previous_handler.take() {
                unsafe {
                    let _ = signal(SIGINT_NUM, prev);
                }
            }
        }
    }
}

/// Return true when `status` indicates `SIGINT` termination (exit code 130 or signal 2).
pub fn is_interrupt_exit_status(status: &ExitStatus) -> bool {
    if status.code() == Some(130) {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if status.signal() == Some(SIGINT_NUM) {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshMode {
    Background,
    Interactive { allocate_tty: bool },
}

#[derive(Debug, Clone)]
pub struct SshCommandBuilder {
    pub host: String,
    pub remote_command: String,
    pub mode: SshMode,
    pub control_dir: Option<PathBuf>,
    pub ssh_program: Option<PathBuf>,
}

impl SshCommandBuilder {
    pub fn new(host: impl Into<String>, remote_command: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            remote_command: remote_command.into(),
            mode: SshMode::Background,
            control_dir: None,
            ssh_program: None,
        }
    }

    pub fn mode(mut self, mode: SshMode) -> Self {
        self.mode = mode;
        self
    }

    pub fn control_dir(mut self, control_dir: impl Into<PathBuf>) -> Self {
        self.control_dir = Some(control_dir.into());
        self
    }

    pub fn ssh_program(mut self, program: impl Into<PathBuf>) -> Self {
        self.ssh_program = Some(program.into());
        self
    }

    pub fn build_args(&self) -> Result<Vec<String>> {
        validate_ssh_host(&self.host).map_err(|e| SshError::InvalidHost(e.to_string()))?;

        let control_path = match &self.control_dir {
            Some(dir) => dir.join("%C"),
            None => ssh_control_path()?,
        };

        let mut args = Vec::new();
        if matches!(self.mode, SshMode::Interactive { allocate_tty: true }) {
            args.push("-t".to_string());
        }
        args.push("-o".to_string());
        args.push("ControlMaster=auto".to_string());
        args.push("-o".to_string());
        args.push("ControlPersist=10m".to_string());
        args.push("-o".to_string());
        args.push(format!("ControlPath={}", control_path.display()));

        match self.mode {
            SshMode::Background => {
                args.push("-o".to_string());
                args.push("BatchMode=yes".to_string());
                args.push("-o".to_string());
                args.push("ConnectTimeout=5".to_string());
                args.push("-o".to_string());
                args.push("ServerAliveInterval=15".to_string());
                args.push("-o".to_string());
                args.push("ServerAliveCountMax=2".to_string());
            }
            SshMode::Interactive { .. } => {
                args.push("-o".to_string());
                args.push("ConnectTimeout=10".to_string());
                args.push("-o".to_string());
                args.push("ServerAliveInterval=15".to_string());
                args.push("-o".to_string());
                args.push("ServerAliveCountMax=3".to_string());
            }
        }

        args.push(self.host.clone());
        args.push(wrap_remote_command(&self.remote_command));
        Ok(args)
    }

    pub fn build_command(&self) -> Result<Command> {
        let args = self.build_args()?;
        let mut cmd = match &self.ssh_program {
            Some(prog) => Command::new(prog),
            None => Command::new("ssh"),
        };
        cmd.args(args);
        Ok(cmd)
    }

    /// Build the OpenSSH arguments that check if a ControlMaster socket is live.
    pub fn build_control_check_args(&self) -> Result<Vec<String>> {
        validate_ssh_host(&self.host).map_err(|e| SshError::InvalidHost(e.to_string()))?;

        let control_path = match &self.control_dir {
            Some(dir) => dir.join("%C"),
            None => ssh_control_path()?,
        };

        Ok(vec![
            "-O".to_string(),
            "check".to_string(),
            "-o".to_string(),
            format!("ControlPath={}", control_path.display()),
            "-o".to_string(),
            "BatchMode=yes".to_string(),
            self.host.clone(),
        ])
    }

    /// Build the OpenSSH command that checks if a ControlMaster socket is live.
    pub fn build_control_check_command(&self) -> Result<Command> {
        let args = self.build_control_check_args()?;
        let mut cmd = match &self.ssh_program {
            Some(prog) => Command::new(prog),
            None => Command::new("ssh"),
        };
        cmd.args(args);
        Ok(cmd)
    }
}

type HostSlot = Arc<(Mutex<usize>, Condvar)>;

/// Limit concurrent in-flight SSH sessions per host.
#[derive(Debug)]
pub struct HostConcurrencyLimiter {
    max_per_host: usize,
    hosts: Mutex<HashMap<String, HostSlot>>,
}

/// Release a host concurrency slot on drop.
#[derive(Debug)]
pub struct HostPermit {
    slot: HostSlot,
}

impl Drop for HostPermit {
    fn drop(&mut self) {
        let (lock, condvar) = &*self.slot;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        *active = active.saturating_sub(1);
        condvar.notify_one();
    }
}

impl HostConcurrencyLimiter {
    pub fn new(max_per_host: usize) -> Self {
        Self {
            max_per_host: max_per_host.max(1),
            hosts: Mutex::new(HashMap::new()),
        }
    }

    pub fn global() -> &'static Self {
        static GLOBAL: OnceLock<HostConcurrencyLimiter> = OnceLock::new();
        GLOBAL.get_or_init(|| Self::new(MAX_HOST_CONCURRENCY))
    }

    pub fn acquire(&self, host: &str) -> HostPermit {
        let key = host.trim().to_string();
        let slot = {
            let mut map = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
            map.entry(key)
                .or_insert_with(|| Arc::new((Mutex::new(0), Condvar::new())))
                .clone()
        };

        let (lock, condvar) = &*slot;
        let mut active = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= self.max_per_host {
            active = condvar.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        drop(active);

        HostPermit { slot }
    }

    pub fn active_count(&self, host: &str) -> usize {
        let key = host.trim();
        let slot = {
            let map = self.hosts.lock().unwrap_or_else(|e| e.into_inner());
            map.get(key).cloned()
        };
        match slot {
            Some(s) => *s.0.lock().unwrap_or_else(|e| e.into_inner()),
            None => 0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SshOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl SshOutput {
    pub fn stdout_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_lossy(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

fn is_executable_file_busy(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::ExecutableFileBusy || err.raw_os_error() == Some(26)
}

/// Spawn `cmd`, retrying briefly when `ETXTBSY` (`ExecutableFileBusy`) occurs in concurrent tests.
pub fn spawn_with_etxtbsy_retry(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    // Lock pipe creation and process spawn so a concurrent fork on macOS
    // does not inherit a pipe write descriptor before FD_CLOEXEC applies.
    static SPAWN_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let lock = SPAWN_LOCK.get_or_init(|| Mutex::new(()));
    let mut attempts = 0;
    loop {
        let res = {
            let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            cmd.spawn()
        };
        match res {
            Ok(child) => return Ok(child),
            // On Linux, a concurrent thread that calls fork() while a test writes a fake ssh script
            // briefly inherits the open write descriptor until execve() closes O_CLOEXEC.
            Err(err) if is_executable_file_busy(&err) && attempts < 10 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(5 * attempts));
            }
            Err(err) => return Err(err),
        }
    }
}

/// Run a non-interactive SSH command with `BatchMode=yes` and per-host concurrency throttling.
pub fn run_ssh_background(
    host: &str,
    parcelle_name: Option<&str>,
    remote_cmd: &str,
    stdin_data: Option<&[u8]>,
) -> std::result::Result<SshOutput, SshError> {
    let builder = SshCommandBuilder::new(host, remote_cmd).mode(SshMode::Background);
    run_ssh_background_with_builder(&builder, parcelle_name, stdin_data)
}

/// Run a non-interactive SSH command from an explicit `SshCommandBuilder`.
pub fn run_ssh_background_with_builder(
    builder: &SshCommandBuilder,
    parcelle_name: Option<&str>,
    stdin_data: Option<&[u8]>,
) -> std::result::Result<SshOutput, SshError> {
    let mut cmd = builder.build_command()?;
    let _permit = HostConcurrencyLimiter::global().acquire(&builder.host);

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }

    let mut child = spawn_with_etxtbsy_retry(&mut cmd).map_err(|source| SshError::Io {
        host: builder.host.clone(),
        source,
    })?;
    if let Some(data) = stdin_data {
        if let Some(mut stdin) = child.stdin.take() {
            if let Err(e) = stdin.write_all(data) {
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(SshError::Io {
                        host: builder.host.clone(),
                        source: e,
                    });
                }
            }
        }
    }

    let output = child.wait_with_output().map_err(|source| SshError::Io {
        host: builder.host.clone(),
        source,
    })?;

    if !output.status.success() {
        let stderr_str = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if is_ssh_auth_failure(output.status.code(), &stderr_str) {
            return Err(SshError::AuthRequired {
                host: builder.host.clone(),
                parcelle_name: parcelle_name.map(str::to_string),
                stderr: stderr_str,
            });
        }
    }

    Ok(SshOutput {
        status: output.status,
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

/// Return true when an OpenSSH ControlMaster socket for the builder host responds before the timeout.
pub fn ssh_control_master_live(builder: &SshCommandBuilder, timeout: Duration) -> bool {
    if timeout.is_zero() {
        return false;
    }
    let Ok(mut cmd) = builder.build_control_check_command() else {
        return false;
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let Ok(mut child) = spawn_with_etxtbsy_retry(&mut cmd) else {
        return false;
    };

    const POLL_SLICE: Duration = Duration::from_millis(5);
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                std::thread::sleep((deadline - now).min(POLL_SLICE));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Run a non-interactive SSH command and kill the child process if the timeout expires.
pub fn run_ssh_bounded(builder: &SshCommandBuilder, timeout: Duration) -> Option<SshOutput> {
    if timeout.is_zero() {
        return None;
    }
    let mut cmd = builder.build_command().ok()?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = spawn_with_etxtbsy_retry(&mut cmd).ok()?;

    const POLL_SLICE: Duration = Duration::from_millis(5);
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout = Vec::new();
                if let Some(mut out) = child.stdout.take() {
                    let _ = out.read_to_end(&mut stdout);
                }
                let mut stderr = Vec::new();
                if let Some(mut err) = child.stderr.take() {
                    let _ = err.read_to_end(&mut stderr);
                }
                return Some(SshOutput {
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep((deadline - now).min(POLL_SLICE));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Run an interactive or relay SSH command that inherits stdout and stderr.
pub fn run_ssh_interactive(
    host: &str,
    remote_cmd: &str,
    stdin_payload: Option<&[u8]>,
    allocate_tty: bool,
) -> std::result::Result<ExitStatus, SshError> {
    let mut cmd = SshCommandBuilder::new(host, remote_cmd)
        .mode(SshMode::Interactive { allocate_tty })
        .build_command()?;
    let _permit = HostConcurrencyLimiter::global().acquire(host);

    cmd.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    if let Some(payload) = stdin_payload {
        cmd.stdin(Stdio::piped());
        let mut child = spawn_with_etxtbsy_retry(&mut cmd).map_err(|source| SshError::Io {
            host: host.to_string(),
            source,
        })?;
        if let Some(mut stdin) = child.stdin.take() {
            if let Err(e) = stdin.write_all(payload) {
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(SshError::Io {
                        host: host.to_string(),
                        source: e,
                    });
                }
            }
        }
        let wait_res = child.wait().map_err(|source| SshError::Io {
            host: host.to_string(),
            source,
        });
        reset_terminal_modes_if_tty(allocate_tty);
        wait_res
    } else {
        cmd.stdin(Stdio::inherit());
        let mut child = spawn_with_etxtbsy_retry(&mut cmd).map_err(|source| SshError::Io {
            host: host.to_string(),
            source,
        })?;
        let wait_res = child.wait().map_err(|source| SshError::Io {
            host: host.to_string(),
            source,
        });
        reset_terminal_modes_if_tty(allocate_tty);
        wait_res
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Barrier,
    };
    use std::thread;
    use std::time::Duration;

    #[test]
    fn test_control_dir_path_len_fits_macos_sun_len_and_sets_0700_permissions() {
        let max_uid_dir = ssh_control_dir_in(Path::new("/tmp"), u32::MAX);
        let expanded_len = expanded_control_socket_max_len(&max_uid_dir);
        assert!(
            expanded_len + 1 < MACOS_SUN_LEN_LIMIT,
            "expected expanded socket path ({expanded_len} bytes + NUL) < {MACOS_SUN_LEN_LIMIT}"
        );

        let current_dir = ssh_control_dir();
        let current_expanded = expanded_control_socket_max_len(&current_dir);
        assert!(current_expanded + 1 < MACOS_SUN_LEN_LIMIT);

        let tmp = tempfile::tempdir().unwrap();
        let uid = current_uid();
        let ensured = ensure_ssh_control_dir_in(tmp.path(), uid).unwrap();
        assert_eq!(ensured, tmp.path().join(format!("vignoble-ssh-{uid}")));
        assert!(ensured.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::symlink_metadata(&ensured).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);

            let symlink_base = tempfile::tempdir().unwrap();
            let target_dir = tempfile::tempdir().unwrap();
            let symlink_path = ssh_control_dir_in(symlink_base.path(), uid);
            std::os::unix::fs::symlink(target_dir.path(), &symlink_path).unwrap();
            let err = ensure_ssh_control_dir_in(symlink_base.path(), uid).unwrap_err();
            assert!(err.to_string().contains("must not be a symlink"));

            let wrong_uid = uid.wrapping_add(1);
            let wrong_uid_dir = ssh_control_dir_in(tmp.path(), wrong_uid);
            fs::create_dir_all(&wrong_uid_dir).unwrap();
            let uid_err = ensure_ssh_control_dir_in(tmp.path(), wrong_uid).unwrap_err();
            assert!(uid_err.to_string().contains("is owned by uid"));
        }
    }

    #[test]
    fn test_path_wrapper_quoting_and_ssh_command_builder_modes() {
        let wrapped = wrap_remote_command("cd '/work/my repo' && vignoble 'api'");
        assert_eq!(
            wrapped,
            "/bin/sh -c 'PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\"; export PATH; trap : INT; cd '\\''/work/my repo'\\'' && vignoble '\\''api'\\'''"
        );

        let control_dir = PathBuf::from("/tmp/vignoble-ssh-501");
        let bg_args = SshCommandBuilder::new("user@devbox", "vignoble api")
            .control_dir(&control_dir)
            .mode(SshMode::Background)
            .build_args()
            .unwrap();
        assert_eq!(
            bg_args,
            vec![
                "-o",
                "ControlMaster=auto",
                "-o",
                "ControlPersist=10m",
                "-o",
                "ControlPath=/tmp/vignoble-ssh-501/%C",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=2",
                "user@devbox",
                "/bin/sh -c 'PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\"; export PATH; trap : INT; vignoble api'",
            ]
        );

        let tty_args = SshCommandBuilder::new("devbox", "saisonnier run")
            .control_dir(&control_dir)
            .mode(SshMode::Interactive { allocate_tty: true })
            .build_args()
            .unwrap();
        assert_eq!(
            tty_args,
            vec![
                "-t",
                "-o",
                "ControlMaster=auto",
                "-o",
                "ControlPersist=10m",
                "-o",
                "ControlPath=/tmp/vignoble-ssh-501/%C",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "devbox",
                "/bin/sh -c 'PATH=\"$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\"; export PATH; trap : INT; saisonnier run'",
            ]
        );

        let no_tty_args = SshCommandBuilder::new("devbox", "saisonnier run -d")
            .control_dir(&control_dir)
            .mode(SshMode::Interactive {
                allocate_tty: false,
            })
            .build_args()
            .unwrap();
        assert!(!no_tty_args.contains(&"-t".to_string()));
        assert!(!no_tty_args.contains(&"BatchMode=yes".to_string()));
        assert!(no_tty_args.contains(&"ConnectTimeout=10".to_string()));
        assert!(no_tty_args.contains(&"ServerAliveInterval=15".to_string()));
        assert!(no_tty_args.contains(&"ServerAliveCountMax=3".to_string()));

        assert_eq!(
            terminal_reset_sequence(),
            "\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1015l\x1b[?2004l\x1b[<u\x1b[?1049l\x1b[?25h\x1b[0m"
        );

        let invalid = SshCommandBuilder::new("-oProxyCommand=evil", "true").build_args();
        assert!(matches!(invalid, Err(SshError::InvalidHost(_))));

        let check_args = SshCommandBuilder::new("user@devbox", "vignoble api")
            .control_dir(&control_dir)
            .build_control_check_args()
            .unwrap();
        assert_eq!(
            check_args,
            vec![
                "-O",
                "check",
                "-o",
                "ControlPath=/tmp/vignoble-ssh-501/%C",
                "-o",
                "BatchMode=yes",
                "user@devbox",
            ]
        );
        let invalid_check =
            SshCommandBuilder::new("-oProxyCommand=evil", "true").build_control_check_args();
        assert!(matches!(invalid_check, Err(SshError::InvalidHost(_))));

        assert_eq!(quote_remote_target_dir("~"), "\"$HOME\"");
        assert_eq!(
            quote_remote_target_dir("~/projects/web ui"),
            "\"$HOME\"/'projects/web ui'"
        );
        assert_eq!(
            quote_remote_target_dir("/srv/repos/web ui"),
            "'/srv/repos/web ui'"
        );

        let attach_script = build_remote_tmux_attach_script(
            "'/srv/worktrees/api/syrah'",
            "'api.v2:prod/syrah.1'",
            "vignoble",
        );
        assert_eq!(
            attach_script,
            "if command -v tmux >/dev/null 2>&1; then case \"${TERM:-}\" in ''|dumb|-*|*[!A-Za-z0-9._+-]*) _term_ok=0 ;; *) _term_ok=1 ;; esac; if [ \"$_term_ok\" = 0 ] || { command -v infocmp >/dev/null 2>&1 && ! infocmp -- \"$TERM\" >/dev/null 2>&1; }; then TERM=xterm-256color; export TERM; for _t in xterm-256color tmux-256color screen-256color xterm; do if ! command -v infocmp >/dev/null 2>&1 || infocmp -- \"$_t\" >/dev/null 2>&1; then TERM=\"$_t\"; export TERM; break; fi; done; fi; exec tmux -L 'vignoble' new-session -A -s 'api_v2_prod/syrah_1' -c '/srv/worktrees/api/syrah' \\; set-option -g @continuum-restore off \\; set-option -g @continuum-save-interval 0 \\; set-option -g @workspaces-restore-state ready \\; set-option -g @resurrect-dir /dev/null \\; set-option -g extended-keys on \\; set-option -g extended-keys-format csi-u \\; set-option -g set-clipboard on \\; set-option -g allow-passthrough on \\; set-option -as terminal-features ',*:clipboard,xterm-kitty:extkeys,screen*:extkeys,tmux*:extkeys'; else echo \"Warning: tmux not found; starting login shell\" >&2; cd -- '/srv/worktrees/api/syrah' && exec \"${SHELL:-/bin/sh}\" -l; fi"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let tmp = tempfile::tempdir().unwrap();
            let bin_dir = tmp.path().join("bin");
            let work_dir = tmp.path().join("work");
            fs::create_dir_all(&bin_dir).unwrap();
            fs::create_dir_all(&work_dir).unwrap();

            let infocmp_log = tmp.path().join("infocmp.log");
            let tmux_term_out = tmp.path().join("tmux-term.txt");
            let tmux_args_out = tmp.path().join("tmux-args.txt");
            let supported_file = tmp.path().join("supported-terms.txt");

            let check_mode_file = tmp.path().join("check-mode.txt");
            let bounded_pid_file = tmp.path().join("bounded.pid");
            let fake_ssh = bin_dir.join("fake-ssh-check");
            fs::write(
                &fake_ssh,
                format!(
                    concat!(
                        "#!/bin/sh\n",
                        "mode=$(cat '{}' 2>/dev/null || echo 'closed')\n",
                        "case \"$*\" in\n",
                        "  *\"-O check\"*)\n",
                        "    if [ \"$mode\" = \"live\" ]; then exit 0; fi\n",
                        "    exit 255\n",
                        "    ;;\n",
                        "  *hang*)\n",
                        "    printf '%s\\n' \"$$\" > '{}'\n",
                        "    exec sleep 2\n",
                        "    ;;\n",
                        "  *)\n",
                        "    printf 'bounded-out'\n",
                        "    printf 'bounded-err' >&2\n",
                        "    exit 0\n",
                        "    ;;\n",
                        "esac\n"
                    ),
                    check_mode_file.display(),
                    bounded_pid_file.display()
                ),
            )
            .unwrap();
            let mut ssh_perms = fs::metadata(&fake_ssh).unwrap().permissions();
            ssh_perms.set_mode(0o755);
            fs::set_permissions(&fake_ssh, ssh_perms).unwrap();

            let check_builder = SshCommandBuilder::new("user@devbox", "fast-cmd")
                .control_dir(tmp.path())
                .ssh_program(&fake_ssh)
                .mode(SshMode::Background);
            fs::write(&check_mode_file, "closed").unwrap();
            assert!(!ssh_control_master_live(
                &check_builder,
                Duration::from_millis(200)
            ));
            fs::write(&check_mode_file, "live").unwrap();
            assert!(ssh_control_master_live(
                &check_builder,
                Duration::from_millis(200)
            ));
            assert!(!ssh_control_master_live(&check_builder, Duration::ZERO));

            let bounded_out = run_ssh_bounded(&check_builder, Duration::from_millis(200)).unwrap();
            assert!(bounded_out.status.success());
            assert_eq!(bounded_out.stdout_lossy(), "bounded-out");
            assert_eq!(bounded_out.stderr_lossy(), "bounded-err");
            assert!(run_ssh_bounded(&check_builder, Duration::ZERO).is_none());

            let hang_builder = SshCommandBuilder::new("user@devbox", "hang")
                .control_dir(tmp.path())
                .ssh_program(&fake_ssh)
                .mode(SshMode::Background);
            let hang_start = Instant::now();
            assert!(run_ssh_bounded(&hang_builder, Duration::from_millis(100)).is_none());
            assert!(hang_start.elapsed() < Duration::from_millis(500));
            let pid: u32 = fs::read_to_string(&bounded_pid_file)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            assert!(!crate::is_pid_alive(pid));

            let fake_infocmp = bin_dir.join("infocmp");
            fs::write(
                &fake_infocmp,
                format!(
                    "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = \"--\" ]; then shift; fi\ngrep -qxF \"$1\" '{}'\n",
                    infocmp_log.display(),
                    supported_file.display()
                ),
            )
            .unwrap();
            let mut perms = fs::metadata(&fake_infocmp).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&fake_infocmp, perms).unwrap();

            let fake_tmux = bin_dir.join("tmux");
            fs::write(
                &fake_tmux,
                format!(
                    "#!/bin/sh\nprintf '%s' \"${{TERM:-}}\" > '{}'\nprintf '%s\\n' \"$*\" > '{}'\nexit 0\n",
                    tmux_term_out.display(),
                    tmux_args_out.display()
                ),
            )
            .unwrap();
            let mut tmux_perms = fs::metadata(&fake_tmux).unwrap().permissions();
            tmux_perms.set_mode(0o755);
            fs::set_permissions(&fake_tmux, tmux_perms).unwrap();

            let script = build_remote_tmux_attach_script(
                &shell_quote(&work_dir.to_string_lossy()),
                "'s'",
                "vignoble",
            );
            let orig_path = std::env::var_os("PATH").unwrap_or_default();
            let mut path_env = std::ffi::OsString::from(&bin_dir);
            path_env.push(":");
            path_env.push(&orig_path);

            for (raw_term, supported, expected_term, must_not_probe) in [
                (
                    Some("xterm-256color"),
                    "xterm-256color\n",
                    "xterm-256color",
                    None,
                ),
                (
                    Some("xterm-kitty"),
                    "xterm-256color\ntmux-256color\n",
                    "xterm-256color",
                    None,
                ),
                (
                    Some("xterm-ghostty"),
                    "tmux-256color\nscreen-256color\n",
                    "tmux-256color",
                    None,
                ),
                (None, "screen-256color\n", "screen-256color", None),
                (
                    Some("dumb"),
                    "xterm-256color\n",
                    "xterm-256color",
                    Some("dumb"),
                ),
                (
                    Some("-bad-flag"),
                    "xterm-256color\n",
                    "xterm-256color",
                    Some("-bad-flag"),
                ),
                (
                    Some("bad;term"),
                    "xterm-256color\n",
                    "xterm-256color",
                    Some("bad;term"),
                ),
            ] {
                let _ = fs::remove_file(&infocmp_log);
                let _ = fs::remove_file(&tmux_term_out);
                let _ = fs::remove_file(&tmux_args_out);
                fs::write(&supported_file, supported).unwrap();

                let mut cmd = Command::new("/bin/sh");
                cmd.args(["-c", &script]).env("PATH", &path_env);
                match raw_term {
                    Some(t) => {
                        cmd.env("TERM", t);
                    }
                    None => {
                        cmd.env_remove("TERM");
                    }
                }
                let status = cmd.status().unwrap();
                assert!(status.success());
                assert_eq!(
                    fs::read_to_string(&tmux_term_out).unwrap(),
                    expected_term,
                    "unexpected TERM for input {:?}",
                    raw_term
                );
                let tmux_args = fs::read_to_string(&tmux_args_out).unwrap();
                for &(opt, val) in crate::TMUX_SERVER_GLOBAL_OPTIONS {
                    let expected_opt = format!("; set-option -g {opt} {val}");
                    assert!(
                        tmux_args.contains(&expected_opt),
                        "expected '{expected_opt}' in:\n{tmux_args}"
                    );
                }
                assert!(tmux_args.contains(&format!(
                    "; set-option -as terminal-features {}",
                    crate::TERMINAL_FEATURES_APPEND
                )));
                if let Some(forbidden) = must_not_probe {
                    let logged = fs::read_to_string(&infocmp_log).unwrap_or_default();
                    assert!(
                        !logged.contains(forbidden),
                        "expected infocmp not to be probed with {:?}, got:\n{}",
                        forbidden,
                        logged
                    );
                }
            }

            // Wrapped `/bin/sh -c` with `trap : INT` returns 0 when child catches SIGINT and 130 when child dies from SIGINT.
            use std::os::unix::process::ExitStatusExt;
            let wrapped_handled =
                wrap_remote_command("/bin/sh -c 'trap \"exit 0\" INT; kill -INT $$'");
            let status_handled = Command::new("/bin/sh")
                .args(["-c", &wrapped_handled])
                .status()
                .unwrap();
            assert_eq!(status_handled.code(), Some(0));
            assert!(!is_interrupt_exit_status(&status_handled));

            let wrapped_killed = wrap_remote_command("/bin/sh -c 'kill -INT $$'");
            let status_killed = Command::new("/bin/sh")
                .args(["-c", &wrapped_killed])
                .status()
                .unwrap();
            assert_eq!(status_killed.code(), Some(130));
            assert_eq!(status_killed.signal(), None);
            assert!(is_interrupt_exit_status(&status_killed));

            let direct_sigint = Command::new("/bin/sh")
                .args(["-c", "kill -INT $$"])
                .status()
                .unwrap();
            assert_eq!(direct_sigint.code(), None);
            assert_eq!(direct_sigint.signal(), Some(2));
            assert!(is_interrupt_exit_status(&direct_sigint));

            for non_interrupt_code in [0, 1, 255] {
                let st = Command::new("/bin/sh")
                    .args(["-c", &format!("exit {non_interrupt_code}")])
                    .status()
                    .unwrap();
                assert!(!is_interrupt_exit_status(&st));
            }

            // Reference-counted SigintGuard catches real OS SIGINT, wakes sleep(), and restores handler when last guard drops.
            let guard1 = SigintGuard::install();
            let guard2 = SigintGuard::install();
            assert!(!guard1.is_interrupted());
            assert!(!guard2.is_interrupted());

            let pid_str = std::process::id().to_string();
            assert!(Command::new("kill")
                .args(["-INT", &pid_str])
                .status()
                .unwrap()
                .success());
            let sleep_start = Instant::now();
            assert!(guard1.sleep(Duration::from_secs(5)));
            assert!(sleep_start.elapsed() < Duration::from_secs(1));
            assert!(guard1.is_interrupted());
            assert!(guard2.is_interrupted());

            // Dropping guard1 while guard2 is still active keeps the custom SIGINT handler installed.
            drop(guard1);
            let guard3 = SigintGuard::install();
            assert!(!guard3.is_interrupted());
            assert!(Command::new("kill")
                .args(["-INT", &pid_str])
                .status()
                .unwrap()
                .success());
            assert!(guard3.sleep(Duration::from_secs(1)));
            assert!(guard3.is_interrupted());

            let guard4 = SigintGuard::install();
            assert!(!guard4.is_interrupted());
            assert!(!guard4.sleep(Duration::from_millis(5)));
            let handle = guard4.cancel_handle();
            handle.store(true, Ordering::SeqCst);
            assert!(guard4.is_interrupted());

            let guard5 = SigintGuard::install();
            assert!(!guard5.is_interrupted());
            guard5.trigger();
            assert!(guard5.is_interrupted());

            drop(guard2);
            drop(guard3);
            drop(guard4);
            drop(guard5);
            let final_state = sigint_handler_state().lock().unwrap();
            assert_eq!(final_state.active_guards, 0);
            assert!(final_state.previous_handler.is_none());
        }
    }

    #[test]
    fn test_auth_failure_classification_and_error_formatting() {
        assert!(is_ssh_auth_failure(
            Some(255),
            "user@devbox: Permission denied (publickey,keyboard-interactive)."
        ));
        assert!(is_ssh_auth_failure(
            Some(255),
            "Host key verification failed.\r\n"
        ));
        assert!(is_ssh_auth_failure(
            Some(255),
            "debug1: No more authentication methods to try."
        ));
        assert!(!is_ssh_auth_failure(
            Some(255),
            "ssh: connect to host devbox port 22: Operation timed out"
        ));
        assert!(!is_ssh_auth_failure(
            Some(0),
            "Permission denied (publickey)"
        ));
        assert!(!is_ssh_auth_failure(
            Some(1),
            "error: open('/etc/shadow'): Permission denied (os error 13)"
        ));
        assert!(!is_ssh_auth_failure(
            Some(128),
            "git@github.com: Permission denied (publickey)."
        ));

        let cmd_failed = SshError::CommandFailed {
            host: "devbox".to_string(),
            exit_code: Some(1),
            stderr: "remote error\n".to_string(),
        };
        assert_eq!(
            cmd_failed.to_string(),
            "SSH command to 'devbox' failed (exit code 1): remote error"
        );
        let cmd_failed_no_code = SshError::CommandFailed {
            host: "devbox".to_string(),
            exit_code: None,
            stderr: "killed".to_string(),
        };
        assert_eq!(
            cmd_failed_no_code.to_string(),
            "SSH command to 'devbox' failed: killed"
        );

        let err = SshError::AuthRequired {
            host: "user@devbox".to_string(),
            parcelle_name: Some("devbox/web-ui".to_string()),
            stderr: "Permission denied (publickey).".to_string(),
        };
        assert!(err.is_auth_required());
        assert_eq!(
            err.to_string(),
            "🔒 SSH auth required — run 'vignoble visit devbox/web-ui'"
        );

        let host_fallback_err = SshError::AuthRequired {
            host: "devbox".to_string(),
            parcelle_name: None,
            stderr: "Host key verification failed.".to_string(),
        };
        assert_eq!(
            host_fallback_err.to_string(),
            "🔒 SSH auth required — run 'vignoble visit devbox'"
        );
        assert_eq!(
            host_fallback_err
                .with_parcelle_name("devbox/api")
                .to_string(),
            "🔒 SSH auth required — run 'vignoble visit devbox/api'"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_run_ssh_background_captures_io_and_maps_exit_255_auth_failure() {
        use std::os::unix::fs::PermissionsExt;

        let opt = ssh_control_path_option().unwrap();
        assert!(opt.starts_with("ControlPath=/tmp/vignoble-ssh-"));
        assert!(opt.ends_with("/%C"));

        let tmp = tempfile::tempdir().unwrap();
        let fake_ssh = tmp.path().join("fake-ssh");
        fs::write(
            &fake_ssh,
            concat!(
                "#!/bin/sh\n",
                "stdin_payload=$(cat || true)\n",
                "case \"$*\" in\n",
                "  *auth-fail*)\n",
                "    echo 'user@devbox: Permission denied (publickey).' >&2\n",
                "    exit 255\n",
                "    ;;\n",
                "  *remote-eacces*)\n",
                "    echo 'Permission denied (os error 13)' >&2\n",
                "    exit 1\n",
                "    ;;\n",
                "  *)\n",
                "    printf 'OUT:%s' \"$stdin_payload\"\n",
                "    printf 'ERR:ok' >&2\n",
                "    exit 0\n",
                "    ;;\n",
                "esac\n"
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_ssh, perms).unwrap();

        let ok_builder = SshCommandBuilder::new("user@devbox", "vignoble api")
            .control_dir(tmp.path())
            .ssh_program(&fake_ssh)
            .mode(SshMode::Background);
        let out = run_ssh_background_with_builder(
            &ok_builder,
            Some("devbox/web-ui"),
            Some(b"{\"hello\":true}"),
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout_lossy(), "OUT:{\"hello\":true}");
        assert_eq!(out.stderr_lossy(), "ERR:ok");

        // Remote command exit code 1 with "Permission denied" on stderr is not an SSH transport 255 auth failure.
        let eacces_builder = SshCommandBuilder::new("user@devbox", "remote-eacces")
            .control_dir(tmp.path())
            .ssh_program(&fake_ssh)
            .mode(SshMode::Background);
        let eacces_out =
            run_ssh_background_with_builder(&eacces_builder, Some("devbox/web-ui"), None).unwrap();
        assert_eq!(eacces_out.status.code(), Some(1));
        assert!(eacces_out.stderr_lossy().contains("Permission denied"));

        // Exit code 255 with SSH auth failure stderr maps to SshError::AuthRequired.
        let auth_builder = SshCommandBuilder::new("user@devbox", "auth-fail")
            .control_dir(tmp.path())
            .ssh_program(&fake_ssh)
            .mode(SshMode::Background);
        let auth_err = run_ssh_background_with_builder(&auth_builder, Some("devbox/web-ui"), None)
            .unwrap_err();
        assert!(auth_err.is_auth_required());
        assert_eq!(
            auth_err.to_string(),
            "🔒 SSH auth required — run 'vignoble visit devbox/web-ui'"
        );
    }

    #[test]
    fn test_host_concurrency_limiter_caps_per_host_at_four_and_isolates_hosts() {
        let limiter = Arc::new(HostConcurrencyLimiter::new(MAX_HOST_CONCURRENCY));
        let active_a = Arc::new(AtomicUsize::new(0));
        let max_seen_a = Arc::new(AtomicUsize::new(0));
        let first_wave_ready = Arc::new(Barrier::new(MAX_HOST_CONCURRENCY + 1));
        let release_first_wave = Arc::new(Barrier::new(MAX_HOST_CONCURRENCY + 1));

        let mut handles = Vec::new();
        for _ in 0..MAX_HOST_CONCURRENCY {
            let limiter = Arc::clone(&limiter);
            let active_a = Arc::clone(&active_a);
            let max_seen_a = Arc::clone(&max_seen_a);
            let ready = Arc::clone(&first_wave_ready);
            let release = Arc::clone(&release_first_wave);
            handles.push(thread::spawn(move || {
                let _permit = limiter.acquire("host-a");
                let cur = active_a.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen_a.fetch_max(cur, Ordering::SeqCst);
                ready.wait();
                release.wait();
                active_a.fetch_sub(1, Ordering::SeqCst);
            }));
        }

        first_wave_ready.wait();
        assert_eq!(limiter.active_count("host-a"), MAX_HOST_CONCURRENCY);

        let extra_entered = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let limiter = Arc::clone(&limiter);
            let active_a = Arc::clone(&active_a);
            let max_seen_a = Arc::clone(&max_seen_a);
            let extra_entered = Arc::clone(&extra_entered);
            handles.push(thread::spawn(move || {
                let _permit = limiter.acquire("host-a");
                extra_entered.fetch_add(1, Ordering::SeqCst);
                let cur = active_a.fetch_add(1, Ordering::SeqCst) + 1;
                max_seen_a.fetch_max(cur, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(20));
                active_a.fetch_sub(1, Ordering::SeqCst);
            }));
        }

        thread::sleep(Duration::from_millis(30));
        assert_eq!(
            extra_entered.load(Ordering::SeqCst),
            0,
            "expected 5th and 6th sessions for host-a to block while 4 are active"
        );

        let permit_b = limiter.acquire("host-b");
        assert_eq!(limiter.active_count("host-b"), 1);
        drop(permit_b);
        assert_eq!(limiter.active_count("host-b"), 0);

        release_first_wave.wait();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(max_seen_a.load(Ordering::SeqCst), MAX_HOST_CONCURRENCY);
        assert_eq!(extra_entered.load(Ordering::SeqCst), 2);
        assert_eq!(limiter.active_count("host-a"), 0);
    }
}
