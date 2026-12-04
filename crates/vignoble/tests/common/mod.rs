#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use tempfile::{tempdir, TempDir};

pub fn git_command(cwd: &Path, args: &[&str]) -> StdCommand {
    let mut cmd = StdCommand::new("git");
    cmd.arg("-c")
        .arg("commit.gpgsign=false")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd
}

pub fn run_git(cwd: &Path, args: &[&str]) -> String {
    let output = git_command(cwd, args)
        .output()
        .expect("failed to execute git");
    assert!(
        output.status.success(),
        "git {:?} failed in {:?}: {}",
        args,
        cwd,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

pub fn configure_local_git_repo(dir: &Path) {
    run_git(dir, &["config", "user.name", "Test User"]);
    run_git(dir, &["config", "user.email", "test@example.com"]);
    run_git(dir, &["config", "commit.gpgsign", "false"]);
}

pub fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    run_git(dir, &["init", "-b", "main"]);
    configure_local_git_repo(dir);
    run_git(dir, &["commit", "--allow-empty", "-m", "initial"]);
}

pub fn commit_file(cwd: &Path, filename: &str, content: &str, message: &str) {
    fs::write(cwd.join(filename), content).unwrap();
    run_git(cwd, &["add", filename]);
    run_git(cwd, &["commit", "-m", message]);
}

pub fn link_subtool_bin(bin_dir: &Path, vignoble_src: &Path, name: &str) -> PathBuf {
    fs::create_dir_all(bin_dir).unwrap();
    let dst = bin_dir.join(format!("{}{}", name, std::env::consts::EXE_SUFFIX));
    #[cfg(unix)]
    std::os::unix::fs::symlink(vignoble_src, &dst).unwrap();
    #[cfg(windows)]
    fs::copy(vignoble_src, &dst).unwrap();
    dst
}

pub struct TestGitRepo {
    pub tmp: TempDir,
    pub remote_dir: PathBuf,
    pub local_dir: PathBuf,
    pub bin_dir: PathBuf,
}

impl TestGitRepo {
    pub fn new(repo_name: &str) -> Self {
        let tmp = tempdir().unwrap();
        let remote_dir = tmp.path().join("remote.git");
        let local_dir = tmp.path().join(repo_name);
        let bin_dir = tmp.path().join("bin");

        fs::create_dir_all(&remote_dir).unwrap();
        fs::create_dir_all(&local_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        run_git(&remote_dir, &["init", "--bare", "--initial-branch=main"]);
        run_git(&local_dir, &["init", "--initial-branch=main"]);
        configure_local_git_repo(&local_dir);
        run_git(
            &local_dir,
            &["remote", "add", "origin", remote_dir.to_str().unwrap()],
        );

        commit_file(&local_dir, "README.md", "initial\n", "Initial commit");
        run_git(&local_dir, &["push", "-u", "origin", "main"]);

        Self {
            tmp,
            remote_dir,
            local_dir,
            bin_dir,
        }
    }

    pub fn link_subtool(&self, name: &str) -> PathBuf {
        let vignoble_src = assert_cmd::cargo::cargo_bin!("vignoble");
        link_subtool_bin(&self.bin_dir, vignoble_src, name)
    }
}

pub struct FakeTmux {
    pub bin_dir: PathBuf,
    pub state_dir: PathBuf,
    pub tmux_bin: PathBuf,
}

impl FakeTmux {
    pub fn new(root_dir: &Path) -> Self {
        let bin_dir = root_dir.join("fake-tmux-bin");
        let state_dir = root_dir.join("fake-tmux-state");
        for sub in [
            "sessions",
            "scrollback",
            "buffers",
            "pasted",
            "dead",
            "attached",
        ] {
            fs::create_dir_all(state_dir.join(sub)).unwrap();
        }
        fs::create_dir_all(&bin_dir).unwrap();

        let tmux_bin = bin_dir.join(format!("tmux{}", std::env::consts::EXE_SUFFIX));
        let script = format!(
            r#"#!/bin/sh
STATE_DIR='{state_dir}'
printf '%s\n' "$*" >> "$STATE_DIR/invocations.log"

norm_target() {{
  t="$1"
  t="${{t#=}}"
  t="${{t%:}}"
  printf '%s' "$t"
}}

session_key() {{
  printf '%s' "$1" | tr '/:.' '___'
}}

if [ "$1" = "-V" ]; then
  if [ -f "$STATE_DIR/fail_version" ]; then
    exit 1
  fi
  echo "tmux 3.4"
  exit 0
fi

while [ $# -gt 0 ]; do
  case "$1" in
    -L|-f|-S)
      shift 2
      ;;
    -V)
      if [ -f "$STATE_DIR/fail_version" ]; then
        exit 1
      fi
      echo "tmux 3.4"
      exit 0
      ;;
    *)
      break
      ;;
  esac
done

subcmd="$1"
if [ $# -gt 0 ]; then
  shift
fi

case "$subcmd" in
  new-session|new-window)
    printf '%s' "${{TERM:-}}" > "$STATE_DIR/last_term"
    if [ -f "$STATE_DIR/fail_new_session" ]; then
      cat "$STATE_DIR/fail_new_session" >&2
      exit 1
    fi
    sess=""
    workdir=""
    cmd=""
    attach_if_exists=0
    while [ $# -gt 0 ]; do
      case "$1" in
        -A)
          attach_if_exists=1
          shift
          ;;
        -d|-P)
          shift
          ;;
        -s)
          sess="$2"
          shift 2
          ;;
        -c)
          workdir="$2"
          shift 2
          ;;
        -F|-n|-t)
          shift 2
          ;;
        ';')
          break
          ;;
        *)
          cmd="$1"
          shift
          ;;
      esac
    done
    if [ -z "$sess" ]; then
      sess="default"
    fi
    skey="$(session_key "$sess")"
    if [ "$subcmd" = "new-session" ] && [ "$attach_if_exists" = "0" ] && [ -f "$STATE_DIR/sessions/$skey.name" ]; then
      echo "duplicate session: $sess" >&2
      exit 1
    fi
    printf '%s\n' "$sess" > "$STATE_DIR/sessions/$skey.name"
    printf '%s\n' "$workdir" > "$STATE_DIR/sessions/$skey.workdir"
    printf '%s\n' "$cmd" > "$STATE_DIR/sessions/$skey.cmd"
    rm -f "$STATE_DIR/dead/$skey"
    if [ -f "$STATE_DIR/exec_on_spawn" ] && [ -n "$cmd" ]; then
      if [ -n "$workdir" ] && [ -d "$workdir" ]; then
        cd "$workdir" || exit 1
      fi
      /bin/sh -c "$cmd"
      if [ ! -f "$STATE_DIR/keep_session_after_exec" ]; then
        rm -f "$STATE_DIR/sessions/$skey.name" "$STATE_DIR/sessions/$skey.workdir" "$STATE_DIR/sessions/$skey.cmd" "$STATE_DIR/dead/$skey" "$STATE_DIR/attached/$skey"
      fi
      exit 0
    fi
    exit 0
    ;;

  has-session)
    if [ -f "$STATE_DIR/fail_has_session" ]; then
      exit 1
    fi
    target=""
    while [ $# -gt 0 ]; do
      case "$1" in
        -t)
          target="$(norm_target "$2")"
          shift 2
          ;;
        *)
          shift
          ;;
      esac
    done
    skey="$(session_key "$target")"
    if [ -f "$STATE_DIR/sessions/$skey.name" ]; then
      exit 0
    fi
    exit 1
    ;;

  list-panes)
    target=""
    while [ $# -gt 0 ]; do
      case "$1" in
        -t)
          target="$(norm_target "$2")"
          shift 2
          ;;
        -F)
          shift 2
          ;;
        *)
          shift
          ;;
      esac
    done
    skey="$(session_key "$target")"
    if [ ! -f "$STATE_DIR/sessions/$skey.name" ]; then
      exit 1
    fi
    start_cmd="saisonnier exec"
    if [ -f "$STATE_DIR/sessions/$skey.cmd" ]; then
      read_cmd="$(cat "$STATE_DIR/sessions/$skey.cmd")"
      if [ -n "$read_cmd" ]; then
        start_cmd="$read_cmd"
      fi
    fi
    if [ -f "$STATE_DIR/dead/$skey" ] || [ -f "$STATE_DIR/all_panes_dead" ]; then
      printf '1\t%s\n' "$start_cmd"
    else
      printf '0\t%s\n' "$start_cmd"
    fi
    if [ -f "$STATE_DIR/on_list_panes.sh" ]; then
      FAKE_TMUX_SESSION="$target" FAKE_TMUX_STATE_DIR="$STATE_DIR" /bin/sh "$STATE_DIR/on_list_panes.sh"
    fi
    exit 0
    ;;

  list-sessions)
    for name_file in "$STATE_DIR/sessions"/*.name; do
      if [ ! -f "$name_file" ]; then
        continue
      fi
      sess_name="$(cat "$name_file")"
      skey="$(session_key "$sess_name")"
      att="0"
      if [ -f "$STATE_DIR/attached/$skey" ]; then
        att="1"
      fi
      printf '%s\t%s\n' "$sess_name" "$att"
    done
    exit 0
    ;;

  kill-session)
    if [ -f "$STATE_DIR/fail_kill_session" ]; then
      cat "$STATE_DIR/fail_kill_session" >&2
      exit 1
    fi
    target=""
    while [ $# -gt 0 ]; do
      case "$1" in
        -t)
          target="$(norm_target "$2")"
          shift 2
          ;;
        *)
          shift
          ;;
      esac
    done
    skey="$(session_key "$target")"
    rm -f "$STATE_DIR/sessions/$skey.name" "$STATE_DIR/sessions/$skey.workdir" "$STATE_DIR/sessions/$skey.cmd" "$STATE_DIR/dead/$skey" "$STATE_DIR/attached/$skey"
    exit 0
    ;;

  capture-pane)
    if [ -f "$STATE_DIR/fail_capture_pane" ]; then
      exit 1
    fi
    target=""
    while [ $# -gt 0 ]; do
      case "$1" in
        -t)
          target="$(norm_target "$2")"
          shift 2
          ;;
        -S|-E|-b)
          shift 2
          ;;
        *)
          shift
          ;;
      esac
    done
    skey="$(session_key "$target")"
    if [ -n "$skey" ] && [ -f "$STATE_DIR/scrollback/$skey" ]; then
      cat "$STATE_DIR/scrollback/$skey"
      exit 0
    fi
    if [ -f "$STATE_DIR/scrollback_default" ]; then
      cat "$STATE_DIR/scrollback_default"
      exit 0
    fi
    exit 0
    ;;

  load-buffer)
    if [ -f "$STATE_DIR/fail_load_buffer" ]; then
      cat "$STATE_DIR/fail_load_buffer" >&2
      exit 1
    fi
    buf="default"
    while [ $# -gt 0 ]; do
      case "$1" in
        -b)
          buf="$(session_key "$2")"
          shift 2
          ;;
        *)
          shift
          ;;
      esac
    done
    cat > "$STATE_DIR/buffers/$buf"
    cp "$STATE_DIR/buffers/$buf" "$STATE_DIR/last_buffer"
    exit 0
    ;;

  paste-buffer)
    if [ -f "$STATE_DIR/fail_paste_buffer" ]; then
      cat "$STATE_DIR/fail_paste_buffer" >&2
      exit 1
    fi
    buf="default"
    target=""
    del=0
    while [ $# -gt 0 ]; do
      case "$1" in
        -b)
          buf="$(session_key "$2")"
          shift 2
          ;;
        -t)
          target="$(norm_target "$2")"
          shift 2
          ;;
        -d)
          del=1
          shift
          ;;
        *)
          shift
          ;;
      esac
    done
    skey="$(session_key "$target")"
    if [ -f "$STATE_DIR/buffers/$buf" ]; then
      cp "$STATE_DIR/buffers/$buf" "$STATE_DIR/last_pasted"
      if [ -n "$skey" ]; then
        cp "$STATE_DIR/buffers/$buf" "$STATE_DIR/pasted/$skey"
      fi
      if [ "$del" = "1" ]; then
        rm -f "$STATE_DIR/buffers/$buf"
      fi
    fi
    exit 0
    ;;

  delete-buffer)
    buf="default"
    while [ $# -gt 0 ]; do
      case "$1" in
        -b)
          buf="$(session_key "$2")"
          shift 2
          ;;
        *)
          shift
          ;;
      esac
    done
    rm -f "$STATE_DIR/buffers/$buf"
    exit 0
    ;;

  send-keys)
    if [ -f "$STATE_DIR/fail_send_keys" ]; then
      cat "$STATE_DIR/fail_send_keys" >&2
      exit 1
    fi
    while [ $# -gt 0 ]; do
      case "$1" in
        -t)
          shift 2
          ;;
        *)
          printf '%s\n' "$1" >> "$STATE_DIR/sent_keys.log"
          shift
          ;;
      esac
    done
    exit 0
    ;;

  attach-session|switch-client|detach-client)
    printf '%s' "${{TERM:-}}" > "$STATE_DIR/last_term"
    if [ -f "$STATE_DIR/fail_attach" ]; then
      cat "$STATE_DIR/fail_attach" >&2
      exit 1
    fi
    exit 0
    ;;

  set-option|bind-key|kill-server)
    exit 0
    ;;
esac

exit 0
"#,
            state_dir = state_dir.display()
        );

        fs::write(&tmux_bin, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&tmux_bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&tmux_bin, perms).unwrap();
        }

        Self {
            bin_dir,
            state_dir,
            tmux_bin,
        }
    }

    pub fn path_env(&self) -> std::ffi::OsString {
        let orig = std::env::var_os("PATH").unwrap_or_default();
        let mut combined = std::ffi::OsString::from(&self.bin_dir);
        combined.push(":");
        combined.push(&orig);
        combined
    }

    fn session_key(session: &str) -> String {
        session
            .trim_start_matches('=')
            .trim_end_matches(':')
            .chars()
            .map(|c| match c {
                '/' | ':' | '.' => '_',
                other => other,
            })
            .collect()
    }

    fn set_flag_file(&self, name: &str, enabled: bool, content: &str) {
        let path = self.state_dir.join(name);
        if enabled {
            fs::write(path, content).unwrap();
        } else {
            let _ = fs::remove_file(path);
        }
    }

    pub fn set_exec_on_spawn(&self, enabled: bool) {
        self.set_flag_file("exec_on_spawn", enabled, "1\n");
    }

    pub fn set_keep_session_after_exec(&self, keep: bool) {
        self.set_flag_file("keep_session_after_exec", keep, "1\n");
    }

    pub fn set_fail_version(&self, fail: bool) {
        self.set_flag_file("fail_version", fail, "tmux unavailable\n");
    }

    pub fn set_fail_new_session(&self, fail: bool) {
        self.set_flag_file(
            "fail_new_session",
            fail,
            "simulated tmux new-session failure\n",
        );
    }

    pub fn set_fail_new_session_with_message(&self, message: &str) {
        self.set_flag_file("fail_new_session", true, &format!("{}\n", message));
    }

    pub fn set_fail_has_session(&self, fail: bool) {
        self.set_flag_file("fail_has_session", fail, "1\n");
    }

    pub fn set_fail_kill_session(&self, fail: bool) {
        self.set_flag_file(
            "fail_kill_session",
            fail,
            "simulated tmux kill-session failure\n",
        );
    }

    pub fn set_fail_capture_pane(&self, fail: bool) {
        self.set_flag_file("fail_capture_pane", fail, "1\n");
    }

    pub fn set_fail_load_buffer(&self, fail: bool) {
        self.set_flag_file(
            "fail_load_buffer",
            fail,
            "simulated tmux load-buffer failure\n",
        );
    }

    pub fn set_fail_paste_buffer(&self, fail: bool) {
        self.set_flag_file(
            "fail_paste_buffer",
            fail,
            "simulated tmux paste-buffer failure\n",
        );
    }

    pub fn set_fail_send_keys(&self, fail: bool) {
        self.set_flag_file("fail_send_keys", fail, "simulated tmux send-keys failure\n");
    }

    pub fn set_fail_attach(&self, fail: bool) {
        self.set_flag_file("fail_attach", fail, "simulated tmux attach failure\n");
    }

    pub fn set_on_list_panes_script(&self, script: Option<&str>) {
        match script {
            Some(content) => self.set_flag_file("on_list_panes.sh", true, content),
            None => self.set_flag_file("on_list_panes.sh", false, ""),
        }
    }

    pub fn register_session(&self, session: &str, workdir: &Path, start_cmd: &str) {
        let key = Self::session_key(session);
        let sessions_dir = self.state_dir.join("sessions");
        fs::write(
            sessions_dir.join(format!("{}.name", key)),
            format!("{}\n", session),
        )
        .unwrap();
        fs::write(
            sessions_dir.join(format!("{}.workdir", key)),
            format!("{}\n", workdir.display()),
        )
        .unwrap();
        fs::write(
            sessions_dir.join(format!("{}.cmd", key)),
            format!("{}\n", start_cmd),
        )
        .unwrap();
        let _ = fs::remove_file(self.state_dir.join("dead").join(&key));
    }

    pub fn remove_session(&self, session: &str) {
        let key = Self::session_key(session);
        let sessions_dir = self.state_dir.join("sessions");
        let _ = fs::remove_file(sessions_dir.join(format!("{}.name", key)));
        let _ = fs::remove_file(sessions_dir.join(format!("{}.workdir", key)));
        let _ = fs::remove_file(sessions_dir.join(format!("{}.cmd", key)));
        let _ = fs::remove_file(self.state_dir.join("dead").join(&key));
        let _ = fs::remove_file(self.state_dir.join("attached").join(&key));
    }

    pub fn is_session_registered(&self, session: &str) -> bool {
        let key = Self::session_key(session);
        self.state_dir
            .join("sessions")
            .join(format!("{}.name", key))
            .is_file()
    }

    pub fn set_pane_dead(&self, session: &str, dead: bool) {
        let key = Self::session_key(session);
        let path = self.state_dir.join("dead").join(key);
        if dead {
            fs::write(path, "1\n").unwrap();
        } else {
            let _ = fs::remove_file(path);
        }
    }

    pub fn set_all_panes_dead(&self, dead: bool) {
        self.set_flag_file("all_panes_dead", dead, "1\n");
    }

    pub fn set_session_attached(&self, session: &str, attached: bool) {
        let key = Self::session_key(session);
        let path = self.state_dir.join("attached").join(key);
        if attached {
            fs::write(path, "1\n").unwrap();
        } else {
            let _ = fs::remove_file(path);
        }
    }

    pub fn spawned_command(&self, session: &str) -> Option<String> {
        let key = Self::session_key(session);
        fs::read_to_string(self.state_dir.join("sessions").join(format!("{}.cmd", key)))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn spawned_workdir(&self, session: &str) -> Option<PathBuf> {
        let key = Self::session_key(session);
        fs::read_to_string(
            self.state_dir
                .join("sessions")
                .join(format!("{}.workdir", key)),
        )
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
    }

    pub fn set_scrollback(&self, content: &str) {
        fs::write(self.state_dir.join("scrollback_default"), content).unwrap();
    }

    pub fn set_session_scrollback(&self, session: &str, content: &str) {
        let key = Self::session_key(session);
        fs::write(self.state_dir.join("scrollback").join(key), content).unwrap();
    }

    pub fn last_loaded_buffer(&self) -> Option<String> {
        fs::read_to_string(self.state_dir.join("last_buffer")).ok()
    }

    pub fn last_pasted_buffer(&self) -> Option<String> {
        fs::read_to_string(self.state_dir.join("last_pasted")).ok()
    }

    pub fn pasted_to_session(&self, session: &str) -> Option<String> {
        let key = Self::session_key(session);
        fs::read_to_string(self.state_dir.join("pasted").join(key)).ok()
    }

    pub fn sent_keys(&self) -> Vec<String> {
        fs::read_to_string(self.state_dir.join("sent_keys.log"))
            .ok()
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    pub fn invocations(&self) -> Vec<String> {
        fs::read_to_string(self.state_dir.join("invocations.log"))
            .ok()
            .map(|s| s.lines().map(str::to_string).collect())
            .unwrap_or_default()
    }

    pub fn clear_invocations(&self) {
        let _ = fs::remove_file(self.state_dir.join("invocations.log"));
    }

    pub fn last_term(&self) -> Option<String> {
        fs::read_to_string(self.state_dir.join("last_term"))
            .ok()
            .filter(|s| !s.is_empty())
    }

    pub fn set_supported_terms(&self, terms: &[&str]) {
        let supported_file = self.state_dir.join("supported_terms");
        let body = if terms.is_empty() {
            String::new()
        } else {
            format!("{}\n", terms.join("\n"))
        };
        fs::write(&supported_file, body).unwrap();

        let infocmp_bin = self
            .bin_dir
            .join(format!("infocmp{}", std::env::consts::EXE_SUFFIX));
        let script = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--\" ]; then shift; fi\ngrep -qxF \"$1\" '{}'\n",
            supported_file.display()
        );
        fs::write(&infocmp_bin, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&infocmp_bin).unwrap().permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&infocmp_bin, perms).unwrap();
        }
    }
}
