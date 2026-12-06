mod common;

use assert_cmd::Command;
use cli_core::{
    config::PathExpandContext,
    parcelle::{
        default_parcelles_toml_path, load_parcelles_from_toml_file, upsert_parcelle_in_toml_file,
        ParcelleConfig,
    },
    version::API_VERSION,
};
use common::{init_git_repo, run_git};
use predicates::prelude::*;
use serde_json::Value;
use std::{fs, path::Path};
use tempfile::tempdir;

#[test]
fn test_parcelle_plant_registers_main_repo_root_even_from_linked_worktree() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();

    let main_repo = tmp.path().join("work").join("web-ui");
    init_git_repo(&main_repo);
    let canonical_main_repo = main_repo.canonicalize().unwrap();

    let linked_wt = tmp.path().join("worktrees").join("syrah");
    fs::create_dir_all(linked_wt.parent().unwrap()).unwrap();
    run_git(
        &main_repo,
        &[
            "worktree",
            "add",
            "--detach",
            linked_wt.to_str().unwrap(),
            "HEAD",
        ],
    );

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // Plant from inside the linked worktree and verify the main repository root is stored.
    Command::new(vignoble_bin)
        .current_dir(&linked_wt)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "."])
        .assert()
        .success()
        .stdout(predicate::str::contains("Planted parcelle"))
        .stdout(predicate::str::contains("web-ui"));

    let expand_ctx = PathExpandContext::for_home(&home_dir);
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    let loaded = load_parcelles_from_toml_file(&parcelles_path, &expand_ctx).unwrap();
    assert_eq!(
        loaded.get("web-ui"),
        Some(&ParcelleConfig::local(
            canonical_main_repo.to_string_lossy().into_owned()
        ))
    );

    // Re-planting the main repository directly is idempotent and keeps the same entry.
    Command::new(vignoble_bin)
        .current_dir(&main_repo)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "."])
        .assert()
        .success();

    let loaded_after = load_parcelles_from_toml_file(&parcelles_path, &expand_ctx).unwrap();
    assert_eq!(loaded_after.len(), 1);
    assert_eq!(
        loaded_after.get("web-ui"),
        Some(&ParcelleConfig::local(
            canonical_main_repo.to_string_lossy().into_owned()
        ))
    );
}

#[test]
fn test_parcelle_plant_disambiguates_duplicate_basename_and_supports_custom_name_and_uproot() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();

    let first_repo = tmp.path().join("work").join("web-ui");
    let second_repo = tmp.path().join("personal").join("web-ui");
    let third_repo = tmp.path().join("sandbox").join("web-ui");
    init_git_repo(&first_repo);
    init_git_repo(&second_repo);
    init_git_repo(&third_repo);

    let canonical_first = first_repo.canonicalize().unwrap();
    let canonical_second = second_repo.canonicalize().unwrap();
    let canonical_third = third_repo.canonicalize().unwrap();

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // Plant the first repository as `web-ui`.
    Command::new(vignoble_bin)
        .current_dir(&first_repo)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "."])
        .assert()
        .success();

    // Plant a second repository with the same basename and verify `<parent>/<repo>` disambiguation.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", second_repo.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("personal/web-ui"));

    // Plant a third repository with an explicit `--name` override.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args([
            "plant",
            "--name",
            "custom/sandbox-ui",
            third_repo.to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("custom/sandbox-ui"));

    let expand_ctx = PathExpandContext::for_home(&home_dir);
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    let raw_toml = fs::read_to_string(&parcelles_path).unwrap();
    assert!(raw_toml.contains("[parcelle.\"personal/web-ui\"]"));
    assert!(raw_toml.contains("[parcelle.\"custom/sandbox-ui\"]"));

    let loaded = load_parcelles_from_toml_file(&parcelles_path, &expand_ctx).unwrap();
    assert_eq!(loaded.len(), 3);
    assert_eq!(
        loaded.get("web-ui"),
        Some(&ParcelleConfig::local(
            canonical_first.to_string_lossy().into_owned()
        ))
    );
    assert_eq!(
        loaded.get("personal/web-ui"),
        Some(&ParcelleConfig::local(
            canonical_second.to_string_lossy().into_owned()
        ))
    );
    assert_eq!(
        loaded.get("custom/sandbox-ui"),
        Some(&ParcelleConfig::local(
            canonical_third.to_string_lossy().into_owned()
        ))
    );

    // Uproot `custom/sandbox-ui` via its unique repository suffix `sandbox-ui` using the `rm` alias.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["rm", "sandbox-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Uprooted parcelle custom/sandbox-ui",
        ));

    // Uproot `personal/web-ui` by local filesystem path (`<path>`).
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["uproot", second_repo.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Uprooted parcelle personal/web-ui",
        ));

    let after_uproot = load_parcelles_from_toml_file(&parcelles_path, &expand_ctx).unwrap();
    assert_eq!(after_uproot.len(), 1);
    assert!(after_uproot.contains_key("web-ui"));

    // Uproot `web-ui` via `vignoble uproot .` (and default 0-arg `vignoble uproot`).
    Command::new(vignoble_bin)
        .current_dir(&first_repo)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["uproot", "."])
        .assert()
        .success()
        .stdout(predicate::str::contains("Uprooted parcelle web-ui"));

    let after_dot_uproot = load_parcelles_from_toml_file(&parcelles_path, &expand_ctx).unwrap();
    assert!(after_dot_uproot.is_empty());

    // Re-plant `web-ui` inside `~/work/web-ui` and uproot via `~/work/web-ui` and 0-arg `vignoble uproot`.
    let home_repo = home_dir.join("work").join("web-ui");
    init_git_repo(&home_repo);
    Command::new(vignoble_bin)
        .current_dir(&home_repo)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "."])
        .assert()
        .success();
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["uproot", "~/work/web-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Uprooted parcelle web-ui"));

    Command::new(vignoble_bin)
        .current_dir(&home_repo)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "."])
        .assert()
        .success();
    Command::new(vignoble_bin)
        .current_dir(&home_repo)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["uproot"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Uprooted parcelle web-ui"));
}

#[test]
fn test_parcelle_uproot_rejects_static_config_toml_parcelle_with_actionable_hint() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let config_dir = home_dir.join(".config").join("vignoble");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("config.toml"),
        "[parcelle.\"static-box/api\"]\nhost = \"user@static-box\"\npath = \"/srv/api\"\n",
    )
    .unwrap();

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["uproot", "api"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Parcelle 'static-box/api' is defined statically in config.toml rather than parcelles.toml",
        ))
        .stderr(predicate::str::contains("~/.config/vignoble/config.toml"));

    // When a dynamic parcelles.toml entry shadows a static config.toml entry, uproot removes the dynamic override and warns that the static definition remains.
    fs::write(
        config_dir.join("parcelles.toml"),
        "[parcelle.\"static-box/api\"]\nhost = \"user@static-box\"\npath = \"/srv/api-override\"\n",
    )
    .unwrap();

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["uproot", "api"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Uprooted parcelle static-box/api",
        ))
        .stderr(predicate::str::contains(
            "Note: Parcelle 'static-box/api' still has a static definition in ~/.config/vignoble/config.toml.",
        ));
}

#[cfg(unix)]
fn write_fake_ssh_script(bin_dir: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(bin_dir).unwrap();
    let ssh_path = bin_dir.join("ssh");
    fs::write(&ssh_path, body).unwrap();
    let mut perms = fs::metadata(&ssh_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&ssh_path, perms).unwrap();
}

#[test]
fn test_parcelle_plant_rejects_remote_nonexistent_and_non_git_targets() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let plain_dir = tmp.path().join("plain-dir");
    let remote_home = tmp.path().join("remote-home");
    let remote_plain = remote_home.join("plain-dir");
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&plain_dir).unwrap();
    fs::create_dir_all(&remote_plain).unwrap();

    #[cfg(unix)]
    let bin_dir = tmp.path().join("bin");
    #[cfg(unix)]
    let path_env = {
        write_fake_ssh_script(
            &bin_dir,
            &format!(
                "#!/bin/sh\n\
                 for last; do :; done\n\
                 export HOME=\"{}\"\n\
                 eval \"$last\"\n",
                remote_home.display()
            ),
        );
        format!(
            "{}:{}",
            bin_dir.display(),
            std::env::var("PATH").unwrap_or_default()
        )
    };

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    #[cfg(unix)]
    {
        // Reject a remote path that does not exist on the remote host.
        Command::new(vignoble_bin)
            .current_dir(tmp.path())
            .env("HOME", &home_dir)
            .env("PATH", &path_env)
            .env_remove("XDG_CONFIG_HOME")
            .args(["plant", "user@devbox:~/does-not-exist"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("does not exist"));

        // Reject an existing remote directory that is not a Git repository.
        Command::new(vignoble_bin)
            .current_dir(tmp.path())
            .env("HOME", &home_dir)
            .env("PATH", &path_env)
            .env_remove("XDG_CONFIG_HOME")
            .args(["plant", "user@devbox:~/plain-dir"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("not a Git repository"));
    }

    // Reject a local path that does not exist on disk.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "./does-not-exist"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("does not exist."));

    // Reject an existing local directory that is not a Git repository.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", plain_dir.to_str().unwrap()])
        .assert()
        .failure();
}

#[test]
fn test_parcelle_list_inside_unplanted_repo_shows_implicit_current_parcelle() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();

    let repo_dir = tmp.path().join("unplanted-app");
    init_git_repo(&repo_dir);

    let linked_wt = tmp.path().join("worktrees").join("syrah");
    fs::create_dir_all(linked_wt.parent().unwrap()).unwrap();
    run_git(
        &repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            "feat/implicit",
            linked_wt.to_str().unwrap(),
            "HEAD",
        ],
    );
    run_git(
        &repo_dir,
        &[
            "worktree",
            "lock",
            "--reason",
            "fixing bug",
            linked_wt.to_str().unwrap(),
        ],
    );
    run_git(&repo_dir, &["config", "cep.state.syrah.marker", "🤖"]);

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // Default 0-arg `vignoble` command inside the linked worktree of an unplanted repository.
    Command::new(vignoble_bin)
        .current_dir(&linked_wt)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .assert()
        .success()
        .stdout(predicate::str::contains("unplanted-app"))
        .stdout(predicate::str::contains("(current, unplanted)"))
        .stdout(predicate::str::contains("unplanted-app:unplanted-app"))
        .stdout(predicate::str::contains("unplanted-app:syrah"))
        .stdout(predicate::str::contains("feat/implicit"))
        .stdout(predicate::str::contains("🔒 claimed (fixing bug)"))
        .stdout(predicate::str::contains("🤖"));

    // Verify `--json` output marks `planted: false`, `is_current: true`, and marks only `syrah` as current worktree.
    let out = Command::new(vignoble_bin)
        .current_dir(&linked_wt)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["list", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let parsed: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(parsed["api_version"], Value::from(API_VERSION));
    assert!(parsed["version"]
        .as_str()
        .is_some_and(|v| !v.trim().is_empty()));

    let parcelles = parsed["parcelles"].as_array().unwrap();
    assert_eq!(parcelles.len(), 1);
    assert_eq!(parcelles[0]["name"], "unplanted-app");
    assert_eq!(parcelles[0]["planted"], false);
    assert_eq!(parcelles[0]["is_current"], true);

    let wts = parcelles[0]["worktrees"].as_array().unwrap();
    assert_eq!(wts.len(), 2);
    let main_wt = wts
        .iter()
        .find(|w| w["short_name"] == "unplanted-app")
        .unwrap();
    assert_eq!(main_wt["target"], "unplanted-app:unplanted-app");
    assert_eq!(main_wt["is_current"], false);

    let syrah_wt = wts.iter().find(|w| w["short_name"] == "syrah").unwrap();
    assert_eq!(syrah_wt["target"], "unplanted-app:syrah");
    assert_eq!(syrah_wt["is_current"], true);
    assert_eq!(syrah_wt["locked"], "fixing bug");
    assert_eq!(syrah_wt["marker"], "🤖");
}

#[cfg(unix)]
#[test]
fn test_parcelle_list_displays_local_and_remote_parcelles_drift_and_ssh_auth_fallback() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();

    let local_repo = tmp.path().join("work").join("web-ui");
    init_git_repo(&local_repo);
    let canonical_local = local_repo.canonicalize().unwrap();

    let syrah_wt = tmp.path().join("worktrees").join("syrah");
    fs::create_dir_all(syrah_wt.parent().unwrap()).unwrap();
    run_git(
        &local_repo,
        &[
            "worktree",
            "add",
            "-b",
            "feat/login",
            syrah_wt.to_str().unwrap(),
            "HEAD",
        ],
    );
    run_git(
        &local_repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "working on login",
            syrah_wt.to_str().unwrap(),
        ],
    );
    run_git(&local_repo, &["config", "cep.state.syrah.marker", "💬"]);

    let expand_ctx = PathExpandContext::for_home(&home_dir);
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "web-ui",
        &ParcelleConfig::local(canonical_local.to_string_lossy().into_owned()),
    )
    .unwrap();
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "devbox/api",
        &ParcelleConfig::remote("user@devbox", "/srv/api"),
    )
    .unwrap();
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "authbox/secret",
        &ParcelleConfig::remote("user@authbox", "/srv/secret"),
    )
    .unwrap();
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "legacybox/old",
        &ParcelleConfig::remote("user@legacybox", "/srv/old"),
    )
    .unwrap();
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "futurebox/next",
        &ParcelleConfig::remote("user@futurebox", "/srv/next"),
    )
    .unwrap();

    let fake_bin = tmp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let fake_ssh = fake_bin.join("ssh");
    fs::write(
        &fake_ssh,
        r#"#!/bin/sh
case "$*" in
  *user@authbox*)
    echo "user@authbox: Permission denied (publickey)." >&2
    exit 255
    ;;
  *user@legacybox*)
    echo "error: unrecognized subcommand 'api'" >&2
    exit 2
    ;;
  *user@futurebox*)
    cat <<'EOF'
{
  "repo_name": "next",
  "main_repo_root": "/srv/next",
  "version": "9.9.9",
  "api_version": 99,
  "worktrees": []
}
EOF
    exit 0
    ;;
  *user@devbox*)
    cat <<'EOF'
{
  "repo_name": "api",
  "main_repo_root": "/srv/api",
  "version": "0.3.0",
  "api_version": 1,
  "worktrees": [
    {
      "short_name": "api",
      "path": "/srv/api",
      "head_sha": "1111111",
      "branch": "main",
      "sync_status": "up_to_date",
      "is_detached": false,
      "is_main": true,
      "is_current": true,
      "locked": null,
      "marker": null,
      "dirty": false,
      "attached": false
    },
    {
      "short_name": "merlot",
      "path": "/srv/worktrees/api/merlot",
      "head_sha": "2222222",
      "branch": "saisonnier/20261130-0001",
      "sync_status": "need_push",
      "is_detached": false,
      "is_main": false,
      "is_current": false,
      "locked": "saisonnier:20261130-0001",
      "marker": "❓",
      "dirty": true,
      "attached": true
    }
  ],
  "active": [
    {
      "run_id": "20261130-0001",
      "task_id": "task-1",
      "title": "Add rate limiting",
      "cep": "merlot",
      "branch": "saisonnier/20261130-0001",
      "profile": "pi",
      "model": "sonnet",
      "tmux_session": "vignoble-api-merlot",
      "marker": "❓",
      "elapsed_secs": 42,
      "duration_label": "42s",
      "attached": true
    }
  ],
  "queued": [
    {
      "task_id": "task-2",
      "title": "Follow-up task",
      "prompt": "Write docs",
      "branch": "feat/docs",
      "hold": false,
      "effective_profile": "pi",
      "effective_model": "sonnet"
    }
  ]
}
EOF
    exit 0
    ;;
  *)
    echo "Unexpected ssh invocation: $*" >&2
    exit 1
    ;;
esac
"#,
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_ssh).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_ssh, perms).unwrap();

    let path_env = format!(
        "{}:{}",
        fake_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    Command::new(vignoble_bin)
        .current_dir(&local_repo)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .env("PATH", &path_env)
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("web-ui:web-ui"))
        .stdout(predicate::str::contains("web-ui:syrah"))
        .stdout(predicate::str::contains("feat/login"))
        .stdout(predicate::str::contains("🔒 claimed (working on login)"))
        .stdout(predicate::str::contains("💬"))
        .stdout(predicate::str::contains("devbox/api:api"))
        .stdout(predicate::str::contains("devbox/api:merlot"))
        .stdout(predicate::str::contains("[1 active, 1 queued]"))
        .stdout(predicate::str::contains(
            "🔒 claimed (saisonnier:20261130-0001)",
        ))
        .stdout(predicate::str::contains("❓"))
        .stdout(predicate::str::contains("[pi:sonnet]"))
        .stdout(predicate::str::contains("👀 attached"))
        .stdout(predicate::str::contains("v0.3.0 → v"))
        .stdout(predicate::str::contains("available"))
        .stdout(predicate::str::contains(
            "🔒 SSH auth required — run 'vignoble visit authbox/secret'",
        ))
        .stdout(predicate::str::contains(
            "Remote vignoble is outdated — run 'vignoble update --parcelle legacybox/old'",
        ))
        .stdout(predicate::str::contains(
            "Remote vignoble api_version 99 is newer than local (1) — run 'vignoble update'",
        ));

    // Verify full `--json` preserves `auth_required: true` and `version`/`api_version` on IncompatibleApi.
    let all_json_out = Command::new(vignoble_bin)
        .current_dir(&local_repo)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .env("PATH", &path_env)
        .args(["ls", "--json"])
        .output()
        .unwrap();
    assert!(all_json_out.status.success());
    let all_envelope: Value = serde_json::from_slice(&all_json_out.stdout).unwrap();
    let all_parcelles = all_envelope["parcelles"].as_array().unwrap();
    let auth_p = all_parcelles
        .iter()
        .find(|p| p["name"] == "authbox/secret")
        .unwrap();
    assert_eq!(auth_p["auth_required"], true);
    let future_p = all_parcelles
        .iter()
        .find(|p| p["name"] == "futurebox/next")
        .unwrap();
    assert_eq!(future_p["version"], "9.9.9");
    assert_eq!(future_p["api_version"], 99);

    // Filter by short name `api` with `--json` and verify envelope fields.
    let json_out = Command::new(vignoble_bin)
        .current_dir(&local_repo)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .env("PATH", &path_env)
        .args(["ls", "api", "--json"])
        .output()
        .unwrap();
    assert!(json_out.status.success());
    let envelope: Value = serde_json::from_slice(&json_out.stdout).unwrap();
    assert_eq!(envelope["api_version"], Value::from(API_VERSION));
    let local_version = envelope["version"].as_str().unwrap();
    assert!(!local_version.is_empty());

    let parcelles = envelope["parcelles"].as_array().unwrap();
    assert_eq!(parcelles.len(), 1);
    let api_parcelle = &parcelles[0];
    assert_eq!(api_parcelle["name"], "devbox/api");
    assert_eq!(api_parcelle["host"], "user@devbox");
    assert_eq!(api_parcelle["path"], "/srv/api");
    assert_eq!(api_parcelle["planted"], true);
    assert_eq!(api_parcelle["is_current"], false);
    assert_eq!(api_parcelle["version"], "0.3.0");
    assert_eq!(api_parcelle["api_version"], Value::from(API_VERSION));
    assert_eq!(
        api_parcelle["version_drift"],
        format!(
            "v0.3.0 → v{} available",
            local_version.trim_start_matches('v')
        )
    );
    assert_eq!(api_parcelle["auth_required"], false);
    assert_eq!(api_parcelle["active_count"], 1);
    assert_eq!(api_parcelle["queued_count"], 1);

    let remote_wts = api_parcelle["worktrees"].as_array().unwrap();
    assert_eq!(remote_wts.len(), 2);
    assert_eq!(remote_wts[0]["target"], "devbox/api:api");
    assert_eq!(remote_wts[0]["is_current"], false);
    assert_eq!(remote_wts[1]["target"], "devbox/api:merlot");
    assert_eq!(remote_wts[1]["marker"], "❓");
    assert_eq!(remote_wts[1]["attached"], true);
}

#[cfg(unix)]
#[test]
fn test_parcelle_plant_remote_resolves_tilde_and_linked_worktree_to_main_repo_root() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let remote_home = tmp.path().join("remote-home");
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&remote_home).unwrap();
    let canonical_remote_home = remote_home.canonicalize().unwrap();

    let remote_repo = canonical_remote_home.join("projects").join("web-ui");
    init_git_repo(&remote_repo);

    let remote_wt = canonical_remote_home.join("worktrees").join("syrah");
    fs::create_dir_all(remote_wt.parent().unwrap()).unwrap();
    run_git(
        &remote_repo,
        &[
            "worktree",
            "add",
            "--detach",
            remote_wt.to_str().unwrap(),
            "HEAD",
        ],
    );

    let bin_dir = tmp.path().join("bin");
    write_fake_ssh_script(
        &bin_dir,
        &format!(
            "#!/bin/sh\n\
             for last; do :; done\n\
             export HOME=\"{remote_home}\"\n\
             out=$(eval \"$last\") || exit $?\n\
             printf '%s\\n' \"$out\" | sed \"s|{remote_home}|/home/user|g\"\n",
            remote_home = canonical_remote_home.display()
        ),
    );
    // Provide fake `vignoble` and `tmux` in `bin_dir` so remote tool checks succeed.
    for tool in ["vignoble", "tmux"] {
        let tool_path = bin_dir.join(tool);
        fs::write(&tool_path, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&tool_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&tool_path, perms).unwrap();
    }

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // 1. Plant `user@devbox.example.com:~/projects/web-ui` and verify `~` expands to `/home/user/projects/web-ui`.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "user@devbox.example.com:~/projects/web-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Planted parcelle devbox/web-ui at user@devbox.example.com:/home/user/projects/web-ui",
        ));

    let expand_ctx = PathExpandContext::for_home(&home_dir);
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    let raw_toml = fs::read_to_string(&parcelles_path).unwrap();
    assert!(raw_toml.contains("[parcelle.\"devbox/web-ui\"]"));
    let loaded = load_parcelles_from_toml_file(&parcelles_path, &expand_ctx).unwrap();
    assert_eq!(
        loaded.get("devbox/web-ui"),
        Some(&ParcelleConfig::remote(
            "user@devbox.example.com",
            "/home/user/projects/web-ui"
        ))
    );

    // 2. Re-planting via the remote linked worktree `~/worktrees/syrah` resolves to the same main repo root and is idempotent.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "user@devbox.example.com:~/worktrees/syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Planted parcelle devbox/web-ui at user@devbox.example.com:/home/user/projects/web-ui",
        ));

    // 3. Planting a different remote host that derives the same `devbox/web-ui` name fails with a collision hint.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "other@devbox.internal:~/projects/web-ui"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Parcelle name 'devbox/web-ui' is already in use. Pass '--name <name>'",
        ));

    // 4. Plant `workspace-w-ouessant:dd/repo` and immediately uproot via `workspace-w-ouessant:dd/repo`
    // without requiring an SSH connection during uproot, and verify `<host:path>` resolves across
    // `vignoble list`, `vignoble update -P`, `saisonnier -P`, and `cep -P`.
    let remote_dd_repo = canonical_remote_home.join("dd").join("repo");
    init_git_repo(&remote_dd_repo);
    write_fake_ssh_script(
        &bin_dir,
        &format!(
            "#!/bin/sh\n\
             for last; do :; done\n\
             export HOME=\"{remote_home}\"\n\
             cd \"$HOME\"\n\
             out=$(eval \"$last\") || exit $?\n\
             printf '%s\\n' \"$out\" | sed \"s|{remote_home}|/home/user|g\"\n",
            remote_home = canonical_remote_home.display()
        ),
    );

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "workspace-w-ouessant:dd/repo"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Planted parcelle workspace-w-ouessant/repo at workspace-w-ouessant:/home/user/dd/repo",
        ));

    // Verify `vignoble list workspace-w-ouessant:dd/repo`, `vignoble update -P workspace-w-ouessant:dd/repo --check`,
    // `saisonnier -P workspace-w-ouessant:dd/repo`, and `cep -P workspace-w-ouessant:dd/repo` resolve the parcelle.
    write_fake_ssh_script(
        &bin_dir,
        r#"#!/bin/sh
for last; do :; done
case "$last" in
  *vignoble\ api*)
    printf '{"repo_name":"repo","main_repo_root":"/home/user/dd/repo","version":"0.4.0","api_version":1,"worktrees":[]}\n'
    exit 0
    ;;
  *vignoble\ update*)
    printf 'Remote update check ok\n'
    exit 0
    ;;
  *saisonnier*)
    printf 'Remote saisonnier list ok\n'
    exit 0
    ;;
  *cep*)
    printf 'Remote cep list ok\n'
    exit 0
    ;;
  *)
    echo "Unexpected ssh command: $last" >&2
    exit 1
    ;;
esac
"#,
    );

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["list", "workspace-w-ouessant:dd/repo", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("workspace-w-ouessant/repo"));

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["update", "-P", "workspace-w-ouessant:dd/repo", "--check"])
        .assert()
        .success()
        .stdout(predicate::str::contains("workspace-w-ouessant/repo"))
        .stdout(predicate::str::contains("Remote update check ok"));

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["saisonnier", "-P", "workspace-w-ouessant:dd/repo"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Remote saisonnier list ok"));

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["cep", "-P", "workspace-w-ouessant:dd/repo"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Remote cep list ok"));

    // Replace `ssh` with a script that fails if invoked to prove `vignoble uproot workspace-w-ouessant:dd/repo`
    // resolves locally without an SSH round-trip.
    write_fake_ssh_script(
        &bin_dir,
        "#!/bin/sh\necho 'unexpected ssh call during uproot' >&2\nexit 99\n",
    );

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["uproot", "workspace-w-ouessant:dd/repo"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Uprooted parcelle workspace-w-ouessant/repo",
        ));

    let after_remote_uproot = load_parcelles_from_toml_file(&parcelles_path, &expand_ctx).unwrap();
    assert!(!after_remote_uproot.contains_key("workspace-w-ouessant/repo"));
}

#[cfg(unix)]
#[test]
fn test_parcelle_plant_remote_prompts_and_runs_bootstrap_when_vignoble_missing() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();

    let bin_dir = tmp.path().join("bin");
    let bootstrap_log = tmp.path().join("bootstrap.log");
    write_fake_ssh_script(
        &bin_dir,
        &format!(
            "#!/bin/sh\n\
             for last; do :; done\n\
             case \"$last\" in\n\
               *install.sh*vignoble\\ plugin\\ install*)\n\
                 printf '%s\\n' \"$last\" >> \"{log}\"\n\
                 exit 0\n\
                 ;;\n\
               *)\n\
                 printf 'REPO_ROOT=/home/user/projects/web-ui\\nHAS_VIGNOBLE=0\\nHAS_TMUX=0\\n'\n\
                 exit 0\n\
                 ;;\n\
             esac\n",
            log = bootstrap_log.display()
        ),
    );

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // Confirm interactive bootstrap prompt via stdin "y\n" and verify tmux warning + bootstrap execution.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .write_stdin("y\n")
        .args(["plant", "user@devbox:~/projects/web-ui"])
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "Warning: 'tmux' was not found on 'user@devbox'",
        ))
        .stdout(predicate::str::contains(
            "'vignoble' is not installed on 'user@devbox'. Install vignoble via install.sh and run 'vignoble plugin install all' on 'user@devbox' now?",
        ))
        .stdout(predicate::str::contains(
            "Installed vignoble and agent plugins on user@devbox",
        ))
        .stdout(predicate::str::contains(
            "Planted parcelle devbox/web-ui at user@devbox:/home/user/projects/web-ui",
        ));

    let logged = fs::read_to_string(&bootstrap_log).unwrap();
    assert!(logged.contains("install.sh"));
    assert!(logged.contains("vignoble plugin install all"));

    // Declining the bootstrap prompt ("n\n") skips remote bootstrap and still plants the parcelle.
    fs::remove_file(&bootstrap_log).unwrap();
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .write_stdin("n\n")
        .args(["plant", "user@devbox:~/projects/web-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Planted parcelle devbox/web-ui at user@devbox:/home/user/projects/web-ui",
        ));
    assert!(!bootstrap_log.exists());

    // Also verify `--yes` runs bootstrap non-interactively without prompting.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "--yes", "user@devbox:~/projects/web-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Installed vignoble and agent plugins on user@devbox",
        ));
    assert!(bootstrap_log.is_file());
}

#[cfg(unix)]
#[test]
fn test_parcelle_plant_sync_config_copies_and_diffs_remote_repo_config() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let remote_home = tmp.path().join("remote-home");
    let local_repo = tmp.path().join("local-web-ui");
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&remote_home).unwrap();
    init_git_repo(&local_repo);
    let canonical_remote_home = remote_home.canonicalize().unwrap();

    let remote_repo = canonical_remote_home.join("projects").join("web-ui");
    init_git_repo(&remote_repo);

    let bin_dir = tmp.path().join("bin");
    write_fake_ssh_script(
        &bin_dir,
        &format!(
            "#!/bin/sh\n\
             for last; do :; done\n\
             export HOME=\"{remote_home}\"\n\
             cd \"$HOME\"\n\
             eval \"$last\"\n",
            remote_home = canonical_remote_home.display()
        ),
    );
    for tool in ["vignoble", "tmux"] {
        let tool_path = bin_dir.join(tool);
        fs::write(&tool_path, "#!/bin/sh\nexit 0\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&tool_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&tool_path, perms).unwrap();
    }

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // 1. Reject `--sync-config` when planting a local repository.
    Command::new(vignoble_bin)
        .current_dir(&local_repo)
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "--sync-config", "."])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "--sync-config is only supported when planting a remote SSH parcelle.",
        ));

    // 2. Reject `--sync-config` when local `~/.config/vignoble/repos/web-ui.toml` does not exist.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args([
            "plant",
            "--sync-config",
            "user@devbox:projects/web-ui",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Local repository configuration file '~/.config/vignoble/repos/web-ui.toml' does not exist.",
        ));

    // 3. Create local `~/.config/vignoble/repos/web-ui.toml` and sync it to the remote host.
    let local_repo_cfg = home_dir.join(".config/vignoble/repos/web-ui.toml");
    fs::create_dir_all(local_repo_cfg.parent().unwrap()).unwrap();
    let initial_toml = "[saisonnier]\ndefault_model = \"sonnet\"\n";
    fs::write(&local_repo_cfg, initial_toml).unwrap();

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "--sync-config", "user@devbox:projects/web-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Synced ~/.config/vignoble/repos/web-ui.toml to user@devbox",
        ))
        .stdout(predicate::str::contains("Planted parcelle devbox/web-ui"));

    let remote_repo_cfg = canonical_remote_home.join(".config/vignoble/repos/web-ui.toml");
    assert_eq!(fs::read_to_string(&remote_repo_cfg).unwrap(), initial_toml);

    // 4. Re-running with identical contents reports up to date without prompting.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "--sync-config", "user@devbox:projects/web-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Remote ~/.config/vignoble/repos/web-ui.toml on user@devbox is already up to date",
        ));

    // 5. Modify local config: declining ("n\n") shows the diff and preserves the remote file.
    let updated_toml = "[saisonnier]\ndefault_model = \"opus\"\n";
    fs::write(&local_repo_cfg, updated_toml).unwrap();

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .write_stdin("n\n")
        .args(["plant", "--sync-config", "user@devbox:projects/web-ui"])
        .assert()
        .failure()
        .stdout(predicate::str::contains(
            "--- user@devbox:~/.config/vignoble/repos/web-ui.toml",
        ))
        .stdout(predicate::str::contains(
            "+++ local:~/.config/vignoble/repos/web-ui.toml",
        ))
        .stdout(predicate::str::contains("-default_model = \"sonnet\""))
        .stdout(predicate::str::contains("+default_model = \"opus\""))
        .stderr(predicate::str::contains(
            "Aborted overwriting ~/.config/vignoble/repos/web-ui.toml on 'user@devbox'.",
        ));
    assert_eq!(fs::read_to_string(&remote_repo_cfg).unwrap(), initial_toml);

    // 6. Confirming ("y\n") overwrites the remote file with the updated config.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .write_stdin("y\n")
        .args(["plant", "--sync-config", "user@devbox:projects/web-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains("-default_model = \"sonnet\""))
        .stdout(predicate::str::contains("+default_model = \"opus\""))
        .stdout(predicate::str::contains(
            "Synced ~/.config/vignoble/repos/web-ui.toml to user@devbox",
        ));
    assert_eq!(fs::read_to_string(&remote_repo_cfg).unwrap(), updated_toml);
}

#[test]
fn test_parcelle_claim_visit_detach_and_release_on_local_parcelle() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let local_repo = tmp.path().join("work").join("web-ui");
    fs::create_dir_all(&home_dir).unwrap();
    init_git_repo(&local_repo);
    let canonical_local = local_repo.canonicalize().unwrap();

    let expand_ctx = PathExpandContext::for_home(&home_dir);
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "web-ui",
        &ParcelleConfig::local(canonical_local.to_string_lossy().into_owned()),
    )
    .unwrap();

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");
    let parcelle_cmd = || {
        let mut cmd = Command::new(vignoble_bin);
        cmd.current_dir(tmp.path())
            .env("HOME", &home_dir)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("VIGNOBLE_SAISONNIER")
            .env_remove("VIGNOBLE_SAISONNIER_INTERNAL");
        cmd
    };

    // 0. `VIGNOBLE_SAISONNIER=1` blocks `vignoble visit --claim` before parcelle execution.
    parcelle_cmd()
        .env("VIGNOBLE_SAISONNIER", "1")
        .args(["visit", "--claim", "web-ui:syrah"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Cannot run 'cep claim' inside a managed saisonnier session (VIGNOBLE_SAISONNIER=1)",
        ));

    // 1. `cep claim --create --shell-eval` on local parcelle `web-ui:syrah` creates and claims `syrah`.
    let claim_out = parcelle_cmd()
        .args([
            "cep",
            "claim",
            "--create",
            "--shell-eval",
            "-b",
            "feat/local-claim",
            "-m",
            "working locally",
            "web-ui:syrah",
        ])
        .output()
        .unwrap();
    assert!(
        claim_out.status.success(),
        "claim failed: {}",
        String::from_utf8_lossy(&claim_out.stderr)
    );

    let expected_syrah_path = canonical_local
        .parent()
        .unwrap()
        .join("web-ui-worktrees")
        .join("syrah")
        .canonicalize()
        .unwrap();
    let claim_stdout = String::from_utf8_lossy(&claim_out.stdout);
    let claim_stderr = String::from_utf8_lossy(&claim_out.stderr);
    assert_eq!(
        claim_stdout.trim(),
        format!("cd '{}'", expected_syrah_path.display())
    );
    assert!(claim_stderr.contains("Claimed worktree web-ui:syrah"));

    // Verify `syrah` is on `feat/local-claim` and locked in `vignoble list --json`.
    let list_json = parcelle_cmd()
        .args(["list", "web-ui", "--json"])
        .output()
        .unwrap();
    let parsed: Value = serde_json::from_slice(&list_json.stdout).unwrap();
    let wts = parsed["parcelles"][0]["worktrees"].as_array().unwrap();
    let syrah_wt = wts.iter().find(|w| w["short_name"] == "syrah").unwrap();
    assert_eq!(syrah_wt["branch"], "feat/local-claim");
    assert_eq!(syrah_wt["locked"], "working locally");

    // 2. `vignoble visit --shell-eval` resolves both `web-ui:syrah` and main `web-ui`.
    parcelle_cmd()
        .args(["visit", "--shell-eval", "web-ui:syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "cd '{}'",
            expected_syrah_path.display()
        )));

    parcelle_cmd()
        .args(["visit", "--shell-eval", "web-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "cd '{}'",
            canonical_local.display()
        )));

    // 3. `cep detach web-ui:syrah` detaches HEAD while preserving the claim lock.
    parcelle_cmd()
        .args(["cep", "detach", "web-ui:syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Detached HEAD in worktree syrah"));

    let after_detach = parcelle_cmd()
        .args(["list", "web-ui", "--json"])
        .output()
        .unwrap();
    let parsed_detach: Value = serde_json::from_slice(&after_detach.stdout).unwrap();
    let syrah_detached = parsed_detach["parcelles"][0]["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["short_name"] == "syrah")
        .unwrap();
    assert_eq!(syrah_detached["is_detached"], true);
    assert_eq!(syrah_detached["locked"], "working locally");

    // 4. `cep release --no-tick web-ui:syrah` unlocks the worktree and returns it to the pool.
    parcelle_cmd()
        .args(["cep", "release", "--no-tick", "web-ui:syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Released worktree syrah"));

    let after_release = parcelle_cmd()
        .args(["list", "web-ui", "--json"])
        .output()
        .unwrap();
    let parsed_release: Value = serde_json::from_slice(&after_release.stdout).unwrap();
    let syrah_released = parsed_release["parcelles"][0]["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["short_name"] == "syrah")
        .unwrap();
    assert_eq!(syrah_released["is_detached"], true);
    assert!(syrah_released["locked"].is_null());

    // 5. Pool-based `cep claim --print-path -P web-ui` claims the released `syrah` worktree.
    parcelle_cmd()
        .args([
            "cep",
            "claim",
            "--print-path",
            "-m",
            "pool-claim",
            "-P",
            "web-ui",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            expected_syrah_path.to_str().unwrap(),
        ));

    parcelle_cmd()
        .args(["cep", "release", "--no-tick", "web-ui:syrah"])
        .assert()
        .success();

    // 6. `vignoble visit --claim --shell-eval web-ui:syrah` claims `syrah` and emits `cd '<path>'`,
    // and `vignoble visit --create --print-path web-ui:merlot` creates `merlot` without claiming it.
    parcelle_cmd()
        .args([
            "visit",
            "--claim",
            "--shell-eval",
            "-m",
            "visit-claim",
            "web-ui:syrah",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "cd '{}'",
            expected_syrah_path.display()
        )));

    let expected_merlot_path = canonical_local
        .parent()
        .unwrap()
        .join("web-ui-worktrees")
        .join("merlot");
    parcelle_cmd()
        .args(["visit", "--create", "--print-path", "web-ui:merlot"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            expected_merlot_path
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap(),
        ));
}

#[cfg(unix)]
#[test]
fn test_parcelle_claim_visit_detach_and_release_on_remote_parcelle() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let remote_home = tmp.path().join("remote-home");
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&remote_home).unwrap();
    let canonical_remote_home = remote_home.canonicalize().unwrap();

    let remote_repo = canonical_remote_home.join("srv").join("api");
    init_git_repo(&remote_repo);
    let canonical_remote_repo = remote_repo.canonicalize().unwrap();

    let expand_ctx = PathExpandContext::for_home(&home_dir);
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "devbox/api",
        &ParcelleConfig::remote(
            "user@devbox",
            canonical_remote_repo.to_string_lossy().into_owned(),
        ),
    )
    .unwrap();

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let remote_local_dir = canonical_remote_home.join(".local");
    fs::create_dir_all(&remote_local_dir).unwrap();
    std::os::unix::fs::symlink(&bin_dir, remote_local_dir.join("bin")).unwrap();

    // Link `vignoble`, `cep`, and `saisonnier` in `bin_dir` so remote SSH commands execute the real binaries.
    for tool in ["vignoble", "cep", "saisonnier"] {
        let link = bin_dir.join(tool);
        std::os::unix::fs::symlink(vignoble_bin, &link).unwrap();
    }

    let tmux_log = tmp.path().join("tmux.log");
    let fake_tmux = bin_dir.join("tmux");
    fs::write(
        &fake_tmux,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"{}\"\nexit 0\n",
            tmux_log.display()
        ),
    )
    .unwrap();
    let mut tmux_perms = fs::metadata(&fake_tmux).unwrap().permissions();
    tmux_perms.set_mode(0o755);
    fs::set_permissions(&fake_tmux, tmux_perms).unwrap();

    let ssh_log = tmp.path().join("ssh.log");
    write_fake_ssh_script(
        &bin_dir,
        &format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> \"{ssh_log}\"\n\
             for last; do :; done\n\
             export HOME=\"{remote_home}\"\n\
             export PATH=\"{bin_dir}:$PATH\"\n\
             unset VIGNOBLE_SAISONNIER VIGNOBLE_SAISONNIER_INTERNAL CLICOLOR_FORCE\n\
             eval \"$last\"\n",
            ssh_log = ssh_log.display(),
            remote_home = canonical_remote_home.display(),
            bin_dir = bin_dir.display(),
        ),
    );

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let parcelle_cmd = || {
        let mut cmd = Command::new(vignoble_bin);
        cmd.current_dir(tmp.path())
            .env("HOME", &home_dir)
            .env("PATH", &path_env)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("VIGNOBLE_SAISONNIER")
            .env_remove("VIGNOBLE_SAISONNIER_INTERNAL")
            .env_remove("CLICOLOR_FORCE")
            .env_remove("NO_COLOR")
            .env_remove("CLICOLOR");
        cmd
    };

    // 1. `cep claim --create --shell-eval` on remote `devbox/api:syrah` emits a single-shot `ssh -t` + `tmux` command.
    let claim_eval_out = parcelle_cmd()
        .args([
            "cep",
            "claim",
            "--create",
            "--shell-eval",
            "-b",
            "feat/remote-auth",
            "-m",
            "remote claim test",
            "devbox/api:syrah",
        ])
        .output()
        .unwrap();
    assert!(
        claim_eval_out.status.success(),
        "remote claim --shell-eval failed: {}",
        String::from_utf8_lossy(&claim_eval_out.stderr)
    );
    let claim_stdout = String::from_utf8_lossy(&claim_eval_out.stdout);
    assert!(claim_stdout.trim().starts_with("ssh -t"));
    assert!(!claim_stdout.contains("BatchMode=yes"));
    assert!(claim_stdout.contains("'user@devbox'"));
    assert!(claim_stdout.contains("tmux -L"));
    assert!(claim_stdout.contains("new-session -A -s"));

    // Execute interactive `cep claim --create` directly to create and claim `syrah` on the remote host.
    parcelle_cmd()
        .args([
            "cep",
            "claim",
            "--create",
            "-b",
            "feat/remote-auth",
            "-m",
            "remote claim test",
            "devbox/api:syrah",
        ])
        .assert()
        .success();

    let expected_remote_wt = canonical_remote_repo
        .parent()
        .unwrap()
        .join("api-worktrees")
        .join("syrah")
        .canonicalize()
        .unwrap();

    // Verify the remote worktree is checked out to `feat/remote-auth` and locked.
    let remote_branch = run_git(&expected_remote_wt, &["rev-parse", "--abbrev-ref", "HEAD"]);
    assert_eq!(remote_branch, "feat/remote-auth");
    let porcelain = run_git(&canonical_remote_repo, &["worktree", "list", "--porcelain"]);
    assert!(porcelain.contains("locked remote claim test"));

    // 2. `vignoble visit --shell-eval api:syrah` emits a single-shot `ssh -t` command without running `BatchMode=yes` pre-flight.
    let visit_eval_out = parcelle_cmd()
        .args(["visit", "--shell-eval", "api:syrah"])
        .output()
        .unwrap();
    assert!(visit_eval_out.status.success());
    let visit_eval_stdout = String::from_utf8_lossy(&visit_eval_out.stdout);
    assert!(visit_eval_stdout.trim().starts_with("ssh -t"));
    assert!(!visit_eval_stdout.contains("BatchMode=yes"));
    assert!(visit_eval_stdout.contains("'user@devbox'"));

    // Direct `vignoble visit devbox/api:syrah` (without `--shell-eval`) spawns interactive `ssh -t` and runs `tmux`.
    fs::write(&tmux_log, "").unwrap();
    parcelle_cmd()
        .args(["visit", "devbox/api:syrah"])
        .assert()
        .success();
    let tmux_logged = fs::read_to_string(&tmux_log).unwrap();
    assert!(tmux_logged.contains("new-session -A -s api/syrah"));
    assert!(tmux_logged.contains(expected_remote_wt.to_str().unwrap()));
    for &(opt, val) in cli_core::TMUX_SERVER_GLOBAL_OPTIONS {
        assert!(
            tmux_logged.contains(&format!("; set-option -g {opt} {val}")),
            "expected '; set-option -g {opt} {val}' in:\n{tmux_logged}"
        );
    }
    assert!(tmux_logged.contains(&format!(
        "; set-option -as terminal-features {}",
        cli_core::TERMINAL_FEATURES_APPEND
    )));

    // 3. `cep detach devbox/api:syrah` detaches HEAD on the remote host while preserving the claim lock.
    parcelle_cmd()
        .args(["cep", "detach", "devbox/api:syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Detached HEAD in worktree syrah"));

    let remote_head_after_detach =
        run_git(&expected_remote_wt, &["rev-parse", "--abbrev-ref", "HEAD"]);
    assert_eq!(remote_head_after_detach, "HEAD");
    let porcelain_after_detach =
        run_git(&canonical_remote_repo, &["worktree", "list", "--porcelain"]);
    assert!(porcelain_after_detach.contains("locked remote claim test"));

    // 4. `cep release --no-tick devbox/api:syrah` unlocks the remote worktree over SSH.
    parcelle_cmd()
        .args(["cep", "release", "--no-tick", "devbox/api:syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Released worktree syrah"));

    let porcelain_after_release =
        run_git(&canonical_remote_repo, &["worktree", "list", "--porcelain"]);
    assert!(!porcelain_after_release.contains("locked"));

    // 5. `vignoble visit --claim --print-path devbox/api:syrah` and `vignoble visit --create --print-path devbox/api:merlot` over SSH.
    parcelle_cmd()
        .args([
            "visit",
            "--claim",
            "--print-path",
            "-m",
            "remote-visit-claim",
            "devbox/api:syrah",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            expected_remote_wt.to_str().unwrap(),
        ));

    let expected_remote_merlot = canonical_remote_repo
        .parent()
        .unwrap()
        .join("api-worktrees")
        .join("merlot");
    parcelle_cmd()
        .args(["visit", "--create", "--print-path", "devbox/api:merlot"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            expected_remote_merlot
                .canonicalize()
                .unwrap()
                .to_str()
                .unwrap(),
        ));

    // Verify remote parcelle color forwarding and non-interactive/JSON isolation.
    parcelle_cmd()
        .args([
            "saisonnier",
            "-P",
            "devbox/api",
            "enqueue",
            "--hold",
            "--profile",
            "pi",
            "Remote color check",
        ])
        .assert()
        .success();

    fs::write(&ssh_log, "").unwrap();
    let plain_cep_out = parcelle_cmd()
        .args(["cep", "-P", "devbox/api", "list"])
        .output()
        .unwrap();
    assert!(plain_cep_out.status.success());
    let plain_cep_stdout = String::from_utf8_lossy(&plain_cep_out.stdout);
    assert!(plain_cep_stdout.contains("syrah"));
    assert!(!plain_cep_stdout.contains("\x1b["));

    let plain_saisonnier_out = parcelle_cmd()
        .args(["saisonnier", "-P", "devbox/api", "list"])
        .output()
        .unwrap();
    assert!(plain_saisonnier_out.status.success());
    let plain_saisonnier_stdout = String::from_utf8_lossy(&plain_saisonnier_out.stdout);
    assert!(plain_saisonnier_stdout.contains("Queued tasks:"));
    assert!(!plain_saisonnier_stdout.contains("\x1b["));

    let plain_ssh_logged = fs::read_to_string(&ssh_log).unwrap();
    assert!(plain_ssh_logged.contains("&& cep "));
    assert!(plain_ssh_logged.contains(
        "&& VIGNOBLE_PARCELLE='\\''devbox/api'\\'' VIGNOBLE_HOST_KEY='\\''devbox'\\'' saisonnier "
    ));
    assert!(!plain_ssh_logged.contains("CLICOLOR_FORCE=1"));

    fs::write(&ssh_log, "").unwrap();
    let color_cep_out = parcelle_cmd()
        .env("CLICOLOR_FORCE", "1")
        .args(["cep", "-P", "devbox/api", "list"])
        .output()
        .unwrap();
    assert!(color_cep_out.status.success());
    let color_cep_stdout = String::from_utf8_lossy(&color_cep_out.stdout);
    assert!(color_cep_stdout.contains("syrah"));
    assert!(color_cep_stdout.contains("\x1b["));

    let color_saisonnier_out = parcelle_cmd()
        .env("CLICOLOR_FORCE", "1")
        .args(["saisonnier", "-P", "devbox/api", "list"])
        .output()
        .unwrap();
    assert!(color_saisonnier_out.status.success());
    let color_saisonnier_stdout = String::from_utf8_lossy(&color_saisonnier_out.stdout);
    assert!(color_saisonnier_stdout.contains("Queued tasks:"));
    assert!(color_saisonnier_stdout.contains("\x1b["));

    let color_ssh_logged = fs::read_to_string(&ssh_log).unwrap();
    assert!(color_ssh_logged.contains("&& CLICOLOR_FORCE=1 cep "));
    assert!(color_ssh_logged.contains(
        "&& CLICOLOR_FORCE=1 VIGNOBLE_PARCELLE='\\''devbox/api'\\'' VIGNOBLE_HOST_KEY='\\''devbox'\\'' saisonnier "
    ));

    let json_saisonnier_out = parcelle_cmd()
        .env("CLICOLOR_FORCE", "1")
        .args(["saisonnier", "-P", "devbox/api", "list", "--json"])
        .output()
        .unwrap();
    assert!(json_saisonnier_out.status.success());
    let json_saisonnier_stdout = String::from_utf8_lossy(&json_saisonnier_out.stdout);
    assert!(!json_saisonnier_stdout.contains("\x1b["));
    let parsed_saisonnier_json: Value =
        serde_json::from_slice(&json_saisonnier_out.stdout).unwrap();
    assert_eq!(
        parsed_saisonnier_json["queued"].as_array().unwrap().len(),
        1
    );

    parcelle_cmd()
        .args(["cep", "release", "--no-tick", "devbox/api:syrah"])
        .assert()
        .success();
    fs::write(&ssh_log, "").unwrap();
    let print_path_claim_out = parcelle_cmd()
        .env("CLICOLOR_FORCE", "1")
        .args([
            "cep",
            "claim",
            "--print-path",
            "-m",
            "color-isolated-claim",
            "devbox/api:syrah",
        ])
        .output()
        .unwrap();
    assert!(print_path_claim_out.status.success());
    let print_path_stdout = String::from_utf8_lossy(&print_path_claim_out.stdout);
    assert_eq!(
        print_path_stdout.trim(),
        expected_remote_wt.to_str().unwrap()
    );
    assert!(!print_path_stdout.contains("\x1b["));
    let print_path_ssh_logged = fs::read_to_string(&ssh_log).unwrap();
    assert!(print_path_ssh_logged.contains("&& cep "));
    assert!(print_path_ssh_logged.contains("--print-path"));
    assert!(!print_path_ssh_logged.contains("CLICOLOR_FORCE=1"));

    // 6. Inside an unplanted local repo named `api`, `vignoble visit --print-path api` resolves to the local repo
    // before falling back to the remote suffix match `devbox/api`.
    let unplanted_local_api = tmp.path().join("local-work").join("api");
    init_git_repo(&unplanted_local_api);
    let canonical_unplanted_api = unplanted_local_api.canonicalize().unwrap();
    Command::new(vignoble_bin)
        .current_dir(&canonical_unplanted_api)
        .env("HOME", &home_dir)
        .env("PATH", &path_env)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("VIGNOBLE_SAISONNIER")
        .env_remove("VIGNOBLE_SAISONNIER_INTERNAL")
        .args(["visit", "--print-path", "api"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            canonical_unplanted_api.to_str().unwrap(),
        ));

    // 7. Anti-Catch-22 & fallback shell test: when `BatchMode=yes` fails with exit 255 AND `tmux` is not installed,
    // `vignoble visit devbox/api` still succeeds via single-shot `ssh -t` and falls back to `$SHELL -l`.
    fs::remove_file(&fake_tmux).unwrap();
    let fake_login_shell = bin_dir.join("fake-login-shell");
    let shell_log = tmp.path().join("shell.log");
    fs::write(
        &fake_login_shell,
        format!(
            "#!/bin/sh\nprintf 'SHELL_ARGS=%s|PWD=%s\\n' \"$*\" \"$(pwd -P)\" >> \"{}\"\nexit 0\n",
            shell_log.display()
        ),
    )
    .unwrap();
    let mut sh_perms = fs::metadata(&fake_login_shell).unwrap().permissions();
    sh_perms.set_mode(0o755);
    fs::set_permissions(&fake_login_shell, sh_perms).unwrap();

    write_fake_ssh_script(
        &bin_dir,
        &format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *BatchMode=yes*)\n\
                 echo 'user@devbox: Permission denied (publickey).' >&2\n\
                 exit 255\n\
                 ;;\n\
             esac\n\
             for last; do :; done\n\
             sanitized=$(printf '%s' \"$last\" | sed 's|/opt/homebrew/bin:/usr/local/bin:||g')\n\
             export HOME=\"{remote_home}\"\n\
             export PATH=\"{bin_dir}\"\n\
             export SHELL=\"{fake_login_shell}\"\n\
             eval \"$sanitized\"\n",
            remote_home = canonical_remote_home.display(),
            bin_dir = bin_dir.display(),
            fake_login_shell = fake_login_shell.display(),
        ),
    );

    parcelle_cmd()
        .args(["visit", "devbox/api"])
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "Warning: tmux not found; starting login shell",
        ));
    let shell_logged = fs::read_to_string(&shell_log).unwrap();
    assert!(shell_logged.contains("SHELL_ARGS=-l"));
    assert!(shell_logged.contains(&format!("PWD={}", canonical_remote_repo.display())));
}

#[test]
fn test_parcelle_plant_use_main_and_no_use_main_and_cep_main_parcelle() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    fs::create_dir_all(&home_dir).unwrap();

    let repo_a = tmp.path().join("repo-a");
    let repo_b = tmp.path().join("repo-b");
    init_git_repo(&repo_a);
    init_git_repo(&repo_b);

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // 1. `vignoble plant --use-main` sets `cep.use-main-worktree = true` and prints the `--disable` hint.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "--use-main", repo_a.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Planted parcelle repo-a"))
        .stdout(predicate::str::contains(
            "Main worktree pool fallback enabled (change anytime with 'cep main -P repo-a --disable')",
        ));

    let git_a = git_core::GitRunner::new(&repo_a, false);
    assert_eq!(
        git_core::worktree::get_use_main_worktree_config(&git_a),
        Some(true)
    );

    // 2. `vignoble plant --no-use-main` sets `cep.use-main-worktree = false` and prints the `--enable` hint.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["plant", "--no-use-main", repo_b.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("Planted parcelle repo-b"))
        .stdout(predicate::str::contains(
            "Main worktree pool fallback disabled (change anytime with 'cep main -P repo-b --enable')",
        ));

    let git_b = git_core::GitRunner::new(&repo_b, false);
    assert_eq!(
        git_core::worktree::get_use_main_worktree_config(&git_b),
        Some(false)
    );

    // 3. `vignoble list` renders `(main, pooled)` for `repo-a` and `(main)` for `repo-b`.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["list", "repo-a"])
        .assert()
        .success()
        .stdout(predicate::str::contains("(main, pooled)"));

    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["list", "repo-b"])
        .assert()
        .success()
        .stdout(predicate::str::contains("(main)"))
        .stdout(predicate::str::contains("(main, pooled)").not());

    // 4. `cep main -P repo-b --enable` toggles `repo-b` from outside any git repo.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("VIGNOBLE_SAISONNIER")
        .env_remove("VIGNOBLE_SAISONNIER_INTERNAL")
        .args(["cep", "main", "-P", "repo-b", "--enable"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Enabled main worktree pool fallback (cep.use-main-worktree = true)",
        ));
    assert_eq!(
        git_core::worktree::get_use_main_worktree_config(&git_b),
        Some(true)
    );
}
