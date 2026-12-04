pub mod config;
pub mod error;
pub mod parcelle;
pub mod repo_url;
pub mod ssh;
pub mod ui;
pub mod update;
pub mod version;

pub use error::{CliError, Result};
pub use version::{
    invoked_tool_name, resolve_suite_subtool_exe, BuildFlavor, SUITE_SUBTOOLS, SUITE_VERSION,
};

pub const DEFAULT_TMUX_SOCKET: &str = "vignoble";
pub const TERMINAL_FEATURES_APPEND: &str =
    ",*:clipboard,xterm-kitty:extkeys,screen*:extkeys,tmux*:extkeys";
pub const TMUX_SERVER_GLOBAL_OPTIONS: &[(&str, &str)] = &[
    ("@continuum-restore", "off"),
    ("@continuum-save-interval", "0"),
    ("@workspaces-restore-state", "ready"),
    ("@resurrect-dir", "/dev/null"),
    ("extended-keys", "on"),
    ("extended-keys-format", "csi-u"),
    ("set-clipboard", "on"),
    ("allow-passthrough", "on"),
];

pub fn configure_tmux_server_options_with_program(program: &std::ffi::OsStr, socket: &str) {
    use std::process::{Command, Stdio};

    for &(opt, val) in TMUX_SERVER_GLOBAL_OPTIONS {
        let _ = Command::new(program)
            .env_remove("TMUX")
            .args(["-L", socket, "set-option", "-g", opt, val])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    let _ = Command::new(program)
        .env_remove("TMUX")
        .args([
            "-L",
            socket,
            "set-option",
            "-as",
            "terminal-features",
            TERMINAL_FEATURES_APPEND,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

pub fn tmux_socket_name_from(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_TMUX_SOCKET)
        .to_string()
}

pub fn tmux_socket_name() -> String {
    let raw = std::env::var("VIGNOBLE_TMUX_SOCKET").ok();
    tmux_socket_name_from(raw.as_deref())
}

pub fn is_tmux_pane_dead_or_resurrected_output(output: &str) -> bool {
    let mut saw_pane = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        saw_pane = true;
        let (dead_flag, start_cmd) = trimmed
            .split_once('\t')
            .map(|(d, c)| (d.trim(), c.trim()))
            .unwrap_or((trimmed, ""));
        let is_dead = dead_flag == "1";
        let is_resurrect_replay =
            start_cmd.contains("/resurrect/") && start_cmd.contains("/pane_contents/");
        if !is_dead && !is_resurrect_replay {
            return false;
        }
    }
    saw_pane
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tmux_socket_name_defaults_to_vignoble_when_unset_or_empty() {
        assert_eq!(tmux_socket_name_from(None), "vignoble");
        assert_eq!(tmux_socket_name_from(Some("")), "vignoble");
        assert_eq!(tmux_socket_name_from(Some("   ")), "vignoble");
        assert_eq!(
            tmux_socket_name_from(Some("vignoble-test-123")),
            "vignoble-test-123"
        );
        assert_eq!(
            tmux_socket_name_from(Some("  custom-sock  ")),
            "custom-sock"
        );
    }

    #[test]
    fn test_is_pid_alive() {
        assert!(!is_pid_alive(0));
        assert!(is_pid_alive(std::process::id()));
        assert!(!is_pid_alive(i32::MAX as u32));
        assert!(!is_pid_alive(u32::MAX));
    }
}
