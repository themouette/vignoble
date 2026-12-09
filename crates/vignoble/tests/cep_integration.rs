mod common;

use assert_cmd::Command;
use cep::names::CEPAGES;
use cli_core::{
    config::PathExpandContext,
    parcelle::{default_parcelles_toml_path, upsert_parcelle_in_toml_file, ParcelleConfig},
};
use common::{commit_file, git_command, run_git, TestGitRepo};
use predicates::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

struct TestGitEnv {
    _tmp: TempDir,
    local_dir: PathBuf,
    cep_bin: PathBuf,
}

impl TestGitEnv {
    fn setup() -> Self {
        let repo = TestGitRepo::new("my-repo");
        let cep_bin = repo.link_subtool("cep");

        Self {
            _tmp: repo.tmp,
            local_dir: repo.local_dir,
            cep_bin,
        }
    }

    fn cmd(&self) -> Command {
        self.cmd_in(&self.local_dir)
    }

    fn cmd_in(&self, dir: &Path) -> Command {
        let mut cmd = Command::new(&self.cep_bin);
        cmd.current_dir(dir);
        cmd.env("HOME", self._tmp.path());
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
        cmd.env_remove("XDG_CONFIG_HOME")
            .env_remove("VIGNOBLE_SAISONNIER")
            .env_remove("VIGNOBLE_SAISONNIER_INTERNAL");
        cmd
    }
}

#[test]
fn test_create_default_cepage_detached_and_custom_vignoble_config() {
    let env = TestGitEnv::setup();

    let output = env.cmd().arg("create").output().unwrap();
    assert!(output.status.success());

    let default_wt_parent = env._tmp.path().join("my-repo-worktrees");
    assert!(default_wt_parent.is_dir());

    let entries: Vec<PathBuf> = fs::read_dir(&default_wt_parent)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(entries.len(), 1);

    let wt_dir = &entries[0];
    let wt_name = wt_dir.file_name().unwrap().to_str().unwrap();
    assert!(
        CEPAGES.contains(&wt_name),
        "expected '{}' to be a valid cepage",
        wt_name
    );

    let symbolic = git_command(wt_dir, &["symbolic-ref", "-q", "HEAD"])
        .output()
        .unwrap();
    assert!(!symbolic.status.success(), "expected detached HEAD");

    let branch_check = git_command(
        &env.local_dir,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{}", wt_name),
        ],
    )
    .output()
    .unwrap();
    assert!(
        !branch_check.status.success(),
        "expected no branch created for detached cepage worktree"
    );

    let custom_cfg = r#"
[cep]
location = "~/custom-pool"
template = "{repo}/{name}"
"#;
    fs::write(env.local_dir.join(".vignoble.toml"), custom_cfg).unwrap();

    let second_name = if wt_name == "syrah" {
        "merlot"
    } else {
        "syrah"
    };

    env.cmd()
        .args([
            "create",
            second_name,
            "-b",
            "feat/custom-branch",
            "-m",
            "agent-1",
        ])
        .assert()
        .success();

    let expected_custom_path = env
        ._tmp
        .path()
        .join("custom-pool")
        .join("my-repo")
        .join(second_name);
    assert!(expected_custom_path.is_dir());

    let branch_in_syrah = run_git(
        &expected_custom_path,
        &["rev-parse", "--abbrev-ref", "HEAD"],
    );
    assert_eq!(branch_in_syrah, "feat/custom-branch");
}

#[test]
fn test_list_displays_main_detached_claimed_branches_and_agent_marker() {
    let env = TestGitEnv::setup();

    env.cmd().args(["create", "merlot"]).assert().success();
    env.cmd()
        .args([
            "create",
            "syrah",
            "-b",
            "feat/syrah-work",
            "-m",
            "fixing-auth",
        ])
        .assert()
        .success();

    run_git(&env.local_dir, &["config", "cep.state.syrah.marker", "🤖"]);

    env.cmd()
        .assert()
        .success()
        .stdout(predicate::str::contains("my-repo"))
        .stdout(predicate::str::contains("(main)"))
        .stdout(predicate::str::contains("merlot"))
        .stdout(predicate::str::contains("(detached @"))
        .stdout(predicate::str::contains("available"))
        .stdout(predicate::str::contains("syrah"))
        .stdout(predicate::str::contains("feat/syrah-work"))
        .stdout(predicate::str::contains("🔒 claimed (fixing-auth)"))
        .stdout(predicate::str::contains("🤖"));
}

#[test]
fn test_claim_pool_exhaustion_and_create_and_release_lifecycle() {
    let env = TestGitEnv::setup();

    env.cmd()
        .arg("claim")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "No unclaimed worktree available in the pool",
        ));

    let out = env
        .cmd()
        .args([
            "claim",
            "--create",
            "--print-path",
            "-b",
            "feat/payment",
            "-m",
            "payment-task",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let claimed_path = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    assert!(claimed_path.is_dir());

    env.cmd()
        .arg("claim")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "No unclaimed worktree available in the pool",
        ));

    fs::write(claimed_path.join("dirty.txt"), "uncommitted\n").unwrap();
    env.cmd()
        .args(["release", "feat/payment"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("has uncommitted changes"));

    fs::remove_file(claimed_path.join("dirty.txt")).unwrap();
    env.cmd()
        .args(["release", "feat/payment"])
        .assert()
        .success();

    let head_ref = run_git(&claimed_path, &["rev-parse", "--abbrev-ref", "HEAD"]);
    assert_eq!(head_ref, "HEAD");

    env.cmd()
        .args(["claim", "-m", "reclaimed"])
        .assert()
        .success();
}

#[test]
fn test_detach_preserves_claim_lock() {
    let env = TestGitEnv::setup();

    env.cmd()
        .args(["create", "pinot", "-b", "feat/pinot", "-m", "pinot-owner"])
        .assert()
        .success();

    env.cmd().args(["detach", "feat/pinot"]).assert().success();

    env.cmd()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("(detached @"))
        .stdout(predicate::str::contains("🔒 claimed (pinot-owner)"));
}

#[test]
fn test_target_resolution_precedence_name_over_branch_over_path() {
    let env = TestGitEnv::setup();

    env.cmd()
        .args(["create", "gamay", "-b", "feat/alpha"])
        .assert()
        .success();

    env.cmd()
        .args(["create", "chenin", "-b", "gamay"])
        .assert()
        .success();

    let gamay_wt_path = env._tmp.path().join("my-repo-worktrees").join("gamay");
    let chenin_wt_path = env._tmp.path().join("my-repo-worktrees").join("chenin");

    let out_name = env
        .cmd()
        .args(["cd", "--shell-eval", "gamay"])
        .output()
        .unwrap();
    assert!(out_name.status.success());
    let stdout_name = String::from_utf8_lossy(&out_name.stdout);
    assert!(
        stdout_name.contains(gamay_wt_path.to_str().unwrap()),
        "expected short_name match {}, got {}",
        gamay_wt_path.display(),
        stdout_name
    );

    let out_branch = env
        .cmd()
        .args(["cd", "--shell-eval", "feat/alpha"])
        .output()
        .unwrap();
    assert!(out_branch.status.success());
    let stdout_branch = String::from_utf8_lossy(&out_branch.stdout);
    assert!(stdout_branch.contains(gamay_wt_path.to_str().unwrap()));

    let out_path = env
        .cmd()
        .args(["cd", "--shell-eval", chenin_wt_path.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out_path.status.success());
    let stdout_path = String::from_utf8_lossy(&out_path.stdout);
    assert!(stdout_path.contains(chenin_wt_path.to_str().unwrap()));

    env.cmd()
        .args(["claim", "chenin", "-m", "busy"])
        .assert()
        .success();
    env.cmd().args(["remove", "chenin"]).assert().failure();
    env.cmd()
        .args(["remove", "-f", "chenin"])
        .assert()
        .success();
    assert!(!chenin_wt_path.exists());
}

#[test]
fn test_cd_and_cd_dash_history_switching() {
    let env = TestGitEnv::setup();

    env.cmd().args(["create", "malbec"]).assert().success();
    let malbec_path = env._tmp.path().join("my-repo-worktrees").join("malbec");

    let to_malbec = env
        .cmd()
        .args(["cd", "--shell-eval", "malbec"])
        .output()
        .unwrap();
    assert!(to_malbec.status.success());
    let to_malbec_stdout = String::from_utf8_lossy(&to_malbec.stdout);
    assert!(to_malbec_stdout.starts_with("cd '"));
    assert!(to_malbec_stdout.contains(malbec_path.to_str().unwrap()));

    let back_to_main = env
        .cmd_in(&malbec_path)
        .args(["cd", "--shell-eval", "-"])
        .output()
        .unwrap();
    assert!(back_to_main.status.success());
    let back_stdout = String::from_utf8_lossy(&back_to_main.stdout);
    assert!(back_stdout.contains(env.local_dir.to_str().unwrap()));

    let default_main = env
        .cmd_in(&malbec_path)
        .args(["cd", "--shell-eval"])
        .output()
        .unwrap();
    assert!(default_main.status.success());
    let default_stdout = String::from_utf8_lossy(&default_main.stdout);
    assert!(default_stdout.contains(env.local_dir.to_str().unwrap()));
}

#[test]
fn test_inferred_base_ref_for_create_and_claim_new_branch() {
    let env = TestGitEnv::setup();
    let initial_main_sha = run_git(&env.local_dir, &["rev-parse", "origin/main"]);

    // Advance a feature branch in the main repo (without pushing to main)
    run_git(&env.local_dir, &["checkout", "-b", "feat/unmerged-work"]);
    commit_file(&env.local_dir, "wip.txt", "wip\n", "WIP commit");
    let wip_sha = run_git(&env.local_dir, &["rev-parse", "HEAD"]);
    assert_ne!(initial_main_sha, wip_sha);

    // 1. `cep create syrah` while standing on `feat/unmerged-work` infers `origin/main`
    env.cmd().args(["create", "syrah"]).assert().success();
    let syrah_path = env._tmp.path().join("my-repo-worktrees").join("syrah");
    let syrah_sha = run_git(&syrah_path, &["rev-parse", "HEAD"]);
    assert_eq!(syrah_sha, initial_main_sha);

    // 2. Advance `main` and push to `origin/main` while `syrah` is sitting at the old commit
    run_git(&env.local_dir, &["checkout", "main"]);
    commit_file(&env.local_dir, "v2.txt", "v2\n", "Main v2");
    run_git(&env.local_dir, &["push", "origin", "main"]);
    let new_main_sha = run_git(&env.local_dir, &["rev-parse", "origin/main"]);
    assert_ne!(new_main_sha, initial_main_sha);

    // 3. Claim `syrah` with `-b feat/from-fresh-main`: the new branch starts at `new_main_sha`
    //    and does not auto-track `origin/main` as its own upstream.
    env.cmd()
        .args(["claim", "syrah", "-b", "feat/from-fresh-main"])
        .assert()
        .success();
    let claimed_sha = run_git(&syrah_path, &["rev-parse", "HEAD"]);
    assert_eq!(claimed_sha, new_main_sha);
    let upstream_check = git_command(
        &syrah_path,
        &[
            "rev-parse",
            "--abbrev-ref",
            "feat/from-fresh-main@{upstream}",
        ],
    )
    .output()
    .unwrap();
    assert!(
        !upstream_check.status.success(),
        "expected new branch created from origin/main not to track origin/main"
    );
}

#[test]
fn test_claim_shell_eval_no_cd_stderr_hygiene_and_history() {
    let env = TestGitEnv::setup();
    env.cmd().args(["create", "syrah"]).assert().success();
    env.cmd().args(["create", "merlot"]).assert().success();
    env.cmd().args(["create", "gamay"]).assert().success();

    let syrah_path = env._tmp.path().join("my-repo-worktrees").join("syrah");
    let merlot_path = env._tmp.path().join("my-repo-worktrees").join("merlot");
    let gamay_path = env._tmp.path().join("my-repo-worktrees").join("gamay");

    // 1. Plain `cep claim` writes status to stderr and nothing to stdout.
    let plain = env.cmd().args(["claim", "gamay"]).output().unwrap();
    assert!(plain.status.success());
    assert!(String::from_utf8_lossy(&plain.stdout).trim().is_empty());
    assert!(String::from_utf8_lossy(&plain.stderr).contains("Claimed worktree"));

    // 2. `cep claim --shell-eval` writes status to stderr, emits `cd '<path>'` on stdout,
    //    and records the previous directory in `cep.history-path` for `cep cd -`.
    let shell_eval = env
        .cmd()
        .args(["claim", "syrah", "--shell-eval"])
        .output()
        .unwrap();
    assert!(shell_eval.status.success());
    let eval_stdout = String::from_utf8_lossy(&shell_eval.stdout);
    let eval_stderr = String::from_utf8_lossy(&shell_eval.stderr);
    assert!(eval_stdout.trim().starts_with("cd '"));
    assert!(eval_stdout.contains(syrah_path.to_str().unwrap()));
    assert!(eval_stderr.contains("Claimed worktree"));

    let back = env
        .cmd_in(&syrah_path)
        .args(["cd", "--shell-eval", "-"])
        .output()
        .unwrap();
    assert!(back.status.success());
    assert!(String::from_utf8_lossy(&back.stdout).contains(env.local_dir.to_str().unwrap()));

    // 3. `cep claim --shell-eval --no-cd` emits empty stdout and does not overwrite history.
    let no_cd = env
        .cmd_in(&gamay_path)
        .args(["claim", "merlot", "--shell-eval", "--no-cd"])
        .output()
        .unwrap();
    assert!(no_cd.status.success());
    assert!(String::from_utf8_lossy(&no_cd.stdout).trim().is_empty());
    assert!(String::from_utf8_lossy(&no_cd.stderr).contains("Claimed worktree"));
    let history = run_git(&env.local_dir, &["config", "--get", "cep.history-path"]);
    assert_eq!(
        PathBuf::from(history).canonicalize().unwrap(),
        syrah_path.canonicalize().unwrap()
    );

    // 4. `cep claim --print-path` writes only the path to stdout and nothing to stderr.
    env.cmd().args(["release", "merlot"]).assert().success();
    let print_path = env
        .cmd()
        .args(["claim", "merlot", "--print-path"])
        .output()
        .unwrap();
    assert!(print_path.status.success());
    assert_eq!(
        PathBuf::from(String::from_utf8_lossy(&print_path.stdout).trim())
            .canonicalize()
            .unwrap(),
        merlot_path.canonicalize().unwrap()
    );
    assert!(String::from_utf8_lossy(&print_path.stderr)
        .trim()
        .is_empty());
}

#[test]
fn test_batch_remove_worktrees_and_upfront_validation() {
    let env = TestGitEnv::setup();
    env.cmd().args(["create", "syrah"]).assert().success();
    env.cmd()
        .args(["create", "merlot", "-b", "feat/merlot-branch"])
        .assert()
        .success();
    env.cmd()
        .args(["create", "gamay", "-m", "claimed-gamay"])
        .assert()
        .success();

    let syrah_path = env._tmp.path().join("my-repo-worktrees").join("syrah");
    let merlot_path = env._tmp.path().join("my-repo-worktrees").join("merlot");
    let gamay_path = env._tmp.path().join("my-repo-worktrees").join("gamay");

    // Batch removal fails before deleting any worktree when one target is claimed without `--force`.
    env.cmd()
        .args(["rm", "syrah", "gamay"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Worktree 'gamay' is claimed"));
    assert!(syrah_path.is_dir());
    assert!(gamay_path.is_dir());

    // Batch removal deletes multiple worktrees resolved by short name and branch name.
    env.cmd()
        .args(["rm", "syrah", "feat/merlot-branch", "syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed worktree syrah"))
        .stdout(predicate::str::contains("Removed worktree merlot"));
    assert!(!syrah_path.exists());
    assert!(!merlot_path.exists());

    // Force batch removal unlocks and deletes claimed worktrees.
    env.cmd()
        .args(["rm", "-f", "gamay"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed worktree gamay"));
    assert!(!gamay_path.exists());
}

#[test]
fn test_saisonnier_env_blocks_cep_claim_detach_and_release() {
    let env = TestGitEnv::setup();
    env.cmd().args(["create", "syrah"]).assert().success();

    for (cmd_name, args) in [
        ("claim", vec!["claim", "syrah"]),
        ("claim", vec!["claim", "-P", "local-p", "syrah"]),
        ("claim", vec!["claim", "-P", "devbox/remote", "syrah"]),
        ("claim", vec!["claim", "devbox/remote:syrah"]),
        ("detach", vec!["detach", "syrah"]),
        ("detach", vec!["detach", "-P", "local-p", "syrah"]),
        ("detach", vec!["detach", "devbox/remote:syrah"]),
        ("release", vec!["release", "syrah"]),
        ("release", vec!["release", "-P", "local-p", "syrah"]),
        ("release", vec!["release", "devbox/remote:syrah"]),
    ] {
        env.cmd()
            .env("VIGNOBLE_SAISONNIER", "1")
            .args(&args)
            .assert()
            .failure()
            .stderr(predicate::str::contains(format!(
                "Cannot run 'cep {}' inside a managed saisonnier session (VIGNOBLE_SAISONNIER=1)",
                cmd_name
            )));
    }
}

#[test]
fn test_cep_parcelle_local_zero_repo_config_isolation_and_disambiguation() {
    let env = TestGitEnv::setup();
    let outside_dir = env._tmp.path().join("outside-no-git");
    fs::create_dir_all(&outside_dir).unwrap();

    let second_repo = env._tmp.path().join("work").join("web-ui");
    fs::create_dir_all(&second_repo).unwrap();
    run_git(&second_repo, &["init", "-b", "main"]);
    commit_file(&second_repo, "README.md", "web-ui\n", "Initial web-ui");
    let canonical_second = second_repo.canonicalize().unwrap();

    let custom_wt_dir = env._tmp.path().join("isolated-wt");
    let config_dir = env._tmp.path().join(".config").join("vignoble");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        config_dir.join("config.toml"),
        format!(
            "[repos.\"web-ui\".cep]\nlocation = \"/nonexistent/basename-pool\"\n\n[repos.\"work/web-ui\".cep]\nlocation = \"{}\"\ntemplate = \"{{name}}\"\n",
            custom_wt_dir.display()
        ),
    )
    .unwrap();

    let expand_ctx = PathExpandContext::for_home(env._tmp.path());
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "work/web-ui",
        &ParcelleConfig::local(canonical_second.to_string_lossy().into_owned()),
    )
    .unwrap();
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "my-repo",
        &ParcelleConfig::local(
            env.local_dir
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        ),
    )
    .unwrap();

    // 1. Execute `cep create -P web-ui syrah` from outside any Git repository and verify config isolation.
    env.cmd_in(&outside_dir)
        .args(["create", "-P", "web-ui", "syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Created worktree syrah"));
    let expected_syrah = custom_wt_dir.join("syrah");
    assert!(expected_syrah.is_dir());

    // 2. Claim via `<parcelle>:<cep>` from outside any Git repository.
    let claim_out = env
        .cmd_in(&outside_dir)
        .args([
            "claim",
            "--create",
            "--shell-eval",
            "-b",
            "feat/cross-parcelle",
            "-m",
            "cross claim",
            "web-ui:merlot",
        ])
        .output()
        .unwrap();
    assert!(
        claim_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&claim_out.stderr)
    );
    let expected_merlot = custom_wt_dir.join("merlot").canonicalize().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&claim_out.stdout).trim(),
        format!("cd '{}'", expected_merlot.display())
    );
    assert!(
        String::from_utf8_lossy(&claim_out.stderr).contains("Claimed worktree work/web-ui:merlot")
    );

    // 3. `cep list -P web-ui` from outside any Git repository lists the parcelle's worktrees.
    env.cmd_in(&outside_dir)
        .args(["list", "-P", "web-ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains("syrah"))
        .stdout(predicate::str::contains("merlot"))
        .stdout(predicate::str::contains("feat/cross-parcelle"))
        .stdout(predicate::str::contains("🔒 claimed (cross claim)"));

    // 4. `cep cd` with `<parcelle>:<cep>` and `<parcelle>:` (main worktree).
    env.cmd_in(&outside_dir)
        .args(["cd", "--shell-eval", "web-ui:merlot"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "cd '{}'",
            expected_merlot.display()
        )));
    env.cmd_in(&outside_dir)
        .args(["cd", "--shell-eval", "web-ui:"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "cd '{}'",
            canonical_second.display()
        )));

    // 5. Disambiguation errors: `-P` + `<parcelle>:<cep>`, missing `<cep>` on detach/release, mixed parcelles on `rm`.
    env.cmd_in(&outside_dir)
        .args(["claim", "-P", "web-ui", "web-ui:syrah"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Cannot combine '--parcelle web-ui'",
        ));

    env.cmd_in(&outside_dir)
        .args(["detach", "-P", "web-ui"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Missing worktree target"));

    env.cmd_in(&outside_dir)
        .args(["release", "web-ui:"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("missing cep name"));

    env.cmd_in(&outside_dir)
        .args(["rm", "web-ui:syrah", "my-repo:merlot"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Cannot remove worktrees across multiple parcelles",
        ));

    // 6. `cep detach`, `cep release`, and `cep rm` across `<parcelle>:<cep>`.
    env.cmd_in(&outside_dir)
        .args(["detach", "web-ui:merlot"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Detached HEAD in worktree merlot"));

    env.cmd_in(&outside_dir)
        .args(["release", "--no-tick", "web-ui:merlot"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Released worktree merlot"));

    env.cmd_in(&outside_dir)
        .args(["rm", "web-ui:syrah", "web-ui:merlot"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed worktree syrah"))
        .stdout(predicate::str::contains("Removed worktree merlot"));
    assert!(!expected_syrah.exists());
    assert!(!expected_merlot.exists());
}

#[cfg(unix)]
#[test]
fn test_cep_parcelle_remote_ssh_relay_and_single_shot_interactive() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestGitEnv::setup();
    let outside_dir = env._tmp.path().join("outside");
    let remote_home = env._tmp.path().join("remote-home");
    fs::create_dir_all(&outside_dir).unwrap();
    fs::create_dir_all(&remote_home).unwrap();
    let canonical_remote_home = remote_home.canonicalize().unwrap();

    let remote_repo = canonical_remote_home.join("srv").join("api");
    fs::create_dir_all(&remote_repo).unwrap();
    run_git(&remote_repo, &["init", "-b", "main"]);
    commit_file(&remote_repo, "README.md", "remote api\n", "Initial remote");
    let canonical_remote_repo = remote_repo.canonicalize().unwrap();

    let expand_ctx = PathExpandContext::for_home(env._tmp.path());
    let parcelles_path = default_parcelles_toml_path(&expand_ctx);
    upsert_parcelle_in_toml_file(
        &parcelles_path,
        "devbox/api",
        &ParcelleConfig::remote("user@devbox", "~/srv/api"),
    )
    .unwrap();

    let bin_dir = env._tmp.path().join("bin");
    let remote_local_dir = canonical_remote_home.join(".local");
    fs::create_dir_all(&remote_local_dir).unwrap();
    let _ = std::os::unix::fs::symlink(&bin_dir, remote_local_dir.join("bin"));

    let tmux_log = env._tmp.path().join("tmux.log");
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

    let ssh_log = env._tmp.path().join("ssh.log");
    let fake_ssh = bin_dir.join("ssh");
    fs::write(
        &fake_ssh,
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> \"{ssh_log}\"\n\
             if [ -n \"${{FAKE_SSH_EXIT:-}}\" ]; then exit \"$FAKE_SSH_EXIT\"; fi\n\
             for last; do :; done\n\
             export HOME=\"{remote_home}\"\n\
             export PATH=\"{bin_dir}:$PATH\"\n\
             unset VIGNOBLE_SAISONNIER VIGNOBLE_SAISONNIER_INTERNAL\n\
             eval \"$last\"\n",
            ssh_log = ssh_log.display(),
            remote_home = canonical_remote_home.display(),
            bin_dir = bin_dir.display(),
        ),
    )
    .unwrap();
    let mut ssh_perms = fs::metadata(&fake_ssh).unwrap().permissions();
    ssh_perms.set_mode(0o755);
    fs::set_permissions(&fake_ssh, ssh_perms).unwrap();

    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let remote_cmd = || {
        let mut cmd = env.cmd_in(&outside_dir);
        cmd.env("PATH", &path_env);
        cmd
    };

    // 1. Remote `cep create -P devbox/api syrah` and `cep list -P devbox/api`.
    remote_cmd()
        .args(["create", "-P", "devbox/api", "syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Created worktree syrah"));

    remote_cmd()
        .args(["list", "-P", "devbox/api"])
        .assert()
        .success()
        .stdout(predicate::str::contains("syrah"));

    // 2. Reject `cep cd -P devbox/api -` on remote parcelle.
    remote_cmd()
        .args(["cd", "-P", "devbox/api", "-"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Cannot use 'cep cd -' on remote parcelle 'devbox/api'",
        ));

    // 3. `cep cd --shell-eval devbox/api:syrah` emits a single-shot `ssh -t` command without running SSH first.
    fs::write(&ssh_log, "").unwrap();
    let cd_eval = remote_cmd()
        .args(["cd", "--shell-eval", "devbox/api:syrah"])
        .output()
        .unwrap();
    assert!(cd_eval.status.success());
    assert!(
        fs::read_to_string(&ssh_log).unwrap().trim().is_empty(),
        "expected zero background ssh calls during --shell-eval"
    );
    let cd_stdout = String::from_utf8_lossy(&cd_eval.stdout);
    assert!(cd_stdout.trim().starts_with("ssh -t"));
    assert!(!cd_stdout.contains("BatchMode=yes"));
    assert!(cd_stdout.contains("trap : INT;"));
    assert!(cd_stdout.contains("tmux -L"));

    // 4. `cep claim --shell-eval` emits a single-shot `ssh -t` command that safely quotes metacharacters in `-m`.
    let claim_eval = remote_cmd()
        .args([
            "claim",
            "--shell-eval",
            "--create",
            "-b",
            "feat/remote-claim",
            "-m",
            "fix 'quotes' & $(echo safe)",
            "devbox/api:merlot",
        ])
        .output()
        .unwrap();
    assert!(claim_eval.status.success());
    assert!(
        fs::read_to_string(&ssh_log).unwrap().trim().is_empty(),
        "expected zero background ssh calls during claim --shell-eval"
    );
    let claim_eval_stdout = String::from_utf8_lossy(&claim_eval.stdout);
    assert!(claim_eval_stdout.trim().starts_with("ssh -t"));
    assert!(!claim_eval_stdout.contains("BatchMode=yes"));

    // Direct interactive `cep claim` (without `--shell-eval`) executes the single-shot `ssh -t` and attaches `tmux`.
    remote_cmd()
        .args([
            "claim",
            "--create",
            "-b",
            "feat/remote-claim",
            "-m",
            "fix 'quotes' & $(echo safe)",
            "devbox/api:merlot",
        ])
        .assert()
        .success();
    let tmux_logged = fs::read_to_string(&tmux_log).unwrap();
    assert!(tmux_logged.contains("new-session -A -s api/merlot"));

    // Interactive `cep cd` treats exit status 130 (Ctrl-C) as clean cancellation while failing on 255.
    remote_cmd()
        .env("FAKE_SSH_EXIT", "130")
        .args(["cd", "devbox/api:syrah"])
        .assert()
        .success()
        .stderr(predicate::str::is_empty());

    remote_cmd()
        .env("FAKE_SSH_EXIT", "255")
        .args(["cd", "devbox/api:syrah"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Remote session on parcelle 'devbox/api' (user@devbox) exited with exit status: 255",
        ));

    // 5. Non-interactive `cep claim --print-path` and `cep claim --no-cd`.
    let expected_syrah = canonical_remote_repo
        .parent()
        .unwrap()
        .join("api-worktrees")
        .join("syrah")
        .canonicalize()
        .unwrap();
    remote_cmd()
        .args([
            "claim",
            "--print-path",
            "-m",
            "non-interactive",
            "devbox/api:syrah",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(expected_syrah.to_str().unwrap()));

    remote_cmd()
        .args([
            "claim",
            "--no-cd",
            "--force",
            "-m",
            "reclaimed-no-cd",
            "devbox/api:syrah",
        ])
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "Claimed worktree devbox/api:syrah",
        ));

    // 6. Remote `cep detach`, `cep release`, and `cep rm`.
    remote_cmd()
        .args(["detach", "devbox/api:merlot"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Detached HEAD in worktree merlot"));

    remote_cmd()
        .args(["release", "--no-tick", "devbox/api:merlot"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Released worktree merlot"));

    remote_cmd()
        .args(["rm", "-f", "devbox/api:syrah", "devbox/api:merlot"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed worktree syrah"))
        .stdout(predicate::str::contains("Removed worktree merlot"));

    remote_cmd()
        .args(["main", "-P", "devbox/api", "--enable"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Enabled main worktree pool fallback (cep.use-main-worktree = true)",
        ));
    remote_cmd()
        .args(["list", "-P", "devbox/api"])
        .assert()
        .success()
        .stdout(predicate::str::contains("(main, pooled)"));
}

#[test]
fn test_claim_and_release_main_worktree_via_main_locked() {
    let env = TestGitEnv::setup();
    let lock_file = env.local_dir.join(".git/vignoble/main.locked");

    // 1. Releasing an unlocked main worktree is forbidden.
    env.cmd()
        .arg("release")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Cannot release the main repository worktree",
        ));

    // 2. Dirty main worktree cannot be claimed without --force.
    fs::write(env.local_dir.join("dirty.txt"), "uncommitted\n").unwrap();
    env.cmd()
        .args(["claim", "main", "-b", "feat/main-work"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("has uncommitted changes"));
    fs::remove_file(env.local_dir.join("dirty.txt")).unwrap();

    // 3. Explicit `cep claim main` locks `.git/vignoble/main.locked` and checks out the branch.
    env.cmd()
        .args([
            "claim",
            "main",
            "-b",
            "feat/main-work",
            "-m",
            "working-in-main",
        ])
        .assert()
        .success()
        .stderr(predicate::str::contains("Claimed worktree my-repo"));
    assert!(lock_file.is_file());
    assert_eq!(fs::read_to_string(&lock_file).unwrap(), "working-in-main");

    // 4. `cep list` shows `(main) 🔒 claimed (working-in-main)`.
    env.cmd()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "(main) 🔒 claimed (working-in-main)",
        ));

    // 5. `cep remove` remains forbidden on the main worktree even when claimed or with `--force`.
    env.cmd()
        .args(["remove", "-f", "main"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Cannot remove the main repository worktree",
        ));

    // 6. `cep release main` detaches HEAD and removes `.git/vignoble/main.locked`.
    env.cmd()
        .args(["release", "--no-tick", "main"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Released worktree my-repo"));
    assert!(!lock_file.exists());
    assert_eq!(
        run_git(&env.local_dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD"
    );

    // 7. By default, `cep main` reports disabled and zero-arg `cep claim` fails with the `cep main --enable` hint.
    env.cmd()
        .arg("main")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Main worktree pool fallback is disabled (cep.use-main-worktree = false). Run 'cep main --enable' to enable.",
        ));
    env.cmd()
        .arg("claim")
        .assert()
        .failure()
        .stderr(predicate::str::contains("cep main --enable"));

    // 8. `cep main --enable` sets `cep.use-main-worktree = true`, `cep list` shows `(main, pooled)`,
    //    and zero-arg `cep claim` falls back to `main` when no linked cep is free.
    env.cmd()
        .args(["main", "--enable"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Enabled main worktree pool fallback (cep.use-main-worktree = true)",
        ));
    env.cmd()
        .arg("main")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Main worktree pool fallback is enabled (cep.use-main-worktree = true). Run 'cep main --disable' to disable.",
        ));
    env.cmd()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("(main, pooled)"));

    // Zero-arg `cep claim` skips `main` when `main` has uncommitted changes or an active agent marker,
    // and explains why without suggesting `cep main --enable` when already enabled.
    fs::write(env.local_dir.join("dirty-pool.txt"), "uncommitted\n").unwrap();
    env.cmd()
        .arg("claim")
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "main 'my-repo' has uncommitted changes",
        ))
        .stderr(predicate::str::contains("cep main --enable").not());
    fs::remove_file(env.local_dir.join("dirty-pool.txt")).unwrap();

    let live_pid = std::process::id();
    run_git(
        &env.local_dir,
        &["config", "cep.state.my-repo.marker", "🤖"],
    );
    run_git(
        &env.local_dir,
        &["config", "cep.state.my-repo.pid", &live_pid.to_string()],
    );
    env.cmd()
        .arg("claim")
        .assert()
        .failure()
        .stderr(predicate::str::contains(format!(
            "main 'my-repo' has active agent 🤖 (pid {})",
            live_pid
        )))
        .stderr(predicate::str::contains("cep main --enable").not());

    // Dead PID in `cep.state.my-repo.pid` is auto-cleared so `cep claim` claims `my-repo`.
    run_git(
        &env.local_dir,
        &[
            "config",
            "cep.state.my-repo.pid",
            &(i32::MAX as u32).to_string(),
        ],
    );

    env.cmd()
        .args(["claim", "-b", "feat/pool-main", "-m", "pooled-main-claim"])
        .assert()
        .success()
        .stderr(predicate::str::contains("Claimed worktree my-repo"));
    assert!(lock_file.is_file());
    env.cmd()
        .args(["release", "--no-tick", "main"])
        .assert()
        .success();

    // 9. `cep main --disable` sets `cep.use-main-worktree = false` and restores `(main)` in `cep list`.
    env.cmd()
        .args(["main", "--disable"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Disabled main worktree pool fallback (cep.use-main-worktree = false)",
        ));
    env.cmd()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("(main)"))
        .stdout(predicate::str::contains("(main, pooled)").not());
}

#[test]
fn test_cep_release_force_on_saisonnier_dirty_worktree_snapshots_to_paused_ref_and_cleans_pool() {
    let env = TestGitEnv::setup();
    env.cmd().args(["create", "syrah"]).assert().success();
    env.cmd().args(["create", "merlot"]).assert().success();

    let pool_dir = env._tmp.path().join("my-repo-worktrees");
    let syrah_dir = pool_dir.join("syrah");
    let merlot_dir = pool_dir.join("merlot");

    // 1. Worktree locked by `saisonnier:<run_id>` with a live worker PID and tracked, staged, and untracked edits:
    //    `cep release -f syrah` terminates the worker, waits for exit, snapshots changes to `refs/vignoble/paused/<run_id>`, and cleans `syrah`.
    let run_id = "20261202-0001-saisonnier-force";
    run_git(&syrah_dir, &["checkout", "-b", "feat/saisonnier-dirty"]);
    run_git(
        &env.local_dir,
        &[
            "worktree",
            "lock",
            "--reason",
            &format!("saisonnier:{} (feat/saisonnier-dirty)", run_id),
            syrah_dir.to_str().unwrap(),
        ],
    );
    let mut worker_child = std::process::Command::new("sleep")
        .arg("30")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let worker_pid = worker_child.id();
    let reaper = std::thread::spawn(move || {
        let _ = worker_child.wait();
    });
    let runs_dir = env.local_dir.join(".git/vignoble/runs");
    fs::create_dir_all(&runs_dir).unwrap();
    fs::write(
        runs_dir.join(format!("{}.json", run_id)),
        format!(
            r#"{{"schema_version":1,"run_id":"{}","status":"running","pid":{}}}"#,
            run_id, worker_pid
        ),
    )
    .unwrap();
    fs::write(syrah_dir.join("README.md"), "saisonnier tracked edit\n").unwrap();
    fs::write(syrah_dir.join("staged.txt"), "saisonnier staged\n").unwrap();
    run_git(&syrah_dir, &["add", "staged.txt"]);
    fs::write(syrah_dir.join("untracked.txt"), "saisonnier untracked\n").unwrap();

    env.cmd()
        .args(["release", "-f", "--no-tick", "syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Released worktree syrah"));
    reaper.join().unwrap();
    assert!(!cli_core::is_pid_alive(worker_pid));

    let syrah_status = run_git(&syrah_dir, &["status", "--porcelain"]);
    assert!(syrah_status.is_empty(), "expected syrah to be clean");
    assert_eq!(
        run_git(&syrah_dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "HEAD"
    );
    let paused_ref = format!("refs/vignoble/paused/{}", run_id);
    let stash_sha = run_git(&env.local_dir, &["rev-parse", "--verify", &paused_ref]);
    assert!(!stash_sha.is_empty());
    let stash_stat = run_git(&env.local_dir, &["show", "--format=", "--stat", &stash_sha]);
    assert!(stash_stat.contains("README.md"));
    assert!(stash_stat.contains("staged.txt"));
    assert!(stash_stat.contains("untracked.txt"));

    // 2. Manual (non-saisonnier) dirty worktree:
    //    `cep release -f merlot` stashes changes to `refs/stash` without leaking `refs/vignoble/paused/*`.
    env.cmd()
        .args(["claim", "merlot", "-b", "feat/manual-dirty", "-m", "manual"])
        .assert()
        .success();
    fs::write(merlot_dir.join("README.md"), "manual tracked edit\n").unwrap();
    fs::write(merlot_dir.join("manual-new.txt"), "manual untracked\n").unwrap();

    env.cmd()
        .args(["release", "-f", "--no-tick", "merlot"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Released worktree merlot"));

    let merlot_status = run_git(&merlot_dir, &["status", "--porcelain"]);
    assert!(merlot_status.is_empty(), "expected merlot to be clean");
    let stash_list = run_git(&env.local_dir, &["stash", "list"]);
    assert!(stash_list.contains("cep-release:merlot"));
    let paused_refs = run_git(
        &env.local_dir,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/vignoble/paused",
        ],
    );
    assert_eq!(paused_refs.trim(), paused_ref);
}

#[test]
fn test_cep_release_force_keep_branch_preserves_working_tree() {
    let env = TestGitEnv::setup();
    env.cmd().args(["create", "syrah"]).assert().success();
    let syrah_dir = env._tmp.path().join("my-repo-worktrees").join("syrah");

    let run_id = "20261202-0002-keep-branch";
    run_git(&syrah_dir, &["checkout", "-b", "feat/keep-dirty"]);
    run_git(
        &env.local_dir,
        &[
            "worktree",
            "lock",
            "--reason",
            &format!("saisonnier:{} (feat/keep-dirty)", run_id),
            syrah_dir.to_str().unwrap(),
        ],
    );
    fs::write(syrah_dir.join("README.md"), "keep dirty edit\n").unwrap();
    fs::write(syrah_dir.join("keep-untracked.txt"), "keep untracked\n").unwrap();

    env.cmd()
        .args(["release", "-f", "--keep-branch", "--no-tick", "syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Released worktree syrah"));

    assert_eq!(
        run_git(&syrah_dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "feat/keep-dirty"
    );
    assert_eq!(
        fs::read_to_string(syrah_dir.join("README.md")).unwrap(),
        "keep dirty edit\n"
    );
    assert_eq!(
        fs::read_to_string(syrah_dir.join("keep-untracked.txt")).unwrap(),
        "keep untracked\n"
    );
    let paused_refs = run_git(
        &env.local_dir,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/vignoble/paused",
        ],
    );
    assert!(paused_refs.trim().is_empty());

    // If a live saisonnier worker ignores SIGTERM past the 2-second poll window,
    // `cep release -f` bails rather than snapshotting or detaching under the live process.
    let stubborn_run_id = "20261202-0003-stubborn-worker";
    run_git(
        &env.local_dir,
        &[
            "worktree",
            "lock",
            "--reason",
            &format!("saisonnier:{} (feat/keep-dirty)", stubborn_run_id),
            syrah_dir.to_str().unwrap(),
        ],
    );
    let mut stubborn_child = std::process::Command::new("sh")
        .args(["-c", "trap '' TERM; sleep 30"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let stubborn_pid = stubborn_child.id();
    std::thread::sleep(std::time::Duration::from_millis(100));
    let runs_dir = env.local_dir.join(".git/vignoble/runs");
    fs::create_dir_all(&runs_dir).unwrap();
    fs::write(
        runs_dir.join(format!("{}.json", stubborn_run_id)),
        format!(
            r#"{{"schema_version":1,"run_id":"{}","status":"running","pid":{}}}"#,
            stubborn_run_id, stubborn_pid
        ),
    )
    .unwrap();

    env.cmd()
        .args(["release", "-f", "--no-tick", "syrah"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "still has a live saisonnier worker",
        ));

    let _ = stubborn_child.kill();
    let _ = stubborn_child.wait();
    assert_eq!(
        fs::read_to_string(syrah_dir.join("README.md")).unwrap(),
        "keep dirty edit\n"
    );
}
