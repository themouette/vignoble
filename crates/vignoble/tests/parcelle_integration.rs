use assert_cmd::Command;
use cli_core::{
    config::PathExpandContext,
    parcelle::{default_parcelles_toml_path, load_parcelles_from_toml_file, ParcelleConfig},
};
use predicates::prelude::*;
use std::{fs, path::Path, process::Command as StdCommand};
use tempfile::tempdir;

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    let run_git = |args: &[&str]| {
        let out = StdCommand::new("git")
            .args(args)
            .current_dir(dir)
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
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test User"]);
    run_git(&["commit", "--allow-empty", "-m", "initial"]);
}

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
    let add_wt = StdCommand::new("git")
        .args([
            "worktree",
            "add",
            "--detach",
            linked_wt.to_str().unwrap(),
            "HEAD",
        ])
        .current_dir(&main_repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(add_wt.status.success());

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // Plant from inside the linked worktree and verify the main repository root is stored.
    Command::new(vignoble_bin)
        .current_dir(&linked_wt)
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["parcelle", "plant", "."])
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
        .args(["parcelle", "plant", "."])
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
        .args(["parcelle", "plant", "."])
        .assert()
        .success();

    // Plant a second repository with the same basename and verify `<parent>/<repo>` disambiguation.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["parcelle", "plant", second_repo.to_str().unwrap()])
        .assert()
        .success()
        .stdout(predicate::str::contains("personal/web-ui"));

    // Plant a third repository with an explicit `--name` override.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args([
            "parcelle",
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
        .args(["parcelle", "rm", "sandbox-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Uprooted parcelle custom/sandbox-ui",
        ));

    // Uproot `personal/web-ui` by full name.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["parcelle", "uproot", "personal/web-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Uprooted parcelle personal/web-ui",
        ));

    let after_uproot = load_parcelles_from_toml_file(&parcelles_path, &expand_ctx).unwrap();
    assert_eq!(after_uproot.len(), 1);
    assert!(after_uproot.contains_key("web-ui"));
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
        .args(["parcelle", "uproot", "api"])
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
        .args(["parcelle", "uproot", "api"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Uprooted parcelle static-box/api",
        ))
        .stderr(predicate::str::contains(
            "Note: Parcelle 'static-box/api' still has a static definition in ~/.config/vignoble/config.toml.",
        ));
}

#[test]
fn test_parcelle_plant_rejects_remote_nonexistent_and_non_git_targets() {
    let tmp = tempdir().unwrap();
    let home_dir = tmp.path().join("home");
    let plain_dir = tmp.path().join("plain-dir");
    fs::create_dir_all(&home_dir).unwrap();
    fs::create_dir_all(&plain_dir).unwrap();

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // Reject a remote host:path target with a clear message before remote support lands.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["parcelle", "plant", "user@devbox:repos/web-ui"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Remote parcelle planting ('user@devbox:repos/web-ui') is not supported yet.",
        ));

    // Reject a path that does not exist on disk.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["parcelle", "plant", "./does-not-exist"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("does not exist."));

    // Reject an existing directory that is not a Git repository.
    Command::new(vignoble_bin)
        .current_dir(tmp.path())
        .env("HOME", &home_dir)
        .env_remove("XDG_CONFIG_HOME")
        .args(["parcelle", "plant", plain_dir.to_str().unwrap()])
        .assert()
        .failure();
}
