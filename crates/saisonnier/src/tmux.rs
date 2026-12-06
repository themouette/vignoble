use crate::template::shell_quote;
use anyhow::{bail, Context, Result};
pub use cli_core::{
    configure_tmux_server_options_with_program, tmux_socket_name, tmux_socket_name_from,
    DEFAULT_TMUX_SOCKET, TERMINAL_FEATURES_APPEND, TMUX_SERVER_GLOBAL_OPTIONS,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

pub const DETACH_KEYBINDING: &str = r"C-\";
pub const COMPATIBLE_TERM_FALLBACKS: &[&str] = &[
    "xterm-256color",
    "tmux-256color",
    "screen-256color",
    "xterm",
];

/// Return true when `term` contains only ASCII `[A-Za-z0-9._+-]` characters and does not start with `-`.
pub fn is_valid_term_name(term: &str) -> bool {
    !term.is_empty()
        && !term.starts_with('-')
        && term
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

fn infocmp_supports_term(infocmp_program: &OsStr, term: &str) -> Option<bool> {
    if !is_valid_term_name(term) {
        return Some(false);
    }
    let mut cmd = Command::new(infocmp_program);
    cmd.args(["--", term])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cli_core::ssh::spawn_with_etxtbsy_retry(&mut cmd)
        .ok()?
        .wait()
        .ok()
        .map(|status| status.success())
}

/// Resolve a terminfo entry supported by `infocmp_program`, falling back to `COMPATIBLE_TERM_FALLBACKS`.
pub fn resolve_compatible_term_for(raw_term: Option<&str>, infocmp_program: &OsStr) -> String {
    let candidate = raw_term
        .map(str::trim)
        .filter(|t| !t.is_empty() && *t != "dumb" && is_valid_term_name(t))
        .unwrap_or("xterm-256color");

    match infocmp_supports_term(infocmp_program, candidate) {
        Some(true) => return candidate.to_string(),
        None => return "xterm-256color".to_string(),
        Some(false) => {}
    }

    for &fallback in COMPATIBLE_TERM_FALLBACKS {
        if fallback == candidate {
            continue;
        }
        match infocmp_supports_term(infocmp_program, fallback) {
            Some(true) => return fallback.to_string(),
            None => return "xterm-256color".to_string(),
            Some(false) => {}
        }
    }

    "xterm-256color".to_string()
}

pub fn resolve_compatible_term_with_program(infocmp_program: &OsStr) -> String {
    let raw_term = std::env::var("TERM").ok();
    resolve_compatible_term_for(raw_term.as_deref(), infocmp_program)
}

pub fn resolve_compatible_term() -> String {
    resolve_compatible_term_with_program(OsStr::new("infocmp"))
}

pub fn apply_compatible_term(cmd: &mut Command) {
    cmd.env("TERM", resolve_compatible_term())
        .env_remove("CLICOLOR_FORCE");
}

pub fn socket_name() -> String {
    cli_core::tmux_socket_name()
}

pub fn session_name(repo_name: &str, cep_name: &str) -> String {
    sanitize_tmux_session_name(&format!("{}/{}", repo_name, cep_name))
}

pub fn run_session_name(run_id: &str) -> String {
    sanitize_tmux_session_name(&format!("saisonnier-{}", run_id))
}

pub fn status_bar_text(cep: &str, branch: &str) -> String {
    format!(
        "🍇 saisonnier: {} ({}) │ /detach or Ctrl-\\ to detach (keep running) │ /exit to finish & release cep",
        cep, branch
    )
}

/// Replace `.` and `:` (which tmux parses as `session:window.pane` separators) with `_`.
pub fn sanitize_tmux_session_name(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '.' | ':' => '_',
            other => other,
        })
        .collect()
}

pub fn is_tmux_available() -> bool {
    is_tmux_program_available(OsStr::new("tmux"))
}

pub fn is_tmux_program_available(program: &OsStr) -> bool {
    Command::new(program)
        .arg("-V")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn has_tmux_session_with_program(program: &OsStr, session: &str) -> bool {
    if session.is_empty() {
        return false;
    }
    let socket = socket_name();
    let exact = format!("={}", session);
    Command::new(program)
        .env_remove("TMUX")
        .args(["-L", &socket, "has-session", "-t", &exact])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

pub fn is_pane_dead_or_resurrected_output(output: &str) -> bool {
    cli_core::is_tmux_pane_dead_or_resurrected_output(output)
}

pub fn is_session_alive(session: &str) -> bool {
    is_session_alive_with_program(OsStr::new("tmux"), session)
}

pub fn is_session_alive_with_program(program: &OsStr, session: &str) -> bool {
    if !has_tmux_session_with_program(program, session) {
        return false;
    }
    let socket = socket_name();
    let target = format!("={}:", session);
    let output = Command::new(program)
        .env_remove("TMUX")
        .args([
            "-L",
            &socket,
            "list-panes",
            "-t",
            &target,
            "-F",
            "#{pane_dead}\t#{pane_start_command}",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    if let Ok(out) = output {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if is_pane_dead_or_resurrected_output(&stdout) {
                let _ = kill_session_with_program(program, session);
                return false;
            }
        }
    }
    true
}

pub fn parse_session_attachment_output(output: &str) -> HashMap<String, bool> {
    let mut map = HashMap::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((name, count_str)) = trimmed
            .rsplit_once('\t')
            .or_else(|| trimmed.rsplit_once(' '))
        {
            let session = name.trim();
            if session.is_empty() {
                continue;
            }
            let attached = count_str
                .trim()
                .parse::<u32>()
                .map(|n| n > 0)
                .unwrap_or(false);
            map.insert(session.to_string(), attached);
        }
    }
    map
}

pub fn list_session_attachments() -> HashMap<String, bool> {
    list_session_attachments_with_program(OsStr::new("tmux"))
}

pub fn list_session_attachments_with_program(program: &OsStr) -> HashMap<String, bool> {
    let socket = socket_name();
    let output = Command::new(program)
        .env_remove("TMUX")
        .args([
            "-L",
            &socket,
            "list-sessions",
            "-F",
            "#{session_name}\t#{session_attached}",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    match output {
        Ok(out) if out.status.success() => {
            parse_session_attachment_output(&String::from_utf8_lossy(&out.stdout))
        }
        _ => HashMap::new(),
    }
}

pub fn is_session_attached(session: &str) -> bool {
    is_session_attached_with_program(OsStr::new("tmux"), session)
}

pub fn is_session_attached_with_program(program: &OsStr, session: &str) -> bool {
    if session.is_empty() {
        return false;
    }
    list_session_attachments_with_program(program)
        .get(session)
        .copied()
        .unwrap_or(false)
}

pub fn kill_session(session: &str) -> Result<()> {
    kill_session_with_program(OsStr::new("tmux"), session)
}

pub fn kill_session_with_program(program: &OsStr, session: &str) -> Result<()> {
    let socket = socket_name();
    let exact = format!("={}", session);
    let output = Command::new(program)
        .env_remove("TMUX")
        .args(["-L", &socket, "kill-session", "-t", &exact])
        .stdin(Stdio::null())
        .output()
        .context("Failed to execute tmux kill-session")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("tmux kill-session '{}' failed: {}", session, stderr);
    }
    Ok(())
}

pub fn configure_session(session: &str, cep: &str, branch: &str) {
    configure_session_with_program(OsStr::new("tmux"), session, cep, branch);
}

pub fn configure_session_with_program(program: &OsStr, session: &str, cep: &str, branch: &str) {
    if session.is_empty() {
        return;
    }
    let socket = socket_name();
    // Append `:` so tmux's pane-target parser resolves `=<session>:` as an exact session target.
    let target = format!("={}:", session);
    let status_text = status_bar_text(cep, branch);

    configure_tmux_server_options_with_program(program, &socket);

    for (opt, val) in [
        ("status", "on"),
        ("status-left-length", "200"),
        ("status-left", status_text.as_str()),
        ("status-right", ""),
        ("alternate-screen", "off"),
        ("remain-on-exit", "off"),
        ("prefix", "None"),
        ("prefix2", "None"),
    ] {
        let _ = Command::new(program)
            .env_remove("TMUX")
            .args(["-L", &socket, "set-option", "-t", &target, opt, val])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    let _ = Command::new(program)
        .env_remove("TMUX")
        .args([
            "-L",
            &socket,
            "bind-key",
            "-n",
            DETACH_KEYBINDING,
            "detach-client",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn resolve_worktree_cep_and_branch(workdir: &Path) -> (String, String) {
    let cep = workdir
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("cep")
        .to_string();
    let branch = Command::new("git")
        .args([
            "-C",
            &workdir.to_string_lossy(),
            "symbolic-ref",
            "--quiet",
            "--short",
            "HEAD",
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| "HEAD".to_string());
    (cep, branch)
}

pub fn spawn_detached_exec(
    session: &str,
    workdir: &Path,
    exe_path: &Path,
    run_id: &str,
) -> Result<()> {
    let exec_cmd = build_exec_shell_command(exe_path, run_id);
    spawn_detached_exec_command(session, workdir, &exec_cmd)
}

pub fn spawn_detached_interactive_exec(
    session: &str,
    workdir: &Path,
    exe_path: &Path,
    run_id: &str,
    model: Option<&str>,
) -> Result<()> {
    let exec_cmd = build_interactive_exec_shell_command(exe_path, run_id, model);
    spawn_detached_exec_command(session, workdir, &exec_cmd)
}

fn spawn_detached_exec_command(session: &str, workdir: &Path, exec_cmd: &str) -> Result<()> {
    spawn_detached_exec_command_with_program(OsStr::new("tmux"), session, workdir, exec_cmd)
}

pub fn spawn_detached_exec_command_with_program(
    program: &OsStr,
    session: &str,
    workdir: &Path,
    exec_cmd: &str,
) -> Result<()> {
    let socket = socket_name();
    let args = tmux_spawn_or_reuse_args(session, workdir, exec_cmd);
    let run_new_session = || {
        let mut cmd = Command::new(program);
        apply_compatible_term(&mut cmd);
        cmd.current_dir(workdir)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .args(["-L", &socket])
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .context("Failed to execute tmux new-session")
    };

    let mut output = run_new_session()?;
    if !output.status.success() && has_tmux_session_with_program(program, session) {
        if is_session_alive_with_program(program, session) {
            bail!("tmux session '{}' is already running", session);
        }
        if has_tmux_session_with_program(program, session) {
            let _ = kill_session_with_program(program, session);
        }
        output = run_new_session()?;
    }

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!(
            "tmux new-session '{}' failed: {}",
            session,
            if stderr.is_empty() {
                format!("exit status {}", output.status)
            } else {
                stderr
            }
        );
    }

    let (cep, branch) = resolve_worktree_cep_and_branch(workdir);
    configure_session_with_program(program, session, &cep, &branch);
    Ok(())
}

pub fn build_exec_shell_command(exe_path: &Path, run_id: &str) -> String {
    build_exec_shell_command_with_options(exe_path, run_id, false, false, None)
}

pub fn build_interactive_exec_shell_command(
    exe_path: &Path,
    run_id: &str,
    model: Option<&str>,
) -> String {
    build_exec_shell_command_with_options(exe_path, run_id, false, true, model)
}

pub fn build_resume_exec_shell_command(
    exe_path: &Path,
    run_id: &str,
    model: Option<&str>,
) -> String {
    build_exec_shell_command_with_options(exe_path, run_id, true, false, model)
}

fn build_exec_shell_command_with_options(
    exe_path: &Path,
    run_id: &str,
    resume: bool,
    interactive: bool,
    model: Option<&str>,
) -> String {
    let parcelle_env = std::env::var("VIGNOBLE_PARCELLE").ok();
    let host_key_env = std::env::var("VIGNOBLE_HOST_KEY").ok();
    build_exec_shell_command_with_env(
        exe_path,
        run_id,
        resume,
        interactive,
        model,
        parcelle_env.as_deref(),
        host_key_env.as_deref(),
    )
}

fn build_exec_shell_command_with_env(
    exe_path: &Path,
    run_id: &str,
    resume: bool,
    interactive: bool,
    model: Option<&str>,
    parcelle_env: Option<&str>,
    host_key_env: Option<&str>,
) -> String {
    let resolved_exe =
        cli_core::version::resolve_suite_subtool_exe(Some(exe_path), None, "saisonnier");
    let exe_str = resolved_exe.to_string_lossy();
    let is_saisonnier_bin =
        cli_core::version::invoked_tool_name(&resolved_exe) == Some("saisonnier");

    let mut cmd = String::new();
    if let Some(p) = crate::store::sanitize_dispatch_value(parcelle_env) {
        cmd.push_str("VIGNOBLE_PARCELLE=");
        cmd.push_str(&shell_quote(p));
        cmd.push(' ');
    }
    if let Some(h) = crate::store::sanitize_dispatch_value(host_key_env) {
        cmd.push_str("VIGNOBLE_HOST_KEY=");
        cmd.push_str(&shell_quote(h));
        cmd.push(' ');
    }

    if is_saisonnier_bin {
        cmd.push_str(&format!("{} exec", shell_quote(&exe_str)));
    } else {
        cmd.push_str(&format!("{} saisonnier exec", shell_quote(&exe_str)));
    }

    if interactive {
        cmd.push_str(" --interactive");
    }
    if resume {
        cmd.push_str(" --resume");
    }
    if let Some(m) = model.filter(|s| !s.is_empty()) {
        cmd.push_str(" --model ");
        cmd.push_str(&shell_quote(m));
    }
    cmd.push(' ');
    cmd.push_str(&shell_quote(run_id));
    cmd
}

pub fn capture_pane_scrollback(session: &str) -> Option<String> {
    capture_pane_scrollback_with_program(OsStr::new("tmux"), session)
}

pub fn capture_pane_scrollback_with_program(program: &OsStr, session: &str) -> Option<String> {
    if session.is_empty() {
        return None;
    }
    let socket = socket_name();
    let target = format!("={}:", session);
    let output = Command::new(program)
        .env_remove("TMUX")
        .args([
            "-L",
            &socket,
            "capture-pane",
            "-p",
            "-J",
            "-S",
            "-",
            "-t",
            &target,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let trimmed = raw.trim_end();
    if trimmed.is_empty() {
        Some(String::new())
    } else {
        Some(format!("{}\n", trimmed))
    }
}

pub fn send_prompt_to_session(session: &str, prompt: &str) -> Result<()> {
    send_prompt_to_session_with_program(OsStr::new("tmux"), session, prompt)
}

pub fn send_prompt_to_session_with_program(
    program: &OsStr,
    session: &str,
    prompt: &str,
) -> Result<()> {
    if session.is_empty() {
        bail!("tmux session name cannot be empty");
    }
    let socket = socket_name();
    let target = format!("={}:", session);
    let clean_prompt = prompt
        .strip_suffix("\r\n")
        .or_else(|| prompt.strip_suffix('\n'))
        .unwrap_or(prompt);
    let buf_name = format!(
        "saisonnier-{}-{}",
        sanitize_tmux_session_name(session),
        std::process::id()
    );

    let mut load_child = Command::new(program)
        .env_remove("TMUX")
        .args(["-L", &socket, "load-buffer", "-b", &buf_name, "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to execute tmux load-buffer")?;
    if let Some(mut stdin) = load_child.stdin.take() {
        stdin
            .write_all(clean_prompt.as_bytes())
            .context("Failed to write prompt to tmux load-buffer stdin")?;
    }
    let load_out = load_child
        .wait_with_output()
        .context("Failed waiting for tmux load-buffer")?;
    if !load_out.status.success() {
        let stderr = String::from_utf8_lossy(&load_out.stderr).trim().to_string();
        bail!(
            "tmux load-buffer failed: {}",
            if stderr.is_empty() {
                format!("exit status {}", load_out.status)
            } else {
                stderr
            }
        );
    }

    let paste_out = Command::new(program)
        .env_remove("TMUX")
        .args([
            "-L",
            &socket,
            "paste-buffer",
            "-d",
            "-p",
            "-b",
            &buf_name,
            "-t",
            &target,
        ])
        .stdin(Stdio::null())
        .output()
        .context("Failed to execute tmux paste-buffer")?;
    if !paste_out.status.success() {
        let _ = Command::new(program)
            .env_remove("TMUX")
            .args(["-L", &socket, "delete-buffer", "-b", &buf_name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let stderr = String::from_utf8_lossy(&paste_out.stderr)
            .trim()
            .to_string();
        bail!(
            "tmux paste-buffer '{}' failed: {}",
            session,
            if stderr.is_empty() {
                format!("exit status {}", paste_out.status)
            } else {
                stderr
            }
        );
    }

    let keys_out = Command::new(program)
        .env_remove("TMUX")
        .args(["-L", &socket, "send-keys", "-t", &target, "Enter"])
        .stdin(Stdio::null())
        .output()
        .context("Failed to execute tmux send-keys")?;
    if !keys_out.status.success() {
        let stderr = String::from_utf8_lossy(&keys_out.stderr).trim().to_string();
        bail!(
            "tmux send-keys '{}' failed: {}",
            session,
            if stderr.is_empty() {
                format!("exit status {}", keys_out.status)
            } else {
                stderr
            }
        );
    }

    Ok(())
}

pub fn tmux_spawn_or_reuse_args(session: &str, workdir: &Path, shell_cmd: &str) -> Vec<String> {
    vec![
        "new-session".to_string(),
        "-d".to_string(),
        "-s".to_string(),
        session.to_string(),
        "-c".to_string(),
        workdir.to_string_lossy().into_owned(),
        shell_cmd.to_string(),
    ]
}

pub fn spawn_or_reuse_detached_session(
    session: &str,
    workdir: &Path,
    shell_cmd: &str,
) -> Result<()> {
    spawn_or_reuse_detached_session_with_program(OsStr::new("tmux"), session, workdir, shell_cmd)
}

pub fn spawn_or_reuse_detached_session_with_program(
    program: &OsStr,
    session: &str,
    workdir: &Path,
    shell_cmd: &str,
) -> Result<()> {
    if is_session_alive_with_program(program, session) {
        let (cep, branch) = resolve_worktree_cep_and_branch(workdir);
        configure_session_with_program(program, session, &cep, &branch);
        return Ok(());
    }
    spawn_detached_exec_command_with_program(program, session, workdir, shell_cmd)
}

pub fn is_inside_socket_tmux(tmux_env: Option<&str>, socket: &str) -> bool {
    let Some(raw) = tmux_env.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let socket_path = raw.split(',').next().unwrap_or("").trim();
    if socket_path.is_empty() {
        return false;
    }
    Path::new(socket_path)
        .file_name()
        .and_then(|s| s.to_str())
        .map(|name| name == socket)
        .unwrap_or(false)
}

pub fn is_inside_vignoble_tmux() -> bool {
    let socket = socket_name();
    let tmux_env = std::env::var("TMUX").ok();
    is_inside_socket_tmux(tmux_env.as_deref(), &socket)
}

pub fn can_attempt_detach_from_env(
    tmux_env: Option<&str>,
    saisonnier_env: Option<&str>,
    tmux_pane_env: Option<&str>,
    socket: &str,
) -> bool {
    if is_inside_socket_tmux(tmux_env, socket) {
        return true;
    }
    let has_other_tmux = tmux_env.map(str::trim).filter(|s| !s.is_empty()).is_some();
    if has_other_tmux {
        return false;
    }
    let has_pane = tmux_pane_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some();
    saisonnier_env.map(str::trim) == Some("1") && has_pane
}

pub fn detach_current_client() -> Result<()> {
    detach_current_client_with_program(OsStr::new("tmux"))
}

pub fn detach_current_client_with_program(program: &OsStr) -> Result<()> {
    let socket = socket_name();
    let tmux_env = std::env::var("TMUX").ok();
    let saisonnier_env = std::env::var("VIGNOBLE_SAISONNIER").ok();
    let tmux_pane_env = std::env::var("TMUX_PANE").ok();

    if !can_attempt_detach_from_env(
        tmux_env.as_deref(),
        saisonnier_env.as_deref(),
        tmux_pane_env.as_deref(),
        &socket,
    ) {
        bail!("Not currently inside an attached saisonnier tmux session.");
    }

    let mut cmd = Command::new(program);
    apply_compatible_term(&mut cmd);
    if !is_inside_socket_tmux(tmux_env.as_deref(), &socket) {
        cmd.env_remove("TMUX");
    }
    if let Some(pane) = tmux_pane_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cmd.env("TMUX_PANE", pane);
    }

    let output = cmd
        .args(["-L", &socket, "detach-client"])
        .stdin(Stdio::null())
        .output()
        .context("Failed to execute tmux detach-client")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.is_empty() {
            bail!("Not currently inside an attached saisonnier tmux session.");
        }
        bail!(
            "Not currently inside an attached saisonnier tmux session ({})",
            stderr
        );
    }
    Ok(())
}

pub fn attach_or_switch_session(session: &str) -> Result<()> {
    attach_or_switch_session_with_program(OsStr::new("tmux"), session)
}

pub fn attach_or_switch_session_with_program(program: &OsStr, session: &str) -> Result<()> {
    let socket = socket_name();
    let exact = format!("={}", session);
    let tmux_env = std::env::var("TMUX").ok();
    let inside_target_tmux = is_inside_socket_tmux(tmux_env.as_deref(), &socket);
    let subcmd = if inside_target_tmux {
        "switch-client"
    } else {
        "attach-session"
    };

    let mut cmd = Command::new(program);
    apply_compatible_term(&mut cmd);
    if !inside_target_tmux {
        cmd.env_remove("TMUX");
    }
    let status = cmd
        .args(["-L", &socket, subcmd, "-t", exact.as_str()])
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .context("Failed to attach to tmux session")?;
    if !status.success() {
        bail!("tmux attach failed with {}", status);
    }
    Ok(())
}

pub fn print_detach_notice(cep_name: &str) {
    eprintln!(
        "{}Detached from saisonnier on {} (still running — reattach with 'saisonnier resume {}')",
        cli_core::ui::color_str(cli_core::ui::GREEN_TICK_SYMBOL, "green"),
        cep_name,
        cep_name
    );
}

pub fn attach_and_print_detach_notice(session: &str, cep_name: &str) -> Result<()> {
    attach_and_print_detach_notice_with_program(OsStr::new("tmux"), session, cep_name)
}

pub fn attach_and_print_detach_notice_with_program(
    program: &OsStr,
    session: &str,
    cep_name: &str,
) -> Result<()> {
    attach_or_switch_session_with_program(program, session)?;
    if is_session_alive_with_program(program, session) {
        print_detach_notice(cep_name);
    }
    Ok(())
}

pub fn open_interactive_session(session: &str, workdir: &Path, shell_cmd: &str) -> Result<()> {
    spawn_or_reuse_detached_session(session, workdir, shell_cmd)?;
    attach_or_switch_session(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_exec_shell_command_handles_vignoble_and_saisonnier_binaries() {
        assert_eq!(
            build_exec_shell_command(Path::new("/usr/local/bin/vignoble"), "run-123"),
            "'/usr/local/bin/vignoble' saisonnier exec 'run-123'"
        );
        assert_eq!(
            build_exec_shell_command(Path::new("/usr/local/bin/saisonnier-dev"), "run-123"),
            "'/usr/local/bin/saisonnier-dev' exec 'run-123'"
        );
        assert_eq!(
            build_interactive_exec_shell_command(
                Path::new("/usr/local/bin/vignoble"),
                "run-123",
                None
            ),
            "'/usr/local/bin/vignoble' saisonnier exec --interactive 'run-123'"
        );
        assert_eq!(
            build_interactive_exec_shell_command(
                Path::new("/usr/local/bin/saisonnier-dev"),
                "run-123",
                Some("opus:high")
            ),
            "'/usr/local/bin/saisonnier-dev' exec --interactive --model 'opus:high' 'run-123'"
        );
        assert_eq!(
            build_resume_exec_shell_command(Path::new("/usr/local/bin/vignoble"), "run-123", None),
            "'/usr/local/bin/vignoble' saisonnier exec --resume 'run-123'"
        );
        assert_eq!(
            build_resume_exec_shell_command(
                Path::new("/usr/local/bin/saisonnier-dev"),
                "run-123",
                Some("opus:high")
            ),
            "'/usr/local/bin/saisonnier-dev' exec --resume --model 'opus:high' 'run-123'"
        );
        assert_eq!(
            build_exec_shell_command_with_env(
                Path::new("/usr/local/bin/vignoble"),
                "run-123",
                false,
                false,
                None,
                Some("devbox/web-ui"),
                Some("devbox")
            ),
            "VIGNOBLE_PARCELLE='devbox/web-ui' VIGNOBLE_HOST_KEY='devbox' '/usr/local/bin/vignoble' saisonnier exec 'run-123'"
        );
        assert_eq!(
            build_exec_shell_command_with_env(
                Path::new("/usr/local/bin/saisonnier"),
                "run-123",
                true,
                false,
                Some("sonnet"),
                Some("bad\nval"),
                Some("   ")
            ),
            "'/usr/local/bin/saisonnier' exec --resume --model 'sonnet' 'run-123'"
        );
    }

    #[test]
    fn test_is_inside_socket_tmux_and_can_attempt_detach_from_env() {
        assert!(!is_inside_socket_tmux(None, "vignoble"));
        assert!(!is_inside_socket_tmux(Some(""), "vignoble"));
        assert!(!is_inside_socket_tmux(
            Some("/private/tmp/tmux-502/default,69611,44"),
            "vignoble"
        ));
        assert!(is_inside_socket_tmux(
            Some("/private/tmp/tmux-502/vignoble,69611,0"),
            "vignoble"
        ));
        assert!(is_inside_socket_tmux(
            Some("/tmp/tmux-1000/custom-sock,123,1"),
            "custom-sock"
        ));

        assert!(!can_attempt_detach_from_env(None, None, None, "vignoble"));
        assert!(!can_attempt_detach_from_env(
            Some("/tmp/tmux-502/default,123,0"),
            None,
            Some("%1"),
            "vignoble"
        ));
        assert!(can_attempt_detach_from_env(
            Some("/tmp/tmux-502/vignoble,123,0"),
            None,
            None,
            "vignoble"
        ));
        assert!(!can_attempt_detach_from_env(
            Some("/tmp/tmux-502/default,123,0"),
            Some("1"),
            Some("%0"),
            "vignoble"
        ));
        assert!(!can_attempt_detach_from_env(
            None,
            None,
            Some("%0"),
            "vignoble"
        ));
        assert!(!can_attempt_detach_from_env(
            None,
            Some("1"),
            None,
            "vignoble"
        ));
        assert!(can_attempt_detach_from_env(
            None,
            Some("1"),
            Some("%0"),
            "vignoble"
        ));
    }

    #[test]
    fn test_parse_session_attachment_output_and_status_bar_text() {
        let raw = "saisonnier-run1\t0\nmy-repo/syrah\t1\nmy-repo/merlot\t2\n\n";
        let parsed = parse_session_attachment_output(raw);
        assert_eq!(parsed.get("saisonnier-run1"), Some(&false));
        assert_eq!(parsed.get("my-repo/syrah"), Some(&true));
        assert_eq!(parsed.get("my-repo/merlot"), Some(&true));

        assert_eq!(
            status_bar_text("syrah", "feat/auth"),
            "🍇 saisonnier: syrah (feat/auth) │ /detach or Ctrl-\\ to detach (keep running) │ /exit to finish & release cep"
        );
    }

    #[test]
    fn test_is_pane_dead_or_resurrected_output() {
        assert!(!is_pane_dead_or_resurrected_output(""));
        assert!(!is_pane_dead_or_resurrected_output("   \n  "));
        assert!(!is_pane_dead_or_resurrected_output(
            "0\t'/usr/local/bin/vignoble' saisonnier exec 'run-1'\n"
        ));
        assert!(!is_pane_dead_or_resurrected_output(
            "1\t'/usr/local/bin/vignoble' saisonnier exec 'run-1'\n0\t'/usr/local/bin/vignoble' saisonnier exec 'run-1'\n"
        ));
        assert!(is_pane_dead_or_resurrected_output(
            "1\t'/usr/local/bin/vignoble' saisonnier exec 'run-1'\n"
        ));
        assert!(is_pane_dead_or_resurrected_output(
            "0\t\"sh -c cat\\ /home/bits/.local/share/tmux/servers/0006/resurrect/restore.VxmcCi/pane_contents/pane-saisonnier-20261201:1.0\\ \\&\\&\\ printf\\ done; exec /usr/bin/zsh\"\n"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn test_configure_session_with_program_sets_clipboard_and_extended_keys_options() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let log_path = tmp.path().join("tmux-config.log");
        let fake_tmux = tmp.path().join("fake-tmux.sh");
        std::fs::write(
            &fake_tmux,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
                log_path.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&fake_tmux).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_tmux, perms).unwrap();

        configure_session_with_program(
            fake_tmux.as_os_str(),
            "saisonnier-run1",
            "syrah",
            "feat/clip",
        );

        let socket = socket_name();
        let logged = std::fs::read_to_string(&log_path).unwrap();
        for expected in [
            format!("-L {} set-option -g @continuum-restore off", socket),
            format!("-L {} set-option -g @continuum-save-interval 0", socket),
            format!("-L {} set-option -g @workspaces-restore-state ready", socket),
            format!("-L {} set-option -g @resurrect-dir /dev/null", socket),
            format!("-L {} set-option -g extended-keys on", socket),
            format!("-L {} set-option -g extended-keys-format csi-u", socket),
            format!("-L {} set-option -g set-clipboard on", socket),
            format!("-L {} set-option -g allow-passthrough on", socket),
            format!(
                "-L {} set-option -as terminal-features ,*:clipboard,xterm-kitty:extkeys,screen*:extkeys,tmux*:extkeys",
                socket
            ),
            format!(
                "-L {} set-option -t =saisonnier-run1: alternate-screen off",
                socket
            ),
            format!(
                "-L {} set-option -t =saisonnier-run1: remain-on-exit off",
                socket
            ),
            format!("-L {} bind-key -n C-\\ detach-client", socket),
        ] {
            assert!(
                logged.contains(&expected),
                "expected '{}' in:\n{}",
                expected,
                logged
            );
        }

        // Table-driven terminfo fallback and input validation checks for `resolve_compatible_term_for`.
        assert!(is_valid_term_name("xterm-256color"));
        assert!(is_valid_term_name("rxvt-unicode+256color.1_2"));
        assert!(!is_valid_term_name(""));
        assert!(!is_valid_term_name("-V"));
        assert!(!is_valid_term_name("xterm;rm"));
        assert!(!is_valid_term_name("xterm bad"));

        let infocmp_log = tmp.path().join("infocmp.log");
        let supported_file = tmp.path().join("supported-terms.txt");
        let fake_infocmp = tmp.path().join("fake-infocmp.sh");
        std::fs::write(
            &fake_infocmp,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = \"--\" ]; then shift; fi\ngrep -qxF \"$1\" '{}'\n",
                infocmp_log.display(),
                supported_file.display()
            ),
        )
        .unwrap();
        let mut infocmp_perms = std::fs::metadata(&fake_infocmp).unwrap().permissions();
        infocmp_perms.set_mode(0o755);
        std::fs::set_permissions(&fake_infocmp, infocmp_perms).unwrap();

        for (raw_term, supported, expected, forbidden_probe) in [
            (
                Some("xterm-kitty"),
                "xterm-kitty\nxterm-256color\n",
                "xterm-kitty",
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
            (
                Some("xterm-ghostty"),
                "screen-256color\nxterm\n",
                "screen-256color",
                None,
            ),
            (Some("wezterm"), "xterm\n", "xterm", None),
            (Some("wezterm"), "", "xterm-256color", None),
            (None, "tmux-256color\n", "tmux-256color", None),
            (Some(""), "xterm-256color\n", "xterm-256color", None),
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
            let _ = std::fs::remove_file(&infocmp_log);
            std::fs::write(&supported_file, supported).unwrap();
            let resolved = resolve_compatible_term_for(raw_term, fake_infocmp.as_os_str());
            assert_eq!(resolved, expected, "unexpected term for {:?}", raw_term);
            if let Some(forbidden) = forbidden_probe {
                let logged = std::fs::read_to_string(&infocmp_log).unwrap_or_default();
                assert!(
                    !logged.contains(forbidden),
                    "expected infocmp not to be probed with {:?}, got:\n{}",
                    forbidden,
                    logged
                );
            }
        }

        let missing_infocmp = tmp.path().join("nonexistent-infocmp");
        assert_eq!(
            resolve_compatible_term_for(Some("xterm-kitty"), missing_infocmp.as_os_str()),
            "xterm-256color"
        );

        let mut env_cmd = Command::new("tmux");
        apply_compatible_term(&mut env_cmd);
        assert!(env_cmd
            .get_envs()
            .any(|(k, v)| k == OsStr::new("CLICOLOR_FORCE") && v.is_none()));

        // Live session protection vs dead-pane cleanup in `spawn_detached_exec_command_with_program`
        // and `spawn_or_reuse_detached_session_with_program`.
        let dup_log = tmp.path().join("tmux-dup.log");
        let pane_state = tmp.path().join("pane-state.txt");
        let session_exists = tmp.path().join("session-exists");
        let fake_dup_tmux = tmp.path().join("fake-dup-tmux.sh");
        std::fs::write(
            &fake_dup_tmux,
            format!(
                concat!(
                    "#!/bin/sh\n",
                    "printf '%s\\n' \"$*\" >> '{log}'\n",
                    "while [ $# -gt 0 ]; do\n",
                    "  case \"$1\" in -L|-f|-S) shift 2 ;; *) break ;; esac\n",
                    "done\n",
                    "subcmd=\"$1\"; shift\n",
                    "case \"$subcmd\" in\n",
                    "  new-session)\n",
                    "    if [ -f '{exists}' ]; then\n",
                    "      echo 'duplicate session: saisonnier-run1' >&2\n",
                    "      exit 1\n",
                    "    fi\n",
                    "    touch '{exists}'\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  has-session)\n",
                    "    [ -f '{exists}' ]\n",
                    "    exit $?\n",
                    "    ;;\n",
                    "  list-panes)\n",
                    "    cat '{pane}'\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  kill-session)\n",
                    "    rm -f '{exists}'\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "  *)\n",
                    "    exit 0\n",
                    "    ;;\n",
                    "esac\n",
                ),
                log = dup_log.display(),
                exists = session_exists.display(),
                pane = pane_state.display(),
            ),
        )
        .unwrap();
        let mut dup_perms = std::fs::metadata(&fake_dup_tmux).unwrap().permissions();
        dup_perms.set_mode(0o755);
        std::fs::set_permissions(&fake_dup_tmux, dup_perms).unwrap();

        // 1. Live duplicate session: `spawn_detached_exec_command_with_program` errors without killing it,
        //    whereas `spawn_or_reuse_detached_session_with_program` reuses and configures it in place.
        std::fs::write(&session_exists, "1").unwrap();
        std::fs::write(&pane_state, "0\tsaisonnier exec\n").unwrap();
        let err = spawn_detached_exec_command_with_program(
            fake_dup_tmux.as_os_str(),
            "saisonnier-run1",
            tmp.path(),
            "saisonnier exec run1",
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("tmux session 'saisonnier-run1' is already running"),
            "unexpected error: {err}"
        );
        let logged_live = std::fs::read_to_string(&dup_log).unwrap();
        assert!(
            !logged_live.contains("kill-session"),
            "live session must never be killed:\n{logged_live}"
        );
        assert!(session_exists.is_file());

        let _ = std::fs::remove_file(&dup_log);
        spawn_or_reuse_detached_session_with_program(
            fake_dup_tmux.as_os_str(),
            "saisonnier-run1",
            tmp.path(),
            "saisonnier exec run1",
        )
        .unwrap();
        let logged_reuse = std::fs::read_to_string(&dup_log).unwrap();
        assert!(!logged_reuse.contains("kill-session"));
        assert!(!logged_reuse.contains("new-session"));
        assert!(logged_reuse.contains("set-option"));

        // 2. Dead duplicate pane (`1\tsaisonnier exec`): cleaned up and respawned cleanly.
        let _ = std::fs::remove_file(&dup_log);
        std::fs::write(&pane_state, "1\tsaisonnier exec\n").unwrap();
        spawn_detached_exec_command_with_program(
            fake_dup_tmux.as_os_str(),
            "saisonnier-run1",
            tmp.path(),
            "saisonnier exec run1",
        )
        .unwrap();
        let logged_dead = std::fs::read_to_string(&dup_log).unwrap();
        assert!(logged_dead.contains("kill-session"));
        assert_eq!(
            logged_dead
                .lines()
                .filter(|l| l.contains("new-session"))
                .count(),
            2
        );
    }
}
