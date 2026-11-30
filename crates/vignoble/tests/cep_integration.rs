use assert_cmd::Command;
use cep::names::CEPAGES;
use predicates::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use tempfile::{tempdir, TempDir};

struct TestGitEnv {
    _tmp: TempDir,
    local_dir: PathBuf,
    cep_bin: PathBuf,
}

fn run_git(cwd: &Path, args: &[&str]) -> String {
    let output = StdCommand::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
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

fn commit_file(cwd: &Path, filename: &str, content: &str, message: &str) {
    fs::write(cwd.join(filename), content).unwrap();
    run_git(cwd, &["add", filename]);
    run_git(cwd, &["commit", "-m", message]);
}

impl TestGitEnv {
    fn setup() -> Self {
        let tmp = tempdir().unwrap();
        let remote_dir = tmp.path().join("remote.git");
        let local_dir = tmp.path().join("my-repo");
        let bin_dir = tmp.path().join("bin");

        fs::create_dir_all(&remote_dir).unwrap();
        fs::create_dir_all(&local_dir).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();

        let vignoble_src = assert_cmd::cargo::cargo_bin!("vignoble");
        let cep_bin = bin_dir.join(format!("cep{}", std::env::consts::EXE_SUFFIX));
        #[cfg(unix)]
        std::os::unix::fs::symlink(vignoble_src, &cep_bin).unwrap();
        #[cfg(windows)]
        fs::copy(vignoble_src, &cep_bin).unwrap();

        run_git(&remote_dir, &["init", "--bare", "--initial-branch=main"]);
        run_git(&local_dir, &["init", "--initial-branch=main"]);
        run_git(
            &local_dir,
            &["remote", "add", "origin", remote_dir.to_str().unwrap()],
        );

        commit_file(&local_dir, "README.md", "initial\n", "Initial commit");
        run_git(&local_dir, &["push", "-u", "origin", "main"]);

        Self {
            _tmp: tmp,
            local_dir,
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

    let symbolic = StdCommand::new("git")
        .args(["-C", wt_dir.to_str().unwrap(), "symbolic-ref", "-q", "HEAD"])
        .output()
        .unwrap();
    assert!(!symbolic.status.success(), "expected detached HEAD");

    let branch_check = StdCommand::new("git")
        .args([
            "-C",
            env.local_dir.to_str().unwrap(),
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{}", wt_name),
        ])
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
    let upstream_check = StdCommand::new("git")
        .args([
            "-C",
            syrah_path.to_str().unwrap(),
            "rev-parse",
            "--abbrev-ref",
            "feat/from-fresh-main@{upstream}",
        ])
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
        ("detach", vec!["detach", "syrah"]),
        ("release", vec!["release", "syrah"]),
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
