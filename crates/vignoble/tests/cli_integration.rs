mod common;

use assert_cmd::Command;
use common::init_git_repo;
use predicates::prelude::*;
use serde_json::{json, Value};
use std::{fs, path::Path};
use tempfile::tempdir;

#[test]
fn test_multicall_dispatch_via_postinstall_links_and_subcommands() {
    let tmp = tempdir().unwrap();
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();

    let vignoble_src = assert_cmd::cargo::cargo_bin!("vignoble");
    let vignoble_dst = bin_dir.join(format!("vignoble{}", std::env::consts::EXE_SUFFIX));
    fs::copy(vignoble_src, &vignoble_dst).unwrap();

    // Run `vignoble postinstall --yes` on the copied binary in `bin_dir`
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();

    #[cfg(unix)]
    let stale_parcelle = bin_dir.join("parcelle");
    #[cfg(unix)]
    std::os::unix::fs::symlink("vignoble", &stale_parcelle).unwrap();

    Command::new(&vignoble_dst)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["postinstall", "--yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("sarment"))
        .stdout(predicate::str::contains("cep"))
        .stdout(predicate::str::contains("saisonnier"))
        .stdout(predicate::str::contains("Removed retired link"));

    #[cfg(unix)]
    assert!(fs::symlink_metadata(&stale_parcelle).is_err());

    // Invoke `sarment --help` via the created link in `bin_dir`
    let sarment_link = bin_dir.join(format!("sarment{}", std::env::consts::EXE_SUFFIX));
    Command::new(&sarment_link)
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Check the status of your branches across workflow stages",
        ))
        .stdout(predicate::str::contains("Meaning of the symbols:"));

    // Invoke `cep --help` via the created link in `bin_dir`
    let cep_link = bin_dir.join(format!("cep{}", std::env::consts::EXE_SUFFIX));
    Command::new(&cep_link)
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Manage a pool of long-living, reusable git worktrees",
        ))
        .stdout(predicate::str::contains("Meaning of the symbols:"))
        .stdout(predicate::str::contains(
            "Agent harness icons (set via `vignoble plugin install`):",
        ))
        .stdout(predicate::str::contains("🤖"))
        .stdout(predicate::str::contains("💬"));

    // Verify `vignoble plugin --help` also surfaces the shared agent harness icons section
    Command::new(&vignoble_dst)
        .args(["plugin", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Agent harness icons (set via `vignoble plugin install`):",
        ))
        .stdout(predicate::str::contains("🤖"))
        .stdout(predicate::str::contains("💬"));

    // Invoke `saisonnier --help` via the created link in `bin_dir`
    let saisonnier_link = bin_dir.join(format!("saisonnier{}", std::env::consts::EXE_SUFFIX));
    Command::new(&saisonnier_link)
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Run autonomous coding-agent tasks across a pool of cep worktrees",
        ))
        .stdout(predicate::str::contains("detach"));

    Command::new(&saisonnier_link)
        .args(["detach", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Detach from the current interactive saisonnier tmux session",
        ));

    // Verify top-level `vignoble --help` includes folded parcelle commands (`list`, `plant`, `uproot`, `visit`).
    Command::new(&vignoble_dst)
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("plant"))
        .stdout(predicate::str::contains("uproot"))
        .stdout(predicate::str::contains("visit"));

    // Also verify `vignoble ui --help` and `vignoble update --help`
    Command::new(&vignoble_dst)
        .args(["ui", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Start the web UI to manage the saisonnier queue, review runs, and resume tasks",
        ));

    Command::new(&vignoble_dst)
        .args(["update", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--parcelle"))
        .stdout(predicate::str::contains("--all"));

    // Also verify `vignoble sarment --help`, `vignoble cep --help`, and `vignoble saisonnier --help` fallback dispatch
    Command::new(&vignoble_dst)
        .args(["sarment", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Check the status of your branches across workflow stages",
        ));

    Command::new(&vignoble_dst)
        .args(["cep", "--debug", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Manage a pool of long-living, reusable git worktrees",
        ));

    Command::new(&vignoble_dst)
        .args(["saisonnier", "run", "-d", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("--detach"));

    // Verify retired `vignoble parcelle` and `parcelle` argv[0] return the migration message.
    Command::new(&vignoble_dst)
        .args(["parcelle", "list"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Error: 'parcelle' has been folded into 'vignoble' and 'cep'. Use 'vignoble list|plant|uproot|visit' and 'cep -P <parcelle>' (or '<parcelle>:<cep>').",
        ));

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("vignoble", &stale_parcelle).unwrap();
        Command::new(&stale_parcelle)
            .assert()
            .failure()
            .stderr(predicate::str::contains(
                "Error: 'parcelle' has been folded into 'vignoble' and 'cep'.",
            ));
    }
}

#[test]
fn test_agent_state_integration_with_cep_list() {
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("my-repo");
    init_git_repo(&repo_dir);

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // Set agent marker to 🤖 inside the worktree
    Command::new(vignoble_bin)
        .current_dir(&repo_dir)
        .args(["agent-state", "set", "🤖"])
        .assert()
        .success();

    // Verify `vignoble cep list` shows the 🤖 marker
    Command::new(vignoble_bin)
        .current_dir(&repo_dir)
        .args(["cep", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("🤖"));

    // Clear agent marker
    Command::new(vignoble_bin)
        .current_dir(&repo_dir)
        .args(["agent-state", "clear"])
        .assert()
        .success();

    Command::new(vignoble_bin)
        .current_dir(&repo_dir)
        .args(["cep", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("🤖").not());

    // Without an active pause request, `check-pause` exits 1 with empty stderr and `post-tool` is silent.
    Command::new(vignoble_bin)
        .current_dir(&repo_dir)
        .args(["agent-state", "check-pause"])
        .assert()
        .code(1)
        .stderr(predicate::str::is_empty());

    Command::new(vignoble_bin)
        .current_dir(&repo_dir)
        .env("VIGNOBLE_SAISONNIER", "1")
        .args(["agent-state", "post-tool"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty());

    // When `cep.state.my-repo.pause` is set, `check-pause` exits 0 and `post-tool` emits stop JSON only under VIGNOBLE_SAISONNIER=1.
    let git = git_core::GitRunner::new(&repo_dir, false);
    git_core::worktree::set_pause_request(&git, "my-repo", "20261201-0001-run").unwrap();

    Command::new(vignoble_bin)
        .current_dir(&repo_dir)
        .args(["agent-state", "check-pause"])
        .assert()
        .success();

    Command::new(vignoble_bin)
        .current_dir(&repo_dir)
        .env_remove("VIGNOBLE_SAISONNIER")
        .args(["agent-state", "post-tool"])
        .assert()
        .success()
        .stdout(predicate::str::is_empty());

    Command::new(vignoble_bin)
        .current_dir(&repo_dir)
        .env("VIGNOBLE_SAISONNIER", "1")
        .args(["agent-state", "post-tool"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            r#"{"continue": false, "stopReason": "Paused by saisonnier hold"}"#,
        ));

    git_core::worktree::clear_pause_request(&git, "my-repo").unwrap();

    Command::new(vignoble_bin)
        .current_dir(&repo_dir)
        .args(["agent-state", "check-pause"])
        .assert()
        .code(1)
        .stderr(predicate::str::is_empty());
}

#[test]
fn test_vignoble_api_oneshot_state_and_post_tasks_over_stdin() {
    let tmp = tempdir().unwrap();
    let repo_dir = tmp.path().join("api-repo");
    init_git_repo(&repo_dir);

    fs::write(
        repo_dir.join(".vignoble.toml"),
        r#"
[saisonnier]
default_profile = "worker"
base = "main"

[saisonnier.profiles.worker]
run = "true"
"#,
    )
    .unwrap();

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // `api` is a hidden internal subcommand and must not appear in `vignoble --help`.
    Command::new(vignoble_bin)
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("\n  api ").not());

    // 1. Run `vignoble api --cwd <repo> GET /api/state` and verify envelope + state fields.
    let get_out = Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .args([
            "api",
            "--cwd",
            repo_dir.to_str().unwrap(),
            "GET",
            "/api/state",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let state_json: Value = serde_json::from_slice(&get_out).unwrap();
    assert_eq!(
        state_json["version"],
        json!(cli_core::version::SUITE_VERSION)
    );
    assert_eq!(
        state_json["api_version"],
        json!(cli_core::version::API_VERSION)
    );
    assert_eq!(state_json["repo_name"], json!("api-repo"));
    assert!(state_json["worktrees"].is_array());
    assert_eq!(state_json["queued"], json!([]));
    assert_eq!(state_json["active"], json!([]));
    assert_eq!(state_json["recent"], json!([]));

    // 2. Run `vignoble api --cwd <repo> POST /api/tasks` with JSON body on stdin.
    let body = serde_json::to_vec(&json!({
        "title": "CLI RPC Task",
        "prompt": "Enqueue via vignoble api stdin",
        "branch": "feat/cli-api-task",
        "no_tick": true
    }))
    .unwrap();

    let post_out = Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .args([
            "api",
            "--cwd",
            repo_dir.to_str().unwrap(),
            "POST",
            "/api/tasks",
        ])
        .write_stdin(body)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let post_json: Value = serde_json::from_slice(&post_out).unwrap();
    assert_eq!(post_json["ok"], json!(true));
    assert_eq!(
        post_json["version"],
        json!(cli_core::version::SUITE_VERSION)
    );
    assert_eq!(
        post_json["api_version"],
        json!(cli_core::version::API_VERSION)
    );
    let queued = post_json["state"]["queued"].as_array().unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0]["title"], json!("CLI RPC Task"));
    assert_eq!(queued[0]["prompt"], json!("Enqueue via vignoble api stdin"));
    assert_eq!(queued[0]["branch"], json!("feat/cli-api-task"));

    // 3. Re-query state without `/api/` prefix (`GET state`) and confirm the task is persisted.
    let get2_out = Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .args(["api", "--cwd", repo_dir.to_str().unwrap(), "GET", "state"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let state2_json: Value = serde_json::from_slice(&get2_out).unwrap();
    assert_eq!(state2_json["queued"].as_array().unwrap().len(), 1);
    assert_eq!(
        state2_json["queued"][0]["branch"],
        json!("feat/cli-api-task")
    );

    // 4. Error responses exit non-zero and emit a JSON `{"error": ...}` envelope on stdout.
    let err_out = Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .args([
            "api",
            "--cwd",
            repo_dir.to_str().unwrap(),
            "--",
            "GET",
            "/api/runs/nonexistent",
        ])
        .assert()
        .failure()
        .get_output()
        .stdout
        .clone();

    let err_json: Value = serde_json::from_slice(&err_out).unwrap();
    assert_eq!(err_json["version"], json!(cli_core::version::SUITE_VERSION));
    assert_eq!(
        err_json["api_version"],
        json!(cli_core::version::API_VERSION)
    );
    assert_eq!(
        err_json["error"],
        json!("No run receipt found matching 'nonexistent'")
    );

    // 5. Enqueue without `no_tick` when `tmux new-session` spawns a background daemon that inherits
    //    open file descriptors: `StdoutToStderrGuard` sets FD_CLOEXEC so `vignoble api` does not hang.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        use std::time::Duration;

        let create_wt_body = serde_json::to_vec(&json!({ "name": "syrah" })).unwrap();
        Command::new(vignoble_bin)
            .current_dir(tmp.path())
            .args([
                "api",
                "--cwd",
                repo_dir.to_str().unwrap(),
                "POST",
                "/api/worktrees",
            ])
            .write_stdin(create_wt_body)
            .assert()
            .success();

        let fake_bin = tmp.path().join("fake-tmux-bin");
        fs::create_dir_all(&fake_bin).unwrap();
        let pid_file = tmp.path().join("bg-daemon.pid");
        let fake_tmux = fake_bin.join("tmux");
        let tmux_script = format!(
            r#"#!/bin/sh
case "$*" in
  *-V*)
    echo "tmux 3.4"
    exit 0
    ;;
  *new-session*)
    sleep 30 >/dev/null 2>&1 </dev/null &
    echo $! > "{}"
    exit 0
    ;;
  *has-session*)
    exit 0
    ;;
  *list-panes*)
    printf "0\tvignoble\n"
    exit 0
    ;;
  *list-sessions*)
    exit 0
    ;;
  *)
    exit 0
    ;;
esac
"#,
            pid_file.display()
        );
        let mut f = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o755)
            .open(&fake_tmux)
            .unwrap();
        std::io::Write::write_all(&mut f, tmux_script.as_bytes()).unwrap();
        f.sync_all().unwrap();
        drop(f);

        let path_env = format!(
            "{}:{}",
            fake_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let tick_enq_body = serde_json::to_vec(&json!({
            "title": "Auto-tick RPC Task",
            "prompt": "Enqueue and drain via vignoble api",
            "branch": "feat/cli-api-autotick"
        }))
        .unwrap();

        let tick_enq_out = Command::new(vignoble_bin)
            .current_dir(tmp.path())
            .env("PATH", &path_env)
            .timeout(Duration::from_secs(5))
            .args([
                "api",
                "--cwd",
                repo_dir.to_str().unwrap(),
                "POST",
                "/api/tasks",
            ])
            .write_stdin(tick_enq_body)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();

        if let Ok(raw_pid) = fs::read_to_string(&pid_file) {
            if let Ok(pid) = raw_pid.trim().parse::<u32>() {
                let _ = std::process::Command::new("kill")
                    .args(["-9", &pid.to_string()])
                    .status();
            }
        }

        let tick_enq_json: Value = serde_json::from_slice(&tick_enq_out).unwrap();
        assert_eq!(tick_enq_json["ok"], json!(true));
        let active = tick_enq_json["state"]["active"].as_array().unwrap();
        assert!(!active.is_empty());
    }
}

#[cfg(unix)]
fn write_fake_ssh_script(bin_dir: &Path, body: &str) {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    fs::create_dir_all(bin_dir).unwrap();
    let ssh_path = bin_dir.join("ssh");
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o755)
        .open(&ssh_path)
        .unwrap();
    file.write_all(body.as_bytes()).unwrap();
    file.sync_all().unwrap();
    drop(file);
}

#[cfg(unix)]
#[test]
fn test_vignoble_update_parcelle_relays_over_ssh_with_short_name_and_error_reporting() {
    use cli_core::{
        config::PathExpandContext,
        parcelle::{default_parcelles_toml_path, upsert_parcelle_in_toml_file, ParcelleConfig},
    };

    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();

    let expand_ctx = PathExpandContext::for_home(&home_dir);
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "devbox/web-ui",
        &ParcelleConfig::remote("user@devbox", "/home/user/web-ui"),
    )
    .unwrap();
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "authbox/secret",
        &ParcelleConfig::remote("user@authbox", "/home/user/secret"),
    )
    .unwrap();

    let bin_dir = tmp.path().join("bin");
    let ssh_log = tmp.path().join("ssh-single.log");
    write_fake_ssh_script(
        &bin_dir,
        &format!(
            "#!/bin/sh\n\
             host=\"\"\n\
             prev=\"\"\n\
             for arg in \"$@\"; do\n\
               host=\"$prev\"\n\
               prev=\"$arg\"\n\
             done\n\
             remote_cmd=\"$prev\"\n\
             printf '%s|%s\\n' \"$host\" \"$remote_cmd\" >> \"{log}\"\n\
             case \"$host\" in\n\
               user@authbox)\n\
                 echo \"user@authbox: Permission denied (publickey).\" >&2\n\
                 exit 255\n\
                 ;;\n\
               user@devbox)\n\
                 echo \"Successfully updated vignoble on devbox\"\n\
                 exit 0\n\
                 ;;\n\
               *)\n\
                 echo \"Unexpected host: $host\" >&2\n\
                 exit 1\n\
                 ;;\n\
             esac\n",
            log = ssh_log.display()
        ),
    );

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // 1. Full name `-P devbox/web-ui` invokes `vignoble update --yes` on `user@devbox`.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["update", "-P", "devbox/web-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains("devbox/web-ui (user@devbox)"))
        .stdout(predicate::str::contains(
            "Successfully updated vignoble on devbox",
        ));

    // 2. Short repo name `-P web-ui` and host prefix `--parcelle devbox --check 0.4.0` resolve and forward flags.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["update", "-P", "web-ui"])
        .assert()
        .success();

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["update", "--parcelle", "devbox", "--check", "0.4.0"])
        .assert()
        .success();

    let logged = fs::read_to_string(&ssh_log).unwrap();
    let lines: Vec<&str> = logged.lines().collect();
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("user@devbox|"));
    assert!(lines[0].contains("vignoble update --yes'"));
    assert!(lines[1].starts_with("user@devbox|"));
    assert!(lines[1].contains("vignoble update --yes'"));
    assert!(lines[2].starts_with("user@devbox|"));
    assert!(lines[2].contains("vignoble update --yes --check 0.4.0'"));

    // 3. Unknown parcelle reports a clear configuration error.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["update", "-P", "nonexistent"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Unknown parcelle 'nonexistent'"));

    // 4. SSH exit 255 auth failure formats `🔒 SSH auth required — run 'vignoble visit authbox/secret'`.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["update", "-P", "secret"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "🔒 SSH auth required — run 'vignoble visit authbox/secret'",
        ));
}

#[cfg(unix)]
#[test]
fn test_vignoble_update_all_deduplicates_hosts_and_queries_in_parallel() {
    use cli_core::{
        config::PathExpandContext,
        parcelle::{default_parcelles_toml_path, upsert_parcelle_in_toml_file, ParcelleConfig},
    };

    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // When no remote parcelles are registered, `--all` prints a clear message and exits 0.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["update", "--all", "--check"])
        .assert()
        .success()
        .stdout(predicate::str::contains("No remote parcelles registered."));

    let expand_ctx = PathExpandContext::for_home(&home_dir);
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "local-repo",
        &ParcelleConfig::local(tmp.path().to_string_lossy().into_owned()),
    )
    .unwrap();
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "devbox/web-ui",
        &ParcelleConfig::remote("user@devbox", "/home/user/web-ui"),
    )
    .unwrap();
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "devbox/api",
        &ParcelleConfig::remote("user@devbox", "/home/user/api"),
    )
    .unwrap();
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "staging/web",
        &ParcelleConfig::remote("user@staging", "/srv/web"),
    )
    .unwrap();

    let bin_dir = tmp.path().join("bin");
    let log_dir = tmp.path().join("ssh-calls");
    fs::create_dir_all(&log_dir).unwrap();

    // Fake ssh script records each call and synchronizes on peer startup markers to prove parallel execution.
    write_fake_ssh_script(
        &bin_dir,
        &format!(
            "#!/bin/sh\n\
             host=\"\"\n\
             prev=\"\"\n\
             for arg in \"$@\"; do\n\
               host=\"$prev\"\n\
               prev=\"$arg\"\n\
             done\n\
             remote_cmd=\"$prev\"\n\
             printf '%s|%s\\n' \"$host\" \"$remote_cmd\" > \"{log_dir}/call-$$.log\"\n\
             case \"$host\" in\n\
               user@devbox)\n\
                 : > \"{log_dir}/started-devbox\"\n\
                 i=0\n\
                 while [ ! -f \"{log_dir}/started-staging\" ] && [ \"$i\" -lt 40 ]; do\n\
                   sleep 0.05\n\
                   i=$((i + 1))\n\
                 done\n\
                 if [ ! -f \"{log_dir}/started-staging\" ]; then\n\
                   echo \"staging did not run in parallel\" >&2\n\
                   exit 1\n\
                 fi\n\
                 echo \"devbox: up to date\"\n\
                 exit 0\n\
                 ;;\n\
               user@staging)\n\
                 : > \"{log_dir}/started-staging\"\n\
                 i=0\n\
                 while [ ! -f \"{log_dir}/started-devbox\" ] && [ \"$i\" -lt 40 ]; do\n\
                   sleep 0.05\n\
                   i=$((i + 1))\n\
                 done\n\
                 if [ ! -f \"{log_dir}/started-devbox\" ]; then\n\
                   echo \"devbox did not run in parallel\" >&2\n\
                   exit 1\n\
                 fi\n\
                 echo \"staging: new version available\"\n\
                 exit 0\n\
                 ;;\n\
               *)\n\
                 echo \"Unexpected host: $host\" >&2\n\
                 exit 1\n\
                 ;;\n\
             esac\n",
            log_dir = log_dir.display()
        ),
    );

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let out = Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["update", "--all", "--check"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let stdout_str = String::from_utf8_lossy(&out);
    let devbox_pos = stdout_str
        .find("user@devbox (devbox/api, devbox/web-ui)")
        .expect("expected devbox header in stdout");
    let staging_pos = stdout_str
        .find("user@staging (staging/web)")
        .expect("expected staging header in stdout");
    assert!(
        devbox_pos < staging_pos,
        "expected deterministic host order in stdout:\n{stdout_str}"
    );
    assert!(stdout_str.contains("devbox: up to date"));
    assert!(stdout_str.contains("staging: new version available"));

    let mut call_logs = Vec::new();
    for entry in fs::read_dir(&log_dir).unwrap() {
        let path = entry.unwrap().path();
        if path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("call-"))
        {
            call_logs.push(fs::read_to_string(path).unwrap().trim().to_string());
        }
    }
    call_logs.sort();
    assert_eq!(
        call_logs.len(),
        2,
        "expected exactly 2 ssh calls (deduplicating devbox/api and devbox/web-ui): {call_logs:?}"
    );
    assert!(call_logs[0].starts_with("user@devbox|"));
    assert!(call_logs[0].contains("vignoble update --yes --check'"));
    assert!(call_logs[1].starts_with("user@staging|"));
    assert!(call_logs[1].contains("vignoble update --yes --check'"));

    // Partial failure under `--all`: healthy host output is still printed while failed host is reported.
    write_fake_ssh_script(
        &bin_dir,
        "#!/bin/sh\n\
         host=\"\"\n\
         prev=\"\"\n\
         for arg in \"$@\"; do\n\
           host=\"$prev\"\n\
           prev=\"$arg\"\n\
         done\n\
         case \"$host\" in\n\
           user@devbox)\n\
             echo \"devbox: updated cleanly\"\n\
             exit 0\n\
             ;;\n\
           user@staging)\n\
             echo \"user@staging: Permission denied (publickey).\" >&2\n\
             exit 255\n\
             ;;\n\
           *)\n\
             exit 1\n\
             ;;\n\
         esac\n",
    );

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["update", "--all", "--check"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("devbox: updated cleanly"))
        .stderr(predicate::str::contains(
            "Failed to update 1 remote host(s)",
        ))
        .stderr(predicate::str::contains(
            "🔒 SSH auth required — run 'vignoble visit staging/web'",
        ));
}
