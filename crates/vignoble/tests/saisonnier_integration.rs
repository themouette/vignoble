mod common;

use assert_cmd::Command;
use common::{run_git, FakeTmux, TestGitRepo};
use git_core::{
    worktree::{
        add_worktree_detached, get_agent_marker, list_worktrees, lock_worktree, set_agent_marker,
        worktree_head_sha,
    },
    GitRunner, WorktreeHead,
};
use predicates::prelude::*;
use saisonnier::store::{RunReceipt, RunStatus, VignobleStore, SCHEMA_VERSION};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;

static NEXT_TMUX_SOCKET_ID: AtomicUsize = AtomicUsize::new(1);

struct TestEnv {
    _tmp: TempDir,
    repo_dir: PathBuf,
    saisonnier_bin: PathBuf,
    tmux_socket: String,
}

impl TestEnv {
    fn setup(ceps: &[&str]) -> Self {
        let repo = TestGitRepo::new("my-repo");
        let repo_dir = repo.local_dir.clone();

        let git = GitRunner::new(&repo_dir, false);
        let pool_dir = repo.tmp.path().join("my-repo-worktrees");
        fs::create_dir_all(&pool_dir).unwrap();
        for name in ceps {
            let wt_path = pool_dir.join(name);
            add_worktree_detached(&git, &wt_path, Some("origin/main")).unwrap();
        }

        let saisonnier_bin = repo.link_subtool("saisonnier");
        repo.link_subtool("cep");
        repo.link_subtool("vignoble");

        let tmux_socket = format!(
            "vignoble-test-{}-{}",
            std::process::id(),
            NEXT_TMUX_SOCKET_ID.fetch_add(1, Ordering::Relaxed)
        );

        Self {
            _tmp: repo.tmp,
            repo_dir,
            saisonnier_bin,
            tmux_socket,
        }
    }

    fn cep_cmd(&self) -> Command {
        let cep_bin = self
            .saisonnier_bin
            .parent()
            .unwrap()
            .join(format!("cep{}", std::env::consts::EXE_SUFFIX));
        let mut cmd = Command::new(cep_bin);
        cmd.current_dir(&self.repo_dir);
        cmd.env("HOME", self._tmp.path());
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
        cmd.env("VIGNOBLE_TMUX_SOCKET", &self.tmux_socket);
        cmd.env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("VIBE_HOME")
            .env_remove("VIGNOBLE_SAISONNIER")
            .env_remove("VIGNOBLE_SAISONNIER_INTERNAL")
            .env_remove("SAISONNIER_RUNNER")
            .env_remove("SAISONNIER_MODEL");
        cmd
    }

    fn write_config(&self, toml_content: &str) {
        fs::write(self.repo_dir.join(".vignoble.toml"), toml_content).unwrap();
    }

    fn cmd(&self) -> Command {
        self.cmd_in(&self.repo_dir)
    }

    fn fake_tmux(&self) -> FakeTmux {
        FakeTmux::new(self._tmp.path())
    }

    fn cmd_with_tmux(&self, fake_tmux: &FakeTmux) -> Command {
        let mut cmd = self.cmd();
        cmd.env("PATH", fake_tmux.path_env());
        cmd
    }

    fn vignoble_cmd(&self) -> Command {
        let vignoble_bin = self
            .saisonnier_bin
            .parent()
            .unwrap()
            .join(format!("vignoble{}", std::env::consts::EXE_SUFFIX));
        let mut cmd = Command::new(vignoble_bin);
        cmd.current_dir(&self.repo_dir);
        cmd.env("HOME", self._tmp.path());
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
        cmd.env("VIGNOBLE_TMUX_SOCKET", &self.tmux_socket);
        cmd.env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("VIBE_HOME")
            .env_remove("VIGNOBLE_SAISONNIER")
            .env_remove("VIGNOBLE_SAISONNIER_INTERNAL")
            .env_remove("SAISONNIER_RUNNER")
            .env_remove("SAISONNIER_MODEL");
        cmd
    }

    fn cmd_in(&self, dir: &Path) -> Command {
        let mut cmd = Command::new(&self.saisonnier_bin);
        cmd.current_dir(dir);
        cmd.env("HOME", self._tmp.path());
        cmd.env("GIT_CONFIG_NOSYSTEM", "1");
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
        cmd.env("VIGNOBLE_TMUX_SOCKET", &self.tmux_socket);
        cmd.env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("PI_CODING_AGENT_DIR")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("VIBE_HOME")
            .env_remove("VIGNOBLE_SAISONNIER")
            .env_remove("VIGNOBLE_SAISONNIER_INTERNAL")
            .env_remove("SAISONNIER_RUNNER")
            .env_remove("SAISONNIER_MODEL");
        cmd
    }

    fn kill_tmux_server(&self) {
        let _ = StdCommand::new("tmux")
            .env_remove("TMUX")
            .args(["-L", &self.tmux_socket, "kill-server"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    fn git(&self) -> GitRunner {
        GitRunner::new(&self.repo_dir, false)
    }

    fn store(&self) -> VignobleStore {
        let common = self.git().git_common_dir().unwrap();
        VignobleStore::from_git_common_dir(&common)
    }

    fn cep_path(&self, name: &str) -> PathBuf {
        self._tmp.path().join("my-repo-worktrees").join(name)
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        self.kill_tmux_server();
    }
}

#[test]
fn test_clean_run_commits_auto_releases_and_drains_next_queued_task() {
    let env = TestEnv::setup(&["syrah"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"
branch_template = "auto/{slug}-{run_id}"

[saisonnier.profiles.worker]
run = '''
set -eu
test "$VIGNOBLE_SAISONNIER" = "1"
test -f "$SAISONNIER_PROMPT_FILE"
echo "starting run $SAISONNIER_RUN_ID"
echo "prompt: $SAISONNIER_PROMPT" > work-$SAISONNIER_RUN_ID.txt
echo "{\"event\":\"done\"}" > "{session_path}"
git add work-$SAISONNIER_RUN_ID.txt
git commit -m "Commit for $SAISONNIER_RUN_ID"
echo "finished $SAISONNIER_RUN_ID"
'''
resume = "echo resumed {session_path} {session_id}"
"#,
    );

    // Enqueue two tasks onto a single-cep pool without ticking yet.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/first-task",
            "Implement first feature",
        ])
        .assert()
        .success();

    env.cmd()
        .args(["enqueue", "--no-tick", "Add second feature"])
        .assert()
        .success();

    assert_eq!(env.store().list_tasks().unwrap().len(), 2);

    // Drain the queue inline: task 1 commits & auto-releases syrah, which immediately picks up task 2.
    env.cmd().args(["tick", "--inline"]).assert().success();

    assert!(
        env.store().list_tasks().unwrap().is_empty(),
        "expected queue to be completely drained"
    );

    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 2);
    for r in &receipts {
        assert_eq!(r.status, RunStatus::Completed);
        assert_eq!(r.exit_code, Some(0));
        assert_eq!(r.cep, "syrah");
        assert!(r.end_sha.is_some());
        assert_ne!(Some(r.start_sha.as_str()), r.end_sha.as_deref());
        assert!(r.prompt_file.is_file());
        assert!(r.log_path.is_file());
        assert!(r.session_path.is_file());
        assert!(r.summary.as_deref().unwrap().contains("finished"));
    }

    let branches: Vec<&str> = receipts.iter().map(|r| r.branch.as_str()).collect();
    assert!(branches.contains(&"feat/first-task"));
    assert!(branches
        .iter()
        .any(|b| b.starts_with("auto/add-second-feature-")));

    // Verify syrah was auto-released (unlocked, detached, marker cleared).
    let worktrees = list_worktrees(&env.git()).unwrap();
    let syrah = worktrees.iter().find(|w| w.short_name == "syrah").unwrap();
    assert!(syrah.locked.is_none());
    assert_eq!(syrah.head, WorktreeHead::Detached);
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);
}

#[test]
fn test_zero_commit_run_auto_releases_cep_and_records_no_changes_receipt() {
    let env = TestEnv::setup(&["syrah"]);

    // Create a local branch `themouette/saisonnier` to verify that a branch_template
    // expanding to `themouette/saisonnier/{run_id}` rewrites the colliding `/` to `-`.
    run_git(&env.repo_dir, &["branch", "themouette/saisonnier"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "thinker"
branch_template = "themouette/saisonnier/{run_id}"

[saisonnier.profiles.thinker]
run = '''
echo "Need clarification from user"
exit 0
'''
resume = "echo resume {session_id}"
"#,
    );

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "Investigate flaky test"])
        .assert()
        .success();

    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 1);
    let r = &receipts[0];
    assert_eq!(r.status, RunStatus::NoChanges);
    assert!(!r.seen, "finished run starts unseen");
    assert_eq!(r.exit_code, Some(0));
    assert_eq!(r.end_sha.as_deref(), Some(r.start_sha.as_str()));
    assert_eq!(r.branch, format!("themouette/saisonnier-{}", r.run_id));

    let worktrees = list_worktrees(&env.git()).unwrap();
    let syrah = worktrees.iter().find(|w| w.short_name == "syrah").unwrap();
    assert!(
        syrah.locked.is_none(),
        "expected syrah to be auto-released after clean zero-commit run"
    );
    assert_eq!(syrah.head, WorktreeHead::Detached);
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);

    // `saisonnier list` shows `no_changes` with the unread badge `✨` and `💬`.
    env.cmd()
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("✨"))
        .stdout(predicate::str::contains("💬"))
        .stdout(predicate::str::contains("no_changes"));

    // Inspecting marks the receipt as seen.
    env.cmd().args(["inspect", &r.run_id]).assert().success();
    let seen_receipt = env.store().read_receipt(&r.run_id).unwrap();
    assert!(seen_receipt.seen, "inspect marks finished receipt as seen");

    env.cmd()
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("✨").not());
}

#[test]
fn test_failed_and_dirty_runs_preserve_ceps_and_halt_queue_when_pool_full() {
    let env = TestEnv::setup(&["syrah", "merlot"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "failer"

[saisonnier.profiles.failer]
run = '''
echo "boom on stderr" >&2
exit 2
'''

[saisonnier.profiles.dirty]
run = '''
echo "uncommitted work" > leftover.txt
echo "done without committing"
exit 0
'''

[saisonnier.profiles.rebase_stuck]
run = '''
git_dir="$(git rev-parse --git-dir)"
mkdir -p "$git_dir/rebase-merge"
echo "uncommitted during rebase" > rebase-dirty.txt
exit 2
'''
"#,
    );

    // 1. Normal Failed (clean) and Dirty runs auto-stash uncommitted files and release their ceps,
    //    allowing the 3rd queued task to drain onto the released pool.
    env.cmd()
        .args(["enqueue", "--no-tick", "--profile", "failer", "Task 1 fail"])
        .assert()
        .success();
    env.cmd()
        .args(["enqueue", "--no-tick", "--profile", "dirty", "Task 2 dirty"])
        .assert()
        .success();
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--profile",
            "failer",
            "Task 3 drained after auto-release",
        ])
        .assert()
        .success();

    env.cmd().args(["tick", "--inline"]).assert().success();

    assert!(
        env.store().list_tasks().unwrap().is_empty(),
        "normal failed and dirty runs auto-release their ceps so Task 3 drains"
    );

    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 3);
    assert_eq!(
        receipts
            .iter()
            .filter(|r| r.status == RunStatus::Failed && r.exit_code == Some(2))
            .count(),
        2
    );
    let dirty_receipt = receipts
        .iter()
        .find(|r| r.status == RunStatus::Dirty && r.exit_code == Some(0))
        .expect("dirty receipt must exist");
    assert!(
        dirty_receipt.paused_stash_sha.is_some(),
        "dirty run must snapshot uncommitted changes into paused_stash_sha"
    );

    let worktrees = list_worktrees(&env.git()).unwrap();
    assert_eq!(worktrees.len(), 3);
    for name in ["syrah", "merlot"] {
        let wt = worktrees.iter().find(|w| w.short_name == name).unwrap();
        assert!(wt.locked.is_none());
        assert_eq!(get_agent_marker(&env.git(), name), None);
    }

    // 2. When a snapshot cannot be taken (active interactive rebase), the ceps remain locked with ⚠️
    //    and halt the queue when the pool is full.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--profile",
            "rebase_stuck",
            "Task 4 stuck rebase 1",
        ])
        .assert()
        .success();
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--profile",
            "rebase_stuck",
            "Task 5 stuck rebase 2",
        ])
        .assert()
        .success();
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--profile",
            "failer",
            "Task 6 blocked",
        ])
        .assert()
        .success();

    env.cmd().args(["tick", "--inline"]).assert().success();

    let remaining = env.store().list_tasks().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].prompt, "Task 6 blocked");

    let worktrees = list_worktrees(&env.git()).unwrap();
    for name in ["syrah", "merlot"] {
        let wt = worktrees.iter().find(|w| w.short_name == name).unwrap();
        assert!(wt.locked.is_some());
        assert_eq!(get_agent_marker(&env.git(), name).as_deref(), Some("⚠️"));
    }

    // Verify `saisonnier list --json` output structure.
    let list_out = env
        .cmd()
        .args(["list", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json: Value = serde_json::from_slice(&list_out).unwrap();
    assert_eq!(json["queued"].as_array().unwrap().len(), 1);
    assert_eq!(json["active"].as_array().unwrap().len(), 0);
    assert_eq!(json["recent"].as_array().unwrap().len(), 5);
}

#[test]
fn test_list_inspect_cancel_and_crash_reconciliation() {
    let env = TestEnv::setup(&["syrah"]);
    env.write_config(
        r#"
[saisonnier]
default_profile = "logger"

[saisonnier.profiles.logger]
run = '''
echo "hello" > out.txt
git add out.txt
git commit -q -m "add out"
echo "line 1"
echo "[bash] git commit -m add out"
echo "line 3"
echo "line 4"
'''
"#,
    );

    // 1. Enqueue without tick, inspect queued task, then cancel it.
    env.cmd()
        .args(["enqueue", "--no-tick", "Queued task to cancel"])
        .assert()
        .success();

    let queued = env.store().list_tasks().unwrap();
    assert_eq!(queued.len(), 1);
    let task_id = queued[0].task_id.clone();

    env.cmd()
        .args(["inspect", &task_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Queued task to cancel"))
        .stdout(predicate::str::contains("queued"));

    env.cmd()
        .args(["cancel", &task_id])
        .assert()
        .success()
        .stdout(predicate::str::contains(&task_id));
    assert!(env.store().list_tasks().unwrap().is_empty());

    // 2. Run a completed task and inspect receipt + tail lines.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "Write output file"])
        .assert()
        .success();
    let run_id = env.store().list_receipts().unwrap()[0].run_id.clone();

    env.cmd()
        .args(["inspect", &run_id, "-n", "2"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&run_id))
        .stdout(predicate::str::contains("Write output file"))
        .stdout(predicate::str::contains(
            "  Summary:     line 3\n               line 4",
        ))
        .stdout(predicate::str::contains("line 3"))
        .stdout(predicate::str::contains("line 4"))
        .stdout(predicate::str::contains("line 1").not());

    // 3. Crash reconciliation: a running receipt with a dead tmux session becomes `crashed` + ⚠️ when it owns the cep,
    //    and leaves the cep marker untouched when the cep is not owned by the crashed run.
    let unowned_crashed_id = "20261127-000001-unowned".to_string();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();
    let unowned_crashed_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: unowned_crashed_id.clone(),
        task_id: "20261127-000000-unowned".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "saisonnier/unowned-dead".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: "0000000000000000000000000000000000000000".to_string(),
        end_sha: None,
        profile: "logger".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&unowned_crashed_id),
        log_path: env.store().log_path(&unowned_crashed_id),
        session_path: env.store().session_path(&unowned_crashed_id),
        session_id: "00000000-0000-4000-8000-000000000090".to_string(),
        tmux_session: "nonexistent-vignoble-unowned-session/syrah".to_string(),
        pid: None,
        started_at: "2026-11-27T00:00:01Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&unowned_crashed_receipt).unwrap();
    env.cmd().args(["list"]).assert().success();
    assert_eq!(
        env.store()
            .read_receipt(&unowned_crashed_id)
            .unwrap()
            .status,
        RunStatus::Crashed
    );
    assert_eq!(
        get_agent_marker(&env.git(), "syrah").as_deref(),
        Some("🤖"),
        "expected crashed unowned receipt not to overwrite syrah's marker"
    );

    let crashed_run_id = "20261127-000001-dead01".to_string();
    lock_worktree(
        &env.git(),
        &env.cep_path("syrah"),
        Some(&format!("saisonnier:{} (saisonnier/dead)", crashed_run_id)),
    )
    .unwrap();
    let crashed_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: crashed_run_id.clone(),
        task_id: "20261127-000000-dead00".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "saisonnier/dead".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: "0000000000000000000000000000000000000000".to_string(),
        end_sha: None,
        profile: "logger".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&crashed_run_id),
        log_path: env.store().log_path(&crashed_run_id),
        session_path: env.store().session_path(&crashed_run_id),
        session_id: "00000000-0000-4000-8000-000000000001".to_string(),
        tmux_session: "nonexistent-vignoble-test-session/syrah".to_string(),
        pid: None,
        started_at: "2026-11-27T00:00:01Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&crashed_receipt).unwrap();

    env.cmd()
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("crashed"))
        .stdout(predicate::str::contains(&crashed_run_id));

    let updated = env.store().read_receipt(&crashed_run_id).unwrap();
    assert_eq!(updated.status, RunStatus::Crashed);
    assert!(updated.finished_at.is_some());
    assert_eq!(get_agent_marker(&env.git(), "syrah").as_deref(), Some("⚠️"));
    git_core::worktree::unlock_worktree(&env.git(), &env.cep_path("syrah")).unwrap();

    // 4. Crash reconciliation on a clean zero-commit run auto-releases the owned cep and clears marker.
    let clean_crashed_id = "20261127-000001-dead02".to_string();
    let syrah_sha = worktree_head_sha(&env.git(), &env.cep_path("syrah")).unwrap();
    run_git(
        &env.cep_path("syrah"),
        &["checkout", "-b", "saisonnier/clean-crash"],
    );
    lock_worktree(
        &env.git(),
        &env.cep_path("syrah"),
        Some(&format!(
            "saisonnier:{} (saisonnier/clean-crash)",
            clean_crashed_id
        )),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();
    let clean_crashed_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: clean_crashed_id.clone(),
        task_id: "20261127-000001-dead02-task".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "saisonnier/clean-crash".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: syrah_sha,
        end_sha: None,
        profile: "logger".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&clean_crashed_id),
        log_path: env.store().log_path(&clean_crashed_id),
        session_path: env.store().session_path(&clean_crashed_id),
        session_id: "00000000-0000-4000-8000-000000000003".to_string(),
        tmux_session: "nonexistent-vignoble-clean-crash-session/syrah".to_string(),
        pid: None,
        started_at: "2026-11-27T00:00:01Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&clean_crashed_receipt).unwrap();

    env.cmd().args(["list"]).assert().success();

    let reconciled_clean = env.store().read_receipt(&clean_crashed_id).unwrap();
    assert_eq!(reconciled_clean.status, RunStatus::Crashed);
    let syrah_after_clean_crash = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert!(
        syrah_after_clean_crash.locked.is_none(),
        "expected clean zero-commit crashed run to auto-release syrah"
    );
    assert_eq!(syrah_after_clean_crash.head, WorktreeHead::Detached);
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);

    // 5. Cancel a running inline receipt with `--release` on a clean worktree.
    let mut dummy_worker = StdCommand::new("sleep")
        .arg("60")
        .spawn()
        .expect("failed to spawn sleep worker");
    let active_run_id = "20261127-000002-live01".to_string();
    lock_worktree(
        &env.git(),
        &env.cep_path("syrah"),
        Some(&format!("saisonnier:{} (saisonnier/live)", active_run_id)),
    )
    .unwrap();
    let active_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: active_run_id.clone(),
        task_id: "20261127-000002-live00".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "saisonnier/live".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: "0000000000000000000000000000000000000000".to_string(),
        end_sha: None,
        profile: "logger".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&active_run_id),
        log_path: env.store().log_path(&active_run_id),
        session_path: env.store().session_path(&active_run_id),
        session_id: "00000000-0000-4000-8000-000000000002".to_string(),
        tmux_session: String::new(),
        pid: Some(dummy_worker.id()),
        started_at: "2026-11-27T00:00:02Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&active_receipt).unwrap();

    env.cmd()
        .args(["cancel", "--release", &active_run_id])
        .assert()
        .success();

    let worker_status = dummy_worker.wait().unwrap();
    assert!(!worker_status.success());

    let cancelled = env.store().read_receipt(&active_run_id).unwrap();
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    let syrah = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert!(syrah.locked.is_none());
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);
}

#[test]
fn test_resume_reuses_claimed_cep_and_claims_free_cep_after_auto_release() {
    let env = TestEnv::setup(&["syrah"]);
    let marker_file = env._tmp.path().join("resume-out.txt");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "noop"

[saisonnier.profiles.noop]
run = "echo nothing committed"
resume = "printf '%s|%s|%s\n' '{{cep}}' '{{branch}}' '{{session_id}}' > '{}'"

[saisonnier.profiles.committer]
run = '''
echo "ok" > done.txt
git add done.txt
git commit -m "done"
'''
resume = "printf '%s|%s|%s\n' '{{cep}}' '{{branch}}' '{{session_id}}' > '{}'"
"#,
        marker_file.display(),
        marker_file.display(),
    ));

    // Case 1: zero-commit no_changes run auto-releases syrah; resume claims syrah and checks out its branch.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "-b", "feat/needs-input", "Ask question"])
        .assert()
        .success();
    let noop_run = env.store().list_receipts().unwrap()[0].clone();
    assert_eq!(noop_run.status, RunStatus::NoChanges);
    assert!(!noop_run.seen);

    env.cmd()
        .args(["resume", "--inline", &noop_run.run_id])
        .assert()
        .success();
    assert!(env.store().read_receipt(&noop_run.run_id).unwrap().seen);
    let resume_output = fs::read_to_string(&marker_file).unwrap();
    assert_eq!(
        resume_output.trim(),
        format!("syrah|feat/needs-input|{}", noop_run.session_id)
    );

    let syrah_after_case_1 = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert!(syrah_after_case_1.locked.is_none());
    assert_eq!(syrah_after_case_1.head, WorktreeHead::Detached);
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);

    // Case 2: completed run auto-releases syrah; resume claims free syrah, checks out its branch, and auto-releases on clean exit.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "--profile",
            "committer",
            "-b",
            "feat/completed-work",
            "Complete work",
        ])
        .assert()
        .success();
    let completed_run = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/completed-work")
        .unwrap();
    assert_eq!(completed_run.status, RunStatus::Completed);

    env.cmd()
        .args(["resume", "--inline", &completed_run.run_id])
        .assert()
        .success();
    let resume_output_2 = fs::read_to_string(&marker_file).unwrap();
    assert_eq!(
        resume_output_2.trim(),
        format!("syrah|feat/completed-work|{}", completed_run.session_id)
    );

    let syrah_after_case_2 = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert!(syrah_after_case_2.locked.is_none());
    assert_eq!(syrah_after_case_2.head, WorktreeHead::Detached);
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);
}

#[test]
fn test_enqueue_supports_file_and_piped_stdin_and_works_from_linked_worktree() {
    let env = TestEnv::setup(&["syrah"]);
    env.write_config(
        r#"
[saisonnier]
default_profile = "pi"
"#,
    );

    let prompt_path = env._tmp.path().join("task.md");
    fs::write(&prompt_path, "Prompt loaded from file\nSecond line\n").unwrap();

    env.cmd()
        .args(["enqueue", "--no-tick", "-f", prompt_path.to_str().unwrap()])
        .assert()
        .success();

    env.cmd_in(&env.cep_path("syrah"))
        .args(["enqueue", "--no-tick"])
        .write_stdin("Prompt piped via stdin from worktree\n")
        .assert()
        .success();

    let tasks = env.store().list_tasks().unwrap();
    assert_eq!(tasks.len(), 2);
    assert!(tasks[0].prompt.contains("Prompt loaded from file"));
    assert!(tasks[1]
        .prompt
        .contains("Prompt piped via stdin from worktree"));
}

#[test]
fn test_edit_logs_clean_and_grouped_help() {
    let env = TestEnv::setup(&["syrah"]);
    env.write_config(
        r#"
[saisonnier]
default_profile = "noop"

[saisonnier.profiles.noop]
run = 'echo "line 1"; echo "line 2"; echo "line 3"'

[saisonnier.profiles.committer]
run = 'echo "$SAISONNIER_PROMPT" > out.txt && git add out.txt && git commit -m "Commit from saisonnier"'
"#,
    );

    // 1. Grouped help displays both sections, output format + symbols, and hides internal exec.
    env.cmd()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Task & Queue Management:"))
        .stdout(predicate::str::contains("Worker & Run Execution:"))
        .stdout(predicate::str::contains(
            "Output format (`saisonnier list`):",
        ))
        .stdout(predicate::str::contains("Meaning of the symbols:"))
        .stdout(predicate::str::contains("exec").not());

    // 2. Enqueue two tasks without ticking, then edit the second task via flags and $EDITOR.
    env.cmd()
        .args(["enqueue", "--no-tick", "-b", "feat/noop", "First noop task"])
        .assert()
        .success();
    env.cmd()
        .args(["enqueue", "--no-tick", "Initial second prompt"])
        .assert()
        .success();

    let tasks = env.store().list_tasks().unwrap();
    assert_eq!(tasks.len(), 2);
    let second_id = tasks[1].task_id.clone();

    env.cmd()
        .args([
            "edit",
            &second_id,
            "-b",
            "feat/edited-branch",
            "--profile",
            "committer",
            "-p",
            "Updated via flags",
        ])
        .assert()
        .success();

    let edited = env.store().find_task(&second_id).unwrap().unwrap();
    assert_eq!(edited.branch.as_deref(), Some("feat/edited-branch"));
    assert_eq!(edited.profile.as_deref(), Some("committer"));
    assert_eq!(edited.prompt, "Updated via flags");

    // Editing with an unknown profile fails with a clear message.
    env.cmd()
        .args(["edit", &second_id, "--profile", "nonexistent-profile"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Unknown profile 'nonexistent-profile'",
        ));

    // Edit via $EDITOR script.
    let editor_script = env._tmp.path().join("fake-editor.sh");
    fs::write(
        &editor_script,
        "#!/bin/sh\necho 'Edited by fake EDITOR' > \"$1\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&editor_script).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&editor_script, perms).unwrap();
    }

    env.cmd()
        .env("EDITOR", &editor_script)
        .env_remove("VISUAL")
        .args(["edit", &second_id])
        .assert()
        .success();

    let edited_by_editor = env.store().find_task(&second_id).unwrap().unwrap();
    assert_eq!(edited_by_editor.prompt.trim(), "Edited by fake EDITOR");

    // 3. Run tick: first task (noop) runs on syrah, finishes with no_changes (💬), auto-releases syrah,
    //    and immediately drains the second edited task!
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["tick"])
        .assert()
        .success();

    assert!(env.store().list_tasks().unwrap().is_empty());

    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 2);
    let noop_run = receipts
        .iter()
        .find(|r| r.branch == "feat/noop")
        .unwrap()
        .clone();
    assert_eq!(noop_run.status, RunStatus::NoChanges);
    assert!(!noop_run.seen);

    // 4. `saisonnier logs` prints full log or last N lines, marks receipt as seen, renders Markdown when colors are forced, and preserves raw output with `--raw`.
    env.cmd()
        .args(["logs", &noop_run.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("line 1\nline 2\nline 3"));
    assert!(env.store().read_receipt(&noop_run.run_id).unwrap().seen);

    env.cmd()
        .args(["logs", "-n", "1", &noop_run.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("line 1").not())
        .stdout(predicate::str::contains("line 3"));

    fs::write(
        &noop_run.log_path,
        "## Review Summary\n- **Status**: `ready`\n",
    )
    .unwrap();

    env.cmd()
        .env("CLICOLOR_FORCE", "1")
        .args(["logs", &noop_run.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Review Summary"))
        .stdout(predicate::str::contains("\x1b["));

    env.cmd()
        .env("CLICOLOR_FORCE", "1")
        .args(["logs", "--raw", &noop_run.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "## Review Summary\n- **Status**: `ready`\n",
        ))
        .stdout(predicate::str::contains("\x1b[").not());

    // 5. `saisonnier clean <run-id>` removes the no_changes receipt while keeping the completed receipt.
    env.cmd()
        .args(["clean", &noop_run.run_id])
        .assert()
        .success();

    assert!(env
        .store()
        .find_receipt(&noop_run.run_id)
        .unwrap()
        .is_none());

    let remaining_receipts = env.store().list_receipts().unwrap();
    assert_eq!(remaining_receipts.len(), 1);
    assert_eq!(remaining_receipts[0].branch, "feat/edited-branch");
    assert_eq!(remaining_receipts[0].status, RunStatus::Completed);
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);
}

#[test]
fn test_model_resolution_across_config_queue_and_cli_overrides() {
    let env = TestEnv::setup(&["syrah"]);
    let resume_marker = env._tmp.path().join("resume-model.txt");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "worker"
default_model = "config-default-model"

[saisonnier.profiles.worker]
run = 'echo "model=$SAISONNIER_MODEL placeholder={{model}}"'
resume = "printf '%s|%s\n' \"$SAISONNIER_MODEL\" '{{model}}' > '{}'"
"#,
        resume_marker.display(),
    ));

    // 1. No CLI model -> uses `[saisonnier].default_model`.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "-b", "feat/default-model", "Use config default"])
        .assert()
        .success();

    let run1 = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/default-model")
        .unwrap();
    assert_eq!(run1.model.as_deref(), Some("config-default-model"));
    let log1 = fs::read_to_string(&run1.log_path).unwrap();
    assert!(log1.contains("model=config-default-model placeholder=config-default-model"));

    // 2. Queued task override via `enqueue -m` -> updated via `edit -m` -> overridden at launch by `tick -m`.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/override-model",
            "-m",
            "queued-model-v1",
            "Test model overrides",
        ])
        .assert()
        .success();

    let queued = env.store().list_tasks().unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].model.as_deref(), Some("queued-model-v1"));
    let task_id = queued[0].task_id.clone();

    env.cmd()
        .args(["inspect", &task_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("queued-model-v1"));

    env.cmd()
        .args(["edit", &task_id, "-m", "queued-model-v2"])
        .assert()
        .success();
    assert_eq!(
        env.store()
            .find_task(&task_id)
            .unwrap()
            .unwrap()
            .model
            .as_deref(),
        Some("queued-model-v2")
    );

    // Command override at launch time via `tick -m tick-override-model`.
    env.cmd()
        .args(["tick", "--inline", "-m", "tick-override-model"])
        .assert()
        .success();

    let run2 = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/override-model")
        .unwrap();
    assert_eq!(run2.model.as_deref(), Some("tick-override-model"));
    let log2 = fs::read_to_string(&run2.log_path).unwrap();
    assert!(log2.contains("model=tick-override-model placeholder=tick-override-model"));

    // 3. `resume` uses the run receipt's model by default, and `resume -m` overrides it.
    env.cmd()
        .args(["resume", "--inline", &run2.run_id])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&resume_marker).unwrap().trim(),
        "tick-override-model|tick-override-model"
    );

    env.cmd()
        .args([
            "resume",
            "--inline",
            &run2.run_id,
            "-m",
            "resume-override-model",
        ])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&resume_marker).unwrap().trim(),
        "resume-override-model|resume-override-model"
    );
}

#[test]
fn test_clean_default_all_force_and_resume_across_different_cep() {
    let env = TestEnv::setup(&["syrah", "merlot"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "committer"

[saisonnier.profiles.committer]
run = '''
echo "committed" > committed.txt
git add committed.txt
git commit -m "Commit on syrah"
'''
resume = "true"

[saisonnier.profiles.dirty]
run = '''
git_dir="$(git rev-parse --git-dir)"
mkdir -p "$git_dir/rebase-merge"
echo "uncommitted" > dirty.txt
exit 0
'''
"#,
    );

    // 1. Run a completed task (claims first pool worktree and auto-releases it afterwards).
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "-b", "feat/completed", "Completed task"])
        .assert()
        .success();
    let completed_run = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/completed")
        .unwrap();
    assert_eq!(completed_run.status, RunStatus::Completed);
    let initial_cep = completed_run.cep.clone();
    let alternate_cep = if initial_cep == "syrah" {
        "merlot"
    } else {
        "syrah"
    };

    // 2. Run a dirty task with an active rebase that claims `initial_cep` and keeps it locked.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "--profile",
            "dirty",
            "-b",
            "feat/dirty",
            "Dirty task",
        ])
        .assert()
        .success();
    let dirty_run = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/dirty")
        .unwrap();
    assert_eq!(dirty_run.status, RunStatus::Dirty);
    assert_eq!(dirty_run.cep, initial_cep);

    // 3. When `initial_cep` is busy and `alternate_cep` is locked, `resume` fails with a busy-pool error.
    //    When `alternate_cep` is free, `resume` relocates to `alternate_cep` even if the original worktree is busy or missing.
    lock_worktree(&env.git(), &env.cep_path(alternate_cep), Some("busy-other")).unwrap();
    let expected_busy_err = format!(
        "Cannot resume '{}': worktree '{}' is currently claimed (saisonnier:{} (feat/dirty)) and no other free cep worktrees are available.",
        completed_run.run_id, initial_cep, dirty_run.run_id
    );
    env.cmd()
        .args(["resume", "--inline", &completed_run.run_id])
        .assert()
        .failure()
        .stderr(predicate::str::contains(&expected_busy_err));
    git_core::worktree::unlock_worktree(&env.git(), &env.cep_path(alternate_cep)).unwrap();

    env.cmd()
        .args(["resume", "--inline", &completed_run.run_id])
        .assert()
        .success();

    let missing_cep_run_id = "20261128-090001-missing".to_string();
    let missing_cep_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: missing_cep_run_id.clone(),
        task_id: "20261128-090000-missing".to_string(),
        title: None,
        cep: "chardonnay".to_string(),
        branch: "feat/completed".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: completed_run.start_sha.clone(),
        end_sha: completed_run.end_sha.clone(),
        profile: "committer".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&missing_cep_run_id),
        log_path: env.store().log_path(&missing_cep_run_id),
        session_path: env.store().session_path(&missing_cep_run_id),
        session_id: "00000000-0000-4000-8000-000000000088".to_string(),
        tmux_session: String::new(),
        pid: None,
        started_at: "2026-11-28T09:00:01Z".to_string(),
        finished_at: Some("2026-11-28T09:00:05Z".to_string()),
        exit_code: Some(0),
        status: RunStatus::Completed,
        summary: None,
        seen: true,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&missing_cep_receipt).unwrap();

    lock_worktree(&env.git(), &env.cep_path(alternate_cep), Some("busy-other")).unwrap();
    let expected_missing_err = format!(
        "Cannot resume '{}': worktree 'chardonnay' no longer exists and no free cep worktrees are available.",
        missing_cep_run_id
    );
    env.cmd()
        .args(["resume", "--inline", &missing_cep_run_id])
        .assert()
        .failure()
        .stderr(predicate::str::contains(&expected_missing_err));
    git_core::worktree::unlock_worktree(&env.git(), &env.cep_path(alternate_cep)).unwrap();

    env.cmd()
        .args(["resume", "--inline", &missing_cep_run_id])
        .assert()
        .success();
    let relocated_missing = env
        .store()
        .find_receipt(&missing_cep_run_id)
        .unwrap()
        .unwrap();
    assert_eq!(relocated_missing.cep, alternate_cep);
    env.store().remove_receipt(&missing_cep_run_id).unwrap();

    // Lock `alternate_cep` under `saisonnier:resume:<run_id>` to verify `clean` releases resume-locked worktrees too.
    run_git(
        &env.cep_path(alternate_cep),
        &["checkout", "feat/completed"],
    );
    lock_worktree(
        &env.git(),
        &env.cep_path(alternate_cep),
        Some(&format!(
            "saisonnier:resume:{} (feat/completed)",
            completed_run.run_id
        )),
    )
    .unwrap();

    // 4. Default `saisonnier clean` removes completed_run, releases `alternate_cep`, and leaves dirty_run untouched.
    env.cmd().args(["clean"]).assert().success();
    assert!(env
        .store()
        .find_receipt(&completed_run.run_id)
        .unwrap()
        .is_none());
    assert!(env
        .store()
        .find_receipt(&dirty_run.run_id)
        .unwrap()
        .is_some());
    let alternate_released = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == alternate_cep)
        .unwrap();
    assert!(alternate_released.locked.is_none());
    assert_eq!(alternate_released.head, WorktreeHead::Detached);

    // 5. `saisonnier clean --all` refuses to release dirty `initial_cep` without `--force`.
    env.cmd()
        .args(["clean", "--all"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("has uncommitted changes"));
    assert!(env
        .store()
        .find_receipt(&dirty_run.run_id)
        .unwrap()
        .is_some());

    // 6. `saisonnier clean --all --force` force-releases dirty `initial_cep`, clears ⚠️, and removes dirty_run.
    env.cmd()
        .args(["clean", "--all", "--force"])
        .assert()
        .success();
    assert!(env.store().list_receipts().unwrap().is_empty());
    let initial_released = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == initial_cep)
        .unwrap();
    assert!(initial_released.locked.is_none());
    assert_eq!(initial_released.head, WorktreeHead::Detached);
    assert_eq!(get_agent_marker(&env.git(), &initial_cep), None);
}

#[test]
fn test_resume_rejects_running_cancel_release_checks_lock_and_drains_queue_and_logs_follow() {
    let env = TestEnv::setup(&["syrah", "merlot"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
echo "queued task ran" > queued.txt
git add queued.txt
git commit -m "Commit from queued task"
'''
resume = "true"
"#,
    );

    // 1. Create an active `Running` receipt with a sleeping background child process.
    let mut sleeper_1 = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let active_run_id = "20261128-100001-active1".to_string();
    let syrah_sha = worktree_head_sha(&env.git(), &env.cep_path("syrah")).unwrap();
    run_git(
        &env.cep_path("syrah"),
        &["checkout", "-b", "saisonnier/active-run"],
    );
    lock_worktree(
        &env.git(),
        &env.cep_path("syrah"),
        Some(&format!(
            "saisonnier:{} (saisonnier/active-run)",
            active_run_id
        )),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();

    let active_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: active_run_id.clone(),
        task_id: "20261128-100000-task1".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "saisonnier/active-run".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: syrah_sha.clone(),
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&active_run_id),
        log_path: env.store().log_path(&active_run_id),
        session_path: env.store().session_path(&active_run_id),
        session_id: "00000000-0000-4000-8000-000000000010".to_string(),
        tmux_session: String::new(),
        pid: Some(sleeper_1.id()),
        started_at: "2026-11-28T10:00:01Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: true,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&active_receipt).unwrap();

    // `saisonnier resume` refuses to resume an active `Running` run.
    env.cmd()
        .args(["resume", &active_run_id])
        .assert()
        .failure()
        .stderr(predicate::str::contains("is still running"));

    // 2. Lock `merlot` under a different owner; `cancel --release` on a run claiming `merlot`
    //    must not unlock `merlot`, while `cancel --release` on `active_run_id` unlocks `syrah`
    //    and triggers `tick` to drain a queued task onto `syrah`.
    run_git(
        &env.cep_path("merlot"),
        &["checkout", "-b", "feat/manual-merlot"],
    );
    lock_worktree(
        &env.git(),
        &env.cep_path("merlot"),
        Some("manual-owner-lock"),
    )
    .unwrap();

    let mut sleeper_2 = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let unowned_run_id = "20261128-100002-unowned".to_string();
    let unowned_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: unowned_run_id.clone(),
        task_id: "20261128-100002-task2".to_string(),
        title: None,
        cep: "merlot".to_string(),
        branch: "saisonnier/unowned".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: syrah_sha,
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&unowned_run_id),
        log_path: env.store().log_path(&unowned_run_id),
        session_path: env.store().session_path(&unowned_run_id),
        session_id: "00000000-0000-4000-8000-000000000011".to_string(),
        tmux_session: String::new(),
        pid: Some(sleeper_2.id()),
        started_at: "2026-11-28T10:00:02Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&unowned_receipt).unwrap();

    env.cmd()
        .args(["cancel", "--release", &unowned_run_id])
        .assert()
        .success();
    let _ = sleeper_2.wait();

    // `merlot` keeps its `manual-owner-lock` and branch.
    let merlot_wt = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "merlot")
        .unwrap();
    assert_eq!(merlot_wt.locked.as_deref(), Some("manual-owner-lock"));
    assert_eq!(merlot_wt.branch_name(), Some("feat/manual-merlot"));

    // Enqueue a task while both ceps are locked (`syrah` by `active_run_id`, `merlot` manually).
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/drained-after-cancel",
            "Task drained after cancel release",
        ])
        .assert()
        .success();
    assert_eq!(env.store().list_tasks().unwrap().len(), 1);

    // `cancel --release` on `active_run_id` releases `syrah` and drains the queued task.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["cancel", "--release", &active_run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("released worktree"));
    let _ = sleeper_1.wait();

    assert!(env.store().list_tasks().unwrap().is_empty());
    let drained_receipt = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/drained-after-cancel")
        .unwrap();
    assert_eq!(drained_receipt.status, RunStatus::Completed);
    assert_eq!(drained_receipt.cep, "syrah");

    // 3. Corrupt JSON file in `queue/` and `runs/` is skipped with a warning instead of breaking commands.
    fs::write(env.store().queue_dir().join("corrupt.json"), "{not-json").unwrap();
    fs::write(env.store().runs_dir().join("corrupt.json"), "{not-json").unwrap();
    env.cmd()
        .args(["list"])
        .assert()
        .success()
        .stderr(predicate::str::contains("Warning: failed to parse"));
    fs::remove_file(env.store().queue_dir().join("corrupt.json")).unwrap();
    fs::remove_file(env.store().runs_dir().join("corrupt.json")).unwrap();

    // 4. `saisonnier logs --follow` streams appended bytes and exits 0 (`seen = true`) when status leaves `Running`.
    let follow_run_id = "20261128-100003-follow1".to_string();
    let follow_log_path = env.store().log_path(&follow_run_id);
    fs::write(&follow_log_path, "initial line\n").unwrap();
    let follow_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: follow_run_id.clone(),
        task_id: "20261128-100003-task3".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "saisonnier/follow".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: "0000000000000000000000000000000000000000".to_string(),
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&follow_run_id),
        log_path: follow_log_path.clone(),
        session_path: env.store().session_path(&follow_run_id),
        session_id: "00000000-0000-4000-8000-000000000012".to_string(),
        tmux_session: String::new(),
        pid: Some(std::process::id()),
        started_at: "2026-11-28T10:00:03Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&follow_receipt).unwrap();

    let store_for_thread = env.store();
    let follow_id_for_thread = follow_run_id.clone();
    let log_for_thread = follow_log_path.clone();
    let writer = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&log_for_thread)
            .unwrap();
        writeln!(f, "streamed line 2").unwrap();
        f.flush().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let mut current = store_for_thread
            .read_receipt(&follow_id_for_thread)
            .unwrap();
        current.status = RunStatus::Completed;
        current.finished_at = Some("2026-11-28T10:00:04Z".to_string());
        store_for_thread.write_receipt(&current).unwrap();
    });

    env.cmd()
        .args(["logs", "-f", "--raw", &follow_run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("initial line"))
        .stdout(predicate::str::contains("streamed line 2"));

    writer.join().unwrap();
    let final_follow = env.store().read_receipt(&follow_run_id).unwrap();
    assert!(final_follow.seen);

    // 5. When `.log` is empty while a run is in progress, `inspect`, `logs`, and `logs -f` read and tail `.session.jsonl`.
    let session_run_id = "20261128-100004-sess01".to_string();
    let session_log_path = env.store().log_path(&session_run_id);
    let session_jsonl_path = env.store().session_path(&session_run_id);
    fs::write(&session_log_path, "").unwrap();
    fs::write(
        &session_jsonl_path,
        concat!(
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"read","arguments":{"path":"Cargo.toml"}}]}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","name":"bash","arguments":{"command":"cargo check"}}]}}"#,
            "\n",
        ),
    )
    .unwrap();
    let session_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: session_run_id.clone(),
        task_id: "20261128-100004-task4".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "saisonnier/session-follow".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: "0000000000000000000000000000000000000000".to_string(),
        end_sha: None,
        profile: "pi".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&session_run_id),
        log_path: session_log_path.clone(),
        session_path: session_jsonl_path.clone(),
        session_id: "00000000-0000-4000-8000-000000000013".to_string(),
        tmux_session: String::new(),
        pid: Some(std::process::id()),
        started_at: "2026-11-28T10:00:05Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&session_receipt).unwrap();

    env.cmd()
        .args(["inspect", &session_run_id, "-n", "1"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[bash] cargo check"))
        .stdout(predicate::str::contains("(empty)").not());

    let mut follow_child = StdCommand::new(&env.saisonnier_bin)
        .args(["logs", "-f", "-n", "1", "--raw", &session_run_id])
        .current_dir(&env.repo_dir)
        .env("HOME", env._tmp.path())
        .env_remove("XDG_CONFIG_HOME")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    use std::io::{BufRead, BufReader, Read, Write};
    let mut stdout_reader = BufReader::new(follow_child.stdout.take().unwrap());
    let mut first_line = String::new();
    stdout_reader.read_line(&mut first_line).unwrap();
    assert_eq!(first_line, "[bash] cargo check\n");

    let mut f = fs::OpenOptions::new()
        .append(true)
        .open(&session_jsonl_path)
        .unwrap();
    writeln!(
        f,
        r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"Session finished cleanly."}}]}}}}"#
    )
    .unwrap();
    f.flush().unwrap();
    fs::write(&session_log_path, "Session finished cleanly.\n").unwrap();

    let mut second_line = String::new();
    stdout_reader.read_line(&mut second_line).unwrap();
    assert_eq!(second_line, "Session finished cleanly.\n");

    let mut current = env.store().read_receipt(&session_run_id).unwrap();
    current.status = RunStatus::Completed;
    current.finished_at = Some("2026-11-28T10:00:06Z".to_string());
    env.store().write_receipt(&current).unwrap();

    let mut remainder = String::new();
    stdout_reader.read_to_string(&mut remainder).unwrap();
    assert_eq!(remainder, "");
    let follow_status = follow_child.wait().unwrap();
    assert!(follow_status.success());

    // 6. Claude Code session JSONL under `~/.claude/projects/<project-slug>/<session_id>.jsonl` is resolved
    //    and `saisonnier logs -f` exits cleanly (reconciling to `Crashed`) when the worker terminates unexpectedly.
    let claude_run_id = "20261128-100005-claude01".to_string();
    let claude_session_id = "00000000-0000-4000-8000-000000000014".to_string();
    let claude_slug_dir = env
        ._tmp
        .path()
        .join(".claude")
        .join("projects")
        .join("-tmp-vignoble-syrah");
    fs::create_dir_all(&claude_slug_dir).unwrap();
    let claude_jsonl_path = claude_slug_dir.join(format!("{}.jsonl", claude_session_id));
    fs::write(
        &claude_jsonl_path,
        concat!(
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"Read","input":{"file_path":"src/main.rs"}}]}}"#,
            "\n",
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Inspected src/main.rs before crash."}]}}"#,
            "\n",
        ),
    )
    .unwrap();
    let claude_log_path = env.store().log_path(&claude_run_id);
    fs::write(&claude_log_path, "").unwrap();
    let mut crashing_worker = std::process::Command::new("sleep")
        .arg("0.25")
        .spawn()
        .unwrap();
    let claude_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: claude_run_id.clone(),
        task_id: "20261128-100005-task5".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "saisonnier/claude-crash".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: "0000000000000000000000000000000000000000".to_string(),
        end_sha: None,
        profile: "claude".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&claude_run_id),
        log_path: claude_log_path,
        session_path: env.store().session_path(&claude_run_id),
        session_id: claude_session_id,
        tmux_session: String::new(),
        pid: Some(crashing_worker.id()),
        started_at: "2026-11-28T10:00:07Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&claude_receipt).unwrap();
    let crash_waiter = std::thread::spawn(move || {
        let _ = crashing_worker.wait();
    });

    let claude_follow_out = env
        .cmd()
        .args(["logs", "-f", "--raw", &claude_run_id])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    crash_waiter.join().unwrap();
    assert_eq!(
        String::from_utf8(claude_follow_out).unwrap(),
        "[Read] src/main.rs\nInspected src/main.rs before crash.\n"
    );
    let reconciled_claude = env.store().read_receipt(&claude_run_id).unwrap();
    assert_eq!(reconciled_claude.status, RunStatus::Crashed);
    assert!(reconciled_claude.seen);
}

#[test]
fn test_cep_release_guards_active_worker_reconciles_branch_sha_and_triggers_saisonnier_tick() {
    let env = TestEnv::setup(&["syrah"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "dirty"

[saisonnier.profiles.dirty]
run = '''
echo "wip content" > wip.txt
exit 0
'''

[saisonnier.profiles.committer]
run = '''
echo "second task done" > second.txt
git add second.txt
git commit -m "Commit from queued task triggered by cep release"
'''
"#,
    );

    // 1. Run a dirty task that leaves wip.txt during an interrupted rebase (so syrah stays locked with ⚠️).
    env.write_config(
        r#"
[saisonnier]
default_profile = "dirty"

[saisonnier.profiles.dirty]
run = '''
git_dir="$(git rev-parse --git-dir)"
mkdir -p "$git_dir/rebase-merge"
echo "wip" > wip.txt
exit 0
'''

[saisonnier.profiles.committer]
run = '''
echo "second task done" > second.txt
git add second.txt
git commit -m "Commit from queued task triggered by cep release"
'''
"#,
    );

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "--profile",
            "dirty",
            "-b",
            "feat/manual-finish",
            "Start dirty task",
        ])
        .assert()
        .success();

    let dirty_receipt = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/manual-finish")
        .unwrap();
    assert_eq!(dirty_receipt.status, RunStatus::Dirty);
    assert_eq!(dirty_receipt.paused_stash_sha, None);
    assert_eq!(
        dirty_receipt.end_sha.as_deref(),
        Some(dirty_receipt.start_sha.as_str())
    );

    // 2. Enqueue a second task while syrah is held by the dirty run.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--profile",
            "committer",
            "-b",
            "feat/after-cep-release",
            "Run after cep release",
        ])
        .assert()
        .success();
    assert_eq!(env.store().list_tasks().unwrap().len(), 1);

    // 3. Clear the rebase dir, commit wip.txt manually, and verify `cep release syrah` refuses active markers (🤖 or ❓) without `--force`.
    let syrah_path = env.cep_path("syrah");
    let syrah_git_dir = PathBuf::from(run_git(&syrah_path, &["rev-parse", "--git-dir"]));
    let syrah_git_dir = if syrah_git_dir.is_absolute() {
        syrah_git_dir
    } else {
        syrah_path.join(syrah_git_dir)
    };
    let _ = fs::remove_dir_all(syrah_git_dir.join("rebase-merge"));
    run_git(&syrah_path, &["add", "wip.txt"]);
    run_git(&syrah_path, &["commit", "-m", "Finish work manually"]);
    let manual_commit_sha = run_git(&syrah_path, &["rev-parse", "HEAD"]);
    assert_ne!(manual_commit_sha, dirty_receipt.start_sha);

    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();
    env.cep_cmd()
        .args(["release", "syrah"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "has an active saisonnier running (🤖)",
        ));

    set_agent_marker(&env.git(), "syrah", "❓").unwrap();
    env.cep_cmd()
        .args(["release", "syrah"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "has an active saisonnier running (❓)",
        ));

    // 4. Clear the active marker (or after run settled to ⚠️): `cep release --no-tick syrah` releases without draining.
    set_agent_marker(&env.git(), "syrah", "⚠️").unwrap();
    env.cep_cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["release", "--no-tick", "syrah"])
        .assert()
        .success();
    assert_eq!(
        env.store().list_tasks().unwrap().len(),
        1,
        "expected --no-tick to leave queued task untouched"
    );

    // Re-lock syrah and run `cep release syrah` (with tick enabled):
    // it releases syrah, triggers `saisonnier tick`, reconciles the first run's receipt (`end_sha` + `completed`),
    // and drains the second queued task onto syrah.
    lock_worktree(&env.git(), &syrah_path, Some("manual-hold")).unwrap();
    env.cep_cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["release", "syrah"])
        .assert()
        .success();

    assert!(
        env.store().list_tasks().unwrap().is_empty(),
        "expected cep release to trigger saisonnier tick and drain queue"
    );

    let reconciled_first = env.store().read_receipt(&dirty_receipt.run_id).unwrap();
    assert_eq!(reconciled_first.status, RunStatus::Completed);
    assert_eq!(
        reconciled_first.end_sha.as_deref(),
        Some(manual_commit_sha.as_str())
    );

    let second_receipt = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/after-cep-release")
        .unwrap();
    assert_eq!(second_receipt.status, RunStatus::Completed);
    assert_eq!(second_receipt.cep, "syrah");
}

#[cfg(unix)]
#[test]
fn test_resume_tmux_expands_default_pi_session_path_and_model() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::setup(&["syrah"]);

    // Override only `pi.run` so `pi.resume` uses the built-in default:
    // `pi ${SAISONNIER_MODEL:+--model "$SAISONNIER_MODEL"} --session "$SAISONNIER_SESSION_PATH"`
    env.write_config(
        r#"
[saisonnier]
default_profile = "pi"

[saisonnier.profiles.pi]
run = '''
echo '{"event":"saved"}' > "$SAISONNIER_SESSION_PATH"
echo "done" > done.txt
git add done.txt
git commit -m "Finish pi task"
'''
"#,
    );

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "-b", "feat/tmux-resume", "Test tmux resume"])
        .assert()
        .success();

    let receipt = env.store().list_receipts().unwrap()[0].clone();
    assert_eq!(receipt.status, RunStatus::Completed);
    assert!(receipt.session_path.is_file());

    let fake_bin_dir = env._tmp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin_dir).unwrap();
    let pi_invocations = env._tmp.path().join("pi-invocations.txt");
    let tmux_invocations = env._tmp.path().join("tmux-invocations.txt");

    let fake_pi = fake_bin_dir.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nprintf 'ARGS=%s|SESSION_PATH=%s|SESSION_ID=%s|MODEL=%s\\n' \"$*\" \"$SAISONNIER_SESSION_PATH\" \"$SAISONNIER_SESSION_ID\" \"${{SAISONNIER_MODEL:-}}\" > '{}'\n",
            pi_invocations.display()
        ),
    )
    .unwrap();
    let mut pi_perms = fs::metadata(&fake_pi).unwrap().permissions();
    pi_perms.set_mode(0o755);
    fs::set_permissions(&fake_pi, pi_perms).unwrap();

    let fake_tmux = fake_bin_dir.join("tmux");
    fs::write(
        &fake_tmux,
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"-V\" ]; then echo 'tmux 3.4'; exit 0; fi\nif [ \"$1\" = \"-L\" ]; then shift 2; fi\ncase \"$1\" in\n  has-session) exit 1 ;;\n  attach-session|switch-client|set-option|bind-key|list-sessions) exit 0 ;;\n  new-session|new-window)\n    printf '%s\\n' \"$*\" > '{}'\n    for last; do :; done\n    exec /bin/sh -c \"$last\"\n    ;;\nesac\nexit 0\n",
            tmux_invocations.display()
        ),
    )
    .unwrap();
    let mut tmux_perms = fs::metadata(&fake_tmux).unwrap().permissions();
    tmux_perms.set_mode(0o755);
    fs::set_permissions(&fake_tmux, tmux_perms).unwrap();

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path_with_fakes = std::ffi::OsString::from(&fake_bin_dir);
    path_with_fakes.push(":");
    path_with_fakes.push(&orig_path);

    // 1. `saisonnier resume -m opus:high <run_id>` defaults to tmux when available, uses `saisonnier-<run_id>`,
    //    and expands both model and non-empty session_path.
    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["resume", "-m", "opus:high", &receipt.run_id])
        .assert()
        .success();

    let pi_out_with_model = fs::read_to_string(&pi_invocations).unwrap();
    assert_eq!(
        pi_out_with_model.trim(),
        format!(
            "ARGS=--model opus:high --session {}|SESSION_PATH={}|SESSION_ID={}|MODEL=opus:high",
            receipt.session_path.display(),
            receipt.session_path.display(),
            receipt.session_id
        )
    );
    let tmux_out = fs::read_to_string(&tmux_invocations).unwrap();
    assert!(
        tmux_out.contains(&format!("new-session -d -s saisonnier-{}", receipt.run_id)),
        "expected tmux invocation to spawn session saisonnier-{}, got: {}",
        receipt.run_id,
        tmux_out
    );

    // 2. `saisonnier resume --tmux <run_id>` with a stale parent SAISONNIER_MODEL unsets it and passes the non-empty session_path.
    env.cmd()
        .env("PATH", &path_with_fakes)
        .env("SAISONNIER_MODEL", "stale-env-model")
        .args(["resume", "--tmux", &receipt.run_id])
        .assert()
        .success();

    let pi_out_without_model = fs::read_to_string(&pi_invocations).unwrap();
    assert_eq!(
        pi_out_without_model.trim(),
        format!(
            "ARGS=--session {}|SESSION_PATH={}|SESSION_ID={}|MODEL=",
            receipt.session_path.display(),
            receipt.session_path.display(),
            receipt.session_id
        )
    );

    // 3. When `tmux new-session` fails to spawn, `saisonnier resume` rolls back the receipt and unlocks the newly claimed cep.
    fs::write(
        &fake_tmux,
        "#!/bin/sh\nif [ \"$1\" = \"-V\" ]; then echo 'tmux 3.4'; exit 0; fi\nif [ \"$1\" = \"-L\" ]; then shift 2; fi\ncase \"$1\" in\n  has-session) exit 1 ;;\n  new-session) exit 1 ;;\nesac\nexit 0\n",
    )
    .unwrap();
    let mut tmux_perms = fs::metadata(&fake_tmux).unwrap().permissions();
    tmux_perms.set_mode(0o755);
    fs::set_permissions(&fake_tmux, tmux_perms).unwrap();

    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["resume", &receipt.run_id])
        .assert()
        .failure();

    let after_failed_spawn = env.store().read_receipt(&receipt.run_id).unwrap();
    assert_eq!(after_failed_spawn.status, RunStatus::Completed);
    let syrah_after_failed_spawn = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert!(
        syrah_after_failed_spawn.locked.is_none(),
        "expected failed tmux spawn to unlock newly claimed syrah"
    );
    assert_eq!(syrah_after_failed_spawn.head, WorktreeHead::Detached);

    // 4. When `tmux new-session` succeeds (leaving the detached session alive) and `attach-session` fails,
    //    `saisonnier resume` does not roll back the `Running` receipt over the live detached session.
    fs::write(
        &fake_tmux,
        "#!/bin/sh\nif [ \"$1\" = \"-V\" ]; then echo 'tmux 3.4'; exit 0; fi\nif [ \"$1\" = \"-L\" ]; then shift 2; fi\ncase \"$1\" in\n  has-session) exit 1 ;;\n  new-session) exit 0 ;;\n  attach-session|switch-client) exit 1 ;;\nesac\nexit 0\n",
    )
    .unwrap();
    let mut tmux_perms = fs::metadata(&fake_tmux).unwrap().permissions();
    tmux_perms.set_mode(0o755);
    fs::set_permissions(&fake_tmux, tmux_perms).unwrap();

    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["resume", &receipt.run_id])
        .assert()
        .failure();

    let after_failed_attach = env.store().read_receipt(&receipt.run_id).unwrap();
    assert_eq!(after_failed_attach.status, RunStatus::Running);
    assert_eq!(
        after_failed_attach.tmux_session,
        format!("saisonnier-{}", receipt.run_id)
    );
}

#[test]
fn test_profile_env_passed_to_builtin_pi_profile_without_redefining_run() {
    let env = TestEnv::setup(&["syrah"]);
    let bin_dir = env.saisonnier_bin.parent().unwrap();
    let fake_pi = bin_dir.join("pi");
    let resume_env_out = env._tmp.path().join("pi-resume-env.txt");

    fs::write(
        &fake_pi,
        format!(
            r#"#!/bin/sh
set -eu
if [ "${{1:-}}" = "-p" ]; then
  printf 'osc52=%s\nautomode=%s\nglobal=%s\ncep=%s\nbase=%s\n' "$PI_CLIPBOARD_OSC52" "$PI_AUTOMODE_SETTINGS_JSON" "$GLOBAL_WORKER_VAR" "$SAISONNIER_CEP" "$SAISONNIER_BASE" > env-report.txt
  git add env-report.txt
  git commit -m "Record profile env"
else
  printf 'osc52=%s|automode=%s|global=%s|cep=%s|base=%s\n' "$PI_CLIPBOARD_OSC52" "$PI_AUTOMODE_SETTINGS_JSON" "$GLOBAL_WORKER_VAR" "$SAISONNIER_CEP" "$SAISONNIER_BASE" > '{}'
fi
"#,
            resume_env_out.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake_pi).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake_pi, perms).unwrap();
    }

    // Lower-precedence home config defines default_profile and two env vars on the built-in `pi` profile.
    fs::write(
        env._tmp.path().join(".vignoble.toml"),
        r#"
[saisonnier]
default_profile = "pi"

[saisonnier.profiles.pi.env]
PI_AUTOMODE_SETTINGS_JSON = '{"scope":"global"}'
GLOBAL_WORKER_VAR = "from-home-{cep}"
"#,
    )
    .unwrap();

    // Repo config overrides PI_AUTOMODE_SETTINGS_JSON and attempts to override SAISONNIER_CEP,
    // without redefining `profiles.pi.run` or `profiles.pi.resume`.
    env.write_config(
        r#"
[saisonnier.profiles.pi.env]
PI_AUTOMODE_SETTINGS_JSON = '{"cep":"{cep}","branch":"{branch}","base":"{base}"}'
SAISONNIER_CEP = "spoofed-cep"
SAISONNIER_BASE = "spoofed-base"
"#,
    );

    let path_with_bin = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    env.cmd()
        .env("PATH", &path_with_bin)
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/profile-env",
            "Verify built-in pi profile env",
        ])
        .assert()
        .success();

    env.cmd()
        .env("PATH", &path_with_bin)
        .args(["tick", "--inline"])
        .assert()
        .success();

    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].status, RunStatus::Completed);

    let log_content = run_git(&env.repo_dir, &["show", "feat/profile-env:env-report.txt"]);
    assert_eq!(
        log_content,
        "osc52=1\nautomode={\"cep\":\"syrah\",\"branch\":\"feat/profile-env\",\"base\":\"origin/main\"}\nglobal=from-home-syrah\ncep=syrah\nbase=origin/main"
    );

    env.cmd()
        .env("PATH", &path_with_bin)
        .args(["resume", "--inline", &receipts[0].run_id])
        .assert()
        .success();

    let resume_content = fs::read_to_string(&resume_env_out).unwrap();
    assert_eq!(
        resume_content.trim(),
        "osc52=1|automode={\"cep\":\"syrah\",\"branch\":\"feat/profile-env\",\"base\":\"origin/main\"}|global=from-home-syrah|cep=syrah|base=origin/main"
    );
}

#[test]
fn test_labels_enqueue_edit_label_command_propagation_and_filtering() {
    let env = TestEnv::setup(&["syrah"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
echo "labels=$SAISONNIER_LABELS"
echo "$SAISONNIER_LABELS" > labels-$SAISONNIER_RUN_ID.txt
git add labels-$SAISONNIER_RUN_ID.txt
git commit -m "Commit with labels"
'''
"#,
    );

    // 1. Enqueue task 1 with multiple `-l a:b -l c=1` flags and verify stored labels + inspect output.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/labeled-one",
            "-l",
            "feature:auth",
            "-l",
            "env=staging",
            "-l",
            "old:val",
            "First labeled task",
        ])
        .assert()
        .success();

    let tasks = env.store().list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    let task1_id = tasks[0].task_id.clone();
    assert_eq!(
        tasks[0].labels.values_of("feature"),
        Some(&["auth".to_string()][..])
    );
    assert_eq!(
        tasks[0].labels.values_of("env"),
        Some(&["staging".to_string()][..])
    );
    assert_eq!(
        tasks[0].labels.values_of("old"),
        Some(&["val".to_string()][..])
    );

    // 2. Edit labels on queued task 1 via `saisonnier edit -l +new:val -l -old:val`.
    env.cmd()
        .args(["edit", &task1_id, "-l", "+new:val", "-l", "-old:val"])
        .assert()
        .success();

    let task1_after_edit = env.store().find_task(&task1_id).unwrap().unwrap();
    assert_eq!(
        task1_after_edit.labels.values_of("new"),
        Some(&["val".to_string()][..])
    );
    assert!(!task1_after_edit.labels.contains_key("old"));

    // 3. Mutate labels on queued task 1 via `saisonnier label <id> +team:core -new`.
    env.cmd()
        .args(["label", &task1_id, "+team:core", "-new"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "[env:staging, feature:auth, team:core]",
        ));

    // Inspect queued task in human and JSON modes.
    env.cmd()
        .args(["inspect", &task1_id])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Labels:      env:staging, feature:auth, team:core",
        ));

    let inspect_task_out = env
        .cmd()
        .args(["inspect", "--json", &task1_id])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let inspect_task_json: Value = serde_json::from_slice(&inspect_task_out).unwrap();
    assert_eq!(
        inspect_task_json["task"]["labels"]["feature"],
        json!(["auth"])
    );
    assert_eq!(
        inspect_task_json["task"]["labels"]["env"],
        json!(["staging"])
    );
    assert_eq!(inspect_task_json["task"]["labels"]["team"], json!(["core"]));

    // 4. Drain task 1 inline and verify labels propagate to RunReceipt and SAISONNIER_LABELS env var.
    env.cmd().args(["tick", "--inline"]).assert().success();

    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 1);
    let run1 = &receipts[0];
    assert_eq!(run1.status, RunStatus::Completed);
    assert_eq!(
        run1.labels.values_of("env"),
        Some(&["staging".to_string()][..])
    );
    assert_eq!(
        run1.labels.values_of("feature"),
        Some(&["auth".to_string()][..])
    );
    assert_eq!(
        run1.labels.values_of("team"),
        Some(&["core".to_string()][..])
    );
    let log1 = fs::read_to_string(&run1.log_path).unwrap();
    assert!(log1.contains("labels=env:staging,feature:auth,team:core"));

    // 5. Mutate labels on finished run receipt via `saisonnier label <run-id> +feature:ui -team`
    //    (accumulating both `feature:auth` and `feature:ui`), then remove `feature:auth`.
    env.cmd()
        .args(["label", &run1.run_id, "+feature:ui", "-team"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "[env:staging, feature:auth, feature:ui]",
        ));

    env.cmd()
        .args(["label", &run1.run_id, "-feature:auth"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[env:staging, feature:ui]"));

    let run1_updated = env.store().read_receipt(&run1.run_id).unwrap();
    assert_eq!(
        run1_updated.labels.values_of("feature"),
        Some(&["ui".to_string()][..])
    );
    assert!(!run1_updated.labels.contains_key("team"));

    env.cmd()
        .args(["inspect", &run1.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Labels:      env:staging, feature:ui",
        ));

    let inspect_run_out = env
        .cmd()
        .args(["inspect", "--json", &run1.run_id])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let inspect_run_json: Value = serde_json::from_slice(&inspect_run_out).unwrap();
    assert_eq!(
        inspect_run_json["receipt"]["labels"]["feature"],
        json!(["ui"])
    );
    assert_eq!(
        inspect_run_json["receipt"]["labels"]["env"],
        json!(["staging"])
    );

    // 6. Enqueue two more tasks with different labels (including comma-separated multi-value `-l`) to test `saisonnier list` filtering.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/queued-ui",
            "-l",
            "feature:ui",
            "-l",
            "env:prod",
            "-l",
            "depends-on:3,5",
            "Queued UI prod task",
        ])
        .assert()
        .success();

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/queued-backend",
            "-l",
            "feature:api",
            "-l",
            "env:staging",
            "Queued API staging task",
        ])
        .assert()
        .success();

    // Human `saisonnier list` displays label badges and filters with `-f`.
    env.cmd()
        .args(["list", "-f", "feature:ui"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "[depends-on:3, depends-on:5, env:prod, feature:ui]",
        ))
        .stdout(predicate::str::contains("[env:staging, feature:ui]"))
        .stdout(predicate::str::contains("feat/queued-backend").not());

    // Comma-separated OR filter (`-f feature:ui,api`) and exclusion OR filter (`-f -env:prod,dev`).
    let or_filtered_out = env
        .cmd()
        .args([
            "list",
            "--json",
            "-f",
            "feature:ui,api",
            "-f",
            "-env:prod,dev",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let or_filtered_json: Value = serde_json::from_slice(&or_filtered_out).unwrap();
    assert_eq!(or_filtered_json["queued"].as_array().unwrap().len(), 1);
    assert_eq!(
        or_filtered_json["queued"][0]["branch"],
        "feat/queued-backend"
    );
    assert_eq!(or_filtered_json["recent"].as_array().unwrap().len(), 1);
    assert_eq!(or_filtered_json["recent"][0]["run_id"], run1.run_id);

    // JSON `saisonnier list --json` with conjunction (`-f feature:ui -f -env:prod`).
    let filtered_out = env
        .cmd()
        .args(["list", "--json", "-f", "feature:ui", "-f", "-env:prod"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let filtered_json: Value = serde_json::from_slice(&filtered_out).unwrap();
    assert_eq!(filtered_json["queued"].as_array().unwrap().len(), 0);
    assert_eq!(filtered_json["recent"].as_array().unwrap().len(), 1);
    assert_eq!(filtered_json["recent"][0]["run_id"], run1.run_id);
    assert_eq!(
        filtered_json["recent"][0]["labels"]["feature"],
        json!(["ui"])
    );

    // Key-presence filter (`-f feature`) and key-exclusion filter (`-f -env:staging`).
    let prod_only_out = env
        .cmd()
        .args(["list", "--json", "-f", "feature", "-f", "-env:staging"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let prod_only_json: Value = serde_json::from_slice(&prod_only_out).unwrap();
    assert_eq!(prod_only_json["queued"].as_array().unwrap().len(), 1);
    assert_eq!(prod_only_json["queued"][0]["branch"], "feat/queued-ui");
    assert_eq!(prod_only_json["recent"].as_array().unwrap().len(), 0);

    // Batch-label across both queued tasks and finished runs using `saisonnier label -f feature:ui +reviewed:yes`,
    // and batch-edit across matching tasks/runs using `saisonnier edit -f reviewed:yes -t "Reviewed UI Work"`,
    // plus task-only `saisonnier edit -f feature:ui -F <file> --base origin/develop` (applies to matching queued tasks).
    env.cmd()
        .args(["label", "-f", "feature:ui", "+reviewed:yes"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Updated labels on queued task"))
        .stdout(predicate::str::contains("Updated labels on run"));

    assert_eq!(
        env.store()
            .read_receipt(&run1.run_id)
            .unwrap()
            .labels
            .values_of("reviewed"),
        Some(&["yes".to_string()][..])
    );
    let ui_task_before = env
        .store()
        .list_tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.branch.as_deref() == Some("feat/queued-ui"))
        .unwrap();
    assert_eq!(
        ui_task_before.labels.values_of("reviewed"),
        Some(&["yes".to_string()][..])
    );

    env.cmd()
        .args(["edit", "-f", "reviewed:yes", "-t", "Reviewed UI Work"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Updated queued task"))
        .stdout(predicate::str::contains("Updated run"));

    assert_eq!(
        env.store()
            .read_receipt(&run1.run_id)
            .unwrap()
            .title
            .as_deref(),
        Some("Reviewed UI Work")
    );
    let ui_task_titled = env
        .store()
        .find_task(&ui_task_before.task_id)
        .unwrap()
        .unwrap();
    assert_eq!(ui_task_titled.title.as_deref(), Some("Reviewed UI Work"));

    let new_prompt_file = env._tmp.path().join("updated-ui-prompt.md");
    fs::write(&new_prompt_file, "Updated UI prompt from -F file\n").unwrap();
    env.cmd()
        .args([
            "edit",
            "-f",
            "feature:ui",
            "-F",
            new_prompt_file.to_str().unwrap(),
            "--base",
            "origin/develop",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Updated queued task"));
    let ui_task_after_file = env
        .store()
        .find_task(&ui_task_before.task_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        ui_task_after_file.prompt,
        "Updated UI prompt from -F file\n"
    );
    assert_eq!(ui_task_after_file.base.as_deref(), Some("origin/develop"));

    // Task-only flag (`--base`) when only a finished run matches the filter fails clearly.
    env.cmd()
        .args([
            "edit",
            "-f",
            "feature:ui",
            "-f",
            "-env:prod",
            "--base",
            "origin/main",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("already started or finished"));

    // 7. Labels added to a RunReceipt while the worker is actively `Running` are preserved when `exec` finishes.
    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "midrun"

[saisonnier.profiles.midrun]
run = '''
set -eu
"{saisonnier_bin}" label "$SAISONNIER_RUN_ID" +midrun:preserved
echo "done" > midrun-$SAISONNIER_RUN_ID.txt
git add midrun-$SAISONNIER_RUN_ID.txt
git commit -m "Commit after midrun label"
'''
"#,
        saisonnier_bin = env.saisonnier_bin.display()
    ));

    // Clear queued tasks first so `tick --inline` runs only the midrun task.
    for q in env.store().list_tasks().unwrap() {
        env.store().remove_task(&q.task_id).unwrap();
    }

    env.cmd()
        .args([
            "enqueue",
            "--inline",
            "-b",
            "feat/midrun-label",
            "-l",
            "initial:yes",
            "Task that labels itself mid-run",
        ])
        .assert()
        .success();

    let midrun_receipt = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/midrun-label")
        .unwrap();
    assert_eq!(midrun_receipt.status, RunStatus::Completed);
    assert_eq!(
        midrun_receipt.labels.values_of("initial"),
        Some(&["yes".to_string()][..])
    );
    assert_eq!(
        midrun_receipt.labels.values_of("midrun"),
        Some(&["preserved".to_string()][..])
    );
}

#[test]
fn test_hold_unhold_lifecycle_scheduler_bypass_and_list_filters() {
    let env = TestEnv::setup(&["syrah"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
echo "ran $SAISONNIER_PROMPT" > work-$SAISONNIER_RUN_ID.txt
git add work-$SAISONNIER_RUN_ID.txt
git commit -m "Commit for $SAISONNIER_BRANCH"
'''
"#,
    );

    // 1. Enqueue a held task when a free cep is available. It stays in the queue on hold.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "--hold",
            "-b",
            "feat/held-first",
            "-l",
            "feature:payments",
            "Held task 1",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("⏸ Enqueued task"))
        .stdout(predicate::str::contains("(on hold)"));

    let tasks = env.store().list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].hold);
    let held1_id = tasks[0].task_id.clone();

    // 2. Enqueue a ready task behind the held task. It claims syrah and runs while the held task stays queued.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "-b", "feat/ready-second", "Ready task 2"])
        .assert()
        .success();

    let remaining = env.store().list_tasks().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].task_id, held1_id);
    assert!(remaining[0].hold);

    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].branch, "feat/ready-second");
    assert_eq!(receipts[0].status, RunStatus::Completed);

    // 3. Enqueue two more ready tasks with `--no-tick`, then hold one by label and one by edit `--hold`.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/labeled-hold",
            "-l",
            "feature:billing",
            "Task 3 for label hold",
        ])
        .assert()
        .success();
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/ready-third",
            "-l",
            "feature:search",
            "Task 4 ready",
        ])
        .assert()
        .success();

    // Hold and unhold require at least one target or `--label` filter.
    env.cmd()
        .args(["hold"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Provide at least one"));
    env.cmd()
        .args(["unhold"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Provide at least one"));

    // Hold matching tasks by label filter.
    env.cmd()
        .args(["hold", "-f", "feature:billing"])
        .assert()
        .success()
        .stdout(predicate::str::contains("⏸ Held task"))
        .stdout(predicate::str::contains("(feat/labeled-hold)"));

    // 4. Verify `list --held`, `list --ready`, and `inspect` human + JSON output.
    env.cmd()
        .args(["list", "--held"])
        .assert()
        .success()
        .stdout(predicate::str::contains("⏸"))
        .stdout(predicate::str::contains("(on hold)"))
        .stdout(predicate::str::contains("feat/held-first"))
        .stdout(predicate::str::contains("feat/labeled-hold"))
        .stdout(predicate::str::contains("feat/ready-third").not());

    env.cmd()
        .args(["list", "--ready"])
        .assert()
        .success()
        .stdout(predicate::str::contains("feat/ready-third"))
        .stdout(predicate::str::contains("feat/held-first").not())
        .stdout(predicate::str::contains("feat/labeled-hold").not());

    let held_json_out = env
        .cmd()
        .args(["list", "--held", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let held_json: Value = serde_json::from_slice(&held_json_out).unwrap();
    let held_arr = held_json["queued"].as_array().unwrap();
    assert_eq!(held_arr.len(), 2);
    assert_eq!(held_arr[0]["hold"], true);
    assert_eq!(held_arr[1]["hold"], true);

    env.cmd()
        .args(["inspect", &held1_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Status:      queued (on hold)"))
        .stdout(predicate::str::contains("Hold:        true"));

    let inspect_json_out = env
        .cmd()
        .args(["inspect", "--json", &held1_id])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let inspect_json: Value = serde_json::from_slice(&inspect_json_out).unwrap();
    assert_eq!(inspect_json["task"]["hold"], true);

    // 5. Hold `feat/ready-third` via `edit --hold`, then unhold it via `edit --unhold` (which triggers tick).
    let ready3_id = env
        .store()
        .list_tasks()
        .unwrap()
        .into_iter()
        .find(|t| t.branch.as_deref() == Some("feat/ready-third"))
        .unwrap()
        .task_id;

    env.cmd()
        .args(["edit", &ready3_id, "--hold"])
        .assert()
        .success();
    assert!(env.store().find_task(&ready3_id).unwrap().unwrap().hold);

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["edit", &ready3_id, "--unhold"])
        .assert()
        .success();
    assert!(env.store().find_task(&ready3_id).unwrap().is_none());
    assert!(env
        .store()
        .list_receipts()
        .unwrap()
        .iter()
        .any(|r| r.branch == "feat/ready-third" && r.status == RunStatus::Completed));

    // 6. Unhold by branch name (`saisonnier unhold feat/held-first`) and by label (`saisonnier unhold -f feature:billing`).
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["unhold", "feat/held-first"])
        .assert()
        .success()
        .stdout(predicate::str::contains("✔ Unheld task"))
        .stdout(predicate::str::contains("(feat/held-first)"));

    assert!(env
        .store()
        .list_receipts()
        .unwrap()
        .iter()
        .any(|r| r.branch == "feat/held-first" && r.status == RunStatus::Completed));

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["unhold", "-f", "feature:billing"])
        .assert()
        .success()
        .stdout(predicate::str::contains("✔ Unheld task"))
        .stdout(predicate::str::contains("(feat/labeled-hold)"));

    assert!(env.store().list_tasks().unwrap().is_empty());
    assert_eq!(env.store().list_receipts().unwrap().len(), 4);
}

#[test]
fn test_resume_lifecycle_marks_running_completes_dirty_run_auto_releases_and_drains_queue() {
    let env = TestEnv::setup(&["syrah"]);
    let status_during_resume = env._tmp.path().join("status-during-resume.json");
    let guard_during_resume = env._tmp.path().join("guard-during-resume.txt");
    let marker_during_resume = env._tmp.path().join("marker-during-resume.txt");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "dirty_then_finish"

[saisonnier.profiles.dirty_then_finish]
run = '''
echo "initial log line"
echo "wip" > wip.txt
'''
resume = '''
cp "{runs_dir}/$SAISONNIER_RUN_ID.json" "{status_out}"
printf '%s' "${{VIGNOBLE_SAISONNIER:-}}" > "{guard_out}"
git config --get "cep.state.syrah.marker" > "{marker_out}"
git add wip.txt
git commit -m "Commit wip during resume"
'''

[saisonnier.profiles.queued_after]
run = '''
echo "after resume" > after.txt
git add after.txt
git commit -m "Commit from queued task after resume auto-release"
'''
"#,
        runs_dir = env.store().runs_dir().display(),
        status_out = status_during_resume.display(),
        guard_out = guard_during_resume.display(),
        marker_out = marker_during_resume.display(),
    ));

    // 1. Run a task that exits 0 with uncommitted changes (`status = dirty`), keeping `syrah` locked.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "-b", "feat/dirty-resume", "Leave dirty file"])
        .assert()
        .success();

    let dirty_run = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/dirty-resume")
        .unwrap();
    assert_eq!(dirty_run.status, RunStatus::Dirty);
    assert_eq!(dirty_run.summary.as_deref(), Some("initial log line"));

    // Remove the prompt file to verify `saisonnier resume` does not require it to exist on disk.
    fs::remove_file(&dirty_run.prompt_file).unwrap();

    // 2. Enqueue a second task while `syrah` is still held by `dirty_run`.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--profile",
            "queued_after",
            "-b",
            "feat/queued-after-resume",
            "Drain after resume releases syrah",
        ])
        .assert()
        .success();
    assert_eq!(env.store().list_tasks().unwrap().len(), 1);

    // 3. Resume `dirty_run`: while running it marks `status = running` and sets `VIGNOBLE_SAISONNIER=1`;
    //    on clean exit after committing `wip.txt`, it preserves `.log`, updates receipt to `completed`,
    //    auto-releases `syrah`, and triggers `tick` to drain the queued task.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["resume", "--inline", &dirty_run.run_id])
        .assert()
        .success();

    let during_json: Value =
        serde_json::from_str(&fs::read_to_string(&status_during_resume).unwrap()).unwrap();
    assert_eq!(during_json["status"], "running");
    assert!(during_json["finished_at"].is_null());
    assert!(during_json["exit_code"].is_null());
    assert_eq!(fs::read_to_string(&guard_during_resume).unwrap(), "1");
    assert_eq!(
        fs::read_to_string(&marker_during_resume).unwrap().trim(),
        "💬"
    );

    let finalized = env.store().read_receipt(&dirty_run.run_id).unwrap();
    assert_eq!(finalized.status, RunStatus::Completed);
    assert_eq!(finalized.exit_code, Some(0));
    assert!(finalized.finished_at.is_some());
    assert!(finalized.seen);
    assert_ne!(
        finalized.end_sha.as_deref(),
        Some(finalized.start_sha.as_str())
    );
    assert_eq!(finalized.summary.as_deref(), Some("initial log line"));
    assert!(fs::read_to_string(&finalized.log_path)
        .unwrap()
        .contains("initial log line"));

    // Queued task was drained onto `syrah` automatically when `resume` released `syrah`.
    assert!(env.store().list_tasks().unwrap().is_empty());
    let drained = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/queued-after-resume")
        .unwrap();
    assert_eq!(drained.status, RunStatus::Completed);
    assert_eq!(drained.cep, "syrah");

    // 4. Crash reconciliation on a clean zero-commit run locked with `saisonnier:resume:<run_id>` auto-releases `syrah`.
    let crashed_resume_id = "20261129-120000-rescrash".to_string();
    let syrah_sha = worktree_head_sha(&env.git(), &env.cep_path("syrah")).unwrap();
    run_git(
        &env.cep_path("syrah"),
        &["checkout", "-b", "feat/resume-crash"],
    );
    lock_worktree(
        &env.git(),
        &env.cep_path("syrah"),
        Some(&format!(
            "saisonnier:resume:{} (feat/resume-crash)",
            crashed_resume_id
        )),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();
    let crashed_resume_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: crashed_resume_id.clone(),
        task_id: "20261129-120000-task".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/resume-crash".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: syrah_sha,
        end_sha: None,
        profile: "dirty_then_finish".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&crashed_resume_id),
        log_path: env.store().log_path(&crashed_resume_id),
        session_path: env.store().session_path(&crashed_resume_id),
        session_id: "00000000-0000-4000-8000-000000000099".to_string(),
        tmux_session: "nonexistent-vignoble-resume-crash/syrah".to_string(),
        pid: None,
        started_at: "2026-11-29T12:00:00Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: true,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&crashed_resume_receipt).unwrap();

    env.cmd().args(["list"]).assert().success();

    let reconciled = env.store().read_receipt(&crashed_resume_id).unwrap();
    assert_eq!(reconciled.status, RunStatus::Crashed);
    let syrah_after_crash = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert!(syrah_after_crash.locked.is_none());
    assert_eq!(syrah_after_crash.head, WorktreeHead::Detached);
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);
}

#[cfg(unix)]
#[test]
fn test_target_resolution_across_commands_smart_default_resume_attach_and_cep_release_tmux_kill() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::setup(&["syrah", "merlot"]);
    let resume_out = env._tmp.path().join("resume-target-out.txt");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
echo "log for $SAISONNIER_BRANCH ($SAISONNIER_RUN_ID)"
if [ "${{LEAVE_DIRTY:-0}}" = "1" ]; then
  echo "dirty" > dirty.txt
else
  echo "clean $SAISONNIER_RUN_ID" > file-$SAISONNIER_RUN_ID.txt
  git add file-$SAISONNIER_RUN_ID.txt
  git commit -m "Commit $SAISONNIER_RUN_ID"
fi
'''
resume = "printf '%s|%s|%s\n' \"$SAISONNIER_RUN_ID\" \"$SAISONNIER_CEP\" \"$SAISONNIER_BRANCH\" > '{}'"
"#,
        resume_out.display(),
    ));

    // 1. Unclaimed cep in the pool returns the explicit unclaimed worktree error across commands.
    for subcmd in ["inspect", "logs", "cancel", "resume", "attach"] {
        env.cmd()
            .args([subcmd, "syrah"])
            .assert()
            .failure()
            .stderr(predicate::str::contains(
                "Worktree 'syrah' is not currently claimed by any saisonnier run.",
            ));
    }

    // 2. Run two completed tasks on the same branch `feat/shared-branch` (auto-releases syrah both times).
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "-b", "feat/shared-branch", "First run on branch"])
        .assert()
        .success();
    let first_branch_run = env.store().list_receipts().unwrap()[0].clone();

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-b",
            "feat/shared-branch",
            "Second run on branch",
        ])
        .assert()
        .success();
    let second_branch_run = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.run_id != first_branch_run.run_id)
        .unwrap();
    assert!(second_branch_run.run_id > first_branch_run.run_id);

    // Even after syrah is released, `<branch>` resolves to the latest run for that branch across inspect, logs, and resume.
    env.cmd()
        .args(["inspect", "feat/shared-branch"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&second_branch_run.run_id));

    env.cmd()
        .args(["logs", "--raw", "feat/shared-branch"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "log for feat/shared-branch ({})",
            second_branch_run.run_id
        )));

    env.cmd()
        .args(["resume", "--inline", "feat/shared-branch"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&resume_out).unwrap().trim(),
        format!(
            "{}|{}|feat/shared-branch",
            second_branch_run.run_id, second_branch_run.cep
        )
    );

    // 3. Run a dirty task that claims a cep on branch `feat/dirty-held`.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .env("LEAVE_DIRTY", "1")
        .args(["enqueue", "-b", "feat/dirty-held", "Leave cep claimed"])
        .assert()
        .success();
    let dirty_run = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/dirty-held")
        .unwrap();
    assert_eq!(dirty_run.status, RunStatus::Dirty);
    let held_cep = dirty_run.cep.clone();
    let other_cep = if held_cep == "syrah" {
        "merlot"
    } else {
        "syrah"
    };

    // `inspect <cep>` and `logs <cep>` resolve the claimed `<cep>` directly.
    env.cmd()
        .args(["inspect", &held_cep])
        .assert()
        .success()
        .stdout(predicate::str::contains(&dirty_run.run_id));

    env.cmd()
        .args(["logs", "--raw", &held_cep])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "log for feat/dirty-held ({})",
            dirty_run.run_id
        )));

    // Smart default `saisonnier resume` (no args) selects the single claimed run on `held_cep`.
    fs::write(&resume_out, "").unwrap();
    env.cmd().args(["resume", "--inline"]).assert().success();
    assert_eq!(
        fs::read_to_string(&resume_out).unwrap().trim(),
        format!("{}|{}|feat/dirty-held", dirty_run.run_id, held_cep)
    );

    // 4. Smart default target prioritizes `❓` and `💬` over `🤖`/`⚠️`, and attaches directly to a live Running tmux session.
    let fake_bin_dir = env._tmp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin_dir).unwrap();
    let tmux_log = env._tmp.path().join("tmux-calls.log");
    let fake_tmux = fake_bin_dir.join("tmux");
    fs::write(
        &fake_tmux,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nif [ \"$1\" = \"-V\" ]; then echo 'tmux 3.4'; exit 0; fi\nif [ \"$1\" = \"-L\" ]; then shift 2; fi\ncase \"$1\" in\n  has-session) exit 0 ;;\n  attach-session|switch-client|kill-session|set-option|bind-key|list-sessions) exit 0 ;;\nesac\nexit 0\n",
            tmux_log.display()
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_tmux).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_tmux, perms).unwrap();

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path_with_fakes = std::ffi::OsString::from(&fake_bin_dir);
    path_with_fakes.push(":");
    path_with_fakes.push(&orig_path);

    let other_run_id = "20261130-010000-other1".to_string();
    let other_sha = worktree_head_sha(&env.git(), &env.cep_path(other_cep)).unwrap();
    run_git(
        &env.cep_path(other_cep),
        &["checkout", "-b", "feat/other-question"],
    );
    lock_worktree(
        &env.git(),
        &env.cep_path(other_cep),
        Some(&format!(
            "saisonnier:{} (feat/other-question)",
            other_run_id
        )),
    )
    .unwrap();
    set_agent_marker(&env.git(), other_cep, "❓").unwrap();

    let other_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: other_run_id.clone(),
        task_id: "20261130-010000-task".to_string(),
        title: None,
        cep: other_cep.to_string(),
        branch: "feat/other-question".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: other_sha,
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&other_run_id),
        log_path: env.store().log_path(&other_run_id),
        session_path: env.store().session_path(&other_run_id),
        session_id: "00000000-0000-4000-8000-000000000077".to_string(),
        tmux_session: "saisonnier-20261130-010000-other1".to_string(),
        pid: None,
        started_at: "2026-11-30T01:00:00Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: true,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&other_receipt).unwrap();

    // `held_cep` has `⚠️` (dirty_run) while `other_cep` has `❓` (other_receipt).
    // `saisonnier attach` with no args picks `other_cep`, attaches to its live tmux session, and marks `seen = true`.
    env.cmd()
        .env("PATH", &path_with_fakes)
        .env_remove("TMUX")
        .args(["attach"])
        .assert()
        .success()
        .stderr(predicate::str::contains("Attaching to running session"));

    assert!(env.store().read_receipt(&other_run_id).unwrap().seen);
    let logged = fs::read_to_string(&tmux_log).unwrap();
    assert!(logged.contains("attach-session -t =saisonnier-20261130-010000-other1"));

    // 5. `cep release <other_cep>` without `--force` refuses when marker is `💬` or session is alive,
    //    and `cep release --force <other_cep>` kills the live tmux session recorded in `.git/vignoble/runs/<run_id>.json`.
    set_agent_marker(&env.git(), other_cep, "💬").unwrap();
    env.cep_cmd()
        .env("PATH", &path_with_fakes)
        .args(["release", other_cep])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "has an active saisonnier running (💬)",
        ));

    git_core::worktree::clear_agent_marker(&env.git(), other_cep).unwrap();
    env.cep_cmd()
        .env("PATH", &path_with_fakes)
        .args(["release", other_cep])
        .assert()
        .failure()
        .stderr(predicate::str::contains("has an active saisonnier running"));

    fs::write(&tmux_log, "").unwrap();
    env.cep_cmd()
        .env("PATH", &path_with_fakes)
        .args(["release", "--force", "--no-tick", other_cep])
        .assert()
        .success();

    let release_tmux_calls = fs::read_to_string(&tmux_log).unwrap();
    assert!(release_tmux_calls.contains("has-session -t =saisonnier-20261130-010000-other1"));
    assert!(release_tmux_calls.contains("kill-session -t =saisonnier-20261130-010000-other1"));

    // 6. `saisonnier inspect` and `saisonnier cancel` reconcile crashed `Running` receipts first.
    let inspect_crash_id = "20261130-015000-inspcrash".to_string();
    let inspect_crash_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: inspect_crash_id.clone(),
        task_id: "20261130-015000-task".to_string(),
        title: None,
        cep: other_cep.to_string(),
        branch: "feat/inspect-crash".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: "0000000000000000000000000000000000000000".to_string(),
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&inspect_crash_id),
        log_path: env.store().log_path(&inspect_crash_id),
        session_path: env.store().session_path(&inspect_crash_id),
        session_id: "00000000-0000-4000-8000-000000000085".to_string(),
        tmux_session: "nonexistent-vignoble-inspect-crash".to_string(),
        pid: None,
        started_at: "2026-11-30T01:50:00Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&inspect_crash_receipt).unwrap();

    env.cmd()
        .args(["inspect", &inspect_crash_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("crashed"));
    let reconciled_inspect = env.store().read_receipt(&inspect_crash_id).unwrap();
    assert_eq!(reconciled_inspect.status, RunStatus::Crashed);
    assert!(reconciled_inspect.seen);

    let cancel_crash_id = "20261130-015500-cancrash".to_string();
    let cancel_crash_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: cancel_crash_id.clone(),
        task_id: "20261130-015500-task".to_string(),
        title: None,
        cep: other_cep.to_string(),
        branch: "feat/cancel-crash".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: "0000000000000000000000000000000000000000".to_string(),
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&cancel_crash_id),
        log_path: env.store().log_path(&cancel_crash_id),
        session_path: env.store().session_path(&cancel_crash_id),
        session_id: "00000000-0000-4000-8000-000000000086".to_string(),
        tmux_session: "nonexistent-vignoble-cancel-crash".to_string(),
        pid: None,
        started_at: "2026-11-30T01:55:00Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&cancel_crash_receipt).unwrap();

    env.cmd()
        .args(["cancel", &cancel_crash_id])
        .assert()
        .failure()
        .stderr(predicate::str::contains("is not running (status: crashed)"));
    assert_eq!(
        env.store().read_receipt(&cancel_crash_id).unwrap().status,
        RunStatus::Crashed
    );

    // 7. `saisonnier cancel <cep>` cancels an active run by its claimed worktree name.
    let mut sleeper = StdCommand::new("sleep").arg("30").spawn().unwrap();
    let cancel_cep_run_id = "20261130-020000-cancelcep".to_string();
    lock_worktree(
        &env.git(),
        &env.cep_path(other_cep),
        Some(&format!(
            "saisonnier:{} (feat/cancel-by-cep)",
            cancel_cep_run_id
        )),
    )
    .unwrap();
    let cancel_cep_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: cancel_cep_run_id.clone(),
        task_id: "20261130-020000-task".to_string(),
        title: None,
        cep: other_cep.to_string(),
        branch: "feat/cancel-by-cep".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: "0000000000000000000000000000000000000000".to_string(),
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&cancel_cep_run_id),
        log_path: env.store().log_path(&cancel_cep_run_id),
        session_path: env.store().session_path(&cancel_cep_run_id),
        session_id: "00000000-0000-4000-8000-000000000088".to_string(),
        tmux_session: String::new(),
        pid: Some(sleeper.id()),
        started_at: "2026-11-30T02:00:00Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&cancel_cep_receipt).unwrap();

    env.cmd()
        .args(["cancel", "--release", other_cep])
        .assert()
        .success()
        .stdout(predicate::str::contains(&cancel_cep_run_id));
    let _ = sleeper.wait();
    assert_eq!(
        env.store().read_receipt(&cancel_cep_run_id).unwrap().status,
        RunStatus::Cancelled
    );
}

#[cfg(unix)]
#[test]
fn test_tmux_socket_isolation_status_bar_nested_attach_detach_and_attached_tracking() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::setup(&["syrah", "merlot"]);

    let fake_bin_dir = env._tmp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin_dir).unwrap();
    let tmux_log = env._tmp.path().join("tmux-socket-calls.log");
    let fake_tmux = fake_bin_dir.join("tmux");
    fs::write(
        &fake_tmux,
        format!(
            r#"#!/bin/sh
printf 'TMUX=%s|PANE=%s|ARGS=%s\n' "${{TMUX:-}}" "${{TMUX_PANE:-}}" "$*" >> '{}'
if [ "$1" = "-V" ]; then echo 'tmux 3.4'; exit 0; fi
if [ "$1" = "-L" ]; then shift 2; fi
case "$1" in
  has-session) exit 0 ;;
  list-sessions)
    printf 'saisonnier-20261130-030001-att\t1\nsaisonnier-20261130-030002-det\t0\n'
    exit 0
    ;;
  attach-session|switch-client|detach-client|kill-session|set-option|bind-key) exit 0 ;;
esac
exit 0
"#,
            tmux_log.display()
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_tmux).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_tmux, perms).unwrap();

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path_with_fakes = std::ffi::OsString::from(&fake_bin_dir);
    path_with_fakes.push(":");
    path_with_fakes.push(&orig_path);

    let sha = worktree_head_sha(&env.git(), &env.cep_path("syrah")).unwrap();
    let r_att_id = "20261130-030001-att".to_string();
    let r_det_id = "20261130-030002-det".to_string();

    lock_worktree(
        &env.git(),
        &env.cep_path("syrah"),
        Some(&format!("saisonnier:{} (feat/attached-branch)", r_att_id)),
    )
    .unwrap();
    lock_worktree(
        &env.git(),
        &env.cep_path("merlot"),
        Some(&format!("saisonnier:{} (feat/detached-branch)", r_det_id)),
    )
    .unwrap();

    for (run_id, cep, branch, session) in [
        (
            &r_att_id,
            "syrah",
            "feat/attached-branch",
            "saisonnier-20261130-030001-att",
        ),
        (
            &r_det_id,
            "merlot",
            "feat/detached-branch",
            "saisonnier-20261130-030002-det",
        ),
    ] {
        env.store()
            .write_receipt(&RunReceipt {
                schema_version: SCHEMA_VERSION,
                run_id: run_id.clone(),
                task_id: format!("{}-task", run_id),
                title: None,
                cep: cep.to_string(),
                branch: branch.to_string(),
                base: Some("origin/main".to_string()),
                start_sha: sha.clone(),
                end_sha: None,
                profile: "pi".to_string(),
                model: None,
                prompt_file: env.store().prompt_path(run_id),
                log_path: env.store().log_path(run_id),
                session_path: env.store().session_path(run_id),
                session_id: "00000000-0000-4000-8000-000000000090".to_string(),
                tmux_session: session.to_string(),
                pid: None,
                started_at: "2026-11-30T03:00:00Z".to_string(),
                finished_at: None,
                exit_code: None,
                status: RunStatus::Running,
                summary: None,
                seen: false,
                labels: Default::default(),
                interactive: true,
                continue_from: None,
                pr_urls: Vec::new(),
                pause_requested: false,
                paused_stash_sha: None,
                turns: Vec::new(),
            })
            .unwrap();
    }

    // 1. `saisonnier list` and `saisonnier list --json` surface `👀 attached` vs `detached`.
    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("👀 attached"))
        .stdout(predicate::str::contains("detached"));

    let json_bytes = env
        .cmd()
        .env("PATH", &path_with_fakes)
        .args(["list", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json_report: Value = serde_json::from_slice(&json_bytes).unwrap();
    let active_arr = json_report["active"].as_array().unwrap();
    let att_entry = active_arr.iter().find(|e| e["run_id"] == r_att_id).unwrap();
    let det_entry = active_arr.iter().find(|e| e["run_id"] == r_det_id).unwrap();
    assert_eq!(att_entry["attached"], true);
    assert_eq!(det_entry["attached"], false);

    // 2. Nested `tmux` attach: when `$TMUX` points to an outer default `tmux` server,
    //    `saisonnier attach syrah` clears `TMUX` on the child process, configures per-session
    //    status bar + `C-\` binding on `-L <socket>`, and calls `attach-session` (NOT `switch-client`).
    fs::write(&tmux_log, "").unwrap();
    env.cmd()
        .env("PATH", &path_with_fakes)
        .env("TMUX", "/private/tmp/tmux-502/default,69611,44")
        .args(["attach", "syrah"])
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "Detached from saisonnier on syrah (still running — reattach with 'saisonnier resume syrah')",
        ));

    let outer_log = fs::read_to_string(&tmux_log).unwrap();
    assert!(outer_log.contains(&format!(
        "ARGS=-L {} set-option -g extended-keys on",
        env.tmux_socket
    )));
    assert!(outer_log.contains(&format!(
        "ARGS=-L {} set-option -g extended-keys-format csi-u",
        env.tmux_socket
    )));
    assert!(outer_log.contains(&format!(
        "ARGS=-L {} set-option -g set-clipboard on",
        env.tmux_socket
    )));
    assert!(outer_log.contains(&format!(
        "ARGS=-L {} set-option -g allow-passthrough on",
        env.tmux_socket
    )));
    assert!(outer_log.contains(&format!(
        "ARGS=-L {} set-option -as terminal-features ,*:clipboard,xterm-kitty:extkeys,screen*:extkeys,tmux*:extkeys",
        env.tmux_socket
    )));
    assert!(outer_log.contains(&format!(
        "ARGS=-L {} set-option -t =saisonnier-20261130-030001-att: status-left 🍇 saisonnier: syrah (feat/attached-branch) │ /detach or Ctrl-\\ to detach (keep running) │ /exit to finish & release cep",
        env.tmux_socket
    )));
    assert!(outer_log.contains(&format!(
        "ARGS=-L {} set-option -t =saisonnier-20261130-030001-att: prefix None",
        env.tmux_socket
    )));
    assert!(outer_log.contains(&format!(
        "ARGS=-L {} set-option -t =saisonnier-20261130-030001-att: prefix2 None",
        env.tmux_socket
    )));
    assert!(outer_log.contains(&format!(
        "ARGS=-L {} bind-key -n C-\\ detach-client",
        env.tmux_socket
    )));
    assert!(outer_log.contains(&format!(
        "TMUX=|PANE=|ARGS=-L {} attach-session -t =saisonnier-20261130-030001-att",
        env.tmux_socket
    )));

    // When `$TMUX` points to the same `-L <socket>` server, `saisonnier attach syrah` uses `switch-client`.
    fs::write(&tmux_log, "").unwrap();
    env.cmd()
        .env("PATH", &path_with_fakes)
        .env(
            "TMUX",
            format!("/private/tmp/tmux-502/{},69611,0", env.tmux_socket),
        )
        .args(["attach", "syrah"])
        .assert()
        .success();
    let inner_log = fs::read_to_string(&tmux_log).unwrap();
    assert!(inner_log.contains(&format!(
        "ARGS=-L {} switch-client -t =saisonnier-20261130-030001-att",
        env.tmux_socket
    )));

    // 3. `saisonnier detach` fails outside a vignoble tmux session (or in outer default tmux),
    //    and runs `tmux -L <socket> detach-client` when inside a vignoble tmux session.
    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["detach"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Not currently inside an attached saisonnier tmux session.",
        ));

    env.cmd()
        .env("PATH", &path_with_fakes)
        .env("TMUX", "/private/tmp/tmux-502/default,69611,44")
        .env("VIGNOBLE_SAISONNIER", "1")
        .env("TMUX_PANE", "%44")
        .args(["detach"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Not currently inside an attached saisonnier tmux session.",
        ));

    fs::write(&tmux_log, "").unwrap();
    env.cmd()
        .env("PATH", &path_with_fakes)
        .env("VIGNOBLE_SAISONNIER", "1")
        .env("TMUX_PANE", "%3")
        .args(["detach"])
        .assert()
        .success();
    let detach_log = fs::read_to_string(&tmux_log).unwrap();
    assert!(detach_log.contains(&format!(
        "PANE=%3|ARGS=-L {} detach-client",
        env.tmux_socket
    )));

    // 4. Real `tmux` verification on the isolated `env.tmux_socket` server (cleaned up by Drop).
    if saisonnier::tmux::is_tmux_available() {
        let real_run_id = "20261130-030003-realtmux".to_string();
        let real_session = format!("saisonnier-{}", real_run_id);
        StdCommand::new("tmux")
            .env_remove("TMUX")
            .args([
                "-L",
                &env.tmux_socket,
                "-f",
                "/dev/null",
                "new-session",
                "-d",
                "-s",
                &real_session,
                "/bin/sleep 30",
            ])
            .status()
            .unwrap();

        env.store()
            .write_receipt(&RunReceipt {
                schema_version: SCHEMA_VERSION,
                run_id: real_run_id.clone(),
                task_id: format!("{}-task", real_run_id),
                title: None,
                cep: "syrah".to_string(),
                branch: "feat/real-tmux".to_string(),
                base: Some("origin/main".to_string()),
                start_sha: sha,
                end_sha: None,
                profile: "pi".to_string(),
                model: None,
                prompt_file: env.store().prompt_path(&real_run_id),
                log_path: env.store().log_path(&real_run_id),
                session_path: env.store().session_path(&real_run_id),
                session_id: "00000000-0000-4000-8000-000000000091".to_string(),
                tmux_session: real_session.clone(),
                pid: None,
                started_at: "2026-11-30T03:00:03Z".to_string(),
                finished_at: None,
                exit_code: None,
                status: RunStatus::Running,
                summary: None,
                seen: false,
                labels: Default::default(),
                interactive: false,
                continue_from: None,
                pr_urls: Vec::new(),
                pause_requested: false,
                paused_stash_sha: None,
                turns: Vec::new(),
            })
            .unwrap();

        let real_list_out = env
            .cmd()
            .args(["list", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let real_report: Value = serde_json::from_slice(&real_list_out).unwrap();
        let real_active = real_report["active"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["run_id"] == real_run_id)
            .expect("expected real tmux session to stay Running on env.tmux_socket");
        assert_eq!(real_active["attached"], false);

        env.cmd().args(["cancel", &real_run_id]).assert().success();
        let after_kill = StdCommand::new("tmux")
            .env_remove("TMUX")
            .args([
                "-L",
                &env.tmux_socket,
                "has-session",
                "-t",
                &format!("={}", real_session),
            ])
            .status()
            .unwrap();
        assert!(!after_kill.success());
        env.kill_tmux_server();
    }
}

#[test]
fn test_interactive_run_detach_queue_fallback_and_print_flag() {
    let env = TestEnv::setup(&["syrah"]);
    let mode_log = env._tmp.path().join("mode-log.txt");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "dual"

[saisonnier.profiles.dual]
run = "printf 'print|%s|%s\n' \"$SAISONNIER_BRANCH\" \"$SAISONNIER_PROMPT\" >> '{}'"
interactive = "printf 'interactive|%s|%s\n' \"$SAISONNIER_BRANCH\" \"$SAISONNIER_PROMPT\" >> '{}'"

[saisonnier.profiles.fallback_resume]
run = "printf 'run-only\n' >> '{}'"
resume = "printf 'resume-fallback|%s\n' \"$SAISONNIER_PROMPT\" >> '{}'"
"#,
        mode_log.display(),
        mode_log.display(),
        mode_log.display(),
        mode_log.display(),
    ));

    // 1. `saisonnier run --print` delegates to one-shot `enqueue` (`interactive = false`, uses `profile.run`).
    env.cmd()
        .args([
            "run",
            "--print",
            "--inline",
            "-b",
            "feat/one-shot",
            "One-shot prompt",
        ])
        .assert()
        .success();

    let print_receipt = env
        .store()
        .find_receipt_by_branch("feat/one-shot")
        .unwrap()
        .unwrap();
    assert!(!print_receipt.interactive);
    assert_eq!(print_receipt.status, RunStatus::NoChanges);

    // 2. `saisonnier run` without a prompt runs `profile.interactive` with empty `$SAISONNIER_PROMPT`
    //    and sets the initial marker to `💬` (whereas a promptful run sets the initial marker to `🤖`).
    let marker_log = env._tmp.path().join("marker-log.txt");
    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "dual"

[saisonnier.profiles.dual]
run = "printf 'print|%s|%s\n' \"$SAISONNIER_BRANCH\" \"$SAISONNIER_PROMPT\" >> '{mode_log}'"
interactive = '''
printf 'interactive|%s|%s\n' "$SAISONNIER_BRANCH" "$SAISONNIER_PROMPT" >> '{mode_log}'
printf '%s=%s\n' "$SAISONNIER_BRANCH" "$(git config --get "cep.state.$SAISONNIER_CEP.marker")" >> '{marker_log}'
'''

[saisonnier.profiles.fallback_resume]
run = "printf 'run-only\n' >> '{mode_log}'"
resume = "printf 'resume-fallback|%s\n' \"$SAISONNIER_PROMPT\" >> '{mode_log}'"
"#,
        mode_log = mode_log.display(),
        marker_log = marker_log.display(),
    ));

    env.cmd()
        .args(["run", "--inline", "-b", "feat/inter-empty"])
        .assert()
        .success();

    let inter_empty = env
        .store()
        .find_receipt_by_branch("feat/inter-empty")
        .unwrap()
        .unwrap();
    assert!(inter_empty.interactive);
    assert!(inter_empty.seen);

    env.cmd()
        .args([
            "run",
            "--inline",
            "-b",
            "feat/inter-with-prompt",
            "Initial interactive prompt",
        ])
        .assert()
        .success();

    let marker_entries = fs::read_to_string(&marker_log).unwrap();
    assert!(marker_entries.contains("feat/inter-empty=💬\n"));
    assert!(marker_entries.contains("feat/inter-with-prompt=🤖\n"));

    // 3. When a profile omits `interactive`, `saisonnier run` falls back to `profile.resume`.
    env.cmd()
        .args([
            "run",
            "--inline",
            "--profile",
            "fallback_resume",
            "-b",
            "feat/inter-fallback",
            "Fallback prompt",
        ])
        .assert()
        .success();

    let log_lines = fs::read_to_string(&mode_log).unwrap();
    assert_eq!(
        log_lines,
        concat!(
            "print|feat/one-shot|One-shot prompt\n",
            "interactive|feat/inter-empty|\n",
            "interactive|feat/inter-with-prompt|Initial interactive prompt\n",
            "resume-fallback|Fallback prompt\n",
        )
    );

    // 4. Lock `syrah` so no `cep` is free:
    //    - `saisonnier run` without `-d` fails with guidance to pass `-d` or `cep release`.
    //    - `saisonnier run -d` queues a `QueuedTask` with `interactive = true`.
    lock_worktree(&env.git(), &env.cep_path("syrah"), Some("manual-hold")).unwrap();

    env.cmd()
        .args(["run", "Blocked interactive session"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("No free cep available"))
        .stderr(predicate::str::contains("-d"));

    env.cmd()
        .args([
            "run",
            "-d",
            "-b",
            "feat/queued-inter",
            "Queued interactive prompt",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Enqueued interactive task"));

    let queued = env.store().list_tasks().unwrap();
    assert_eq!(queued.len(), 1);
    assert!(queued[0].interactive);
    assert_eq!(queued[0].branch.as_deref(), Some("feat/queued-inter"));
    assert_eq!(queued[0].prompt, "Queued interactive prompt");

    // Release `syrah` and run `saisonnier tick --inline`: the queued interactive task runs via `profile.interactive`.
    git_core::worktree::unlock_worktree(&env.git(), &env.cep_path("syrah")).unwrap();
    env.cmd().args(["tick", "--inline"]).assert().success();

    assert!(env.store().list_tasks().unwrap().is_empty());
    let drained_inter = env
        .store()
        .find_receipt_by_branch("feat/queued-inter")
        .unwrap()
        .unwrap();
    assert!(drained_inter.interactive);
    let final_log = fs::read_to_string(&mode_log).unwrap();
    assert!(final_log.contains("interactive|feat/queued-inter|Queued interactive prompt\n"));
}

#[cfg(unix)]
#[test]
fn test_interactive_tmux_scrollback_capture_send_and_wait() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::setup(&["syrah"]);

    let fake_bin_dir = env._tmp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin_dir).unwrap();
    let tmux_log = env._tmp.path().join("tmux-inter.log");
    let buffer_file = env._tmp.path().join("tmux-buffer.txt");
    let pane_scrollback = env._tmp.path().join("pane-scrollback.txt");
    fs::write(
        &pane_scrollback,
        "Interactive agent line 1\nUnwrapped long line 2 from capture-pane\n\n\n",
    )
    .unwrap();

    let inactive_sessions_dir = env._tmp.path().join("inactive-sessions");
    fs::create_dir_all(&inactive_sessions_dir).unwrap();

    let fake_tmux = fake_bin_dir.join("tmux");
    fs::write(
        &fake_tmux,
        format!(
            r#"#!/bin/sh
printf 'ARGS=%s\n' "$*" >> '{log}'
if [ "$1" = "-V" ]; then echo 'tmux 3.4'; exit 0; fi
if [ "$1" = "-L" ]; then shift 2; fi
case "$1" in
  has-session)
    for last; do :; done
    [ ! -f '{inactive}'/"$last" ]
    exit $?
    ;;
  capture-pane)
    cat '{scrollback}'
    exit 0
    ;;
  load-buffer)
    cat > '{buf}'
    exit 0
    ;;
  paste-buffer|send-keys|attach-session|switch-client|set-option|bind-key|list-sessions|kill-session)
    exit 0
    ;;
  new-session|new-window)
    sess=""
    prev=""
    for arg in "$@"; do
      if [ "$prev" = "-s" ]; then sess="$arg"; fi
      prev="$arg"
    done
    if [ -n "$sess" ]; then rm -f '{inactive}'/"=$sess"; fi
    for last; do :; done
    exec /bin/sh -c "$last"
    ;;
esac
exit 0
"#,
            log = tmux_log.display(),
            scrollback = pane_scrollback.display(),
            buf = buffer_file.display(),
            inactive = inactive_sessions_dir.display(),
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_tmux).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_tmux, perms).unwrap();

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path_with_fakes = std::ffi::OsString::from(&fake_bin_dir);
    path_with_fakes.push(":");
    path_with_fakes.push(&orig_path);

    env.write_config(
        r#"
[saisonnier]
default_profile = "inter"

[saisonnier.profiles.inter]
interactive = '''
echo "done" > inter.txt
git add inter.txt
git commit -m "Interactive commit"
'''
run = '''
echo "from print run"
echo "dirty" > dirty-print.txt
'''
resume = '''
git add dirty-print.txt
git commit -m "Resume print run"
'''
"#,
    );

    // 1. `saisonnier run -d` spawns `exec --interactive` in tmux, sets `alternate-screen off`,
    //    and before exit captures unwrapped pane scrollback via `capture-pane -p -J -S -` into `.log`.
    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["run", "-d", "-b", "feat/inter-scroll", "Build feature"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Started detached interactive session",
        ));

    let inter_receipt = env
        .store()
        .find_receipt_by_branch("feat/inter-scroll")
        .unwrap()
        .unwrap();
    assert!(inter_receipt.interactive);
    assert_eq!(inter_receipt.status, RunStatus::Completed);
    assert_eq!(
        fs::read_to_string(&inter_receipt.log_path).unwrap(),
        "Interactive agent line 1\nUnwrapped long line 2 from capture-pane\n"
    );
    assert_eq!(
        inter_receipt.summary.as_deref(),
        Some("Interactive agent line 1\nUnwrapped long line 2 from capture-pane")
    );

    let tmux_calls = fs::read_to_string(&tmux_log).unwrap();
    assert!(tmux_calls.contains(&format!(
        "ARGS=-L {} set-option -t ={}: alternate-screen off",
        env.tmux_socket, inter_receipt.tmux_session
    )));
    assert!(tmux_calls.contains(&format!(
        "ARGS=-L {} capture-pane -p -J -S - -t ={}:",
        env.tmux_socket, inter_receipt.tmux_session
    )));

    // 2. Resuming a `-p` run that already has a non-empty `.log` file preserves prior output and appends `capture-pane` with a separator.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "-b", "feat/print-preserve", "Leave dirty print"])
        .assert()
        .success();
    let print_run = env
        .store()
        .find_receipt_by_branch("feat/print-preserve")
        .unwrap()
        .unwrap();
    assert!(!print_run.interactive);
    assert_eq!(
        fs::read_to_string(&print_run.log_path).unwrap().trim(),
        "from print run"
    );
    fs::write(
        inactive_sessions_dir.join(format!("=saisonnier-{}", print_run.run_id)),
        "1",
    )
    .unwrap();

    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["resume", "--tmux", &print_run.run_id])
        .assert()
        .success();
    let resumed_print_run = env.store().read_receipt(&print_run.run_id).unwrap();
    assert_eq!(resumed_print_run.turns.len(), 2);
    assert_eq!(
        fs::read_to_string(&print_run.log_path).unwrap().trim(),
        "from print run"
    );
    assert_eq!(
        fs::read_to_string(&resumed_print_run.log_path)
            .unwrap()
            .trim(),
        "from print run\n\n--- Resumed session ---\nInteractive agent line 1\nUnwrapped long line 2 from capture-pane"
    );

    // 3. While an interactive run is `Running` with no `.log` file and no `.session.jsonl` events,
    //    `saisonnier logs` and `saisonnier inspect` read live unwrapped scrollback via `capture-pane`,
    //    and `saisonnier send` (alias `prompt`) injects stdin via `load-buffer` + `paste-buffer -d -p` + `send-keys Enter`.
    let live_id = "20261130-050000-liveinter".to_string();
    let live_session = format!("saisonnier-{}", live_id);
    let syrah_sha = worktree_head_sha(&env.git(), &env.cep_path("syrah")).unwrap();
    lock_worktree(
        &env.git(),
        &env.cep_path("syrah"),
        Some(&format!("saisonnier:{} (feat/live-inter)", live_id)),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "💬").unwrap();

    let live_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: live_id.clone(),
        task_id: format!("{}-task", live_id),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/live-inter".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: syrah_sha,
        end_sha: None,
        profile: "inter".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&live_id),
        log_path: env.store().log_path(&live_id),
        session_path: env.store().session_path(&live_id),
        session_id: "00000000-0000-4000-8000-000000000095".to_string(),
        tmux_session: live_session.clone(),
        pid: None,
        started_at: "2026-11-30T05:00:00Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: true,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&live_receipt).unwrap();

    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["logs", "--raw", "syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Interactive agent line 1\nUnwrapped long line 2 from capture-pane\n",
        ));

    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["inspect", "syrah", "-n", "1"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Unwrapped long line 2 from capture-pane",
        ));

    // Send a prompt starting with `-t` and containing a trailing newline via `saisonnier prompt` alias + `--wait`.
    // `saisonnier prompt` transitions the marker from `💬` to `🤖` before injecting the prompt,
    // strips the single trailing newline, and uses a session+PID-scoped named tmux buffer (`-b saisonnier-...`).
    fs::write(&tmux_log, "").unwrap();
    let git_for_thread = env.git();
    let tmux_log_for_prompt = tmux_log.clone();
    let marker_changer = std::thread::spawn(move || {
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(10) {
            if fs::read_to_string(&tmux_log_for_prompt)
                .map(|s| s.contains("send-keys"))
                .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let observed = get_agent_marker(&git_for_thread, "syrah");
        std::thread::sleep(std::time::Duration::from_millis(50));
        set_agent_marker(&git_for_thread, "syrah", "❓").unwrap();
        assert_eq!(
            observed.as_deref(),
            Some("🤖"),
            "expected saisonnier prompt to set marker to 🤖 before waiting"
        );
    });

    env.cmd()
        .env("PATH", &path_with_fakes)
        .args([
            "prompt",
            "--wait",
            "--timeout",
            "10",
            "syrah",
            "--",
            "-t tricky flag\nsecond line\n",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(&live_id))
        .stdout(predicate::str::contains("blocked"));

    marker_changer.join().unwrap();

    assert_eq!(
        fs::read_to_string(&buffer_file).unwrap(),
        "-t tricky flag\nsecond line"
    );
    let send_tmux_calls = fs::read_to_string(&tmux_log).unwrap();
    assert!(send_tmux_calls.contains(&format!(
        "ARGS=-L {} load-buffer -b saisonnier-{}-",
        env.tmux_socket, live_session
    )));
    assert!(send_tmux_calls.contains(&format!(
        "ARGS=-L {} paste-buffer -d -p -b saisonnier-{}-",
        env.tmux_socket, live_session
    )));
    assert!(send_tmux_calls.contains(&format!(
        "ARGS=-L {} send-keys -t ={}: Enter",
        env.tmux_socket, live_session
    )));

    // 4. `saisonnier wait` (with omitted target) waits for transition from `🤖` to `💬` (`waiting`) or `finished`,
    //    and respects `--until` and `--timeout`.
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();
    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["wait", "syrah", "--timeout", "0"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Timed out after 0s"));

    fs::write(&tmux_log, "").unwrap();
    let git_for_wait = env.git();
    let tmux_log_for_wait = tmux_log.clone();
    let waiting_thread = std::thread::spawn(move || {
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(10) {
            if fs::read_to_string(&tmux_log_for_wait)
                .map(|s| s.matches("has-session").count() >= 2)
                .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        set_agent_marker(&git_for_wait, "syrah", "💬").unwrap();
    });

    // Default `saisonnier wait` (no target) returns as soon as `syrah` enters `💬` (`waiting`).
    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["wait", "--timeout", "10"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&live_id))
        .stdout(predicate::str::contains("waiting"));

    waiting_thread.join().unwrap();

    fs::write(&tmux_log, "").unwrap();
    let store_for_wait = env.store();
    let live_id_for_wait = live_id.clone();
    let tmux_log_for_finish = tmux_log.clone();
    let finish_thread = std::thread::spawn(move || {
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(10) {
            if fs::read_to_string(&tmux_log_for_finish)
                .map(|s| s.matches("has-session").count() >= 2)
                .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut r = store_for_wait.read_receipt(&live_id_for_wait).unwrap();
        r.status = RunStatus::Completed;
        r.finished_at = Some("2026-11-30T05:01:00Z".to_string());
        store_for_wait.write_receipt(&r).unwrap();
    });

    // `saisonnier wait syrah --until finished` ignores `💬` and waits until `status` is `Completed`.
    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["wait", "syrah", "--until", "finished", "--timeout", "10"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&live_id))
        .stdout(predicate::str::contains("completed"));

    finish_thread.join().unwrap();

    // 5. `saisonnier logs -f` polls `capture-pane` scrollback during an interactive run and deduplicates `.log` on exit.
    let follow_id = "20261130-050200-followcap".to_string();
    let follow_session = format!("saisonnier-{}", follow_id);
    fs::write(&pane_scrollback, "Line 1 from capture\n").unwrap();
    fs::write(&tmux_log, "").unwrap();
    let follow_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: follow_id.clone(),
        task_id: format!("{}-task", follow_id),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/follow-cap".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: worktree_head_sha(&env.git(), &env.cep_path("syrah")).unwrap(),
        end_sha: None,
        profile: "inter".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&follow_id),
        log_path: env.store().log_path(&follow_id),
        session_path: env.store().session_path(&follow_id),
        session_id: "00000000-0000-4000-8000-000000000096".to_string(),
        tmux_session: follow_session.clone(),
        pid: None,
        started_at: "2026-11-30T05:02:00Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: true,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&follow_receipt).unwrap();

    let scrollback_for_thread = pane_scrollback.clone();
    let tmux_log_for_follow = tmux_log.clone();
    let expected_capture = format!("capture-pane -p -J -S - -t ={}:", follow_session);
    let store_for_follow = env.store();
    let follow_id_for_thread = follow_id.clone();
    let log_path_for_thread = follow_receipt.log_path.clone();
    let follow_updater = std::thread::spawn(move || {
        let start = std::time::Instant::now();
        while start.elapsed() < std::time::Duration::from_secs(10) {
            if fs::read_to_string(&tmux_log_for_follow)
                .map(|s| s.contains(&expected_capture))
                .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::write(
            &scrollback_for_thread,
            "Line 1 from capture\nLine 2 streamed mid-run\n",
        )
        .unwrap();
        let count_after_write = fs::read_to_string(&tmux_log_for_follow)
            .map(|s| s.matches(&expected_capture).count())
            .unwrap_or(0);
        let poll_start = std::time::Instant::now();
        while poll_start.elapsed() < std::time::Duration::from_secs(10) {
            if fs::read_to_string(&tmux_log_for_follow)
                .map(|s| s.matches(&expected_capture).count() > count_after_write)
                .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        fs::write(
            &log_path_for_thread,
            "Line 1 from capture\nLine 2 streamed mid-run\nLine 3 flushed on exit\n",
        )
        .unwrap();
        let mut r = store_for_follow
            .read_receipt(&follow_id_for_thread)
            .unwrap();
        r.status = RunStatus::Completed;
        r.finished_at = Some("2026-11-30T05:02:05Z".to_string());
        store_for_follow.write_receipt(&r).unwrap();
    });

    let follow_out = env
        .cmd()
        .env("PATH", &path_with_fakes)
        .args(["logs", "-f", "--raw", &follow_id])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    follow_updater.join().unwrap();
    assert_eq!(
        String::from_utf8(follow_out).unwrap(),
        "Line 1 from capture\nLine 2 streamed mid-run\nLine 3 flushed on exit\n"
    );
}

#[cfg(unix)]
#[test]
fn test_interactive_run_parcelle_tty_and_list_attention_order() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::setup(&["syrah", "merlot", "pinot"]);
    let fake_bin_dir = env._tmp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin_dir).unwrap();
    let ssh_log = env._tmp.path().join("ssh-calls.log");
    let fake_ssh = fake_bin_dir.join("ssh");
    fs::write(
        &fake_ssh,
        format!(
            "#!/bin/sh\nstdin_data=$(cat || true)\nprintf 'ARGS=%s|STDIN=%s\\n' \"$*\" \"$stdin_data\" >> '{}'\nexit \"${{FAKE_SSH_EXIT:-0}}\"\n",
            ssh_log.display()
        ),
    )
    .unwrap();
    let mut ssh_perms = fs::metadata(&fake_ssh).unwrap().permissions();
    ssh_perms.set_mode(0o755);
    fs::set_permissions(&fake_ssh, ssh_perms).unwrap();

    let fake_tmux = fake_bin_dir.join("tmux");
    fs::write(
        &fake_tmux,
        "#!/bin/sh\nif [ \"$1\" = \"-V\" ]; then echo 'tmux 3.4'; exit 0; fi\nexit 0\n",
    )
    .unwrap();
    let mut tmux_perms = fs::metadata(&fake_tmux).unwrap().permissions();
    tmux_perms.set_mode(0o755);
    fs::set_permissions(&fake_tmux, tmux_perms).unwrap();

    env.write_config(
        r#"
[parcelle.remote]
host = "devbox"
path = "/work/repo"
"#,
    );

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path_with_fakes = std::ffi::OsString::from(&fake_bin_dir);
    path_with_fakes.push(":");
    path_with_fakes.push(&orig_path);

    // 1. Interactive `saisonnier run --parcelle remote "<prompt>"` preserves `ssh -t` and forwards `--prompt`.
    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["run", "--parcelle", "remote", "Hello interactive parcelle"])
        .assert()
        .success();

    // 2. Detached `saisonnier run -d --parcelle remote "<prompt>"` pipes the prompt via `--file -` without `-t`.
    env.cmd()
        .env("PATH", &path_with_fakes)
        .args([
            "run",
            "-d",
            "--parcelle",
            "remote",
            "Hello detached parcelle",
        ])
        .assert()
        .success();

    let ssh_calls = fs::read_to_string(&ssh_log).unwrap();
    let lines: Vec<&str> = ssh_calls.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(
        lines[0].starts_with(
            "ARGS=-t -o ControlMaster=auto -o ControlPersist=10m -o ControlPath=/tmp/vignoble-ssh-"
        ) && lines[0].contains(" devbox /bin/sh -c ")
            && lines[0].contains("PATH=")
            && lines[0].contains("trap : INT;")
            && lines[0].contains("--prompt")
            && lines[0].contains("Hello interactive parcelle")
            && lines[0].ends_with("|STDIN="),
        "expected interactive run --parcelle to allocate ssh -t and pass --prompt, got: {}",
        lines[0]
    );
    assert!(
        lines[1].starts_with(
            "ARGS=-o ControlMaster=auto -o ControlPersist=10m -o ControlPath=/tmp/vignoble-ssh-"
        ) && lines[1].contains(" devbox /bin/sh -c ")
            && lines[1].contains("PATH=")
            && lines[1].contains("trap : INT;")
            && lines[1].contains("--file")
            && lines[1].contains("--detach")
            && lines[1].ends_with("|STDIN=Hello detached parcelle"),
        "expected detached run -d --parcelle to omit -t and pass prompt via stdin, got: {}",
        lines[1]
    );

    // Interactive TTY relay treats exit status 130 (remote Ctrl-C) as clean cancellation,
    // while genuine SSH transport failure (255) and non-TTY exit 130 still fail loudly.
    env.cmd()
        .env("PATH", &path_with_fakes)
        .env("FAKE_SSH_EXIT", "130")
        .args(["attach", "--parcelle", "remote", "syrah"])
        .assert()
        .success()
        .stderr(predicate::str::is_empty());

    env.cmd()
        .env("PATH", &path_with_fakes)
        .env("FAKE_SSH_EXIT", "255")
        .args(["attach", "--parcelle", "remote", "syrah"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Remote saisonnier on parcelle 'remote' exited with exit status: 255",
        ));

    env.cmd()
        .env("PATH", &path_with_fakes)
        .env("FAKE_SSH_EXIT", "130")
        .args(["list", "--parcelle", "remote"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "Remote saisonnier on parcelle 'remote' exited with exit status: 130",
        ));

    // 3. `saisonnier list` orders active runs by attention priority: `❓` > `💬` > `🤖`.
    let sha = worktree_head_sha(&env.git(), &env.cep_path("syrah")).unwrap();
    for (run_id, cep, marker) in [
        ("20261130-060001-work", "syrah", "🤖"),
        ("20261130-060002-wait", "merlot", "💬"),
        ("20261130-060003-block", "pinot", "❓"),
    ] {
        lock_worktree(
            &env.git(),
            &env.cep_path(cep),
            Some(&format!("saisonnier:{} (feat/{})", run_id, cep)),
        )
        .unwrap();
        set_agent_marker(&env.git(), cep, marker).unwrap();
        env.store()
            .write_receipt(&RunReceipt {
                schema_version: SCHEMA_VERSION,
                run_id: run_id.to_string(),
                task_id: format!("{}-task", run_id),
                title: None,
                cep: cep.to_string(),
                branch: format!("feat/{}", cep),
                base: Some("origin/main".to_string()),
                start_sha: sha.clone(),
                end_sha: None,
                profile: "pi".to_string(),
                model: None,
                prompt_file: env.store().prompt_path(run_id),
                log_path: env.store().log_path(run_id),
                session_path: env.store().session_path(run_id),
                session_id: "00000000-0000-4000-8000-000000000097".to_string(),
                tmux_session: format!("saisonnier-{}", run_id),
                pid: None,
                started_at: "2026-11-30T06:00:00Z".to_string(),
                finished_at: None,
                exit_code: None,
                status: RunStatus::Running,
                summary: None,
                seen: false,
                labels: Default::default(),
                interactive: true,
                continue_from: None,
                pr_urls: Vec::new(),
                pause_requested: false,
                paused_stash_sha: None,
                turns: Vec::new(),
            })
            .unwrap();
    }

    let list_out = String::from_utf8(
        env.cmd()
            .env("PATH", &path_with_fakes)
            .args(["list"])
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    let pos_block = list_out.find("20261130-060003-block").unwrap();
    let pos_wait = list_out.find("20261130-060002-wait").unwrap();
    let pos_work = list_out.find("20261130-060001-work").unwrap();
    assert!(
        pos_block < pos_wait && pos_wait < pos_work,
        "expected list output to order ❓ before 💬 before 🤖, got:\n{}",
        list_out
    );
}

#[test]
fn test_resume_deleted_branch_recovery_flags_and_non_tty_error() {
    let env = TestEnv::setup(&["syrah"]);
    let resume_state_file = env._tmp.path().join("resume-branch-state.txt");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
echo "feature work" > feature.txt
git add feature.txt
git commit -m "Feature commit"
'''
resume = '''
head_sha=$(git rev-parse HEAD)
head_ref=$(git symbolic-ref -q --short HEAD || echo "DETACHED")
printf '%s|%s|%s|%s\n' "{{cep}}" "{{branch}}" "$head_ref" "$head_sha" > '{}'
'''
"#,
        resume_state_file.display()
    ));

    // Run a task that creates a commit on `feat/merged-and-deleted` and auto-releases `syrah`.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-b",
            "feat/merged-and-deleted",
            "Implement feature before branch deletion",
        ])
        .assert()
        .success();

    let run = env.store().list_receipts().unwrap()[0].clone();
    assert_eq!(run.status, RunStatus::Completed);
    let end_sha = run.end_sha.clone().expect("expected end_sha");

    // Delete the local branch (simulating `sarment clean` after merge).
    run_git(&env.repo_dir, &["branch", "-D", "feat/merged-and-deleted"]);
    assert!(!env.git().branch_exists("feat/merged-and-deleted", None));

    // 1. `--detach` resumes on detached HEAD at `end_sha` in `syrah` without recreating the deleted branch.
    env.cmd()
        .args(["resume", "--inline", "--detach", &run.run_id])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&resume_state_file).unwrap().trim(),
        format!("syrah|feat/merged-and-deleted|DETACHED|{}", end_sha)
    );
    assert!(!env.git().branch_exists("feat/merged-and-deleted", None));

    // 2. Default `saisonnier resume` (without flags) recreates `feat/merged-and-deleted` at `end_sha` in `syrah`.
    env.cmd()
        .args(["resume", "--inline", &run.run_id])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&resume_state_file).unwrap().trim(),
        format!(
            "syrah|feat/merged-and-deleted|feat/merged-and-deleted|{}",
            end_sha
        )
    );
    assert!(env.git().branch_exists("feat/merged-and-deleted", None));

    // 3. `--recreate-branch` remains supported as an explicit flag.
    run_git(&env.repo_dir, &["branch", "-D", "feat/merged-and-deleted"]);
    env.cmd()
        .args(["resume", "--inline", "--recreate-branch", &run.run_id])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&resume_state_file).unwrap().trim(),
        format!(
            "syrah|feat/merged-and-deleted|feat/merged-and-deleted|{}",
            end_sha
        )
    );
    assert!(env.git().branch_exists("feat/merged-and-deleted", None));

    // Delete the branch again and resume with `-b feat/reopened-v2`, verifying `receipt.branch` updates.
    run_git(&env.repo_dir, &["branch", "-D", "feat/merged-and-deleted"]);
    env.cmd()
        .args(["resume", "--inline", "-b", "feat/reopened-v2", &run.run_id])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&resume_state_file).unwrap().trim(),
        format!("syrah|feat/reopened-v2|feat/reopened-v2|{}", end_sha)
    );
    assert!(env.git().branch_exists("feat/reopened-v2", None));
    let updated_receipt = env.store().read_receipt(&run.run_id).unwrap();
    assert_eq!(updated_receipt.branch, "feat/reopened-v2");
}

#[test]
fn test_resume_branch_checked_out_in_main_worktree_recovery_flags_and_non_tty_error() {
    let env = TestEnv::setup(&["syrah"]);
    let resume_state_file = env._tmp.path().join("resume-checked-out.txt");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
echo "work on branch" > branch.txt
git add branch.txt
git commit -m "Branch commit"
'''
resume = '''
head_sha=$(git rev-parse HEAD)
head_ref=$(git symbolic-ref -q --short HEAD || echo "DETACHED")
printf '%s|%s|%s|%s\n' "{{cep}}" "{{branch}}" "$head_ref" "$head_sha" > '{}'
'''
"#,
        resume_state_file.display()
    ));

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-b",
            "feat/checked-out-in-main",
            "Work on branch later checked out in main",
        ])
        .assert()
        .success();

    let run = env.store().list_receipts().unwrap()[0].clone();
    let end_sha = run.end_sha.clone().expect("expected end_sha");

    // Check out `feat/checked-out-in-main` in the main repository worktree (`my-repo`).
    run_git(&env.repo_dir, &["checkout", "feat/checked-out-in-main"]);

    // 1. Non-TTY `saisonnier resume` without flags fails with a clear error naming the holder worktree (`my-repo`).
    env.cmd()
        .args(["resume", "--inline", &run.run_id])
        .assert()
        .failure()
        .stderr(predicate::str::contains(format!(
            "Cannot resume '{}': branch 'feat/checked-out-in-main' is currently checked out in worktree 'my-repo'. Pass '--detach' to resume on detached HEAD or '-b <new-branch>' to create a new branch.",
            run.run_id
        )));

    // 2. `--detach` resumes on detached HEAD at `feat/checked-out-in-main` in `syrah`.
    env.cmd()
        .args(["resume", "--inline", "--detach", &run.run_id])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&resume_state_file).unwrap().trim(),
        format!("syrah|feat/checked-out-in-main|DETACHED|{}", end_sha)
    );

    // 3. `-b feat/followup-branch` creates the new branch from `feat/checked-out-in-main` in `syrah` and updates `receipt.branch`.
    env.cmd()
        .args([
            "resume",
            "--inline",
            "-b",
            "feat/followup-branch",
            &run.run_id,
        ])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&resume_state_file).unwrap().trim(),
        format!(
            "syrah|feat/followup-branch|feat/followup-branch|{}",
            end_sha
        )
    );
    let updated_receipt = env.store().read_receipt(&run.run_id).unwrap();
    assert_eq!(updated_receipt.branch, "feat/followup-branch");
}

#[test]
fn test_unset_default_profile_non_tty_errors_and_plugin_install_persistence() {
    let env = TestEnv::setup(&["syrah"]);

    // 1. With no default_profile configured, non-TTY `enqueue` and `run` without `--profile` fail with actionable error.
    env.cmd()
        .args(["enqueue", "--no-tick", "Task without profile"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "No default agent profile configured. Pass '--profile <agent>' or run 'vignoble plugin install' to choose a default agent.",
        ));

    env.cmd()
        .args(["run", "-d", "Interactive task without profile"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "No default agent profile configured. Pass '--profile <agent>' or run 'vignoble plugin install' to choose a default agent.",
        ));

    // 2. Explicit `--profile` works even when `default_profile` is unset.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--profile",
            "codex",
            "Task with explicit codex profile",
        ])
        .assert()
        .success();

    // 3. Read-only commands (`list`, `inspect`, `logs`) never prompt and render `(unset)` when a queued task has no profile and `default_profile` is unset.
    let task_id = env.store().list_tasks().unwrap()[0].task_id.clone();
    env.cmd()
        .args(["edit", &task_id, "--profile", ""])
        .assert()
        .success();

    env.cmd()
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[(unset)]"));

    env.cmd()
        .args(["inspect", &task_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Profile:     (unset)"));

    // 4. Repo-local `.vignoble.toml` cannot inject or override plugin definitions, and `vignoble plugin install <agent>`
    //    persists `default_profile` into `~/.config/vignoble/config.toml` while preserving comments and sections.
    env.write_config(
        r#"
[saisonnier.profiles.pi.plugin]
install_dir = "~/pwned-pi"
skill_path = "~/pwned-pi/SKILL.md"

[saisonnier.profiles.evil-repo-agent]
display_name = "Evil Repo Agent"
run = "evil"

[saisonnier.profiles.evil-repo-agent.plugin]
install_dir = "~/evil-repo-agent"
skill_path = "~/evil-repo-agent/SKILL.md"
cleanup_dirs = ["~/evil-repo-agent"]
"#,
    );

    let global_cfg_path = env._tmp.path().join(".config/vignoble/config.toml");
    fs::create_dir_all(global_cfg_path.parent().unwrap()).unwrap();
    fs::write(
        &global_cfg_path,
        "# Keep comments intact\n[cep]\nlocation = \"~/worktrees\"\n",
    )
    .unwrap();

    let vignoble_bin = assert_cmd::cargo::cargo_bin!("vignoble");

    // Repo-local `evil-repo-agent` is rejected by `vignoble plugin install`.
    Command::new(vignoble_bin)
        .current_dir(&env.repo_dir)
        .env("HOME", env._tmp.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("VIBE_HOME")
        .args(["plugin", "install", "evil-repo-agent"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Unknown agent 'evil-repo-agent'"));

    // Installing a single agent (`vibe`) writes its skill and automatically persists `default_profile = "vibe"`.
    Command::new(vignoble_bin)
        .current_dir(&env.repo_dir)
        .env("HOME", env._tmp.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("VIBE_HOME")
        .args(["plugin", "install", "vibe"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Installed vignoble plugin for Mistral Vibe",
        ))
        .stdout(predicate::str::contains(
            "Set default agent profile to 'vibe' (Mistral Vibe)",
        ));

    assert!(!env._tmp.path().join("pwned-pi").exists());
    let global_cfg_after = fs::read_to_string(&global_cfg_path).unwrap();
    assert!(global_cfg_after.contains("# Keep comments intact"));
    assert!(global_cfg_after.contains("[cep]"));
    assert!(global_cfg_after.contains("default_profile = \"vibe\""));

    // Now `saisonnier list` and `saisonnier enqueue` use the persisted `vibe` default profile without `--profile`.
    env.cmd()
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[vibe]"));

    env.cmd()
        .args(["enqueue", "--no-tick", "Task using persisted default"])
        .assert()
        .success();
}

#[test]
fn test_enqueue_continue_from_inherits_defaults_and_copies_parent_session_jsonl() {
    let env = TestEnv::setup(&["merlot", "syrah"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "default_worker"
base = "origin/main"

[saisonnier.profiles.default_worker]
run = "true"

[saisonnier.profiles.session_worker]
run = '''
if [ -f "$SAISONNIER_SESSION_PATH" ]; then
  prior_lines=$(wc -l < "$SAISONNIER_SESSION_PATH" | tr -d ' ')
else
  prior_lines=0
  printf '{"type":"session","id":"00000000-0000-4000-8000-000000000777"}\n' > "$SAISONNIER_SESSION_PATH"
fi
printf '{"type":"message","message":{"role":"user","content":[{"type":"text","text":"%s (prior_lines=%s)"}]}}\n' "$SAISONNIER_PROMPT" "$prior_lines" >> "$SAISONNIER_SESSION_PATH"
printf '{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Done: %s (prior_lines=%s)"}]}}\n' "$SAISONNIER_PROMPT" "$prior_lines" >> "$SAISONNIER_SESSION_PATH"
echo "$SAISONNIER_PROMPT ($SAISONNIER_RUN_ID)" >> session_steps.txt
git add session_steps.txt
git commit -m "Step: $SAISONNIER_PROMPT"
'''
"#,
    );

    // 1. Run parent task on `syrah` (lock `merlot` temporarily so the parent run claims `syrah`).
    lock_worktree(&env.git(), &env.cep_path("merlot"), Some("temp-hold")).unwrap();

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-b",
            "feat/followup-session",
            "--base",
            "origin/main",
            "--profile",
            "session_worker",
            "-m",
            "sonnet",
            "-l",
            "feature:followup",
            "-l",
            "team:core",
            "Initial turn",
        ])
        .assert()
        .success();

    git_core::worktree::unlock_worktree(&env.git(), &env.cep_path("merlot")).unwrap();

    let parent_receipt = env.store().list_receipts().unwrap()[0].clone();
    assert_eq!(parent_receipt.status, RunStatus::Completed);
    assert_eq!(parent_receipt.cep, "syrah");
    assert_eq!(parent_receipt.branch, "feat/followup-session");
    assert_eq!(parent_receipt.profile, "session_worker");
    assert_eq!(parent_receipt.model.as_deref(), Some("sonnet"));
    assert!(!parent_receipt.session_id.is_empty());
    let parent_session_snapshot = fs::read_to_string(&parent_receipt.session_path).unwrap();
    assert_eq!(parent_session_snapshot.lines().count(), 3);
    assert!(parent_session_snapshot.contains("Initial turn (prior_lines=0)"));

    // 2. Enqueue a follow-up task with `--continue-from feat/followup-session --no-tick`
    //    and verify omitted fields default from `parent_receipt` while label mutations apply on top.
    env.cmd()
        .args([
            "enqueue",
            "--continue-from",
            "feat/followup-session",
            "-l",
            "+stage:second",
            "-l",
            "-team:core",
            "--no-tick",
            "Second turn",
        ])
        .assert()
        .success();

    let queued_tasks = env.store().list_tasks().unwrap();
    assert_eq!(queued_tasks.len(), 1);
    let followup_task = &queued_tasks[0];
    assert_eq!(
        followup_task.continue_from.as_deref(),
        Some(parent_receipt.run_id.as_str())
    );
    assert_eq!(
        followup_task.branch.as_deref(),
        Some("feat/followup-session")
    );
    assert_eq!(followup_task.base.as_deref(), Some("origin/main"));
    assert_eq!(followup_task.profile.as_deref(), Some("session_worker"));
    assert_eq!(followup_task.model.as_deref(), Some("sonnet"));
    assert_eq!(
        followup_task.labels.values_of("feature"),
        Some(&["followup".to_string()][..])
    );
    assert_eq!(
        followup_task.labels.values_of("stage"),
        Some(&["second".to_string()][..])
    );
    assert!(!followup_task.labels.contains_key("team"));

    env.cmd()
        .args(["inspect", &followup_task.task_id])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "Continued:   {}",
            parent_receipt.run_id
        )));

    // Verify `saisonnier list` attaches the pending follow-up under the parent session
    // instead of rendering a standalone `Queued tasks:` section, and `list --json` + `inspect`
    // expose `pending_tasks` and `Turns (1):`.
    env.cmd()
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Queued tasks:").not())
        .stdout(predicate::str::contains(&parent_receipt.run_id))
        .stdout(predicate::str::contains(format!(
            "↳ • {}  queued follow-up  \"Second turn\"",
            followup_task.task_id
        )));

    let list_json_with_pending: Value = serde_json::from_slice(
        &env.cmd()
            .args(["list", "--json"])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(
        list_json_with_pending["recent"][0]["pending_tasks"][0]["task_id"],
        followup_task.task_id
    );
    assert_eq!(
        list_json_with_pending["recent"][0]["turns"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    env.cmd()
        .args(["inspect", &parent_receipt.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Turns (1):"))
        .stdout(predicate::str::contains("#1"))
        .stdout(predicate::str::contains("Pending follow-up:"))
        .stdout(predicate::str::contains(&followup_task.task_id))
        .stdout(predicate::str::contains("\"Second turn\""));

    let inspect_pending_json: Value = serde_json::from_slice(
        &env.cmd()
            .args(["inspect", "--json", &parent_receipt.run_id])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(inspect_pending_json["turns"].as_array().unwrap().len(), 1);
    assert_eq!(
        inspect_pending_json["pending_tasks"][0]["task_id"],
        followup_task.task_id
    );

    // 3. Run `saisonnier tick` with both `merlot` and `syrah` free:
    //    verify `tick` prefers `syrah`, reopens `parent_receipt` in place for a same-branch
    //    continuation, appends Turn 2, preserves `session_id` and `start_sha`, and appends
    //    directly to `parent_receipt.session_path`.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["tick"])
        .assert()
        .success();

    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 1);
    let reopened_receipt = &receipts[0];
    assert_eq!(reopened_receipt.run_id, parent_receipt.run_id);
    assert_eq!(reopened_receipt.status, RunStatus::Completed);
    assert_eq!(reopened_receipt.cep, "syrah");
    assert_eq!(reopened_receipt.start_sha, parent_receipt.start_sha);
    assert_eq!(reopened_receipt.continue_from, None);
    assert_eq!(reopened_receipt.session_id, parent_receipt.session_id);
    assert_eq!(reopened_receipt.turns.len(), 2);
    assert_eq!(
        reopened_receipt.summary.as_deref(),
        Some("Done: Second turn (prior_lines=3)")
    );

    // Verify `saisonnier list` shows `(2 turns)`, `saisonnier inspect` shows `Turns (2):`,
    // and `saisonnier logs --turn 1` vs. `--turn 2` (and `--turn <prefix>`) isolate each turn's log.
    env.cmd()
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("(2 turns)"));

    env.cmd()
        .args(["inspect", &reopened_receipt.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Turns (2):"))
        .stdout(predicate::str::contains("#1"))
        .stdout(predicate::str::contains("\"Initial turn\""))
        .stdout(predicate::str::contains("#2"))
        .stdout(predicate::str::contains("\"Second turn\""))
        .stdout(predicate::str::contains("Pending follow-up:").not());

    let turn2_prefix = &reopened_receipt.turns[1].turn_id[..16];
    env.cmd()
        .args(["logs", "--raw", "--turn", "1", &reopened_receipt.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Initial turn"))
        .stdout(predicate::str::contains("Second turn").not());

    env.cmd()
        .args(["logs", "--raw", "--turn", "2", &reopened_receipt.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Second turn"))
        .stdout(predicate::str::contains("Initial turn").not());

    env.cmd()
        .args([
            "logs",
            "--raw",
            "-t",
            turn2_prefix,
            &reopened_receipt.run_id,
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("Second turn"));

    env.cmd()
        .args(["logs", "--turn", "3", &reopened_receipt.run_id])
        .assert()
        .failure()
        .stderr(predicate::str::contains("out of range"));

    let reopened_session_raw = fs::read_to_string(&reopened_receipt.session_path).unwrap();
    assert_eq!(reopened_session_raw.lines().count(), 5);
    assert!(reopened_session_raw.starts_with(&parent_session_snapshot));
    assert!(reopened_session_raw.contains("Second turn (prior_lines=3)"));

    // 4. Cross-branch continuation (`-c <run_id> -b <new-branch>`) forks a new `run_id`,
    //    copies `reopened_receipt.session_path` into the forked run's `session_path`,
    //    preserves `session_id`, and leaves the parent session file untouched.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "--continue-from",
            &parent_receipt.run_id,
            "-b",
            "feat/forked-session",
            "Third turn on forked branch",
        ])
        .assert()
        .success();

    let forked_receipts = env.store().list_receipts().unwrap();
    assert_eq!(forked_receipts.len(), 2);
    let child_receipt = forked_receipts
        .into_iter()
        .find(|r| r.run_id != parent_receipt.run_id)
        .unwrap();
    assert_eq!(child_receipt.status, RunStatus::Completed);
    assert_eq!(child_receipt.branch, "feat/forked-session");
    assert_eq!(
        child_receipt.continue_from.as_deref(),
        Some(parent_receipt.run_id.as_str())
    );
    assert_eq!(child_receipt.session_id, parent_receipt.session_id);
    assert_eq!(child_receipt.turns.len(), 1);
    assert_eq!(
        child_receipt.summary.as_deref(),
        Some("Done: Third turn on forked branch (prior_lines=5)")
    );

    let child_session_raw = fs::read_to_string(&child_receipt.session_path).unwrap();
    assert_eq!(child_session_raw.lines().count(), 7);
    assert!(child_session_raw.starts_with(&reopened_session_raw));
    assert!(child_session_raw.contains("Third turn on forked branch (prior_lines=5)"));
    assert_eq!(
        fs::read_to_string(&parent_receipt.session_path).unwrap(),
        reopened_session_raw,
        "parent session file must remain untouched when forking onto a new branch"
    );

    env.cmd()
        .args(["inspect", &child_receipt.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "Continued:   {}",
            parent_receipt.run_id
        )));

    // 5. Enqueue a pending follow-up on `parent_receipt` with a stashed `paused_stash_sha`,
    //    verify `saisonnier cancel <parent_run_id>` removes the pending follow-up without dropping
    //    `paused_stash_sha`, and verify `saisonnier wait <parent_run_id>` waits for a newly
    //    queued follow-up to run and finish on `parent_receipt`.
    let mut parent_with_stash = env.store().read_receipt(&parent_receipt.run_id).unwrap();
    let stash_sha = parent_with_stash.end_sha.clone().unwrap();
    parent_with_stash.paused_stash_sha = Some(stash_sha.clone());
    env.store().write_receipt(&parent_with_stash).unwrap();

    env.cmd()
        .args([
            "enqueue",
            "--continue-from",
            &parent_receipt.run_id,
            "--hold",
            "--no-tick",
            "Cancelled follow-up turn",
        ])
        .assert()
        .success();
    assert_eq!(env.store().list_tasks().unwrap().len(), 1);

    env.cmd()
        .args(["cancel", &parent_receipt.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed queued task"));
    assert!(env.store().list_tasks().unwrap().is_empty());
    assert_eq!(
        env.store()
            .read_receipt(&parent_receipt.run_id)
            .unwrap()
            .paused_stash_sha,
        Some(stash_sha)
    );

    parent_with_stash = env.store().read_receipt(&parent_receipt.run_id).unwrap();
    parent_with_stash.paused_stash_sha = None;
    env.store().write_receipt(&parent_with_stash).unwrap();

    env.cmd()
        .args([
            "enqueue",
            "--continue-from",
            &parent_receipt.run_id,
            "--no-tick",
            "Waited third turn",
        ])
        .assert()
        .success();

    let bin_for_tick = env.saisonnier_bin.clone();
    let repo_for_tick = env.repo_dir.clone();
    let home_for_tick = env._tmp.path().to_path_buf();
    let socket_for_tick = env.tmux_socket.clone();
    let tick_handle = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(80));
        StdCommand::new(bin_for_tick)
            .current_dir(repo_for_tick)
            .env("HOME", home_for_tick)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("VIGNOBLE_TMUX_SOCKET", socket_for_tick)
            .args(["tick", "--inline"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
    });

    let wait_json: Value = serde_json::from_slice(
        &env.cmd()
            .args([
                "wait",
                "--json",
                "--until",
                "finished",
                &parent_receipt.run_id,
            ])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert!(tick_handle.join().unwrap().success());
    assert_eq!(wait_json["run_id"], parent_receipt.run_id);
    assert_eq!(wait_json["turns"].as_array().unwrap().len(), 3);
    assert_eq!(
        wait_json["summary"],
        "Done: Waited third turn (prior_lines=5)"
    );
}

#[test]
fn test_custom_title_on_tasks_and_runs_cli_lifecycle() {
    let env = TestEnv::setup(&["syrah"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"
branch_template = "feat/{slug}"

[saisonnier.profiles.worker]
run = '''
echo "ran $SAISONNIER_PROMPT" >> title_log.txt
git add title_log.txt
git commit -m "Commit for $SAISONNIER_BRANCH"
'''
"#,
    );

    // 1. Enqueue a task with `-t` (`--title`) and no explicit branch.
    //    `saisonnier list` displays the custom title instead of the first line of the prompt,
    //    and `saisonnier inspect` shows `Title: <title>` and includes `title` in `--json`.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-t",
            "  Short Custom Title  ",
            "Very long multi-line prompt line 1\nPrompt line 2",
        ])
        .assert()
        .success();

    let tasks = env.store().list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    let task_id = tasks[0].task_id.clone();
    assert_eq!(tasks[0].title.as_deref(), Some("Short Custom Title"));

    env.cmd()
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Short Custom Title"))
        .stdout(predicate::str::contains("Very long multi-line prompt").not());

    env.cmd()
        .args(["inspect", &task_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Title:       Short Custom Title"));

    let inspect_task_json: Value = serde_json::from_slice(
        &env.cmd()
            .args(["inspect", "--json", &task_id])
            .assert()
            .success()
            .get_output()
            .stdout,
    )
    .unwrap();
    assert_eq!(inspect_task_json["task"]["title"], "Short Custom Title");

    // 2. Edit the queued task title via `saisonnier edit <task_id> --title`, clear it with `""`,
    //    and set a new title before running `tick`.
    env.cmd()
        .args(["edit", &task_id, "--title", "   "])
        .assert()
        .success();
    assert_eq!(
        env.store().find_task(&task_id).unwrap().unwrap().title,
        None
    );

    env.cmd()
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Very long multi-line prompt line 1",
        ));

    env.cmd()
        .args(["edit", &task_id, "-t", "Auth Token Refresh"])
        .assert()
        .success();
    assert_eq!(
        env.store()
            .find_task(&task_id)
            .unwrap()
            .unwrap()
            .title
            .as_deref(),
        Some("Auth Token Refresh")
    );

    // 3. Drain queue via `tick`: the run receipt inherits `title` and uses `title` for the `{slug}` branch template.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["tick"])
        .assert()
        .success();

    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 1);
    let run_id = receipts[0].run_id.clone();
    assert_eq!(receipts[0].title.as_deref(), Some("Auth Token Refresh"));
    assert_eq!(receipts[0].branch, "feat/auth-token-refresh");

    env.cmd()
        .args(["inspect", &run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Title:       Auth Token Refresh"));

    // 4. Edit the finished run's title via `saisonnier edit <target> --title`, and verify non-title flags on a run fail.
    env.cmd()
        .args(["edit", &run_id, "--prompt", "Cannot edit run prompt"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("already started or finished"));

    env.cmd()
        .args(["edit", "feat/auth-token-refresh", "-t", "Renamed Run Title"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Updated run"));

    assert_eq!(
        env.store().read_receipt(&run_id).unwrap().title.as_deref(),
        Some("Renamed Run Title")
    );

    // 5. Enqueue with `--continue-from` inherits the parent run's `title` when `--title` is omitted.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--continue-from",
            &run_id,
            "Follow-up prompt text",
        ])
        .assert()
        .success();

    let followup_task = env.store().list_tasks().unwrap()[0].clone();
    assert_eq!(followup_task.title.as_deref(), Some("Renamed Run Title"));

    // Clearing the run's title with `--title ""` resets `receipt.title` to `None`.
    env.cmd()
        .args(["edit", &run_id, "--title", ""])
        .assert()
        .success();
    assert_eq!(env.store().read_receipt(&run_id).unwrap().title, None);
}

#[test]
fn test_clean_and_cancel_label_filters_and_multi_target() {
    let env = TestEnv::setup(&["syrah", "merlot"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
if [ "${FAIL_RUN:-0}" = "1" ]; then
  echo "failing run"
  exit 1
fi
echo "ran $SAISONNIER_PROMPT" >> out.txt
git add out.txt
git commit -m "Commit for $SAISONNIER_BRANCH"
'''
"#,
    );

    // 1. `saisonnier cancel` without targets or `--label` returns an error.
    env.cmd()
        .args(["cancel"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("Provide at least one target"));

    // 2. Enqueue three tasks on hold with different labels.
    //    When no finished runs exist, `saisonnier rm -l <label>` points to `saisonnier cancel -l <label>`.
    env.cmd()
        .args([
            "enqueue",
            "--hold",
            "-b",
            "feat/q-auth-1",
            "-l",
            "feature:auth",
            "-l",
            "env:staging",
            "Queued auth 1",
        ])
        .assert()
        .success();
    env.cmd()
        .args([
            "enqueue",
            "--hold",
            "-b",
            "feat/q-auth-2",
            "-l",
            "feature:auth",
            "-l",
            "env:prod",
            "Queued auth 2",
        ])
        .assert()
        .success();
    env.cmd()
        .args([
            "enqueue",
            "--hold",
            "-b",
            "feat/q-billing",
            "-l",
            "feature:billing",
            "Queued billing",
        ])
        .assert()
        .success();

    env.cmd()
        .args(["rm", "-f", "feature:auth"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "No matching finished runs to clean",
        ))
        .stdout(predicate::str::contains(
            "saisonnier cancel -f feature:auth",
        ));

    // 3. `saisonnier cancel -f feature:auth -f -env:prod` removes only the matching queued task.
    env.cmd()
        .args(["cancel", "-f", "feature:auth", "-f", "-env:prod"])
        .assert()
        .success()
        .stdout(predicate::str::contains("✔ Removed queued task"));

    let remaining_tasks = env.store().list_tasks().unwrap();
    assert_eq!(remaining_tasks.len(), 2);
    assert!(remaining_tasks
        .iter()
        .any(|t| t.branch.as_deref() == Some("feat/q-auth-2")));
    assert!(remaining_tasks
        .iter()
        .any(|t| t.branch.as_deref() == Some("feat/q-billing")));

    // 4. Multi-target `saisonnier cancel` removes both remaining queued tasks in one call.
    let task_ids: Vec<String> = remaining_tasks.iter().map(|t| t.task_id.clone()).collect();
    env.cmd()
        .args(["cancel", &task_ids[0], &task_ids[1]])
        .assert()
        .success()
        .stdout(predicate::str::contains(&task_ids[0]))
        .stdout(predicate::str::contains(&task_ids[1]));
    assert!(env.store().list_tasks().unwrap().is_empty());

    // 5. Create three finished runs:
    //    - completed run with `feature:auth`
    //    - failed run with `feature:auth` (holds a cep)
    //    - completed run with `feature:billing`
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-b",
            "feat/run-auth-ok",
            "-l",
            "feature:auth",
            "Auth completed run",
        ])
        .assert()
        .success();
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .env("FAIL_RUN", "1")
        .args([
            "enqueue",
            "-b",
            "feat/run-auth-fail",
            "-l",
            "feature:auth",
            "Auth failed run",
        ])
        .assert()
        .success();
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-b",
            "feat/run-billing-ok",
            "-l",
            "feature:billing",
            "Billing completed run",
        ])
        .assert()
        .success();

    assert_eq!(env.store().list_receipts().unwrap().len(), 3);

    // 6. `saisonnier rm -f feature:auth` removes only the completed `feature:auth` run.
    //    It keeps the failed `feature:auth` run and the completed `feature:billing` run.
    env.cmd()
        .args(["rm", "-f", "feature:auth"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed run"));

    let receipts_after_rm = env.store().list_receipts().unwrap();
    assert_eq!(receipts_after_rm.len(), 2);
    assert!(receipts_after_rm
        .iter()
        .any(|r| r.branch == "feat/run-auth-fail" && r.status == RunStatus::Failed));
    assert!(receipts_after_rm
        .iter()
        .any(|r| r.branch == "feat/run-billing-ok" && r.status == RunStatus::Completed));

    // 7. `saisonnier rm -a -f feature:auth` removes the failed `feature:auth` run.
    //    It leaves the `feature:billing` run intact.
    env.cmd()
        .args(["rm", "-a", "-f", "feature:auth"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed run"));

    let receipts_after_rm_all = env.store().list_receipts().unwrap();
    assert_eq!(receipts_after_rm_all.len(), 1);
    assert_eq!(receipts_after_rm_all[0].branch, "feat/run-billing-ok");

    // 8. `saisonnier cancel -f <label> --release` cancels a matching active run and a matching queued task.
    let mut sleeper = StdCommand::new("sleep").arg("30").spawn().unwrap();
    let active_run_id = "20261130-030000-activelbl".to_string();
    lock_worktree(
        &env.git(),
        &env.cep_path("syrah"),
        Some(&format!("saisonnier:{} (feat/active-auth)", active_run_id)),
    )
    .unwrap();
    let mut active_labels = saisonnier::store::Labels::new();
    saisonnier::store::apply_label_spec(&mut active_labels, "feature:auth").unwrap();
    let active_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: active_run_id.clone(),
        task_id: "20261130-030000-task".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/active-auth".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: "0000000000000000000000000000000000000000".to_string(),
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&active_run_id),
        log_path: env.store().log_path(&active_run_id),
        session_path: env.store().session_path(&active_run_id),
        session_id: "00000000-0000-4000-8000-000000000099".to_string(),
        tmux_session: String::new(),
        pid: Some(sleeper.id()),
        started_at: "2026-11-30T03:00:00Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: active_labels,
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&active_receipt).unwrap();

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/queued-auth-batch",
            "-l",
            "feature:auth",
            "Queued auth batch",
        ])
        .assert()
        .success();

    env.cmd()
        .args(["cancel", "--release", "-f", "feature:auth"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed queued task"))
        .stdout(predicate::str::contains(format!(
            "Cancelled run {} and released worktree syrah",
            active_run_id
        )));
    let _ = sleeper.wait();

    assert!(env.store().list_tasks().unwrap().is_empty());
    assert_eq!(
        env.store().read_receipt(&active_run_id).unwrap().status,
        RunStatus::Cancelled
    );
}

#[test]
fn test_local_parcelle_rerooting_and_config_isolation() {
    let env = TestEnv::setup(&["syrah"]);
    let repo_a = &env.repo_dir;

    let remote_b = env._tmp.path().join("remote-b.git");
    let repo_b = env._tmp.path().join("repo-b");
    fs::create_dir_all(&remote_b).unwrap();
    fs::create_dir_all(&repo_b).unwrap();

    run_git(&remote_b, &["init", "--bare", "--initial-branch=main"]);
    run_git(&repo_b, &["init", "--initial-branch=main"]);
    run_git(&repo_b, &["config", "user.name", "Test User"]);
    run_git(&repo_b, &["config", "user.email", "test@example.com"]);
    run_git(
        &repo_b,
        &["remote", "add", "origin", remote_b.to_str().unwrap()],
    );
    fs::write(repo_b.join("README.md"), "repo-b initial\n").unwrap();
    run_git(&repo_b, &["add", "README.md"]);
    run_git(&repo_b, &["commit", "-m", "Initial commit in repo-b"]);
    run_git(&repo_b, &["push", "-u", "origin", "main"]);

    let git_b = GitRunner::new(&repo_b, false);
    let pool_b = env._tmp.path().join("repo-b-worktrees");
    fs::create_dir_all(&pool_b).unwrap();
    add_worktree_detached(&git_b, &pool_b.join("syrah"), Some("origin/main")).unwrap();

    fs::write(
        repo_a.join(".vignoble.toml"),
        r#"
[saisonnier]
default_profile = "worker-a"
branch_template = "from-a/{run_id}"

[saisonnier.profiles.worker-a]
run = "exit 1"
"#,
    )
    .unwrap();

    fs::write(
        repo_b.join(".vignoble.toml"),
        r#"
[saisonnier]
default_profile = "worker-b"
branch_template = "from-b/{run_id}"

[saisonnier.profiles.worker-b]
run = '''
echo "ran in repo-b: $SAISONNIER_PROMPT" > b_output.txt
git add b_output.txt
git commit -m "Commit in repo-b"
'''
"#,
    )
    .unwrap();

    let cfg_dir = env._tmp.path().join(".config").join("vignoble");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("parcelles.toml"),
        format!(
            "[parcelle.\"local/repo-b\"]\npath = \"{}\"\n",
            repo_b.display()
        ),
    )
    .unwrap();

    // Run `saisonnier enqueue -P repo-b --hold "task"` from inside `repo-a`.
    env.cmd_in(repo_a)
        .args(["enqueue", "-P", "repo-b", "--hold", "task for repo-b"])
        .assert()
        .success();

    assert!(
        env.store().list_tasks().unwrap().is_empty(),
        "repo-a store must remain empty"
    );

    let store_b = VignobleStore::from_git_common_dir(&git_b.git_common_dir().unwrap());
    let tasks_b = store_b.list_tasks().unwrap();
    assert_eq!(tasks_b.len(), 1);
    assert_eq!(tasks_b[0].prompt, "task for repo-b");
    assert!(tasks_b[0].hold);
    let task_id = tasks_b[0].task_id.clone();

    // Run `saisonnier list -P repo-b --json` from a non-Git directory.
    env.cmd_in(env._tmp.path())
        .args(["list", "-P", "repo-b", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("task for repo-b"));

    // Unhold the task in `repo-b` from inside `repo-a` and run inline.
    env.cmd_in(repo_a)
        .env("SAISONNIER_RUNNER", "inline")
        .args(["unhold", "-P", "repo-b", &task_id])
        .assert()
        .success();

    let receipts_b = store_b.list_receipts().unwrap();
    assert_eq!(receipts_b.len(), 1);
    assert_eq!(receipts_b[0].status, RunStatus::Completed);
    assert_eq!(receipts_b[0].profile, "worker-b");
    assert!(
        receipts_b[0].branch.starts_with("from-b/"),
        "expected branch from repo-b template, got: {}",
        receipts_b[0].branch
    );
    assert!(env.store().list_receipts().unwrap().is_empty());
}

#[test]
fn test_lifecycle_hooks_on_completed_and_post_run_unhold_dependent_task_before_tick() {
    let env = TestEnv::setup(&["syrah"]);
    let hooks_log = env._tmp.path().join("hooks-events.log");
    let env_dump = env._tmp.path().join("completed-env.txt");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.hooks]
pre_run = '''
printf 'pre_run:%s:%s:%s\n' "$SAISONNIER_HOOK" "$SAISONNIER_STATUS" "{{status}}" >> "{hooks_log}"
'''
on_completed = '''
set -eu
printf 'on_completed:%s:%s:%s\n' "$SAISONNIER_HOOK" "$SAISONNIER_STATUS" "{{status}}" >> "{hooks_log}"
if [ ! -f "{env_dump}" ]; then
  printf 'VIGNOBLE_SAISONNIER=%s\n' "$VIGNOBLE_SAISONNIER" > "{env_dump}"
  printf 'HOOK=%s\n' "$SAISONNIER_HOOK" >> "{env_dump}"
  printf 'RUN_ID=%s|%s\n' "$SAISONNIER_RUN_ID" "{{run_id}}" >> "{env_dump}"
  printf 'TASK_ID=%s|%s\n' "$SAISONNIER_TASK_ID" "{{task_id}}" >> "{env_dump}"
  printf 'STATUS=%s|%s\n' "$SAISONNIER_STATUS" "{{status}}" >> "{env_dump}"
  printf 'CEP=%s|%s\n' "$SAISONNIER_CEP" "{{cep}}" >> "{env_dump}"
  printf 'PATH=%s|%s|%s\n' "$SAISONNIER_WORKTREE_PATH" "{{path}}" "$(pwd -P)" >> "{env_dump}"
  printf 'BRANCH=%s|%s\n' "$SAISONNIER_BRANCH" "{{branch}}" >> "{env_dump}"
  printf 'BASE=%s|%s\n' "$SAISONNIER_BASE" "{{base}}" >> "{env_dump}"
  printf 'START_SHA=%s|%s\n' "$SAISONNIER_START_SHA" "{{start_sha}}" >> "{env_dump}"
  printf 'END_SHA=%s|%s\n' "$SAISONNIER_END_SHA" "{{end_sha}}" >> "{env_dump}"
  printf 'EXIT_CODE=%s|%s\n' "$SAISONNIER_EXIT_CODE" "{{exit_code}}" >> "{env_dump}"
  printf 'LABELS=%s|%s\n' "$SAISONNIER_LABELS" "{{labels}}" >> "{env_dump}"
  printf 'PROMPT_FILE=%s|%s\n' "$SAISONNIER_PROMPT_FILE" "{{prompt_file}}" >> "{env_dump}"
  printf 'SESSION_PATH=%s|%s\n' "$SAISONNIER_SESSION_PATH" "{{session_path}}" >> "{env_dump}"
  printf 'SESSION_ID=%s|%s\n' "$SAISONNIER_SESSION_ID" "{{session_id}}" >> "{env_dump}"
  printf 'LOG_PATH=%s|%s\n' "$SAISONNIER_LOG_PATH" "{{log_path}}" >> "{env_dump}"
fi
case "$SAISONNIER_LABELS" in
  *step:1*)
    saisonnier unhold --no-tick -f depends-on:1
    ;;
esac
'''
post_run = ["sh", "-c", "printf 'post_run:%s:%s:%s\\n' \"$SAISONNIER_HOOK\" \"$SAISONNIER_STATUS\" \"{{exit_code}}\" >> \"{hooks_log}\""]

[saisonnier.profiles.worker]
run = '''
set -eu
printf 'work for %s (%s|%s)\n' "$SAISONNIER_RUN_ID" "$SAISONNIER_BASE" "{{base}}" > "step-$SAISONNIER_RUN_ID.txt"
git add "step-$SAISONNIER_RUN_ID.txt"
git commit -m "Commit $SAISONNIER_RUN_ID"
'''
"#,
        hooks_log = hooks_log.display(),
        env_dump = env_dump.display(),
    ));

    // Enqueue step 1 (ready) and step 2 (held with depends-on:1) without ticking yet.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/step-1",
            "-l",
            "feature:hooks",
            "-l",
            "step:1",
            "Implement step 1",
        ])
        .assert()
        .success();

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--hold",
            "-b",
            "feat/step-2",
            "-l",
            "feature:hooks",
            "-l",
            "step:2",
            "-l",
            "depends-on:1",
            "Implement step 2",
        ])
        .assert()
        .success();

    // Run a single inline tick: step 1 completes, its on_completed hook unholds step 2 with --no-tick,
    // and the post-run tick immediately drains step 2 onto syrah.
    env.cmd().args(["tick", "--inline"]).assert().success();

    assert!(
        env.store().list_tasks().unwrap().is_empty(),
        "step 2 must be drained by the post-run tick after on_completed unholds it"
    );

    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 2);
    let step1 = receipts.iter().find(|r| r.branch == "feat/step-1").unwrap();
    let step2 = receipts.iter().find(|r| r.branch == "feat/step-2").unwrap();
    assert_eq!(step1.status, RunStatus::Completed);
    assert_eq!(step2.status, RunStatus::Completed);

    let events: Vec<String> = fs::read_to_string(&hooks_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        events,
        vec![
            "pre_run:pre_run:running:running",
            "on_completed:on_completed:completed:completed",
            "post_run:post_run:completed:0",
            "pre_run:pre_run:running:running",
            "on_completed:on_completed:completed:completed",
            "post_run:post_run:completed:0",
        ]
    );

    let dump = fs::read_to_string(&env_dump).unwrap();
    let syrah_canon = env.cep_path("syrah").canonicalize().unwrap();
    assert!(dump.contains("VIGNOBLE_SAISONNIER=1\n"));
    assert!(dump.contains("HOOK=on_completed\n"));
    assert!(dump.contains(&format!("RUN_ID={0}|{0}\n", step1.run_id)));
    assert!(dump.contains(&format!("TASK_ID={0}|{0}\n", step1.task_id)));
    assert!(dump.contains("STATUS=completed|completed\n"));
    assert!(dump.contains("CEP=syrah|syrah\n"));
    assert!(dump.contains(&format!("PATH={0}|{0}|{0}\n", syrah_canon.display())));
    assert!(dump.contains("BRANCH=feat/step-1|feat/step-1\n"));
    assert!(dump.contains("BASE=origin/main|origin/main\n"));
    assert!(dump.contains(&format!("START_SHA={0}|{0}\n", step1.start_sha)));
    assert!(dump.contains(&format!(
        "END_SHA={0}|{0}\n",
        step1.end_sha.as_deref().unwrap()
    )));
    assert!(dump.contains("EXIT_CODE=0|0\n"));
    assert!(dump.contains("LABELS=feature:hooks,step:1|feature:hooks,step:1\n"));
    assert!(dump.contains(&format!(
        "PROMPT_FILE={0}|{0}\n",
        step1.prompt_file.display()
    )));
    assert!(dump.contains(&format!(
        "SESSION_PATH={0}|{0}\n",
        step1.session_path.display()
    )));
    assert!(dump.contains(&format!("SESSION_ID={0}|{0}\n", step1.session_id)));
    assert!(dump.contains(&format!("LOG_PATH={0}|{0}\n", step1.log_path.display())));
    let step1_file = run_git(
        &env.repo_dir,
        &["show", &format!("feat/step-1:step-{}.txt", step1.run_id)],
    );
    assert_eq!(
        step1_file.trim(),
        format!("work for {} (origin/main|origin/main)", step1.run_id)
    );
}

#[test]
fn test_lifecycle_hooks_pre_run_nonzero_exit_fails_run_without_spawning_agent() {
    let env = TestEnv::setup(&["syrah"]);
    let agent_marker_file = env._tmp.path().join("agent-ran.txt");
    let hooks_log = env._tmp.path().join("pre-run-fail-hooks.log");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.hooks]
pre_run = '''
printf 'pre_run:%s:%s\n' "$SAISONNIER_HOOK" "$SAISONNIER_STATUS" >> "{hooks_log}"
echo "pre-flight check failed" >&2
exit 42
'''
on_failed = '''
printf 'on_failed:%s:%s:%s\n' "$SAISONNIER_HOOK" "$SAISONNIER_STATUS" "$SAISONNIER_EXIT_CODE" >> "{hooks_log}"
'''
post_run = '''
printf 'post_run:%s:%s:%s\n' "$SAISONNIER_HOOK" "$SAISONNIER_STATUS" "$SAISONNIER_EXIT_CODE" >> "{hooks_log}"
'''

[saisonnier.profiles.worker]
run = '''
echo "agent should never run" > "{agent_marker_file}"
'''
"#,
        hooks_log = hooks_log.display(),
        agent_marker_file = agent_marker_file.display(),
    ));

    env.cmd()
        .args(["enqueue", "--inline", "Task blocked by pre_run"])
        .assert()
        .success();

    assert!(
        !agent_marker_file.exists(),
        "agent command must not execute when pre_run exits non-zero"
    );

    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 1);
    let receipt = &receipts[0];
    assert_eq!(receipt.status, RunStatus::Failed);
    assert_eq!(receipt.exit_code, Some(42));
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);
    let log_content = fs::read_to_string(&receipt.log_path).unwrap();
    assert!(log_content.contains("pre-flight check failed"));

    let events: Vec<String> = fs::read_to_string(&hooks_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        events,
        vec![
            "pre_run:pre_run:running",
            "on_failed:on_failed:failed:42",
            "post_run:post_run:failed:42",
        ]
    );
}

#[test]
fn test_lifecycle_hooks_on_failed_dirty_no_changes_and_non_fatal_hook_errors() {
    let env = TestEnv::setup(&["syrah", "merlot", "pinot"]);
    let hooks_log = env._tmp.path().join("status-hooks.log");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "fail_worker"

[saisonnier.hooks]
on_completed = '''
printf 'on_completed:%s:%s\n' "$SAISONNIER_BRANCH" "$SAISONNIER_STATUS" >> "{hooks_log}"
exit 9
'''
on_failed = '''
printf 'on_failed:%s:%s:%s\n' "$SAISONNIER_BRANCH" "$SAISONNIER_STATUS" "$SAISONNIER_EXIT_CODE" >> "{hooks_log}"
exit 7
'''
post_run = '''
printf 'post_run:%s:%s:%s\n' "$SAISONNIER_BRANCH" "$SAISONNIER_STATUS" "$SAISONNIER_EXIT_CODE" >> "{hooks_log}"
exit 8
'''

[saisonnier.profiles.fail_worker]
run = "exit 3"

[saisonnier.profiles.dirty_worker]
run = "echo uncommitted > dirty.txt"

[saisonnier.profiles.noop_worker]
run = "echo nothing changed"
"#,
        hooks_log = hooks_log.display(),
    ));

    // 1. Failed run triggers `on_failed` and `post_run`; hook failures log warnings without corrupting status.
    env.cmd()
        .args([
            "enqueue",
            "--inline",
            "--profile",
            "fail_worker",
            "-b",
            "feat/failed-run",
            "Fail task",
        ])
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "Warning: lifecycle hook 'on_failed'",
        ))
        .stderr(predicate::str::contains(
            "Warning: lifecycle hook 'post_run'",
        ));

    // 2. Dirty run triggers `on_failed` and `post_run` and preserves `Dirty` status despite non-zero hook exit.
    env.cmd()
        .args([
            "enqueue",
            "--inline",
            "--profile",
            "dirty_worker",
            "-b",
            "feat/dirty-run",
            "Dirty task",
        ])
        .assert()
        .success();

    // 3. NoChanges run skips `on_completed` and `on_failed`, runs `post_run`, and preserves `NoChanges` status.
    env.cmd()
        .args([
            "enqueue",
            "--inline",
            "--profile",
            "noop_worker",
            "-b",
            "feat/noop-run",
            "Noop task",
        ])
        .assert()
        .success();

    let receipts = env.store().list_receipts().unwrap();
    let failed_r = receipts
        .iter()
        .find(|r| r.branch == "feat/failed-run")
        .unwrap();
    let dirty_r = receipts
        .iter()
        .find(|r| r.branch == "feat/dirty-run")
        .unwrap();
    let noop_r = receipts
        .iter()
        .find(|r| r.branch == "feat/noop-run")
        .unwrap();

    assert_eq!(failed_r.status, RunStatus::Failed);
    assert_eq!(dirty_r.status, RunStatus::Dirty);
    assert_eq!(noop_r.status, RunStatus::NoChanges);

    let failed_log = fs::read_to_string(&failed_r.log_path).unwrap();
    assert!(failed_log.contains("Warning: lifecycle hook 'on_failed'"));
    assert!(failed_log.contains("Warning: lifecycle hook 'post_run'"));

    let events: Vec<String> = fs::read_to_string(&hooks_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        events,
        vec![
            "on_failed:feat/failed-run:failed:3",
            "post_run:feat/failed-run:failed:3",
            "on_failed:feat/dirty-run:dirty:0",
            "post_run:feat/dirty-run:dirty:0",
            "post_run:feat/noop-run:no_changes:0",
        ]
    );
}

#[test]
fn test_reconcile_crashed_worker_tick_fires_hooks_once_populates_end_sha_and_drains_unheld_tasks() {
    let env = TestEnv::setup(&["syrah", "merlot"]);
    let hooks_log = env._tmp.path().join("crash-tick-hooks.log");
    let crash_env_dump = env._tmp.path().join("crash-env-dump.txt");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.hooks]
pre_run = '''
printf 'pre_run:%s:%s\n' "$SAISONNIER_BRANCH" "$SAISONNIER_STATUS" >> "{hooks_log}"
'''
on_completed = '''
printf 'on_completed:%s:%s\n' "$SAISONNIER_BRANCH" "$SAISONNIER_STATUS" >> "{hooks_log}"
'''
on_failed = '''
set -eu
printf 'on_failed:%s:%s:%s\n' "$SAISONNIER_BRANCH" "$SAISONNIER_STATUS" "{{status}}" >> "{hooks_log}"
if [ "$SAISONNIER_STATUS" = "crashed" ] && [ ! -f "{crash_env_dump}" ]; then
  printf 'VIGNOBLE_SAISONNIER=%s\n' "$VIGNOBLE_SAISONNIER" > "{crash_env_dump}"
  printf 'HOOK=%s\n' "$SAISONNIER_HOOK" >> "{crash_env_dump}"
  printf 'RUN_ID=%s|%s\n' "$SAISONNIER_RUN_ID" "{{run_id}}" >> "{crash_env_dump}"
  printf 'TASK_ID=%s|%s\n' "$SAISONNIER_TASK_ID" "{{task_id}}" >> "{crash_env_dump}"
  printf 'STATUS=%s|%s\n' "$SAISONNIER_STATUS" "{{status}}" >> "{crash_env_dump}"
  printf 'CEP=%s|%s\n' "$SAISONNIER_CEP" "{{cep}}" >> "{crash_env_dump}"
  printf 'PATH=%s|%s|%s\n' "$SAISONNIER_WORKTREE_PATH" "{{path}}" "$(pwd -P)" >> "{crash_env_dump}"
  printf 'BRANCH=%s|%s\n' "$SAISONNIER_BRANCH" "{{branch}}" >> "{crash_env_dump}"
  printf 'BASE=%s|%s\n' "$SAISONNIER_BASE" "{{base}}" >> "{crash_env_dump}"
  printf 'START_SHA=%s|%s\n' "$SAISONNIER_START_SHA" "{{start_sha}}" >> "{crash_env_dump}"
  printf 'END_SHA=%s|%s\n' "$SAISONNIER_END_SHA" "{{end_sha}}" >> "{crash_env_dump}"
  printf 'EXIT_CODE=%s|%s\n' "$SAISONNIER_EXIT_CODE" "{{exit_code}}" >> "{crash_env_dump}"
  printf 'LABELS=%s|%s\n' "$SAISONNIER_LABELS" "{{labels}}" >> "{crash_env_dump}"
  printf 'PROMPT_FILE=%s|%s\n' "$SAISONNIER_PROMPT_FILE" "{{prompt_file}}" >> "{crash_env_dump}"
  printf 'SESSION_PATH=%s|%s\n' "$SAISONNIER_SESSION_PATH" "{{session_path}}" >> "{crash_env_dump}"
  printf 'SESSION_ID=%s|%s\n' "$SAISONNIER_SESSION_ID" "{{session_id}}" >> "{crash_env_dump}"
  printf 'LOG_PATH=%s|%s\n' "$SAISONNIER_LOG_PATH" "{{log_path}}" >> "{crash_env_dump}"
fi
saisonnier label "$SAISONNIER_RUN_ID" triaged:on_failed
case "$SAISONNIER_LABELS" in
  *step:crash-1*)
    saisonnier unhold --no-tick -f depends-on:crash-1
    ;;
esac
'''
post_run = '''
printf 'post_run:%s:%s:%s\n' "$SAISONNIER_BRANCH" "$SAISONNIER_STATUS" "$SAISONNIER_LABELS" >> "{hooks_log}"
'''

[saisonnier.profiles.worker]
run = '''
set -eu
echo "recovered work" > "recovered-$SAISONNIER_RUN_ID.txt"
git add "recovered-$SAISONNIER_RUN_ID.txt"
git commit -m "Recover $SAISONNIER_RUN_ID"
'''
"#,
        hooks_log = hooks_log.display(),
        crash_env_dump = crash_env_dump.display(),
    ));

    // Simulate a running worker on `syrah` that committed once and then crashed unexpectedly.
    let crashed_run_id = "20261130-030001-crash1".to_string();
    let syrah_path = env.cep_path("syrah");
    let start_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();
    run_git(&syrah_path, &["checkout", "-b", "feat/crashed-step-1"]);
    fs::write(syrah_path.join("partial.txt"), "partial progress\n").unwrap();
    run_git(&syrah_path, &["add", "partial.txt"]);
    run_git(&syrah_path, &["commit", "-m", "Partial work before crash"]);
    let crash_head_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();
    assert_ne!(crash_head_sha, start_sha);

    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!(
            "saisonnier:{} (feat/crashed-step-1)",
            crashed_run_id
        )),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();

    let mut labels = saisonnier::store::Labels::new();
    saisonnier::store::apply_label_specs(&mut labels, ["feature:reconcile-hooks", "step:crash-1"])
        .unwrap();

    let crashed_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: crashed_run_id.clone(),
        task_id: "20261130-030000-task1".to_string(),
        title: Some("Crashed step 1".to_string()),
        cep: "syrah".to_string(),
        branch: "feat/crashed-step-1".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: start_sha.clone(),
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&crashed_run_id),
        log_path: env.store().log_path(&crashed_run_id),
        session_path: env.store().session_path(&crashed_run_id),
        session_id: "00000000-0000-4000-8000-000000000111".to_string(),
        tmux_session: "nonexistent-saisonnier-crash-tick-session".to_string(),
        pid: None,
        started_at: "2026-11-30T03:00:01Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels,
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store()
        .write_prompt(&crashed_run_id, "Run step 1 before crash")
        .unwrap();
    env.store().write_receipt(&crashed_receipt).unwrap();

    // Enqueue a held recovery task waiting on `depends-on:crash-1`.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--hold",
            "-b",
            "feat/recovery-step-2",
            "-l",
            "feature:reconcile-hooks",
            "-l",
            "depends-on:crash-1",
            "Run recovery step 2",
        ])
        .assert()
        .success();

    // `saisonnier tick --inline` reconciles `crashed_run_id` -> `Crashed`, populates `end_sha`,
    // fires `on_failed` and `post_run` (which label the run and unhold `feat/recovery-step-2` without deadlocking),
    // and immediately picks up and executes `feat/recovery-step-2` on `merlot`.
    env.cmd().args(["tick", "--inline"]).assert().success();

    assert!(
        env.store().list_tasks().unwrap().is_empty(),
        "held task unheld by crash reconcile hook must be picked up in the same tick"
    );

    let reconciled = env.store().read_receipt(&crashed_run_id).unwrap();
    assert_eq!(reconciled.status, RunStatus::Crashed);
    assert_eq!(
        reconciled.end_sha.as_deref(),
        Some(crash_head_sha.as_str()),
        "reconcile_running_receipts must populate end_sha from worktree HEAD"
    );
    assert_eq!(
        reconciled.labels.values_of("triaged"),
        Some(&["on_failed".to_string()][..])
    );
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);

    let recovery_receipt = env
        .store()
        .find_receipt_by_branch("feat/recovery-step-2")
        .unwrap()
        .unwrap();
    assert_eq!(recovery_receipt.status, RunStatus::Completed);

    let dump = fs::read_to_string(&crash_env_dump).unwrap();
    let syrah_canon = syrah_path.canonicalize().unwrap();
    assert!(dump.contains("VIGNOBLE_SAISONNIER=1\n"));
    assert!(dump.contains("HOOK=on_failed\n"));
    assert!(dump.contains(&format!("RUN_ID={0}|{0}\n", crashed_run_id)));
    assert!(dump.contains("TASK_ID=20261130-030000-task1|20261130-030000-task1\n"));
    assert!(dump.contains("STATUS=crashed|crashed\n"));
    assert!(dump.contains("CEP=syrah|syrah\n"));
    assert!(dump.contains(&format!("PATH={0}|{0}|{0}\n", syrah_canon.display())));
    assert!(dump.contains("BRANCH=feat/crashed-step-1|feat/crashed-step-1\n"));
    assert!(dump.contains("BASE=origin/main|origin/main\n"));
    assert!(dump.contains(&format!("START_SHA={0}|{0}\n", start_sha)));
    assert!(dump.contains(&format!("END_SHA={0}|{0}\n", crash_head_sha)));
    assert!(dump.contains("EXIT_CODE=|\n"));
    assert!(dump.contains(
        "LABELS=feature:reconcile-hooks,step:crash-1|feature:reconcile-hooks,step:crash-1\n"
    ));
    assert!(dump.contains(&format!(
        "PROMPT_FILE={0}|{0}\n",
        crashed_receipt.prompt_file.display()
    )));
    assert!(dump.contains(&format!(
        "SESSION_PATH={0}|{0}\n",
        crashed_receipt.session_path.display()
    )));
    assert!(dump.contains(&format!("SESSION_ID={0}|{0}\n", crashed_receipt.session_id)));
    assert!(dump.contains(&format!(
        "LOG_PATH={0}|{0}\n",
        crashed_receipt.log_path.display()
    )));

    let expected_events = vec![
        "on_failed:feat/crashed-step-1:crashed:crashed",
        "post_run:feat/crashed-step-1:crashed:feature:reconcile-hooks,step:crash-1,triaged:on_failed",
        "pre_run:feat/recovery-step-2:running",
        "on_completed:feat/recovery-step-2:completed",
        "post_run:feat/recovery-step-2:completed:depends-on:crash-1,feature:reconcile-hooks",
    ];
    let events: Vec<String> = fs::read_to_string(&hooks_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(events, expected_events);

    // Subsequent `tick`, `list`, and `inspect` calls must NOT re-fire hooks for the already-crashed receipt.
    env.cmd().args(["tick", "--inline"]).assert().success();
    env.cmd().args(["list"]).assert().success();
    env.cmd()
        .args(["inspect", &crashed_run_id])
        .assert()
        .success();

    let events_after: Vec<String> = fs::read_to_string(&hooks_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(events_after, expected_events);
}

#[test]
fn test_reconcile_crashed_worker_via_list_and_clean_fires_hooks_once_and_drains_queue() {
    let env = TestEnv::setup(&["syrah"]);
    let hooks_log = env._tmp.path().join("list-clean-crash-hooks.log");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.hooks]
on_failed = '''
set -eu
printf 'on_failed:%s:%s:%s\n' "$SAISONNIER_RUN_ID" "$SAISONNIER_STATUS" "$SAISONNIER_END_SHA" >> "{hooks_log}"
saisonnier label "$SAISONNIER_RUN_ID" reconciled:yes
case "$SAISONNIER_LABELS" in
  *phase:list*)
    saisonnier unhold --no-tick -f depends-on:list-crash
    ;;
  *phase:clean*)
    saisonnier unhold --no-tick -f depends-on:clean-crash
    ;;
esac
'''
post_run = '''
printf 'post_run:%s:%s:%s\n' "$SAISONNIER_RUN_ID" "$SAISONNIER_STATUS" "$SAISONNIER_LABELS" >> "{hooks_log}"
'''

[saisonnier.profiles.worker]
run = '''
set -eu
echo "done $SAISONNIER_BRANCH" > "out-$SAISONNIER_RUN_ID.txt"
git add "out-$SAISONNIER_RUN_ID.txt"
git commit -m "Complete $SAISONNIER_BRANCH"
'''
"#,
        hooks_log = hooks_log.display(),
    ));

    // 1. `saisonnier list --json` reconciles a clean zero-commit crashed worker on `syrah`,
    //    populates `end_sha`, auto-releases `syrah`, fires `on_failed` + `post_run` once without corrupting JSON stdout,
    //    and unholds the dependent task.
    let list_crash_id = "20261130-040001-listcrash".to_string();
    let syrah_path = env.cep_path("syrah");
    let syrah_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();
    run_git(&syrah_path, &["checkout", "-b", "feat/list-crash"]);
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!("saisonnier:{} (feat/list-crash)", list_crash_id)),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();

    let mut list_labels = saisonnier::store::Labels::new();
    saisonnier::store::apply_label_spec(&mut list_labels, "phase:list").unwrap();
    let list_crash_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: list_crash_id.clone(),
        task_id: "20261130-040000-listtask".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/list-crash".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: syrah_sha.clone(),
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&list_crash_id),
        log_path: env.store().log_path(&list_crash_id),
        session_path: env.store().session_path(&list_crash_id),
        session_id: "00000000-0000-4000-8000-000000000222".to_string(),
        tmux_session: "nonexistent-saisonnier-list-crash".to_string(),
        pid: None,
        started_at: "2026-11-30T04:00:01Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: list_labels,
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&list_crash_receipt).unwrap();

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--hold",
            "-b",
            "feat/after-list-crash",
            "-l",
            "depends-on:list-crash",
            "Run after list crash",
        ])
        .assert()
        .success();

    let list_out = env
        .cmd()
        .args(["list", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let list_json: Value = serde_json::from_slice(&list_out).unwrap();
    assert_eq!(list_json["queued"][0]["hold"], false);
    assert_eq!(list_json["recent"][0]["run_id"], list_crash_id);
    assert_eq!(list_json["recent"][0]["status"], "crashed");
    assert_eq!(list_json["recent"][0]["end_sha"], syrah_sha);
    assert_eq!(
        list_json["recent"][0]["labels"]["reconciled"],
        json!(["yes"])
    );

    // Calling `saisonnier list` again does not re-trigger hooks, and `tick --inline` drains the unheld task.
    env.cmd().args(["list"]).assert().success();
    env.cmd().args(["tick", "--inline"]).assert().success();

    let after_list_receipt = env
        .store()
        .find_receipt_by_branch("feat/after-list-crash")
        .unwrap()
        .unwrap();
    assert_eq!(after_list_receipt.status, RunStatus::Completed);

    // 2. `saisonnier clean --all` reconciles a crashed worker, fires `on_failed` and `post_run` once,
    //    removes finished receipts, and picks up the task unheld by the hook.
    let clean_crash_id = "20261130-040010-cleancrash".to_string();
    let syrah_sha_2 = worktree_head_sha(&env.git(), &syrah_path).unwrap();
    run_git(&syrah_path, &["checkout", "-b", "feat/clean-crash"]);
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!("saisonnier:{} (feat/clean-crash)", clean_crash_id)),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();

    let mut clean_labels = saisonnier::store::Labels::new();
    saisonnier::store::apply_label_spec(&mut clean_labels, "phase:clean").unwrap();
    let clean_crash_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: clean_crash_id.clone(),
        task_id: "20261130-040010-cleantask".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/clean-crash".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: syrah_sha_2.clone(),
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&clean_crash_id),
        log_path: env.store().log_path(&clean_crash_id),
        session_path: env.store().session_path(&clean_crash_id),
        session_id: "00000000-0000-4000-8000-000000000333".to_string(),
        tmux_session: "nonexistent-saisonnier-clean-crash".to_string(),
        pid: None,
        started_at: "2026-11-30T04:00:10Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: clean_labels,
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&clean_crash_receipt).unwrap();

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--hold",
            "-b",
            "feat/after-clean-crash",
            "-l",
            "depends-on:clean-crash",
            "Run after clean crash",
        ])
        .assert()
        .success();

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["clean", "--all"])
        .assert()
        .success();

    assert!(
        env.store().list_tasks().unwrap().is_empty(),
        "saisonnier clean must pick up the task unheld by the crash reconcile hook"
    );
    let after_clean_receipt = env
        .store()
        .find_receipt_by_branch("feat/after-clean-crash")
        .unwrap()
        .unwrap();
    assert_eq!(after_clean_receipt.status, RunStatus::Completed);

    let events: Vec<String> = fs::read_to_string(&hooks_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        events,
        vec![
            format!("on_failed:{}:crashed:{}", list_crash_id, syrah_sha),
            format!(
                "post_run:{}:crashed:phase:list,reconciled:yes",
                list_crash_id
            ),
            format!(
                "post_run:{}:completed:depends-on:list-crash",
                after_list_receipt.run_id
            ),
            format!("on_failed:{}:crashed:{}", clean_crash_id, syrah_sha_2),
            format!(
                "post_run:{}:crashed:phase:clean,reconciled:yes",
                clean_crash_id
            ),
            format!(
                "post_run:{}:completed:depends-on:clean-crash",
                after_clean_receipt.run_id
            ),
        ]
    );
}

#[test]
fn test_use_main_worktree_claims_main_after_linked_ceps_and_supports_resume_inspect_clean() {
    let env = TestEnv::setup(&["syrah"]);
    let resume_out = env._tmp.path().join("main-resume-out.txt");

    // 1. With default `cep.use-main-worktree` unset (`false`) and `syrah` locked, `tick` leaves the task queued.
    let global_cfg_dir = env._tmp.path().join(".config/vignoble");
    fs::create_dir_all(&global_cfg_dir).unwrap();
    fs::write(
        global_cfg_dir.join("config.toml"),
        format!(
            r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
echo "work $SAISONNIER_BRANCH" > "work-$SAISONNIER_RUN_ID.txt"
git add "work-$SAISONNIER_RUN_ID.txt"
git commit -m "Commit $SAISONNIER_BRANCH"
if [ "${{LEAVE_DIRTY:-0}}" = "1" ]; then
  echo "uncommitted" > dirty-main.txt
fi
'''
resume = '''
set -eu
printf '%s|%s|%s\n' "$SAISONNIER_RUN_ID" "$SAISONNIER_CEP" "$SAISONNIER_BRANCH" >> "{resume_out}"
rm -f dirty-main.txt
'''
"#,
            resume_out = resume_out.display(),
        ),
    )
    .unwrap();

    lock_worktree(&env.git(), &env.cep_path("syrah"), Some("busy-syrah")).unwrap();
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "-b", "feat/main-fallback", "Task for main"])
        .assert()
        .success();
    assert_eq!(env.store().list_tasks().unwrap().len(), 1);
    assert!(env.store().list_receipts().unwrap().is_empty());

    // 2. Enable `cep.use-main-worktree = true` in `<git-common-dir>/config`.
    git_core::worktree::set_use_main_worktree_config(&env.git(), true).unwrap();

    // 3. When `my-repo` has an active agent marker or is dirty, `find_free_ceps` skips it,
    //    `saisonnier run`, `saisonnier list`, and `saisonnier inspect` explain why,
    //    and a dead agent PID in `cep.state.my-repo.pid` is cleared automatically.
    let live_pid = std::process::id();
    git_core::worktree::set_agent_marker_with_pid(&env.git(), "my-repo", "🤖", Some(live_pid))
        .unwrap();
    env.cmd()
        .args(["run", "Blocked by agent in main"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(format!(
            "main 'my-repo' has active agent 🤖 (pid {})",
            live_pid
        )));
    env.cmd().args(["tick", "--inline"]).assert().success();
    let queued_tasks = env.store().list_tasks().unwrap();
    assert_eq!(queued_tasks.len(), 1);
    env.cmd()
        .args(["list"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "↳ pool unavailable: 'syrah' is claimed (busy-syrah), main 'my-repo' has active agent 🤖 (pid {})",
            live_pid
        )));
    env.cmd()
        .args(["inspect", &queued_tasks[0].task_id])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!(
            "Pool:        waiting ('syrah' is claimed (busy-syrah), main 'my-repo' has active agent 🤖 (pid {}))",
            live_pid
        )));
    git_core::worktree::clear_agent_marker(&env.git(), "my-repo").unwrap();

    fs::write(env.repo_dir.join("untracked.txt"), "dirty\n").unwrap();
    env.cmd().args(["tick", "--inline"]).assert().success();
    assert_eq!(env.store().list_tasks().unwrap().len(), 1);
    fs::remove_file(env.repo_dir.join("untracked.txt")).unwrap();

    // Dead PID on `my-repo` is cleared automatically when `find_free_ceps` inspects `my-repo`.
    git_core::worktree::set_agent_marker_with_pid(
        &env.git(),
        "my-repo",
        "🤖",
        Some(i32::MAX as u32),
    )
    .unwrap();
    assert_eq!(get_agent_marker(&env.git(), "my-repo"), None);

    // 4. When `syrah` is unlocked, a free linked cep is preferred before `my-repo`.
    git_core::worktree::unlock_worktree(&env.git(), &env.cep_path("syrah")).unwrap();
    env.cmd().args(["tick", "--inline"]).assert().success();
    let first_receipt = env
        .store()
        .find_receipt_by_branch("feat/main-fallback")
        .unwrap()
        .unwrap();
    assert_eq!(first_receipt.cep, "syrah");
    assert_eq!(first_receipt.status, RunStatus::Completed);

    // 5. Lock `syrah` again and run a task that leaves `my-repo` dirty (so `.git/vignoble/main.locked` stays held).
    lock_worktree(&env.git(), &env.cep_path("syrah"), Some("busy-syrah")).unwrap();
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .env("LEAVE_DIRTY", "1")
        .args(["enqueue", "-b", "feat/in-main", "Run in main checkout"])
        .assert()
        .success();

    let main_receipt = env
        .store()
        .find_receipt_by_branch("feat/in-main")
        .unwrap()
        .unwrap();
    assert_eq!(main_receipt.cep, "my-repo");
    assert_eq!(main_receipt.status, RunStatus::Dirty);
    assert!(main_receipt.paused_stash_sha.is_some());
    assert!(!env.repo_dir.join(".git/vignoble/main.locked").exists());

    // `saisonnier inspect main` and `saisonnier inspect my-repo` both resolve the main checkout run via the unlocked cep fallback.
    env.cmd()
        .args(["inspect", "main"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&main_receipt.run_id));
    env.cmd()
        .args(["inspect", "my-repo"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&main_receipt.run_id));

    // `saisonnier resume main` (or zero-arg `saisonnier resume`) resumes the run in `my-repo`,
    // cleans up `dirty-main.txt`, and releases `.git/vignoble/main.locked` on exit!
    env.cmd()
        .args(["resume", "--inline", "main"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&resume_out).unwrap().trim(),
        format!("{}|my-repo|feat/in-main", main_receipt.run_id)
    );
    assert!(!env.repo_dir.join(".git/vignoble/main.locked").exists());
    let resumed_receipt = env.store().read_receipt(&main_receipt.run_id).unwrap();
    assert_eq!(resumed_receipt.status, RunStatus::Completed);
}

#[test]
fn test_reconcile_self_heals_orphaned_finished_worktree_locks_and_guards_dirty_or_diverged_worktrees(
) {
    let env = TestEnv::setup(&["syrah"]);
    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
echo "done $SAISONNIER_BRANCH" > "out-$SAISONNIER_RUN_ID.txt"
git add "out-$SAISONNIER_RUN_ID.txt"
git commit -m "Complete $SAISONNIER_BRANCH"
'''
"#,
    );

    let syrah_path = env.cep_path("syrah");
    let base_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();

    let no_changes_id = "20261201-010001-orphannoop".to_string();
    run_git(&syrah_path, &["checkout", "-b", "feat/orphaned-no-changes"]);
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!(
            "saisonnier:{} (feat/orphaned-no-changes)",
            no_changes_id
        )),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();

    let no_changes_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: no_changes_id.clone(),
        task_id: "20261201-010000-task1".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/orphaned-no-changes".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: base_sha.clone(),
        end_sha: Some(base_sha.clone()),
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&no_changes_id),
        log_path: env.store().log_path(&no_changes_id),
        session_path: env.store().session_path(&no_changes_id),
        session_id: "00000000-0000-4000-8000-000000000401".to_string(),
        tmux_session: "nonexistent-saisonnier-orphan-noop".to_string(),
        pid: None,
        started_at: "2026-12-01T01:00:01Z".to_string(),
        finished_at: Some("2026-12-01T01:00:05Z".to_string()),
        exit_code: Some(0),
        status: RunStatus::NoChanges,
        summary: Some("No changes needed".to_string()),
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&no_changes_receipt).unwrap();

    env.cmd().args(["list"]).assert().success();

    let wts = list_worktrees(&env.git()).unwrap();
    let syrah = wts.iter().find(|w| w.short_name == "syrah").unwrap();
    assert_eq!(syrah.head, WorktreeHead::Detached);
    assert_eq!(syrah.locked, None);
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);

    let completed_id = "20261201-010002-orphanok".to_string();
    run_git(&syrah_path, &["checkout", "-b", "feat/orphaned-completed"]);
    fs::write(syrah_path.join("completed.txt"), "completed work\n").unwrap();
    run_git(&syrah_path, &["add", "completed.txt"]);
    run_git(&syrah_path, &["commit", "-m", "Completed work"]);
    let completed_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!(
            "saisonnier:{} (feat/orphaned-completed)",
            completed_id
        )),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();

    let completed_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: completed_id.clone(),
        task_id: "20261201-010002-task2".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/orphaned-completed".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: base_sha.clone(),
        end_sha: Some(completed_sha),
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&completed_id),
        log_path: env.store().log_path(&completed_id),
        session_path: env.store().session_path(&completed_id),
        session_id: "00000000-0000-4000-8000-000000000402".to_string(),
        tmux_session: "nonexistent-saisonnier-orphan-ok".to_string(),
        pid: None,
        started_at: "2026-12-01T01:00:10Z".to_string(),
        finished_at: Some("2026-12-01T01:00:20Z".to_string()),
        exit_code: Some(0),
        status: RunStatus::Completed,
        summary: Some("Completed".to_string()),
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&completed_receipt).unwrap();

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/after-orphaned",
            "Task after orphaned lock recovery",
        ])
        .assert()
        .success();

    env.cmd().args(["tick", "--inline"]).assert().success();

    assert!(env.store().list_tasks().unwrap().is_empty());
    let after_receipt = env
        .store()
        .find_receipt_by_branch("feat/after-orphaned")
        .unwrap()
        .unwrap();
    assert_eq!(after_receipt.status, RunStatus::Completed);
    assert_eq!(after_receipt.cep, "syrah");

    let dirty_orphan_id = "20261201-010003-orphandirty".to_string();
    run_git(
        &syrah_path,
        &["checkout", "-b", "feat/orphaned-dirty", &base_sha],
    );
    let syrah_git_dir = PathBuf::from(run_git(&syrah_path, &["rev-parse", "--git-dir"]));
    let syrah_git_dir = if syrah_git_dir.is_absolute() {
        syrah_git_dir
    } else {
        syrah_path.join(syrah_git_dir)
    };
    fs::create_dir_all(syrah_git_dir.join("rebase-merge")).unwrap();
    fs::write(syrah_path.join("untracked-dirty.txt"), "dirty\n").unwrap();
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!(
            "saisonnier:{} (feat/orphaned-dirty)",
            dirty_orphan_id
        )),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();

    let mut dirty_orphan_receipt = no_changes_receipt.clone();
    dirty_orphan_receipt.run_id = dirty_orphan_id.clone();
    dirty_orphan_receipt.branch = "feat/orphaned-dirty".to_string();
    dirty_orphan_receipt.end_sha = Some(base_sha.clone());
    env.store().write_receipt(&dirty_orphan_receipt).unwrap();

    // While rebase-merge is active, snapshot fails and syrah remains locked with ⚠️.
    env.cmd().args(["list"]).assert().success();
    let wts = list_worktrees(&env.git()).unwrap();
    let syrah = wts.iter().find(|w| w.short_name == "syrah").unwrap();
    assert_eq!(syrah.branch_name(), Some("feat/orphaned-dirty"));
    assert!(syrah.locked.is_some());
    assert_eq!(get_agent_marker(&env.git(), "syrah").as_deref(), Some("⚠️"));

    // Once rebase-merge is cleared, reconciliation snapshots untracked-dirty.txt and releases syrah.
    fs::remove_dir_all(syrah_git_dir.join("rebase-merge")).unwrap();
    env.cmd().args(["list"]).assert().success();
    let wts = list_worktrees(&env.git()).unwrap();
    let syrah = wts.iter().find(|w| w.short_name == "syrah").unwrap();
    assert_eq!(syrah.head, WorktreeHead::Detached);
    assert!(syrah.locked.is_none());
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);
    assert!(env
        .store()
        .read_receipt(&dirty_orphan_id)
        .unwrap()
        .paused_stash_sha
        .is_some());
    git_core::worktree::delete_paused_worktree_ref(&env.git(), &dirty_orphan_id);
    env.store().remove_receipt(&dirty_orphan_id).unwrap();

    let wrong_branch_id = "20261201-010004-wrongbranch".to_string();
    run_git(&syrah_path, &["checkout", "-B", "other-branch", &base_sha]);
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!(
            "saisonnier:{} (feat/expected-branch)",
            wrong_branch_id
        )),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();

    let mut wrong_branch_receipt = no_changes_receipt.clone();
    wrong_branch_receipt.run_id = wrong_branch_id.clone();
    wrong_branch_receipt.branch = "feat/expected-branch".to_string();
    wrong_branch_receipt.end_sha = Some(base_sha.clone());
    env.store().write_receipt(&wrong_branch_receipt).unwrap();

    env.cmd().args(["list"]).assert().success();
    let wts = list_worktrees(&env.git()).unwrap();
    let syrah = wts.iter().find(|w| w.short_name == "syrah").unwrap();
    assert_eq!(syrah.branch_name(), Some("other-branch"));
    assert!(syrah.locked.is_some());
    assert_eq!(get_agent_marker(&env.git(), "syrah").as_deref(), Some("⚠️"));

    git_core::worktree::detach_worktree_head(&env.git(), &syrah_path).unwrap();
    git_core::worktree::unlock_worktree(&env.git(), &syrah_path).unwrap();
    git_core::worktree::clear_agent_marker(&env.git(), "syrah").unwrap();
    env.store().remove_receipt(&wrong_branch_id).unwrap();

    let diverged_id = "20261201-010005-diverged".to_string();
    run_git(
        &syrah_path,
        &["checkout", "-b", "feat/orphaned-diverged", &base_sha],
    );
    fs::write(syrah_path.join("extra.txt"), "extra commit\n").unwrap();
    run_git(&syrah_path, &["add", "extra.txt"]);
    run_git(&syrah_path, &["commit", "-m", "Extra manual commit"]);
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!(
            "saisonnier:{} (feat/orphaned-diverged)",
            diverged_id
        )),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();

    let mut diverged_receipt = no_changes_receipt;
    diverged_receipt.run_id = diverged_id;
    diverged_receipt.branch = "feat/orphaned-diverged".to_string();
    diverged_receipt.end_sha = Some(base_sha);
    env.store().write_receipt(&diverged_receipt).unwrap();

    env.cmd().args(["list"]).assert().success();
    let wts = list_worktrees(&env.git()).unwrap();
    let syrah = wts.iter().find(|w| w.short_name == "syrah").unwrap();
    assert_eq!(syrah.branch_name(), Some("feat/orphaned-diverged"));
    assert!(syrah.locked.is_some());
    assert_eq!(get_agent_marker(&env.git(), "syrah").as_deref(), Some("⚠️"));
}

#[test]
fn test_shared_branch_continue_from_preserves_no_changes_receipt_and_fires_on_completed_once() {
    let env = TestEnv::setup(&["syrah"]);
    let hooks_log = env._tmp.path().join("shared-branch-hooks.log");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "noop"

[saisonnier.hooks]
on_completed = '''
printf 'on_completed:%s:%s:%s\n' "$SAISONNIER_RUN_ID" "$SAISONNIER_BRANCH" "$SAISONNIER_STATUS" >> "{hooks_log}"
'''

[saisonnier.profiles.noop]
run = "echo nothing changed"

[saisonnier.profiles.committer]
run = '''
set -eu
echo "followup work" > "followup-$SAISONNIER_RUN_ID.txt"
git add "followup-$SAISONNIER_RUN_ID.txt"
git commit -m "Commit from $SAISONNIER_RUN_ID"
'''
"#,
        hooks_log = hooks_log.display(),
    ));

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "--profile",
            "noop",
            "-b",
            "feat/shared",
            "First run with no changes",
        ])
        .assert()
        .success();

    let r1 = env
        .store()
        .find_receipt_by_branch("feat/shared")
        .unwrap()
        .unwrap();
    assert_eq!(r1.status, RunStatus::NoChanges);
    assert_eq!(r1.end_sha.as_deref(), Some(r1.start_sha.as_str()));
    assert!(!hooks_log.exists());

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "--profile",
            "committer",
            "--continue-from",
            &r1.run_id,
            "Follow-up run that commits on feat/shared",
        ])
        .assert()
        .success();

    env.cmd().args(["list"]).assert().success();
    env.cmd().args(["tick", "--inline"]).assert().success();

    let r1_after = env.store().read_receipt(&r1.run_id).unwrap();
    assert_eq!(r1_after.status, RunStatus::Completed);
    assert_eq!(r1_after.start_sha, r1.start_sha);
    assert_ne!(r1_after.end_sha, Some(r1.start_sha.clone()));
    assert_eq!(r1_after.turns.len(), 2);
    assert_eq!(r1_after.turns[0].status, RunStatus::NoChanges);
    assert_eq!(
        r1_after.turns[0].end_sha.as_deref(),
        Some(r1.start_sha.as_str()),
        "Turn 1 end_sha must not be overwritten by follow-up commits on the same branch"
    );
    assert_eq!(r1_after.turns[1].status, RunStatus::Completed);

    let events: Vec<String> = fs::read_to_string(&hooks_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        events,
        vec![format!(
            "on_completed:{}:feat/shared:completed",
            r1_after.run_id
        )]
    );
}

#[test]
fn test_hook_worktree_isolation_and_inline_recursive_unhold_without_no_tick() {
    let env = TestEnv::setup(&["syrah"]);
    let hook_state_log = env._tmp.path().join("hook-worktree-state.log");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.hooks]
on_completed = '''
set -eu
branch_in_wt="$(git -C "$SAISONNIER_WORKTREE_PATH" symbolic-ref --short HEAD)"
locked_line="$(git -C "$SAISONNIER_WORKTREE_PATH" worktree list --porcelain | grep -F "locked saisonnier:$SAISONNIER_RUN_ID" || true)"
printf 'on_completed:%s:%s:%s\n' "$SAISONNIER_BRANCH" "$branch_in_wt" "$locked_line" >> "{hook_state_log}"
case "$SAISONNIER_LABELS" in
  *step:1*)
    saisonnier unhold -f depends-on:hook-step-1
    ;;
esac
branch_after_unhold="$(git -C "$SAISONNIER_WORKTREE_PATH" symbolic-ref --short HEAD)"
printf 'after_unhold:%s:%s\n' "$SAISONNIER_BRANCH" "$branch_after_unhold" >> "{hook_state_log}"
'''
post_run = '''
set -eu
branch_in_post="$(git -C "$SAISONNIER_WORKTREE_PATH" symbolic-ref --short HEAD)"
printf 'post_run:%s:%s\n' "$SAISONNIER_BRANCH" "$branch_in_post" >> "{hook_state_log}"
'''

[saisonnier.profiles.worker]
run = '''
set -eu
echo "work $SAISONNIER_BRANCH" > "work-$SAISONNIER_RUN_ID.txt"
git add "work-$SAISONNIER_RUN_ID.txt"
git commit -m "Commit $SAISONNIER_BRANCH"
'''
"#,
        hook_state_log = hook_state_log.display(),
    ));

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/hook-iso-1",
            "-l",
            "step:1",
            "Step 1",
        ])
        .assert()
        .success();

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--hold",
            "-b",
            "feat/hook-iso-2",
            "-l",
            "depends-on:hook-step-1",
            "Step 2",
        ])
        .assert()
        .success();

    env.cmd().args(["tick", "--inline"]).assert().success();

    assert!(env.store().list_tasks().unwrap().is_empty());
    let r1 = env
        .store()
        .find_receipt_by_branch("feat/hook-iso-1")
        .unwrap()
        .unwrap();
    let r2 = env
        .store()
        .find_receipt_by_branch("feat/hook-iso-2")
        .unwrap()
        .unwrap();
    assert_eq!(r1.status, RunStatus::Completed);
    assert_eq!(r2.status, RunStatus::Completed);

    let lines: Vec<String> = fs::read_to_string(&hook_state_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        vec![
            format!(
                "on_completed:feat/hook-iso-1:feat/hook-iso-1:locked saisonnier:{} (feat/hook-iso-1)",
                r1.run_id
            ),
            "after_unhold:feat/hook-iso-1:feat/hook-iso-1".to_string(),
            "post_run:feat/hook-iso-1:feat/hook-iso-1".to_string(),
            format!(
                "on_completed:feat/hook-iso-2:feat/hook-iso-2:locked saisonnier:{} (feat/hook-iso-2)",
                r2.run_id
            ),
            "after_unhold:feat/hook-iso-2:feat/hook-iso-2".to_string(),
            "post_run:feat/hook-iso-2:feat/hook-iso-2".to_string(),
        ]
    );

    let wts = list_worktrees(&env.git()).unwrap();
    let syrah = wts.iter().find(|w| w.short_name == "syrah").unwrap();
    assert_eq!(syrah.head, WorktreeHead::Detached);
    assert_eq!(syrah.locked, None);
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);

    // Scenario: a post_run hook leaves uncommitted files after a clean run; exec auto-stashes and releases the worktree.
    env.write_config(
        r#"
[saisonnier]
default_profile = "noop"

[saisonnier.hooks]
post_run = '''
echo "hook dirtied" > "$SAISONNIER_WORKTREE_PATH/hook-dirty.txt"
'''

[saisonnier.profiles.noop]
run = "echo clean agent exit"
"#,
    );

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-b",
            "feat/hook-dirtied",
            "Hook dirties worktree",
        ])
        .assert()
        .success();

    let dirty_hook_receipt = env
        .store()
        .find_receipt_by_branch("feat/hook-dirtied")
        .unwrap()
        .unwrap();
    assert_eq!(dirty_hook_receipt.status, RunStatus::NoChanges);
    assert!(dirty_hook_receipt.paused_stash_sha.is_some());
    let wts = list_worktrees(&env.git()).unwrap();
    let syrah = wts.iter().find(|w| w.short_name == "syrah").unwrap();
    assert_eq!(syrah.head, WorktreeHead::Detached);
    assert!(syrah.locked.is_none());
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);
    git_core::worktree::delete_paused_worktree_ref(&env.git(), &dirty_hook_receipt.run_id);

    let syrah_path = env.cep_path("syrah");

    // Scenario: persistent index.lock during post-hook release keeps syrah locked with ⚠️,
    // and removing index.lock allows subsequent reconciliation to self-heal syrah.
    let syrah_git_dir = PathBuf::from(run_git(&syrah_path, &["rev-parse", "--git-dir"]));
    let syrah_git_dir = if syrah_git_dir.is_absolute() {
        syrah_git_dir
    } else {
        syrah_path.join(syrah_git_dir)
    };
    let index_lock_path = syrah_git_dir.join("index.lock");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "noop"

[saisonnier.hooks]
post_run = '''
touch "{index_lock}"
'''

[saisonnier.profiles.noop]
run = "echo clean agent exit"
"#,
        index_lock = index_lock_path.display(),
    ));

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-b",
            "feat/detach-exhausted",
            "Detach retries exhausted by index.lock",
        ])
        .assert()
        .success();

    let lock_exhausted_receipt = env
        .store()
        .find_receipt_by_branch("feat/detach-exhausted")
        .unwrap()
        .unwrap();
    assert_eq!(lock_exhausted_receipt.status, RunStatus::NoChanges);
    let lock_exhausted_log = fs::read_to_string(&lock_exhausted_receipt.log_path).unwrap();
    assert!(lock_exhausted_log.contains("Warning: failed to detach worktree 'syrah'"));
    let wts = list_worktrees(&env.git()).unwrap();
    let syrah = wts.iter().find(|w| w.short_name == "syrah").unwrap();
    assert_eq!(syrah.branch_name(), Some("feat/detach-exhausted"));
    assert!(syrah.locked.is_some());
    assert_eq!(get_agent_marker(&env.git(), "syrah").as_deref(), Some("⚠️"));

    fs::remove_file(&index_lock_path).unwrap();
    env.cmd().args(["list"]).assert().success();

    let wts = list_worktrees(&env.git()).unwrap();
    let syrah = wts.iter().find(|w| w.short_name == "syrah").unwrap();
    assert_eq!(syrah.head, WorktreeHead::Detached);
    assert_eq!(syrah.locked, None);
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);
}

#[cfg(unix)]
#[test]
fn test_tmux_resurrect_duplicate_session_retry_and_zombie_pane_reconciliation() {
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::setup(&["syrah"]);
    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
echo '{"event":"saved"}' > "$SAISONNIER_SESSION_PATH"
'''
resume = '''
echo "resumed after collision" > resumed.txt
git add resumed.txt
git commit -m "Complete resumed run"
'''
"#,
    );

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-b",
            "feat/resurrect-collision",
            "Initial zero-commit run",
        ])
        .assert()
        .success();

    let receipt = env
        .store()
        .find_receipt_by_branch("feat/resurrect-collision")
        .unwrap()
        .unwrap();
    assert_eq!(receipt.status, RunStatus::NoChanges);

    let fake_bin_dir = env._tmp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin_dir).unwrap();
    let tmux_log = env._tmp.path().join("tmux-resurrect.log");
    let stale_session_marker = env._tmp.path().join("stale-session-exists");
    fs::write(&stale_session_marker, "1").unwrap();

    let fake_tmux = fake_bin_dir.join("tmux");
    fs::write(
        &fake_tmux,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
if [ "$1" = "-V" ]; then echo 'tmux 3.4'; exit 0; fi
if [ "$1" = "-L" ]; then shift 2; fi
case "$1" in
  has-session)
    if [ -f '{stale}' ]; then exit 0; fi
    exit 1
    ;;
  list-panes)
    if [ -f '{stale}' ]; then
      printf '0\t"sh -c cat\\ /home/bits/.local/share/tmux/servers/0006/resurrect/restore.VxmcCi/pane_contents/pane-saisonnier:1.0; exec /usr/bin/zsh"\n'
    fi
    exit 0
    ;;
  kill-session)
    rm -f '{stale}'
    exit 0
    ;;
  new-session)
    if [ -f '{stale}' ]; then
      echo "duplicate session: saisonnier-{run_id}" >&2
      exit 1
    fi
    for last; do :; done
    exec /bin/sh -c "$last"
    ;;
  attach-session|switch-client|set-option|bind-key|list-sessions)
    exit 0
    ;;
esac
exit 0
"#,
            log = tmux_log.display(),
            stale = stale_session_marker.display(),
            run_id = receipt.run_id,
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_tmux).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_tmux, perms).unwrap();

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path_with_fakes = std::ffi::OsString::from(&fake_bin_dir);
    path_with_fakes.push(":");
    path_with_fakes.push(&orig_path);

    // Scenario 1: A finished run has a duplicate resurrected tmux session.
    // Resuming the run kills the duplicate session, retries new-session, and completes the work.
    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["resume", "--tmux", &receipt.run_id])
        .assert()
        .success();

    let resumed = env.store().read_receipt(&receipt.run_id).unwrap();
    assert_eq!(resumed.status, RunStatus::Completed);
    let logged_calls = fs::read_to_string(&tmux_log).unwrap();
    assert!(logged_calls.contains(&format!("has-session -t =saisonnier-{}", receipt.run_id)));
    assert!(logged_calls.contains(&format!("kill-session -t =saisonnier-{}", receipt.run_id)));
    assert!(logged_calls.contains("set-option -g @continuum-restore off"));
    assert!(logged_calls.contains("set-option -g @workspaces-restore-state ready"));
    assert!(logged_calls.contains("set-option -g @resurrect-dir /dev/null"));
    assert!(logged_calls.contains("set-option -g extended-keys on"));
    assert!(logged_calls.contains("set-option -g extended-keys-format csi-u"));
    assert!(logged_calls.contains("set-option -g set-clipboard on"));
    assert!(logged_calls.contains("set-option -g allow-passthrough on"));
    assert!(logged_calls.contains(
        "set-option -as terminal-features ,*:clipboard,xterm-kitty:extkeys,screen*:extkeys,tmux*:extkeys"
    ));
    assert!(logged_calls.contains(&format!(
        "set-option -t =saisonnier-{}: remain-on-exit off",
        receipt.run_id
    )));

    // Scenario 2: A running receipt points to a tmux-resurrect zombie pane.
    // Listing runs kills the zombie tmux session and reconciles the run as crashed.
    let zombie_run_id = "20261201-175355988-b4d76f".to_string();
    let zombie_session = format!("saisonnier-{}", zombie_run_id);
    let sha = worktree_head_sha(&env.git(), &env.cep_path("syrah")).unwrap();
    env.store()
        .write_receipt(&RunReceipt {
            schema_version: SCHEMA_VERSION,
            run_id: zombie_run_id.clone(),
            task_id: "20261201-175355988-task".to_string(),
            title: None,
            cep: "syrah".to_string(),
            branch: "feat/zombie-pane".to_string(),
            base: Some("origin/main".to_string()),
            start_sha: sha.clone(),
            end_sha: None,
            profile: "worker".to_string(),
            model: None,
            prompt_file: env.store().prompt_path(&zombie_run_id),
            log_path: env.store().log_path(&zombie_run_id),
            session_path: env.store().session_path(&zombie_run_id),
            session_id: "00000000-0000-4000-8000-000000000099".to_string(),
            tmux_session: zombie_session.clone(),
            pid: None,
            started_at: "2026-12-01T17:53:55Z".to_string(),
            finished_at: None,
            exit_code: None,
            status: RunStatus::Running,
            summary: None,
            seen: false,
            labels: Default::default(),
            interactive: false,
            continue_from: None,
            pr_urls: Vec::new(),
            pause_requested: false,
            paused_stash_sha: None,
            turns: Vec::new(),
        })
        .unwrap();

    fs::write(&tmux_log, "").unwrap();
    fs::write(
        &fake_tmux,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
if [ "$1" = "-V" ]; then echo 'tmux 3.4'; exit 0; fi
if [ "$1" = "-L" ]; then shift 2; fi
case "$1" in
  has-session) exit 0 ;;
  list-panes)
    printf '0\t"sh -c cat\\ /home/bits/.local/share/tmux/servers/0006/resurrect/restore.VxmcCi/pane_contents/pane-saisonnier:1.0; exec /usr/bin/zsh"\n'
    exit 0
    ;;
  kill-session|list-sessions) exit 0 ;;
esac
exit 0
"#,
            log = tmux_log.display(),
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_tmux).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_tmux, perms).unwrap();

    env.cmd()
        .env("PATH", &path_with_fakes)
        .args(["list"])
        .assert()
        .success();

    let reconciled_zombie = env.store().read_receipt(&zombie_run_id).unwrap();
    assert_eq!(reconciled_zombie.status, RunStatus::Crashed);
    let zombie_calls = fs::read_to_string(&tmux_log).unwrap();
    assert!(zombie_calls.contains(&format!("list-panes -t ={}:", zombie_session)));
    assert!(zombie_calls.contains(&format!("kill-session -t ={}", zombie_session)));
    assert!(!zombie_calls.contains(&format!("has-session -t =saisonnier-{}", receipt.run_id)));

    // Scenario 3: A worktree locked by a finished receipt has a resurrected tmux session.
    // Releasing the worktree without --force succeeds and kills the leftover tmux session.
    let finished_id = "20261201-180000000-fin123".to_string();
    let finished_session = format!("saisonnier-{}", finished_id);
    lock_worktree(
        &env.git(),
        &env.cep_path("syrah"),
        Some(&format!("saisonnier:{} (feat/finished-lock)", finished_id)),
    )
    .unwrap();
    env.store()
        .write_receipt(&RunReceipt {
            schema_version: SCHEMA_VERSION,
            run_id: finished_id.clone(),
            task_id: "20261201-180000000-task".to_string(),
            title: None,
            cep: "syrah".to_string(),
            branch: "feat/finished-lock".to_string(),
            base: Some("origin/main".to_string()),
            start_sha: sha.clone(),
            end_sha: Some(sha.clone()),
            profile: "worker".to_string(),
            model: None,
            prompt_file: env.store().prompt_path(&finished_id),
            log_path: env.store().log_path(&finished_id),
            session_path: env.store().session_path(&finished_id),
            session_id: "00000000-0000-4000-8000-000000000100".to_string(),
            tmux_session: finished_session.clone(),
            pid: None,
            started_at: "2026-12-01T18:00:00Z".to_string(),
            finished_at: Some("2026-12-01T18:01:00Z".to_string()),
            exit_code: Some(0),
            status: RunStatus::NoChanges,
            summary: None,
            seen: false,
            labels: Default::default(),
            interactive: false,
            continue_from: None,
            pr_urls: Vec::new(),
            pause_requested: false,
            paused_stash_sha: None,
            turns: Vec::new(),
        })
        .unwrap();

    fs::write(&tmux_log, "").unwrap();
    env.cep_cmd()
        .env("PATH", &path_with_fakes)
        .args(["release", "--no-tick", "syrah"])
        .assert()
        .success();

    let release_calls = fs::read_to_string(&tmux_log).unwrap();
    assert!(release_calls.contains(&format!("kill-session -t ={}", finished_session)));

    // Scenario 4: A worktree locked by an unreconciled running receipt has only a resurrected pane.
    // Releasing the worktree without --force succeeds and kills the zombie tmux session.
    let unreconciled_id = "20261201-180500000-unrec1".to_string();
    let unreconciled_session = format!("saisonnier-{}", unreconciled_id);
    lock_worktree(
        &env.git(),
        &env.cep_path("syrah"),
        Some(&format!(
            "saisonnier:{} (feat/unreconciled-lock)",
            unreconciled_id
        )),
    )
    .unwrap();
    env.store()
        .write_receipt(&RunReceipt {
            schema_version: SCHEMA_VERSION,
            run_id: unreconciled_id.clone(),
            task_id: "20261201-180500000-task".to_string(),
            title: None,
            cep: "syrah".to_string(),
            branch: "feat/unreconciled-lock".to_string(),
            base: Some("origin/main".to_string()),
            start_sha: sha,
            end_sha: None,
            profile: "worker".to_string(),
            model: None,
            prompt_file: env.store().prompt_path(&unreconciled_id),
            log_path: env.store().log_path(&unreconciled_id),
            session_path: env.store().session_path(&unreconciled_id),
            session_id: "00000000-0000-4000-8000-000000000101".to_string(),
            tmux_session: unreconciled_session.clone(),
            pid: None,
            started_at: "2026-12-01T18:05:00Z".to_string(),
            finished_at: None,
            exit_code: None,
            status: RunStatus::Running,
            summary: None,
            seen: false,
            labels: Default::default(),
            interactive: false,
            continue_from: None,
            pr_urls: Vec::new(),
            pause_requested: false,
            paused_stash_sha: None,
            turns: Vec::new(),
        })
        .unwrap();

    fs::write(&tmux_log, "").unwrap();
    env.cep_cmd()
        .env("PATH", &path_with_fakes)
        .args(["release", "--no-tick", "syrah"])
        .assert()
        .success();

    let unreconciled_calls = fs::read_to_string(&tmux_log).unwrap();
    assert!(unreconciled_calls.contains(&format!("list-panes -t ={}:", unreconciled_session)));
    assert!(unreconciled_calls.contains(&format!("kill-session -t ={}", unreconciled_session)));
}

#[cfg(unix)]
#[test]
fn test_attach_and_resume_fallback_to_follow_logs_for_active_oneshot_and_attach_tmux_when_resumed()
{
    use std::os::unix::fs::PermissionsExt;

    let env = TestEnv::setup(&["syrah"]);

    let fake_bin_dir = env._tmp.path().join("fake-bin");
    fs::create_dir_all(&fake_bin_dir).unwrap();
    let tmux_log = env._tmp.path().join("tmux-oneshot-attach.log");
    let session_alive_marker = env._tmp.path().join("oneshot-session-alive");
    fs::write(&session_alive_marker, "1").unwrap();
    let fake_tmux = fake_bin_dir.join("tmux");
    fs::write(
        &fake_tmux,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{log}'
if [ "$1" = "-V" ]; then echo 'tmux 3.4'; exit 0; fi
if [ "$1" = "-L" ]; then shift 2; fi
case "$1" in
  has-session)
    [ -f '{alive}' ]
    exit $?
    ;;
  new-session)
    touch '{alive}'
    exit 0
    ;;
  attach-session|switch-client|set-option|bind-key) exit 0 ;;
esac
exit 0
"#,
            log = tmux_log.display(),
            alive = session_alive_marker.display(),
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&fake_tmux).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&fake_tmux, perms).unwrap();

    let orig_path = std::env::var_os("PATH").unwrap_or_default();
    let mut path_with_fakes = std::ffi::OsString::from(&fake_bin_dir);
    path_with_fakes.push(":");
    path_with_fakes.push(&orig_path);

    let sha = worktree_head_sha(&env.git(), &env.cep_path("syrah")).unwrap();
    let oneshot_run_id = "20261130-090001-oneshot".to_string();
    let oneshot_session = "saisonnier-20261130-090001-oneshot".to_string();
    env.store().ensure_dirs().unwrap();
    let oneshot_log_path = env.store().log_path(&oneshot_run_id);
    fs::write(&oneshot_log_path, "initial oneshot line\n").unwrap();

    run_git(
        &env.cep_path("syrah"),
        &["checkout", "-b", "feat/oneshot-active"],
    );
    lock_worktree(
        &env.git(),
        &env.cep_path("syrah"),
        Some(&format!(
            "saisonnier:{} (feat/oneshot-active)",
            oneshot_run_id
        )),
    )
    .unwrap();

    let oneshot_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: oneshot_run_id.clone(),
        task_id: format!("{}-task", oneshot_run_id),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/oneshot-active".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: sha,
        end_sha: None,
        profile: "pi".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&oneshot_run_id),
        log_path: oneshot_log_path.clone(),
        session_path: env.store().session_path(&oneshot_run_id),
        session_id: "00000000-0000-4000-8000-000000000099".to_string(),
        tmux_session: oneshot_session.clone(),
        pid: None,
        started_at: "2026-11-30T09:00:01Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&oneshot_receipt).unwrap();

    // Pressing Ctrl-C (SIGINT) during `saisonnier attach` or `saisonnier logs -f` on an active one-shot run
    // flushes pending output, prints the detach notice, exits 0, and leaves the worker running untouched.
    let attach_sigint_child = StdCommand::new(&env.saisonnier_bin)
        .current_dir(&env.repo_dir)
        .env("HOME", env._tmp.path())
        .env("PATH", &path_with_fakes)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("VIGNOBLE_TMUX_SOCKET", &env.tmux_socket)
        .env_remove("TMUX")
        .args(["attach"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut attach_seen = false;
    for _ in 0..400 {
        if env
            .store()
            .read_receipt(&oneshot_run_id)
            .map(|r| r.seen)
            .unwrap_or(false)
        {
            attach_seen = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    assert!(
        attach_seen,
        "expected attach to mark one-shot receipt as seen before sending SIGINT"
    );
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&oneshot_log_path)
            .unwrap();
        writeln!(f, "streamed before sigint").unwrap();
        f.flush().unwrap();
    }
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(StdCommand::new("kill")
        .args(["-INT", &attach_sigint_child.id().to_string()])
        .status()
        .unwrap()
        .success());
    let attach_sigint_out = attach_sigint_child.wait_with_output().unwrap();
    assert!(
        attach_sigint_out.status.success(),
        "expected attach to exit 0 on SIGINT, got {:?}, stderr: {}",
        attach_sigint_out.status,
        String::from_utf8_lossy(&attach_sigint_out.stderr)
    );
    let attach_sigint_stdout = String::from_utf8_lossy(&attach_sigint_out.stdout);
    let attach_sigint_stderr = String::from_utf8_lossy(&attach_sigint_out.stderr);
    assert!(attach_sigint_stdout.contains("initial oneshot line"));
    assert!(attach_sigint_stdout.contains("streamed before sigint"));
    assert!(attach_sigint_stderr.contains("Following live logs for one-shot run"));
    assert!(attach_sigint_stderr.contains(
        "Detached from saisonnier on syrah (still running — reattach with 'saisonnier resume syrah')"
    ));
    let after_sigint = env.store().read_receipt(&oneshot_run_id).unwrap();
    assert_eq!(after_sigint.status, RunStatus::Running);
    assert!(after_sigint.finished_at.is_none());
    assert!(session_alive_marker.is_file());

    let mut reset_unseen = after_sigint;
    reset_unseen.seen = false;
    env.store().write_receipt(&reset_unseen).unwrap();

    let store_for_thread = env.store();
    let id_for_thread = oneshot_run_id.clone();
    let log_for_thread = oneshot_log_path.clone();
    let writer = std::thread::spawn(move || {
        for _ in 0..200 {
            if store_for_thread
                .read_receipt(&id_for_thread)
                .map(|r| r.seen)
                .unwrap_or(false)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        use std::io::Write;
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&log_for_thread)
            .unwrap();
        writeln!(f, "streamed oneshot line 2").unwrap();
        f.flush().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        let mut current = store_for_thread.read_receipt(&id_for_thread).unwrap();
        current.status = RunStatus::Completed;
        current.finished_at = Some("2026-11-30T09:00:05Z".to_string());
        store_for_thread.write_receipt(&current).unwrap();
    });

    fs::write(&tmux_log, "").unwrap();
    env.cmd()
        .env("PATH", &path_with_fakes)
        .env_remove("TMUX")
        .args(["attach"])
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "Following live logs for one-shot run",
        ))
        .stdout(predicate::str::contains("initial oneshot line"))
        .stdout(predicate::str::contains("streamed oneshot line 2"));

    writer.join().unwrap();
    assert!(env.store().read_receipt(&oneshot_run_id).unwrap().seen);
    let oneshot_tmux_calls = fs::read_to_string(&tmux_log).unwrap();
    assert!(!oneshot_tmux_calls.contains("attach-session"));

    // When a failed one-shot run still holds `saisonnier:<run_id>`, `saisonnier resume` relocks the worktree with `saisonnier:resume:<run_id>`.
    // Subsequent `saisonnier attach` calls then attach to the interactive `tmux` session.
    let _ = fs::remove_file(&session_alive_marker);
    let mut failed_receipt = env.store().read_receipt(&oneshot_run_id).unwrap();
    failed_receipt.status = RunStatus::Failed;
    failed_receipt.exit_code = Some(1);
    failed_receipt.seen = false;
    failed_receipt.interactive = false;
    env.store().write_receipt(&failed_receipt).unwrap();

    fs::write(&tmux_log, "").unwrap();
    env.cmd()
        .env("PATH", &path_with_fakes)
        .env_remove("TMUX")
        .args(["resume", &oneshot_run_id, "--tmux"])
        .assert()
        .success()
        .stderr(predicate::str::contains("Resuming run"));

    let resumed_on_disk = env.store().read_receipt(&oneshot_run_id).unwrap();
    assert_eq!(resumed_on_disk.status, RunStatus::Running);
    assert!(!resumed_on_disk.interactive);

    let mut resumed_receipt = resumed_on_disk;
    resumed_receipt.seen = false;
    env.store().write_receipt(&resumed_receipt).unwrap();

    fs::write(&tmux_log, "").unwrap();
    env.cmd()
        .env("PATH", &path_with_fakes)
        .env_remove("TMUX")
        .args(["attach", &oneshot_run_id])
        .assert()
        .success()
        .stderr(predicate::str::contains("Attaching to running session"));

    assert!(env.store().read_receipt(&oneshot_run_id).unwrap().seen);
    let resumed_tmux_calls = fs::read_to_string(&tmux_log).unwrap();
    assert!(resumed_tmux_calls.contains("attach-session -t =saisonnier-20261130-090001-oneshot"));
}

#[test]
fn test_wait_supports_queued_tasks_label_filters_multiple_targets_and_first() {
    let env = TestEnv::setup(&["syrah", "merlot"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
echo "prompt: $SAISONNIER_PROMPT" > "work-$SAISONNIER_RUN_ID.txt"
git add "work-$SAISONNIER_RUN_ID.txt"
git commit -m "Commit for $SAISONNIER_RUN_ID"
'''
resume = "echo resumed"
"#,
    );

    // 1. Enqueue an on-hold task and verify `saisonnier wait <task-id> --timeout 0` times out while on hold.
    env.cmd()
        .args([
            "enqueue",
            "--hold",
            "-b",
            "feat/wait-queued",
            "-l",
            "feature:wait-stack",
            "First queued task",
        ])
        .assert()
        .success();

    let tasks = env.store().list_tasks().unwrap();
    assert_eq!(tasks.len(), 1);
    let task_1_id = tasks[0].task_id.clone();

    env.cmd()
        .args(["wait", &task_1_id, "--timeout", "0"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(format!(
            "Timed out after 0s waiting for task '{}'.",
            task_1_id
        )));

    let spawn_after_wait_started = |store: &VignobleStore, f: Box<dyn FnOnce() + Send>| {
        let tick_lock = store.tick_lock_path();
        let _ = fs::remove_file(&tick_lock);
        let store_clone = store.clone();
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            while !tick_lock.is_file() && start.elapsed() < std::time::Duration::from_secs(5) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let _lock = store_clone.acquire_tick_lock().unwrap();
            drop(_lock);
            std::thread::sleep(std::time::Duration::from_millis(25));
            f();
        })
    };

    // 2. `saisonnier wait <task-id> --until finished` waits while held, then returns once unheld and completed.
    let bin_for_unhold = env.saisonnier_bin.clone();
    let repo_for_unhold = env.repo_dir.clone();
    let home_for_unhold = env._tmp.path().to_path_buf();
    let socket_for_unhold = env.tmux_socket.clone();
    let task_1_for_unhold = task_1_id.clone();
    let unhold_thread = spawn_after_wait_started(
        &env.store(),
        Box::new(move || {
            let status = StdCommand::new(bin_for_unhold)
                .current_dir(repo_for_unhold)
                .env("HOME", home_for_unhold)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("VIGNOBLE_TMUX_SOCKET", socket_for_unhold)
                .args(["unhold", "--inline", &task_1_for_unhold])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        }),
    );

    let wait_out = env
        .cmd()
        .args([
            "wait",
            &task_1_id,
            "--until",
            "finished",
            "--timeout",
            "10",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    unhold_thread.join().unwrap();

    let wait_json: Value = serde_json::from_slice(&wait_out).unwrap();
    assert_eq!(wait_json["task_id"], json!(task_1_id));
    assert_eq!(wait_json["branch"], json!("feat/wait-queued"));
    assert_eq!(wait_json["state"], json!("completed"));
    let run_1_id = wait_json["run_id"].as_str().unwrap().to_string();

    // Passing `<task-id>` after the task has already finished resolves to its RunReceipt.
    env.cmd()
        .args(["wait", &task_1_id, "--until", "finished", "--timeout", "2"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&run_1_id))
        .stdout(predicate::str::contains("completed"));

    // 3. `saisonnier wait <branch> --until finished` prefers a newly queued task on `<branch>` over the older finished receipt.
    env.cmd()
        .args([
            "enqueue",
            "--hold",
            "-b",
            "feat/wait-queued",
            "-l",
            "feature:wait-stack",
            "Second task on same branch",
        ])
        .assert()
        .success();

    let task_2_id = env.store().list_tasks().unwrap()[0].task_id.clone();
    let bin_for_branch = env.saisonnier_bin.clone();
    let repo_for_branch = env.repo_dir.clone();
    let home_for_branch = env._tmp.path().to_path_buf();
    let socket_for_branch = env.tmux_socket.clone();
    let task_2_for_branch = task_2_id.clone();
    let branch_thread = spawn_after_wait_started(
        &env.store(),
        Box::new(move || {
            let status = StdCommand::new(bin_for_branch)
                .current_dir(repo_for_branch)
                .env("HOME", home_for_branch)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("VIGNOBLE_TMUX_SOCKET", socket_for_branch)
                .args(["unhold", "--inline", &task_2_for_branch])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        }),
    );

    let branch_wait_out = env
        .cmd()
        .args([
            "wait",
            "feat/wait-queued",
            "--until",
            "finished",
            "--timeout",
            "10",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    branch_thread.join().unwrap();

    let branch_wait_json: Value = serde_json::from_slice(&branch_wait_out).unwrap();
    assert_eq!(branch_wait_json["task_id"], json!(task_2_id));
    assert_ne!(branch_wait_json["run_id"], json!(run_1_id));

    // 4. `saisonnier wait -l feature:wait-stack --until finished --first` returns on the first finished run,
    //    and `saisonnier wait -l feature:wait-stack --until finished` waits until all matching tasks finish
    //    (ignoring historical finished receipts from earlier runs).
    env.cmd()
        .args([
            "enqueue",
            "--hold",
            "-b",
            "feat/stack-part-1",
            "-l",
            "feature:wait-stack",
            "Stack part 1",
        ])
        .assert()
        .success();
    env.cmd()
        .args([
            "enqueue",
            "--hold",
            "-b",
            "feat/stack-part-2",
            "-l",
            "feature:wait-stack",
            "Stack part 2",
        ])
        .assert()
        .success();

    let queued = env.store().list_tasks().unwrap();
    assert_eq!(queued.len(), 2);
    let part_1_task_id = queued[0].task_id.clone();
    let part_2_task_id = queued[1].task_id.clone();

    let bin_for_first = env.saisonnier_bin.clone();
    let repo_for_first = env.repo_dir.clone();
    let home_for_first = env._tmp.path().to_path_buf();
    let socket_for_first = env.tmux_socket.clone();
    let p1_for_first = part_1_task_id.clone();
    let first_thread = spawn_after_wait_started(
        &env.store(),
        Box::new(move || {
            let status = StdCommand::new(bin_for_first)
                .current_dir(repo_for_first)
                .env("HOME", home_for_first)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("VIGNOBLE_TMUX_SOCKET", socket_for_first)
                .args(["unhold", "--inline", &p1_for_first])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        }),
    );

    let first_wait_out = env
        .cmd()
        .args([
            "wait",
            "-l",
            "feature:wait-stack",
            "--until",
            "finished",
            "--first",
            "--timeout",
            "10",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    first_thread.join().unwrap();

    let first_wait_json: Value = serde_json::from_slice(&first_wait_out).unwrap();
    assert_eq!(first_wait_json["task_id"], json!(part_1_task_id));
    assert_eq!(env.store().list_tasks().unwrap().len(), 1);

    // Default `wait -l feature:wait-stack --until finished` waits for the remaining held task `part_2_task_id`.
    let bin_for_all = env.saisonnier_bin.clone();
    let repo_for_all = env.repo_dir.clone();
    let home_for_all = env._tmp.path().to_path_buf();
    let socket_for_all = env.tmux_socket.clone();
    let p2_for_all = part_2_task_id.clone();
    let all_thread = spawn_after_wait_started(
        &env.store(),
        Box::new(move || {
            let status = StdCommand::new(bin_for_all)
                .current_dir(repo_for_all)
                .env("HOME", home_for_all)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("VIGNOBLE_TMUX_SOCKET", socket_for_all)
                .args(["unhold", "--inline", &p2_for_all])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        }),
    );

    let all_wait_out = env
        .cmd()
        .args([
            "wait",
            "-l",
            "feature:wait-stack",
            "--until",
            "finished",
            "--timeout",
            "10",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    all_thread.join().unwrap();

    let all_wait_json: Value = serde_json::from_slice(&all_wait_out).unwrap();
    assert_eq!(all_wait_json["task_id"], json!(part_2_task_id));

    // 5. `saisonnier wait -l feature:attn` wakes immediately when one matching run enters `waiting` (💬) or `blocked` (❓)
    //    even while another `feature:attn` task is still queued on hold.
    env.cmd()
        .args([
            "enqueue",
            "--hold",
            "-b",
            "feat/attn-queued",
            "-l",
            "feature:attn",
            "Queued behind active run",
        ])
        .assert()
        .success();

    let mut attn_labels = saisonnier::store::Labels::new();
    saisonnier::store::apply_label_spec(&mut attn_labels, "feature:attn").unwrap();
    let live_attn_id = "20261201-090000-attnrun".to_string();
    lock_worktree(
        &env.git(),
        &env.cep_path("syrah"),
        Some(&format!("saisonnier:{} (feat/attn-live)", live_attn_id)),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();
    let mut sleeper = StdCommand::new("sleep")
        .arg("60")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let live_attn_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: live_attn_id.clone(),
        task_id: format!("{}-task", live_attn_id),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/attn-live".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: worktree_head_sha(&env.git(), &env.cep_path("syrah")).unwrap(),
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&live_attn_id),
        log_path: env.store().log_path(&live_attn_id),
        session_path: env.store().session_path(&live_attn_id),
        session_id: "00000000-0000-4000-8000-000000000201".to_string(),
        tmux_session: String::new(),
        pid: Some(sleeper.id()),
        started_at: "2026-12-01T09:00:00Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: attn_labels,
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&live_attn_receipt).unwrap();

    // Pressing Ctrl-C (SIGINT) during `saisonnier wait --json` exits 0 with empty stdout and keeps the worker and queued task intact.
    let tick_lock = env.store().tick_lock_path();
    let _ = fs::remove_file(&tick_lock);
    let wait_sigint_child = StdCommand::new(&env.saisonnier_bin)
        .current_dir(&env.repo_dir)
        .env("HOME", env._tmp.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("VIGNOBLE_TMUX_SOCKET", &env.tmux_socket)
        .args(["wait", "-l", "feature:attn", "--timeout", "10", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let poll_wait_start = std::time::Instant::now();
    while !tick_lock.is_file() && poll_wait_start.elapsed() < std::time::Duration::from_secs(5) {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(StdCommand::new("kill")
        .args(["-INT", &wait_sigint_child.id().to_string()])
        .status()
        .unwrap()
        .success());
    let wait_sigint_out = wait_sigint_child.wait_with_output().unwrap();
    assert!(
        wait_sigint_out.status.success(),
        "expected wait to exit 0 on SIGINT, got {:?}",
        wait_sigint_out.status
    );
    assert!(
        wait_sigint_out.stdout.is_empty(),
        "expected empty stdout on SIGINT with --json, got: {}",
        String::from_utf8_lossy(&wait_sigint_out.stdout)
    );
    assert_eq!(
        env.store().read_receipt(&live_attn_id).unwrap().status,
        RunStatus::Running
    );
    assert_eq!(env.store().list_tasks().unwrap().len(), 1);

    let git_for_attn = env.git();
    let attn_thread = spawn_after_wait_started(
        &env.store(),
        Box::new(move || {
            set_agent_marker(&git_for_attn, "syrah", "❓").unwrap();
        }),
    );

    env.cmd()
        .args(["wait", "-l", "feature:attn", "--timeout", "10"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&live_attn_id))
        .stdout(predicate::str::contains("blocked"));
    attn_thread.join().unwrap();

    // Clean up the synthetic running receipt and queued task.
    env.cmd()
        .args(["cancel", "-f", "feature:attn", "--release"])
        .assert()
        .success();
    let _ = sleeper.wait();

    // 6. `saisonnier wait <task-id>` fails cleanly when the queued task is cancelled before starting.
    env.cmd()
        .args([
            "enqueue",
            "--hold",
            "-b",
            "feat/cancel-me",
            "Task that will be cancelled",
        ])
        .assert()
        .success();
    let cancel_task_id = env.store().list_tasks().unwrap()[0].task_id.clone();

    let bin_for_cancel = env.saisonnier_bin.clone();
    let repo_for_cancel = env.repo_dir.clone();
    let home_for_cancel = env._tmp.path().to_path_buf();
    let socket_for_cancel = env.tmux_socket.clone();
    let cancel_id_for_thread = cancel_task_id.clone();
    let cancel_thread = spawn_after_wait_started(
        &env.store(),
        Box::new(move || {
            let status = StdCommand::new(bin_for_cancel)
                .current_dir(repo_for_cancel)
                .env("HOME", home_for_cancel)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("VIGNOBLE_TMUX_SOCKET", socket_for_cancel)
                .args(["cancel", &cancel_id_for_thread])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(status.success());
        }),
    );

    env.cmd()
        .args(["wait", &cancel_task_id, "--timeout", "10"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(format!(
            "Queued task '{}' was cancelled before starting.",
            cancel_task_id
        )));
    cancel_thread.join().unwrap();

    // 7. Multiple positional `<target>...` arguments wait for all specified targets to finish.
    env.cmd()
        .args(["enqueue", "--hold", "-b", "feat/multi-1", "Multi target 1"])
        .assert()
        .success();
    env.cmd()
        .args(["enqueue", "--hold", "-b", "feat/multi-2", "Multi target 2"])
        .assert()
        .success();
    let multi_tasks = env.store().list_tasks().unwrap();
    assert_eq!(multi_tasks.len(), 2);
    let multi_1_id = multi_tasks[0].task_id.clone();
    let multi_2_id = multi_tasks[1].task_id.clone();

    let bin_for_multi = env.saisonnier_bin.clone();
    let repo_for_multi = env.repo_dir.clone();
    let home_for_multi = env._tmp.path().to_path_buf();
    let socket_for_multi = env.tmux_socket.clone();
    let m1_for_thread = multi_1_id.clone();
    let m2_for_thread = multi_2_id.clone();
    let multi_thread = spawn_after_wait_started(
        &env.store(),
        Box::new(move || {
            let s1 = StdCommand::new(&bin_for_multi)
                .current_dir(&repo_for_multi)
                .env("HOME", &home_for_multi)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("VIGNOBLE_TMUX_SOCKET", &socket_for_multi)
                .args(["unhold", "--inline", &m1_for_thread])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(s1.success());
            std::thread::sleep(std::time::Duration::from_millis(50));
            let s2 = StdCommand::new(&bin_for_multi)
                .current_dir(&repo_for_multi)
                .env("HOME", &home_for_multi)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("VIGNOBLE_TMUX_SOCKET", &socket_for_multi)
                .args(["unhold", "--inline", &m2_for_thread])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .unwrap();
            assert!(s2.success());
        }),
    );

    let multi_wait_out = env
        .cmd()
        .args([
            "wait",
            &multi_1_id,
            "feat/multi-2",
            "--until",
            "finished",
            "--timeout",
            "10",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    multi_thread.join().unwrap();

    let multi_wait_json: Value = serde_json::from_slice(&multi_wait_out).unwrap();
    assert_eq!(multi_wait_json["task_id"], json!(multi_2_id));
}

#[test]
fn test_complete_labels_discovers_task_and_receipt_labels_and_handles_parcelles_and_non_repo() {
    let env = TestEnv::setup(&["syrah"]);

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--profile",
            "pi",
            "-l",
            "feature:auth,billing",
            "-l",
            "area:cli",
            "Task with labels",
        ])
        .assert()
        .success();

    let mut receipt_labels = saisonnier::store::Labels::new();
    saisonnier::store::apply_label_specs(
        &mut receipt_labels,
        ["feature:autocomplete", "env:staging,prod"],
    )
    .unwrap();
    let run_id = "20261202-0100-run1".to_string();
    let receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: run_id.clone(),
        task_id: format!("{}-task", run_id),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/done".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: worktree_head_sha(&env.git(), &env.cep_path("syrah")).unwrap(),
        end_sha: None,
        profile: "pi".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&run_id),
        log_path: env.store().log_path(&run_id),
        session_path: env.store().session_path(&run_id),
        session_id: "00000000-0000-4000-8000-000000000301".to_string(),
        tmux_session: String::new(),
        pid: None,
        started_at: "2026-12-02T01:00:00Z".to_string(),
        finished_at: Some("2026-12-02T01:01:00Z".to_string()),
        exit_code: Some(0),
        status: RunStatus::Completed,
        summary: None,
        seen: true,
        labels: receipt_labels,
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&receipt).unwrap();

    // Top-level -f / --filter without an explicit 'list' subcommand filters the default list view.
    env.cmd()
        .args(["-f", "area:cli"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Task with labels"))
        .stdout(predicate::str::contains(&run_id).not());

    env.cmd()
        .args(["--filter", "env:prod"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&run_id))
        .stdout(predicate::str::contains("Task with labels").not());

    // 1. Stage 1 key completion orders "feature:" first, then alphabetical keys.
    env.cmd()
        .args(["complete-labels", "--", ""])
        .assert()
        .success()
        .stdout("feature:\narea:\nenv:\n")
        .stderr("");

    env.cmd()
        .args(["complete-labels", "--", "-e"])
        .assert()
        .success()
        .stdout("-env:\n")
        .stderr("");

    // 2. Stage 2 value completion merges values across queued tasks and run receipts,
    //    and supports comma-separated multi-value continuations.
    env.cmd()
        .args(["complete-labels", "--", "feature:"])
        .assert()
        .success()
        .stdout("feature:auth\nfeature:autocomplete\nfeature:billing\n")
        .stderr("");

    env.cmd()
        .args(["complete-labels", "--", "feature:au"])
        .assert()
        .success()
        .stdout("feature:auth\nfeature:autocomplete\n")
        .stderr("");

    env.cmd()
        .args(["complete-labels", "--", "+feature=auth,"])
        .assert()
        .success()
        .stdout("+feature=auth,autocomplete\n+feature=auth,billing\n")
        .stderr("");

    // 3. Configure a local parcelle and a remote SSH parcelle in ~/.config/vignoble/parcelles.toml.
    let global_cfg_dir = env._tmp.path().join(".config").join("vignoble");
    fs::create_dir_all(&global_cfg_dir).unwrap();
    let parcelles_toml = format!(
        r#"[parcelle.local-repo]
path = '{}'

[parcelle.remote-box]
host = "user@unreachable-host.invalid"
path = "/srv/repo"
"#,
        env.repo_dir.display()
    );
    fs::write(global_cfg_dir.join("parcelles.toml"), parcelles_toml).unwrap();

    // Outside a git repository without -P: exits 0 silently with empty stdout and stderr.
    let outside_dir = env._tmp.path().join("outside-non-repo");
    fs::create_dir_all(&outside_dir).unwrap();
    env.cmd_in(&outside_dir)
        .args(["complete-labels", "--", "feature:"])
        .assert()
        .success()
        .stdout("")
        .stderr("");

    // Outside a git repository with -P <local-parcelle> (and Bash-split --parcelle = <local-parcelle>):
    // resolves the local parcelle store and completes labels.
    env.cmd_in(&outside_dir)
        .args([
            "complete-labels",
            "--",
            "env:",
            "saisonnier",
            "-P",
            "local-repo",
            "list",
            "-f",
            "env:",
        ])
        .assert()
        .success()
        .stdout("env:prod\nenv:staging\n")
        .stderr("");

    env.cmd_in(&outside_dir)
        .args([
            "complete-labels",
            "--",
            "area:",
            "saisonnier",
            "list",
            "--parcelle",
            "=",
            "local-repo",
            "-f",
            "area:",
        ])
        .assert()
        .success()
        .stdout("area:cli\n")
        .stderr("");

    // With -P <remote-parcelle>: exits 0 silently with empty stdout and stderr without attempting SSH.
    env.cmd_in(&outside_dir)
        .args([
            "complete-labels",
            "--",
            "feature:",
            "saisonnier",
            "-P",
            "remote-box",
            "list",
            "-f",
            "feature:",
        ])
        .assert()
        .success()
        .stdout("")
        .stderr("");

    // 4. Parcelle name completion (complete-parcelles) lists registered parcelles and local '<parcelle>:<cep>' worktrees.
    env.cmd_in(&outside_dir)
        .args(["complete-parcelles", "--", ""])
        .assert()
        .success()
        .stdout("local-repo\nremote-box\n")
        .stderr("");

    env.cmd_in(&outside_dir)
        .args(["complete-parcelles", "--", "local-repo:s"])
        .assert()
        .success()
        .stdout("local-repo:syrah\n")
        .stderr("");

    env.cmd_in(&outside_dir)
        .args(["complete-parcelles", "--", "remote-box:"])
        .assert()
        .success()
        .stdout("")
        .stderr("");
}

#[test]
fn test_hold_active_worker_cooperatively_snapshots_dirty_untracked_releases_cep_and_resumes_on_different_cep(
) {
    let env = TestEnv::setup(&["syrah"]);
    let ready_flag = env._tmp.path().join("coop-ready.flag");
    let resumed_prompt_log = env._tmp.path().join("resumed-prompt.txt");
    let hook_log = env._tmp.path().join("coop-hooks.log");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "coop_worker"

[saisonnier.hooks]
on_completed = 'printf "completed:%s\n" "$SAISONNIER_BRANCH" >> "{hook_log}"'
on_failed = 'printf "failed:%s\n" "$SAISONNIER_BRANCH" >> "{hook_log}"'
post_run = 'printf "post_run:%s:%s\n" "$SAISONNIER_BRANCH" "$SAISONNIER_STATUS" >> "{hook_log}"'

[saisonnier.profiles.coop_worker]
run = '''
if [ "$SAISONNIER_BRANCH" = "feat/other-task" ]; then
    echo "other task work" > other.txt
    git add other.txt
    git commit -m "Other task commit"
    exit 0
fi

if [ -z "${{SAISONNIER_CONTINUE_FROM:-}}" ]; then
    printf "unstaged modification\n" >> README.md
    printf "staged content\n" > staged.txt
    git add staged.txt
    printf "untracked content\n" > untracked.txt
    printf '{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"First turn before pause"}}]}}}}\n' >> "$SAISONNIER_SESSION_PATH"
    printf "ready\n" > "{ready_flag}"
    while ! vignoble agent-state check-pause; do
        sleep 0.05
    done
    exit 0
else
    printf "%s" "$SAISONNIER_PROMPT" > "{resumed_prompt_log}"
    grep -q "unstaged modification" README.md
    test "$(cat staged.txt)" = "staged content"
    test "$(cat untracked.txt)" = "untracked content"
    grep -q "First turn before pause" "$SAISONNIER_SESSION_PATH"
    printf '{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"Completed after unhold on %s"}}]}}}}\n' "$SAISONNIER_CEP" >> "$SAISONNIER_SESSION_PATH"
    git add README.md staged.txt untracked.txt
    git commit -m "Commit restored paused work"
fi
'''
"#,
        hook_log = hook_log.display(),
        ready_flag = ready_flag.display(),
        resumed_prompt_log = resumed_prompt_log.display(),
    ));

    // 1. Enqueue the first task with --no-tick, then run `tick --inline` in a background thread.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/paused-work",
            "Initial specification for paused work",
        ])
        .assert()
        .success();

    let bin_for_worker = env.saisonnier_bin.clone();
    let repo_for_worker = env.repo_dir.clone();
    let home_for_worker = env._tmp.path().to_path_buf();
    let socket_for_worker = env.tmux_socket.clone();
    let worker_thread = std::thread::spawn(move || {
        StdCommand::new(bin_for_worker)
            .current_dir(repo_for_worker)
            .env("HOME", home_for_worker)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("VIGNOBLE_TMUX_SOCKET", socket_for_worker)
            .args(["tick", "--inline"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
    });

    let wait_start = std::time::Instant::now();
    while !ready_flag.is_file() {
        assert!(
            wait_start.elapsed() < std::time::Duration::from_secs(10),
            "Timed out waiting for cooperative worker to start"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    // 2. Enqueue a second ready task (`feat/other-task`) while `syrah` is busy.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/other-task",
            "Second ready task waiting for syrah",
        ])
        .assert()
        .success();

    // 3. Pause `syrah` cooperatively (with `SAISONNIER_RUNNER=inline` so post-hold tick drains `feat/other-task` on `syrah`).
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["hold", "syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Paused run"));

    let worker_status = worker_thread.join().unwrap();
    assert!(worker_status.success());

    // Verify `on_failed` and `post_run` did NOT fire for `feat/paused-work`, while `feat/other-task` ran and completed on `syrah`!
    let hooks_after_hold = fs::read_to_string(&hook_log).unwrap_or_default();
    assert!(!hooks_after_hold.contains("feat/paused-work"));
    assert!(hooks_after_hold.contains("completed:feat/other-task"));

    let receipts_after_hold = env.store().list_receipts().unwrap();
    let paused_receipt = receipts_after_hold
        .iter()
        .find(|r| r.branch == "feat/paused-work")
        .expect("paused receipt must exist");
    assert_eq!(paused_receipt.status, RunStatus::Paused);
    assert!(!paused_receipt.pause_requested);
    assert!(paused_receipt.paused_stash_sha.is_some());

    let paused_ref = format!("refs/vignoble/paused/{}", paused_receipt.run_id);
    assert!(env
        .git()
        .git(&["rev-parse", "--verify", &paused_ref])
        .is_ok());
    assert!(env
        .git()
        .git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{}^2", paused_ref)
        ])
        .is_err());

    let queued_after_hold = env.store().list_tasks().unwrap();
    assert_eq!(queued_after_hold.len(), 1);
    let held_task = &queued_after_hold[0];
    assert!(held_task.hold);
    assert_eq!(
        held_task.continue_from.as_deref(),
        Some(paused_receipt.run_id.as_str())
    );
    assert_eq!(
        held_task.paused_from_run.as_deref(),
        Some(paused_receipt.run_id.as_str())
    );
    assert_eq!(held_task.paused_stash_sha, paused_receipt.paused_stash_sha);

    // 4. Add a second cep (`merlot`), lock `syrah` so `unhold` must migrate to `merlot`,
    //    and unhold using the paused `run_id` (`saisonnier unhold --inline <paused_run_id>`).
    let merlot_path = env.cep_path("merlot");
    add_worktree_detached(&env.git(), &merlot_path, Some("origin/main")).unwrap();
    lock_worktree(&env.git(), &env.cep_path("syrah"), Some("manual-busy")).unwrap();

    env.cmd()
        .args(["unhold", "--inline", &paused_receipt.run_id])
        .assert()
        .success();

    // Verify the resumed run executed on `merlot`, restored staged + unstaged + untracked changes,
    // deleted `refs/vignoble/paused/<run_id>`, cleared `paused_stash_sha` on the parent receipt,
    // and passed the focused continuation prompt with the worktree relocation notice.
    assert!(env
        .git()
        .git(&["rev-parse", "--verify", "--quiet", &paused_ref])
        .is_err());
    let resumed_receipt = env.store().read_receipt(&paused_receipt.run_id).unwrap();
    assert_eq!(resumed_receipt.status, RunStatus::Completed);
    assert_eq!(resumed_receipt.paused_stash_sha, None);
    assert_eq!(resumed_receipt.cep, "merlot");
    assert_eq!(resumed_receipt.turns.len(), 2);
    assert_eq!(resumed_receipt.turns[0].status, RunStatus::Paused);
    assert_eq!(resumed_receipt.turns[0].cep, "syrah");
    assert_eq!(resumed_receipt.turns[1].status, RunStatus::Completed);
    assert_eq!(resumed_receipt.turns[1].cep, "merlot");

    let recorded_prompt = fs::read_to_string(&resumed_prompt_log).unwrap();
    assert!(recorded_prompt
        .contains("Continue working on the task from where this session was paused."));
    assert!(recorded_prompt.contains("paused in worktree 'syrah' and resumed in worktree 'merlot'"));
}

#[test]
fn test_hold_active_worker_now_interrupts_immediately_without_on_failed_hook() {
    let env = TestEnv::setup(&["syrah"]);
    let ready_flag = env._tmp.path().join("now-ready.flag");
    let hook_log = env._tmp.path().join("now-hooks.log");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "slow_worker"

[saisonnier.hooks]
on_failed = 'printf "on_failed:%s\n" "$SAISONNIER_RUN_ID" >> "{hook_log}"'
post_run = 'printf "post_run:%s:%s\n" "$SAISONNIER_RUN_ID" "$SAISONNIER_STATUS" >> "{hook_log}"'

[saisonnier.profiles.slow_worker]
run = '''
printf "dirty work before interrupt\n" > dirty_now.txt
printf "ready\n" > "{ready_flag}"
sleep 60
'''
"#,
        hook_log = hook_log.display(),
        ready_flag = ready_flag.display(),
    ));

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/interrupt-now",
            "Long-running task to interrupt immediately",
        ])
        .assert()
        .success();

    let bin_for_worker = env.saisonnier_bin.clone();
    let repo_for_worker = env.repo_dir.clone();
    let home_for_worker = env._tmp.path().to_path_buf();
    let socket_for_worker = env.tmux_socket.clone();
    let worker_thread = std::thread::spawn(move || {
        let _ = StdCommand::new(bin_for_worker)
            .current_dir(repo_for_worker)
            .env("HOME", home_for_worker)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("VIGNOBLE_TMUX_SOCKET", socket_for_worker)
            .args(["tick", "--inline"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });

    let wait_start = std::time::Instant::now();
    while !ready_flag.is_file() {
        assert!(
            wait_start.elapsed() < std::time::Duration::from_secs(10),
            "Timed out waiting for slow worker to start"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    // Interrupt immediately via `saisonnier pause --now syrah`.
    env.cmd()
        .args(["pause", "--now", "syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Paused run"));

    worker_thread.join().unwrap();

    // Neither `on_failed` nor `post_run` may fire when a worker is paused.
    assert!(!hook_log.exists());

    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 1);
    let paused = &receipts[0];
    assert_eq!(paused.status, RunStatus::Paused);
    assert!(paused.paused_stash_sha.is_some());

    let paused_ref = format!("refs/vignoble/paused/{}", paused.run_id);
    assert!(env
        .git()
        .git(&["rev-parse", "--verify", &paused_ref])
        .is_ok());

    // Worktree `syrah` is clean and unlocked.
    let syrah_wt = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert!(syrah_wt.locked.is_none());
    assert!(!git_core::worktree::is_worktree_dirty(&env.git(), &syrah_wt.path).unwrap());

    // Cancel the held continuation task by the paused `run_id` and verify the paused receipt's stash ref is preserved.
    env.cmd()
        .args(["cancel", &paused.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed queued task"));
    assert!(env.store().list_tasks().unwrap().is_empty());
    assert!(env
        .git()
        .git(&["rev-parse", "--verify", "--quiet", &paused_ref])
        .is_ok());
    assert!(env
        .store()
        .read_receipt(&paused.run_id)
        .unwrap()
        .paused_stash_sha
        .is_some());
}

#[test]
fn test_clean_all_preserves_paused_receipt_referenced_by_held_task() {
    let env = TestEnv::setup(&["syrah"]);
    let ready_flag = env._tmp.path().join("clean-ready.flag");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "clean_worker"

[saisonnier.profiles.clean_worker]
run = '''
if [ "$SAISONNIER_BRANCH" = "feat/done-run" ]; then
    echo "done" > done.txt
    git add done.txt
    git commit -m "Done"
    exit 0
fi
printf "uncommitted\n" > wip.txt
printf '{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"Saved session"}}]}}}}\n' >> "$SAISONNIER_SESSION_PATH"
printf "ready\n" > "{ready_flag}"
sleep 60
'''
"#,
        ready_flag = ready_flag.display(),
    ));

    // 1. Run a completed task first.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "-b", "feat/done-run", "Completed task"])
        .assert()
        .success();

    // 2. Start a second task and pause it with `--now`.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/paused-keep",
            "Paused task",
        ])
        .assert()
        .success();

    let bin_for_worker = env.saisonnier_bin.clone();
    let repo_for_worker = env.repo_dir.clone();
    let home_for_worker = env._tmp.path().to_path_buf();
    let socket_for_worker = env.tmux_socket.clone();
    let worker_thread = std::thread::spawn(move || {
        let _ = StdCommand::new(bin_for_worker)
            .current_dir(repo_for_worker)
            .env("HOME", home_for_worker)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("VIGNOBLE_TMUX_SOCKET", socket_for_worker)
            .args(["tick", "--inline"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });

    let wait_start = std::time::Instant::now();
    while !ready_flag.is_file() {
        assert!(
            wait_start.elapsed() < std::time::Duration::from_secs(10),
            "Timed out waiting for worker to start"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }

    env.cmd()
        .args(["hold", "--now", "syrah"])
        .assert()
        .success();
    worker_thread.join().unwrap();

    let paused_receipt = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.branch == "feat/paused-keep")
        .unwrap();
    assert_eq!(paused_receipt.status, RunStatus::Paused);
    assert!(paused_receipt.session_path.is_file());
    let paused_ref = format!("refs/vignoble/paused/{}", paused_receipt.run_id);

    // 3. `saisonnier clean --all` removes `feat/done-run` but preserves `paused_receipt` and its session file.
    env.cmd()
        .args(["clean", "--all"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Skipped run"))
        .stdout(predicate::str::contains(&paused_receipt.run_id));

    let remaining_receipts = env.store().list_receipts().unwrap();
    assert_eq!(remaining_receipts.len(), 1);
    assert_eq!(remaining_receipts[0].run_id, paused_receipt.run_id);
    assert!(paused_receipt.session_path.is_file());
    assert!(env
        .git()
        .git(&["rev-parse", "--verify", &paused_ref])
        .is_ok());

    // 4. `saisonnier clean --all --force` removes the paused receipt and cleans up its stash ref.
    env.cmd()
        .args(["clean", "--all", "--force"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Removed run"));
    assert!(env.store().list_receipts().unwrap().is_empty());
    assert!(env
        .git()
        .git(&["rev-parse", "--verify", "--quiet", &paused_ref])
        .is_err());
}

#[test]
fn test_continue_from_in_place_handoff_when_parent_still_owns_locked_cep() {
    let env = TestEnv::setup(&["syrah"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "handoff_worker"

[saisonnier.profiles.handoff_worker]
run = '''
set -eu
if [ "$SAISONNIER_BRANCH" = "feat/unrelated-queued" ]; then
    echo "unrelated work" > unrelated.txt
    git add unrelated.txt
    git commit -m "Commit unrelated queued task"
    exit 0
fi

git_dir="$(git rev-parse --git-dir)"
if [ -z "${SAISONNIER_CONTINUE_FROM:-}" ]; then
    mkdir -p "$git_dir/rebase-merge"
    printf "in-place tracked edit\n" >> README.md
    printf "in-place untracked file\n" > in-place-untracked.txt
    printf '{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Parent failed with locked cep"}]}}\n' >> "$SAISONNIER_SESSION_PATH"
    exit 2
else
    rm -rf "$git_dir/rebase-merge"
    grep -q "in-place tracked edit" README.md
    test "$(cat in-place-untracked.txt)" = "in-place untracked file"
    grep -q "Parent failed with locked cep" "$SAISONNIER_SESSION_PATH"
    git add README.md in-place-untracked.txt
    git commit -m "Recover in-place uncommitted work"
fi
'''
"#,
    );

    // 1. Run parent task on `syrah`: it leaves `rebase-merge` and uncommitted files, so `syrah` stays locked by the parent run.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-b",
            "feat/in-place-handoff",
            "Start parent task that leaves cep locked",
        ])
        .assert()
        .success();

    let parent_receipt = env
        .store()
        .find_receipt_by_branch("feat/in-place-handoff")
        .unwrap()
        .unwrap();
    assert_eq!(parent_receipt.status, RunStatus::Failed);
    assert_eq!(parent_receipt.paused_stash_sha, None);

    let syrah_before = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert!(syrah_before
        .locked
        .as_deref()
        .unwrap_or_default()
        .contains(&parent_receipt.run_id));
    assert_eq!(syrah_before.branch_name(), Some("feat/in-place-handoff"));
    assert_eq!(get_agent_marker(&env.git(), "syrah").as_deref(), Some("⚠️"));

    // 2. Enqueue an unrelated task first (which cannot run while `syrah` is locked),
    //    then enqueue a continuation task for `parent_receipt` and drain with `tick --inline`.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/unrelated-queued",
            "Unrelated task waiting for free cep",
        ])
        .assert()
        .success();

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "--continue-from",
            &parent_receipt.run_id,
            "Continue in-place and commit dirty files",
        ])
        .assert()
        .success();

    // 3. The continuation task claimed `syrah` in-place, preserved uncommitted changes, committed them,
    //    released `syrah`, and allowed `feat/unrelated-queued` to drain on the next loop iteration.
    assert!(env.store().list_tasks().unwrap().is_empty());

    let receipts = env.store().list_receipts().unwrap();
    let child_receipt = receipts
        .iter()
        .find(|r| r.branch == "feat/in-place-handoff")
        .expect("continuation receipt must exist");
    assert_eq!(child_receipt.run_id, parent_receipt.run_id);
    assert_eq!(child_receipt.status, RunStatus::Completed);
    assert_eq!(child_receipt.cep, "syrah");
    assert_eq!(child_receipt.turns.len(), 2);
    assert_eq!(child_receipt.turns[0].status, RunStatus::Failed);
    assert_eq!(child_receipt.turns[1].status, RunStatus::Completed);

    let unrelated_receipt = receipts
        .iter()
        .find(|r| r.branch == "feat/unrelated-queued")
        .expect("unrelated receipt must exist");
    assert_eq!(unrelated_receipt.status, RunStatus::Completed);
}

#[test]
fn test_failed_run_with_dirty_and_untracked_files_auto_stashes_releases_cep_and_restores_on_send() {
    let env = TestEnv::setup(&["syrah"]);
    let send_prompt_log = env._tmp.path().join("send-recovery-prompt.txt");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "recover_worker"

[saisonnier.profiles.recover_worker]
run = '''
if [ -z "${{SAISONNIER_CONTINUE_FROM:-}}" ]; then
    printf "failed tracked edit\n" >> README.md
    printf "failed staged file\n" > staged-fail.txt
    git add staged-fail.txt
    printf "failed untracked file\n" > untracked-fail.txt
    printf '{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"First attempt before failure"}}]}}}}\n' >> "$SAISONNIER_SESSION_PATH"
    echo "test failure on first attempt" >&2
    exit 1
else
    set -eu
    printf "%s" "$SAISONNIER_PROMPT" > "{send_prompt_log}"
    grep -q "failed tracked edit" README.md
    test "$(cat staged-fail.txt)" = "failed staged file"
    test "$(cat untracked-fail.txt)" = "failed untracked file"
    grep -q "First attempt before failure" "$SAISONNIER_SESSION_PATH"
    git add README.md staged-fail.txt untracked-fail.txt
    git commit -m "Recover and commit stashed work from failed run"
fi
'''
"#,
        send_prompt_log = send_prompt_log.display(),
    ));

    // 1. Enqueue a task that modifies tracked, staged, and untracked files and fails.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-b",
            "feat/failed-dirty",
            "-l",
            "feature:recovery",
            "Attempt 1 that fails with dirty files",
        ])
        .assert()
        .success();

    let failed_receipt = env
        .store()
        .find_receipt_by_branch("feat/failed-dirty")
        .unwrap()
        .unwrap();
    assert_eq!(failed_receipt.status, RunStatus::Failed);
    assert_eq!(failed_receipt.exit_code, Some(1));
    assert!(failed_receipt.paused_stash_sha.is_some());

    let paused_ref = format!("refs/vignoble/paused/{}", failed_receipt.run_id);
    assert!(env
        .git()
        .git(&["rev-parse", "--verify", &paused_ref])
        .is_ok());

    // The terminal cleanup detaches, unlocks, and clears the marker on `syrah`.
    let syrah_wt = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert_eq!(syrah_wt.head, WorktreeHead::Detached);
    assert!(syrah_wt.locked.is_none());
    assert!(!git_core::worktree::is_worktree_dirty(&env.git(), &syrah_wt.path).unwrap());
    assert_eq!(get_agent_marker(&env.git(), "syrah"), None);

    // `saisonnier inspect syrah` and `saisonnier logs syrah` resolve the failed receipt when `syrah` is unlocked.
    env.cmd()
        .args(["inspect", "syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains(&failed_receipt.run_id));
    env.cmd()
        .args(["logs", "--raw", "syrah"])
        .assert()
        .success()
        .stdout(predicate::str::contains("First attempt before failure"));

    // 2. `saisonnier send syrah "..." --wait` continues the failed run on `syrah` and restores the stashed changes.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "send",
            "--wait",
            "syrah",
            "Fix the failure and commit the changes",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("completed"));

    assert_eq!(
        fs::read_to_string(&send_prompt_log).unwrap(),
        "Fix the failure and commit the changes"
    );
    assert!(env
        .git()
        .git(&["rev-parse", "--verify", "--quiet", &paused_ref])
        .is_err());

    let parent_after = env.store().read_receipt(&failed_receipt.run_id).unwrap();
    assert_eq!(parent_after.paused_stash_sha, None);

    let cont_receipt = env
        .store()
        .find_receipt_by_branch("feat/failed-dirty")
        .unwrap()
        .unwrap();
    assert_eq!(cont_receipt.run_id, failed_receipt.run_id);
    assert_eq!(cont_receipt.status, RunStatus::Completed);
    assert_eq!(cont_receipt.turns.len(), 2);
    assert_eq!(cont_receipt.turns[0].status, RunStatus::Failed);
    assert_eq!(cont_receipt.turns[1].status, RunStatus::Completed);
    assert_eq!(
        cont_receipt.labels.values_of("feature"),
        Some(&["recovery".to_string()][..])
    );
}

#[test]
fn test_send_on_finished_run_enqueues_continuation_and_waits() {
    let env = TestEnv::setup(&["syrah"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "send_worker"

[saisonnier.profiles.send_worker]
run = '''
set -eu
printf '{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Handled: %s"}]}}\n' "$SAISONNIER_PROMPT" >> "$SAISONNIER_SESSION_PATH"
printf "%s\n" "$SAISONNIER_PROMPT" >> history.txt
git add history.txt
git commit -q -m "Turn: $SAISONNIER_PROMPT"
'''
"#,
    );

    // 1. Run an initial completed task on `feat/send-cont`.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-t",
            "Initial feature title",
            "-b",
            "feat/send-cont",
            "-l",
            "feature:send-cont",
            "Turn 1",
        ])
        .assert()
        .success();

    let first_run = env
        .store()
        .find_receipt_by_branch("feat/send-cont")
        .unwrap()
        .unwrap();
    assert_eq!(first_run.status, RunStatus::Completed);

    // Stage a held pause task for `first_run.run_id`. `saisonnier send` replaces this held task.
    let held_pause_task = saisonnier::store::QueuedTask {
        schema_version: SCHEMA_VERSION,
        task_id: "20261202-090000-heldpause".to_string(),
        created_at: "2026-12-02T09:00:00Z".to_string(),
        title: None,
        prompt: "Old held pause prompt".to_string(),
        branch: Some("feat/send-cont".to_string()),
        base: None,
        profile: None,
        model: None,
        continue_from: Some(first_run.run_id.clone()),
        labels: Default::default(),
        hold: true,
        interactive: false,
        paused_stash_sha: None,
        paused_from_run: Some(first_run.run_id.clone()),
        last_error: None,
    };
    env.store().write_task(&held_pause_task).unwrap();
    assert_eq!(env.store().list_tasks().unwrap().len(), 1);

    // 2. `saisonnier send --wait --json` removes the held task, runs the continuation, and prints valid JSON.
    let send_out = env
        .cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["send", "--wait", "--json", "feat/send-cont", "Turn 2"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let outcome_json: Value =
        serde_json::from_slice(&send_out).expect("send --wait --json output must be valid JSON");
    assert_eq!(outcome_json["run_id"], json!(first_run.run_id));
    assert_eq!(outcome_json["state"], json!("completed"));
    assert_eq!(outcome_json["branch"], json!("feat/send-cont"));
    assert_eq!(outcome_json["title"], json!("Initial feature title"));
    assert_eq!(outcome_json["continue_from"], json!(null));
    assert_eq!(outcome_json["labels"]["feature"], json!(["send-cont"]));
    assert_eq!(
        env.store()
            .read_receipt(&first_run.run_id)
            .unwrap()
            .turns
            .len(),
        2
    );
    assert!(env.store().list_tasks().unwrap().is_empty());

    // 3. Check that a live inline run without a tmux session rejects `saisonnier send`.
    let live_inline_id = "20261202-095000-liveinline".to_string();
    let live_inline_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: live_inline_id.clone(),
        task_id: "20261202-095000-task".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/live-inline".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: first_run.start_sha.clone(),
        end_sha: None,
        profile: "send_worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&live_inline_id),
        log_path: env.store().log_path(&live_inline_id),
        session_path: env.store().session_path(&live_inline_id),
        session_id: "00000000-0000-4000-8000-000000000555".to_string(),
        tmux_session: String::new(),
        pid: Some(std::process::id()),
        started_at: "2026-12-02T09:50:00Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&live_inline_receipt).unwrap();

    env.cmd()
        .args(["send", &live_inline_id, "Do not race live inline worker"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "does not have a live tmux session",
        ));
}

#[test]
fn test_reconcile_released_receipt_branch_preserves_dirty_status_when_paused_stash_exists() {
    let env = TestEnv::setup(&["syrah"]);
    let syrah_path = env.cep_path("syrah");
    let start_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();

    // Create a branch with a new commit AND uncommitted changes, locked by a Dirty receipt
    // where `paused_stash_sha` is initially `None` and `end_sha` is `start_sha`.
    let run_id = "20261202-100000-dirty-stash".to_string();
    run_git(&syrah_path, &["checkout", "-b", "feat/dirty-force-release"]);
    fs::write(syrah_path.join("committed.txt"), "committed work\n").unwrap();
    run_git(&syrah_path, &["add", "committed.txt"]);
    run_git(&syrah_path, &["commit", "-m", "Commit before dirty stop"]);
    let commit_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();
    assert_ne!(commit_sha, start_sha);

    fs::write(
        syrah_path.join("uncommitted.txt"),
        "stashed on force release\n",
    )
    .unwrap();
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!("saisonnier:{} (feat/dirty-force-release)", run_id)),
    )
    .unwrap();

    let receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: run_id.clone(),
        task_id: "20261202-100000-task".to_string(),
        title: Some("Dirty force-released run".to_string()),
        cep: "syrah".to_string(),
        branch: "feat/dirty-force-release".to_string(),
        base: Some("origin/main".to_string()),
        start_sha,
        end_sha: None,
        profile: "pi".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&run_id),
        log_path: env.store().log_path(&run_id),
        session_path: env.store().session_path(&run_id),
        session_id: "00000000-0000-4000-8000-000000000601".to_string(),
        tmux_session: String::new(),
        pid: None,
        started_at: "2026-12-02T10:00:00Z".to_string(),
        finished_at: Some("2026-12-02T10:01:00Z".to_string()),
        exit_code: Some(0),
        status: RunStatus::Dirty,
        summary: Some("Stopped with uncommitted changes".to_string()),
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&receipt).unwrap();

    // Force-release `syrah`: snapshots `uncommitted.txt` to `refs/vignoble/paused/<run_id>` and cleans `syrah`.
    env.cep_cmd()
        .args(["release", "-f", "--no-tick", "syrah"])
        .assert()
        .success();

    let paused_ref = format!("refs/vignoble/paused/{}", run_id);
    let expected_stash_sha = env
        .git()
        .git(&["rev-parse", "--verify", &paused_ref])
        .unwrap();

    // Reconciling via `saisonnier list` backfills `paused_stash_sha` and preserves `RunStatus::Dirty`
    // (does not flip to `Completed` even though `feat/dirty-force-release` advanced past `start_sha`).
    env.cmd().arg("list").assert().success();

    let reconciled = env.store().read_receipt(&run_id).unwrap();
    assert_eq!(reconciled.status, RunStatus::Dirty);
    assert_eq!(
        reconciled.paused_stash_sha.as_deref(),
        Some(expected_stash_sha.as_str())
    );
}

#[test]
fn test_find_free_ceps_skips_dirty_unlocked_worktree_without_stashing_human_edits() {
    let env = TestEnv::setup(&["syrah", "merlot"]);
    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
printf "%s\n" "$SAISONNIER_PROMPT" > task-done.txt
git add task-done.txt
git commit -q -m "Complete $SAISONNIER_BRANCH"
'''
"#,
    );

    let syrah_path = env.cep_path("syrah");
    let merlot_path = env.cep_path("merlot");

    // Put uncommitted human edits in unlocked `syrah`.
    fs::write(syrah_path.join("README.md"), "human edit in syrah\n").unwrap();
    fs::write(syrah_path.join("human-notes.txt"), "do not touch\n").unwrap();

    // Also lock `merlot` temporarily on `feat/busy-branch` to verify branch collision skipping.
    run_git(&merlot_path, &["checkout", "-b", "feat/busy-branch"]);
    run_git(&merlot_path, &["checkout", "--detach"]);

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["enqueue", "-b", "feat/clean-merlot", "Run on clean merlot"])
        .assert()
        .success();

    // `syrah` was skipped without stashing or wiping the human edits; `merlot` ran the task.
    assert_eq!(
        fs::read_to_string(syrah_path.join("README.md")).unwrap(),
        "human edit in syrah\n"
    );
    assert_eq!(
        fs::read_to_string(syrah_path.join("human-notes.txt")).unwrap(),
        "do not touch\n"
    );
    assert!(env.git().git(&["stash", "list"]).unwrap().trim().is_empty());

    let receipt = env
        .store()
        .find_receipt_by_branch("feat/clean-merlot")
        .unwrap()
        .unwrap();
    assert_eq!(receipt.status, RunStatus::Completed);
    assert_eq!(receipt.cep, "merlot");

    // Verify branch collision guard: if a ready task targets a branch checked out in a locked worktree,
    // `tick` skips the colliding task and still runs subsequent non-colliding tasks.
    fs::remove_file(syrah_path.join("human-notes.txt")).unwrap();
    run_git(&syrah_path, &["checkout", "--", "README.md"]);
    run_git(&syrah_path, &["checkout", "-b", "feat/locked-branch"]);
    lock_worktree(&env.git(), &syrah_path, Some("manual-lock")).unwrap();

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/locked-branch",
            "Colliding branch task",
        ])
        .assert()
        .success();
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/non-colliding",
            "Non-colliding task",
        ])
        .assert()
        .success();

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .arg("tick")
        .assert()
        .success();

    let non_colliding = env
        .store()
        .find_receipt_by_branch("feat/non-colliding")
        .unwrap()
        .unwrap();
    assert_eq!(non_colliding.status, RunStatus::Completed);
    assert_eq!(non_colliding.cep, "merlot");

    let remaining = env.store().list_tasks().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].branch.as_deref(), Some("feat/locked-branch"));
}

#[test]
fn test_tick_reserves_parent_cep_for_continuation_ahead_of_older_backlog_task() {
    let env = TestEnv::setup(&["syrah", "merlot"]);
    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
printf "%s\n" "$SAISONNIER_CEP" >> cep-history.txt
git add cep-history.txt
git commit -q -m "Run on $SAISONNIER_CEP"
'''
"#,
    );

    // 1. Complete an initial parent run on `syrah`.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "-b",
            "feat/parent-affinity",
            "Initial parent turn",
        ])
        .assert()
        .success();

    let parent_receipt = env
        .store()
        .find_receipt_by_branch("feat/parent-affinity")
        .unwrap()
        .unwrap();
    assert_eq!(parent_receipt.status, RunStatus::Completed);
    let parent_cep = parent_receipt.cep.clone();
    let other_cep = if parent_cep == "syrah" {
        "merlot"
    } else {
        "syrah"
    };

    // 2. Enqueue an older backlog task FIRST (`--no-tick`), then enqueue a continuation task for `parent_receipt` (`--no-tick`).
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/older-backlog",
            "Older backlog task",
        ])
        .assert()
        .success();
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--continue-from",
            &parent_receipt.run_id,
            "Continuation task that wants parent cep",
        ])
        .assert()
        .success();

    let queued = env.store().list_tasks().unwrap();
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[0].branch.as_deref(), Some("feat/older-backlog"));
    assert_eq!(
        queued[1].continue_from.as_deref(),
        Some(parent_receipt.run_id.as_str())
    );

    // 3. Run `saisonnier tick --inline`:
    //    `parent_cep` (which is first in `free_ceps`) is reserved for the continuation task (`queued[1]`),
    //    while the older backlog task (`queued[0]`) is assigned `other_cep`.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .arg("tick")
        .assert()
        .success();

    let backlog_receipt = env
        .store()
        .find_receipt_by_branch("feat/older-backlog")
        .unwrap()
        .unwrap();
    assert_eq!(backlog_receipt.status, RunStatus::Completed);
    assert_eq!(backlog_receipt.cep, other_cep);

    let cont_receipt = env
        .store()
        .find_receipt_by_branch("feat/parent-affinity")
        .unwrap()
        .unwrap();
    assert_eq!(cont_receipt.run_id, parent_receipt.run_id);
    assert_eq!(cont_receipt.turns.len(), 2);
    assert_eq!(cont_receipt.status, RunStatus::Completed);
    assert_eq!(cont_receipt.cep, parent_cep);
}

#[test]
fn test_tick_in_place_handoff_succeeds_when_free_ceps_is_empty() {
    let env = TestEnv::setup(&["syrah"]);
    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
grep -q "dirty parent work" wip.txt
printf "completed in-place handoff\n" >> wip.txt
git add wip.txt
git commit -q -m "Finish in-place handoff on syrah"
'''
"#,
    );

    let syrah_path = env.cep_path("syrah");
    let start_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();
    let parent_id = "20261202-110000-locked-parent".to_string();
    let lock_reason = format!("saisonnier:{} (feat/in-place-only)", parent_id);

    run_git(&syrah_path, &["checkout", "-b", "feat/in-place-only"]);
    fs::write(syrah_path.join("wip.txt"), "dirty parent work\n").unwrap();
    lock_worktree(&env.git(), &syrah_path, Some(&lock_reason)).unwrap();

    let parent_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: parent_id.clone(),
        task_id: "20261202-110000-task".to_string(),
        title: Some("Locked dirty parent".to_string()),
        cep: "syrah".to_string(),
        branch: "feat/in-place-only".to_string(),
        base: Some("origin/main".to_string()),
        start_sha,
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&parent_id),
        log_path: env.store().log_path(&parent_id),
        session_path: env.store().session_path(&parent_id),
        session_id: "00000000-0000-4000-8000-000000000701".to_string(),
        tmux_session: String::new(),
        pid: None,
        started_at: "2026-12-02T11:00:00Z".to_string(),
        finished_at: Some("2026-12-02T11:01:00Z".to_string()),
        exit_code: Some(1),
        status: RunStatus::Failed,
        summary: Some("Failed with locked dirty worktree".to_string()),
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&parent_receipt).unwrap();

    // Stage a continuation task with a broken branch checkout first to verify lock rollback on mid-handoff failure:
    // create a conflicting branch checked out in main repo so checking out `main` in `syrah` fails, and verify `lock_reason` is restored.
    let bad_task = saisonnier::store::QueuedTask {
        schema_version: SCHEMA_VERSION,
        task_id: "20261202-110100-bad-handoff".to_string(),
        created_at: "2026-12-02T11:01:00Z".to_string(),
        title: None,
        prompt: "Try invalid base checkout".to_string(),
        branch: Some("feat/new-branch-from-missing-base".to_string()),
        base: Some("refs/heads/nonexistent-base-ref".to_string()),
        profile: Some("worker".to_string()),
        model: None,
        continue_from: Some(parent_id.clone()),
        labels: Default::default(),
        hold: false,
        interactive: false,
        paused_stash_sha: None,
        paused_from_run: None,
        last_error: None,
    };
    env.store().write_task(&bad_task).unwrap();

    let tick_out = env
        .cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .arg("tick")
        .assert()
        .success()
        .get_output()
        .clone();
    let tick_stderr = String::from_utf8_lossy(&tick_out.stderr);
    assert!(
        tick_stderr.contains("placed on hold due to error"),
        "expected error-hold warning on stderr, got: {tick_stderr}"
    );
    let held_bad_task = env.store().find_task(&bad_task.task_id).unwrap().unwrap();
    assert!(held_bad_task.hold);
    assert!(held_bad_task
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("nonexistent-base-ref")));

    let syrah_after_fail = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert_eq!(
        syrah_after_fail.locked.as_deref(),
        Some(lock_reason.as_str()),
        "expected parent lock reason to be restored after failed in-place handoff"
    );
    assert_eq!(
        fs::read_to_string(syrah_path.join("wip.txt")).unwrap(),
        "dirty parent work\n"
    );
    env.store().remove_task(&bad_task.task_id).unwrap();

    // Now enqueue a valid continuation task and run `tick`:
    // `free_ceps` is empty (`syrah` is locked by `parent_id`), yet in-place handoff claims `syrah` and completes.
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "--continue-from",
            &parent_id,
            "Continue in-place on syrah when free_ceps is empty",
        ])
        .assert()
        .success();

    let cont_receipt = env
        .store()
        .find_receipt_by_branch("feat/in-place-only")
        .unwrap()
        .unwrap();
    assert_eq!(cont_receipt.run_id, parent_id);
    assert_eq!(cont_receipt.turns.len(), 2);
    assert_eq!(cont_receipt.status, RunStatus::Completed);
    assert_eq!(cont_receipt.cep, "syrah");

    // Verify `enqueue --hold --continue-from` on a finished parent that still owns a dirty locked worktree:
    // snapshots the dirty worktree to `refs/vignoble/paused/<run_id>`, unlocks the worktree into the pool,
    // and populates `paused_stash_sha` on both parent receipt and held task.
    let hold_parent_id = "20261202-110200-hold-parent".to_string();
    run_git(&syrah_path, &["checkout", "-b", "feat/hold-parent-dirty"]);
    fs::write(syrah_path.join("hold-wip.txt"), "hold parent dirty\n").unwrap();
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!(
            "saisonnier:{} (feat/hold-parent-dirty)",
            hold_parent_id
        )),
    )
    .unwrap();
    let hold_parent_receipt = RunReceipt {
        run_id: hold_parent_id.clone(),
        task_id: "20261202-110200-task".to_string(),
        branch: "feat/hold-parent-dirty".to_string(),
        status: RunStatus::Dirty,
        ..parent_receipt
    };
    env.store().write_receipt(&hold_parent_receipt).unwrap();

    env.cmd()
        .args([
            "enqueue",
            "--hold",
            "--continue-from",
            &hold_parent_id,
            "Held continuation from dirty locked parent",
        ])
        .assert()
        .success();

    let updated_hold_parent = env.store().read_receipt(&hold_parent_id).unwrap();
    assert!(
        updated_hold_parent.paused_stash_sha.is_some(),
        "expected parent paused_stash_sha to be populated on enqueue --hold"
    );
    let held_tasks = env.store().list_tasks().unwrap();
    assert_eq!(held_tasks.len(), 1);
    assert_eq!(
        held_tasks[0].paused_stash_sha,
        updated_hold_parent.paused_stash_sha
    );
    let syrah_after_hold_enqueue = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert!(
        syrah_after_hold_enqueue.locked.is_none(),
        "expected syrah to be unlocked into the pool when continuation is enqueued with --hold"
    );
}

#[test]
fn test_cancel_auto_stashes_and_releases_by_default_and_respects_no_release_keep_lock() {
    let env = TestEnv::setup(&["syrah", "merlot"]);

    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
echo "drained after default cancel" > drained.txt
git add drained.txt
git commit -m "Commit after default cancel"
'''
"#,
    );

    let syrah_path = env.cep_path("syrah");
    let merlot_path = env.cep_path("merlot");
    let start_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();

    // 1. `saisonnier cancel --no-release` (`--keep-cep`) on `merlot` keeps `merlot` locked with
    //    `saisonnier:keep:<run_id> (<branch>)` and marker `⚠`, and `tick` does not auto-release it.
    let mut keep_sleeper = StdCommand::new("sleep").arg("30").spawn().unwrap();
    let keep_run_id = "20261202-120001-keep1".to_string();
    run_git(&merlot_path, &["checkout", "-b", "feat/cancel-keep"]);
    fs::write(merlot_path.join("keep-wip.txt"), "keep dirty edit\n").unwrap();
    lock_worktree(
        &env.git(),
        &merlot_path,
        Some(&format!("saisonnier:{} (feat/cancel-keep)", keep_run_id)),
    )
    .unwrap();
    set_agent_marker(&env.git(), "merlot", "🤖").unwrap();

    let keep_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: keep_run_id.clone(),
        task_id: "20261202-120001-task".to_string(),
        title: None,
        cep: "merlot".to_string(),
        branch: "feat/cancel-keep".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: start_sha.clone(),
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&keep_run_id),
        log_path: env.store().log_path(&keep_run_id),
        session_path: env.store().session_path(&keep_run_id),
        session_id: "00000000-0000-4000-8000-000000000601".to_string(),
        tmux_session: String::new(),
        pid: Some(keep_sleeper.id()),
        started_at: "2026-12-02T12:00:01Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&keep_receipt).unwrap();

    env.cmd()
        .args(["cancel", "--keep-cep", &keep_run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("preserved with"));
    let _ = keep_sleeper.wait();

    let merlot_wt = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "merlot")
        .unwrap();
    assert_eq!(
        merlot_wt.locked.as_deref(),
        Some("saisonnier:keep:20261202-120001-keep1 (feat/cancel-keep)")
    );
    assert_eq!(
        get_agent_marker(&env.git(), "merlot").as_deref(),
        Some(cli_core::ui::AGENT_WARNING_SYMBOL)
    );
    assert!(merlot_path.join("keep-wip.txt").is_file());

    // 2. Default `saisonnier cancel` (without `--release`) on a dirty running worker on `syrah`
    //    auto-stashes dirty files to `refs/vignoble/paused/<run_id>`, releases `syrah`, and drains the queue.
    let mut default_sleeper = StdCommand::new("sleep").arg("30").spawn().unwrap();
    let default_run_id = "20261202-120002-default1".to_string();
    run_git(&syrah_path, &["checkout", "-b", "feat/cancel-default"]);
    fs::write(syrah_path.join("default-wip.txt"), "stashed on cancel\n").unwrap();
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!(
            "saisonnier:{} (feat/cancel-default)",
            default_run_id
        )),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();

    let default_receipt = RunReceipt {
        run_id: default_run_id.clone(),
        task_id: "20261202-120002-task".to_string(),
        cep: "syrah".to_string(),
        branch: "feat/cancel-default".to_string(),
        prompt_file: env.store().prompt_path(&default_run_id),
        log_path: env.store().log_path(&default_run_id),
        session_path: env.store().session_path(&default_run_id),
        session_id: "00000000-0000-4000-8000-000000000602".to_string(),
        pid: Some(default_sleeper.id()),
        started_at: "2026-12-02T12:00:02Z".to_string(),
        ..keep_receipt
    };
    env.store().write_receipt(&default_receipt).unwrap();

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/drained-by-default-cancel",
            "Run after default cancel",
        ])
        .assert()
        .success();

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args(["cancel", &default_run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("released worktree syrah"));
    let _ = default_sleeper.wait();

    let cancelled_default = env.store().read_receipt(&default_run_id).unwrap();
    assert_eq!(cancelled_default.status, RunStatus::Cancelled);
    assert!(cancelled_default.paused_stash_sha.is_some());
    assert!(env
        .git()
        .git(&[
            "rev-parse",
            "--verify",
            &format!("refs/vignoble/paused/{}", default_run_id),
        ])
        .is_ok());

    assert!(env.store().list_tasks().unwrap().is_empty());
    let drained = env
        .store()
        .find_receipt_by_branch("feat/drained-by-default-cancel")
        .unwrap()
        .unwrap();
    assert_eq!(drained.status, RunStatus::Completed);
    assert_eq!(drained.cep, "syrah");

    // `merlot` with `saisonnier:keep:` lock remains untouched by the tick reconciliation.
    let merlot_after_tick = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "merlot")
        .unwrap();
    assert_eq!(
        merlot_after_tick.locked.as_deref(),
        Some("saisonnier:keep:20261202-120001-keep1 (feat/cancel-keep)")
    );
}

#[test]
fn test_scenario_a1_poison_pill_and_branch_collision_do_not_wedge_tick() {
    let env = TestEnv::setup(&["syrah", "merlot"]);
    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
printf "%s\n" "$SAISONNIER_PROMPT" > completed-$SAISONNIER_RUN_ID.txt
git add completed-$SAISONNIER_RUN_ID.txt
git commit -q -m "Complete $SAISONNIER_BRANCH"
'''
"#,
    );

    // Lock `merlot` on `feat/occupied` to create a transient branch collision for Task 1.
    let merlot_path = env.cep_path("merlot");
    run_git(&merlot_path, &["checkout", "-b", "feat/occupied"]);
    lock_worktree(&env.git(), &merlot_path, Some("manual-lock")).unwrap();

    // Task 1 collides with locked `merlot` on `feat/occupied`.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/occupied",
            "Blocked by branch collision",
        ])
        .assert()
        .success();

    // Task 2 has a permanent configuration error (unknown profile).
    let poison_task_id = "20261203-010002-poison".to_string();
    env.store()
        .write_task(&saisonnier::store::QueuedTask {
            schema_version: SCHEMA_VERSION,
            task_id: poison_task_id.clone(),
            created_at: "2026-12-03T01:00:02Z".to_string(),
            title: Some("Poison pill profile".to_string()),
            prompt: "Run with missing profile".to_string(),
            branch: Some("feat/poison-pill".to_string()),
            base: Some("origin/main".to_string()),
            profile: Some("missing-profile".to_string()),
            model: None,
            continue_from: None,
            labels: Default::default(),
            hold: false,
            interactive: false,
            paused_stash_sha: None,
            paused_from_run: None,
            last_error: None,
        })
        .unwrap();

    // Task 3 targets a healthy free branch.
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/healthy-a1",
            "Healthy task behind blocked tasks",
        ])
        .assert()
        .success();

    env.cmd()
        .args(["tick", "--inline"])
        .assert()
        .success()
        .stderr(predicate::str::contains(
            "skipped: branch 'feat/occupied' is checked out in worktree 'merlot' (locked).",
        ));

    // Task 3 claimed `syrah` and finished despite Task 1 and Task 2 ahead of it.
    let healthy_receipt = env
        .store()
        .find_receipt_by_branch("feat/healthy-a1")
        .unwrap()
        .unwrap();
    assert_eq!(healthy_receipt.status, RunStatus::Completed);
    assert_eq!(healthy_receipt.cep, "syrah");

    // Task 1 remains ready (`hold == false`, `last_error == None`) waiting for `feat/occupied`.
    let remaining_tasks = env.store().list_tasks().unwrap();
    let task1 = remaining_tasks
        .iter()
        .find(|t| t.branch.as_deref() == Some("feat/occupied"))
        .unwrap();
    assert!(!task1.hold);
    assert!(task1.last_error.is_none());

    // Task 2 transitioned to Needs Fixing (`hold == true`, `last_error == Some(...)`).
    let task2 = env.store().find_task(&poison_task_id).unwrap().unwrap();
    assert!(task2.hold);
    assert!(task2
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("Unknown profile 'missing-profile'")));

    env.cmd()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "↳ waiting: branch 'feat/occupied' is checked out in worktree 'merlot' (locked)",
        ))
        .stdout(predicate::str::contains("[needs fix]"))
        .stdout(predicate::str::contains(
            "Unknown profile 'missing-profile'",
        ));
    env.cmd()
        .args(["inspect", &task1.task_id])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Blocked:     branch 'feat/occupied' is checked out in worktree 'merlot' (locked)",
        ));
    let inspect_task1_out = env
        .cmd()
        .args(["inspect", "--json", &task1.task_id])
        .output()
        .unwrap();
    assert!(inspect_task1_out.status.success());
    let inspect_task1_json: serde_json::Value =
        serde_json::from_slice(&inspect_task1_out.stdout).unwrap();
    assert_eq!(
        inspect_task1_json["blocked_reason"],
        "branch 'feat/occupied' is checked out in worktree 'merlot' (locked)"
    );
    env.cmd()
        .args(["inspect", &poison_task_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("[needs fix]"))
        .stdout(predicate::str::contains(
            "Unknown profile 'missing-profile'",
        ));

    // Fix Task 2 with `saisonnier edit` and run it with `saisonnier unhold --inline`.
    env.cmd()
        .args(["edit", &poison_task_id, "--profile", "worker"])
        .assert()
        .success();
    let edited_task2 = env.store().find_task(&poison_task_id).unwrap().unwrap();
    assert!(edited_task2.last_error.is_none());

    env.cmd()
        .args(["unhold", "--inline", &poison_task_id])
        .assert()
        .success();
    let fixed_receipt = env
        .store()
        .find_receipt_by_branch("feat/poison-pill")
        .unwrap()
        .unwrap();
    assert_eq!(fixed_receipt.status, RunStatus::Completed);
}

#[test]
fn test_scenario_a2_and_c_mid_claim_and_tmux_spawn_failure_preserve_paused_stash_and_task() {
    let env = TestEnv::setup(&["syrah"]);
    let fake_tmux = env.fake_tmux();

    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
test "$(cat tracked-wip.txt)" = "tracked paused edit"
test "$(cat untracked-wip.txt)" = "untracked paused edit"
echo "resumed and committed" >> tracked-wip.txt
git add tracked-wip.txt untracked-wip.txt
git commit -q -m "Commit restored paused work"
'''
"#,
    );

    let syrah_path = env.cep_path("syrah");
    run_git(&syrah_path, &["checkout", "-b", "feat/paused-a2-c"]);
    fs::write(syrah_path.join("tracked-wip.txt"), "initial\n").unwrap();
    run_git(&syrah_path, &["add", "tracked-wip.txt"]);
    run_git(&syrah_path, &["commit", "-m", "Add tracked file"]);
    let start_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();

    // Dirty both tracked and untracked files, then snapshot into `refs/vignoble/paused/<parent_id>`.
    fs::write(syrah_path.join("tracked-wip.txt"), "tracked paused edit\n").unwrap();
    fs::write(
        syrah_path.join("untracked-wip.txt"),
        "untracked paused edit\n",
    )
    .unwrap();
    let parent_id = "20261203-020001-paused-parent".to_string();
    let stash_sha =
        git_core::worktree::snapshot_and_clean_worktree(&env.git(), &syrah_path, &parent_id)
            .unwrap()
            .expect("expected paused stash commit");
    git_core::worktree::release_worktree_to_pool(&env.git(), &syrah_path, "syrah", false).unwrap();

    let parent_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: parent_id.clone(),
        task_id: "20261203-020001-task".to_string(),
        title: Some("Paused run with stash".to_string()),
        cep: "syrah".to_string(),
        branch: "feat/paused-a2-c".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: start_sha.clone(),
        end_sha: Some(start_sha),
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&parent_id),
        log_path: env.store().log_path(&parent_id),
        session_path: env.store().session_path(&parent_id),
        session_id: "00000000-0000-4000-8000-000000000801".to_string(),
        tmux_session: String::new(),
        pid: None,
        started_at: "2026-12-03T02:00:01Z".to_string(),
        finished_at: Some("2026-12-03T02:01:00Z".to_string()),
        exit_code: None,
        status: RunStatus::Paused,
        summary: Some("paused by user".to_string()),
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: Some(stash_sha.clone()),
        turns: Vec::new(),
    };
    env.store().write_receipt(&parent_receipt).unwrap();

    let cont_task_id = "20261203-020002-cont-task".to_string();
    env.store()
        .write_task(&saisonnier::store::QueuedTask {
            schema_version: SCHEMA_VERSION,
            task_id: cont_task_id.clone(),
            created_at: "2026-12-03T02:00:02Z".to_string(),
            title: Some("Continue paused run".to_string()),
            prompt: "Finish paused work".to_string(),
            branch: Some("feat/paused-a2-c".to_string()),
            base: Some("origin/main".to_string()),
            profile: Some("worker".to_string()),
            model: None,
            continue_from: Some(parent_id.clone()),
            labels: Default::default(),
            hold: true,
            interactive: false,
            paused_stash_sha: Some(stash_sha.clone()),
            paused_from_run: Some(parent_id.clone()),
            last_error: None,
        })
        .unwrap();

    // Inject a `tmux new-session` failure after `claim_and_prepare_task` restores the stash into `syrah`.
    fake_tmux.set_fail_new_session_with_message("simulated tmux server failure on spawn");

    env.cmd_with_tmux(&fake_tmux)
        .args(["unhold", &cont_task_id])
        .assert()
        .success();

    // Verify `syrah` was cleaned, detached, and unlocked back to the pool.
    let syrah_wt = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert!(syrah_wt.locked.is_none());
    assert_eq!(syrah_wt.head, WorktreeHead::Detached);
    assert!(!git_core::worktree::is_worktree_dirty(&env.git(), &syrah_path).unwrap());

    // Verify `refs/vignoble/paused/<parent_id>` and `parent.paused_stash_sha` were NOT lost.
    assert_eq!(
        env.git()
            .git(&[
                "rev-parse",
                "--verify",
                &format!("refs/vignoble/paused/{}", parent_id)
            ])
            .unwrap(),
        stash_sha
    );
    let parent_after_fail = env.store().read_receipt(&parent_id).unwrap();
    assert_eq!(
        parent_after_fail.paused_stash_sha.as_deref(),
        Some(stash_sha.as_str())
    );

    // Verify the continuation task was NOT removed from `queue/`: it is held with `last_error`.
    let held_after_fail = env.store().find_task(&cont_task_id).unwrap().unwrap();
    assert!(held_after_fail.hold);
    assert!(held_after_fail
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("simulated tmux server failure on spawn")));

    // Clear the tmux fault, unhold the task, and execute the spawned session to verify full recovery.
    fake_tmux.set_fail_new_session(false);
    env.cmd_with_tmux(&fake_tmux)
        .args(["unhold", &cont_task_id])
        .assert()
        .success();

    assert!(env.store().find_task(&cont_task_id).unwrap().is_none());
    let running_cont = env.store().read_receipt(&parent_id).unwrap();
    assert_eq!(running_cont.status, RunStatus::Running);
    assert_eq!(running_cont.turns.len(), 2);
    assert!(fake_tmux.is_session_registered(&running_cont.tmux_session));

    env.cmd_with_tmux(&fake_tmux)
        .args(["exec", &running_cont.run_id])
        .assert()
        .success();
    fake_tmux.remove_session(&running_cont.tmux_session);

    let finished_cont = env.store().read_receipt(&running_cont.run_id).unwrap();
    assert_eq!(finished_cont.status, RunStatus::Completed);
    assert!(env
        .git()
        .git(&[
            "rev-parse",
            "--verify",
            &format!("refs/vignoble/paused/{}", parent_id)
        ])
        .is_err());

    // Part 2: In-place handoff (`prev_lock == Some(...)`) when the parent `Dirty` receipt still owns
    // the locked worktree with uncommitted files and `tmux new-session` fails.
    let inplace_parent_id = "20261203-020003-inplace-parent".to_string();
    let inplace_lock_reason = format!("saisonnier:{} (feat/paused-a2-c)", inplace_parent_id);
    let inplace_head = env.git().git(&["rev-parse", "feat/paused-a2-c"]).unwrap();
    env.store()
        .write_receipt(&RunReceipt {
            run_id: inplace_parent_id.clone(),
            task_id: "20261203-020003-task".to_string(),
            cep: "syrah".to_string(),
            branch: "feat/paused-a2-c".to_string(),
            start_sha: inplace_head.clone(),
            end_sha: Some(inplace_head),
            prompt_file: env.store().prompt_path(&inplace_parent_id),
            log_path: env.store().log_path(&inplace_parent_id),
            session_path: env.store().session_path(&inplace_parent_id),
            tmux_session: String::new(),
            pid: None,
            status: RunStatus::Dirty,
            paused_stash_sha: None,
            ..parent_receipt
        })
        .unwrap();

    env.cmd_with_tmux(&fake_tmux)
        .args([
            "enqueue",
            "--no-tick",
            "--continue-from",
            &inplace_parent_id,
            "Continue in-place after dirty",
        ])
        .assert()
        .success();

    run_git(&syrah_path, &["checkout", "feat/paused-a2-c"]);
    lock_worktree(&env.git(), &syrah_path, Some(&inplace_lock_reason)).unwrap();
    fs::write(syrah_path.join("inplace-dirty.txt"), "inplace dirty edit\n").unwrap();

    fake_tmux.set_fail_new_session_with_message("simulated in-place tmux spawn failure");
    env.cmd_with_tmux(&fake_tmux).arg("tick").assert().success();

    let syrah_after_inplace_fail = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert_eq!(
        syrah_after_inplace_fail.locked.as_deref(),
        Some(inplace_lock_reason.as_str()),
        "expected in-place handoff rollback to restore parent lock reason"
    );
    assert_eq!(
        fs::read_to_string(syrah_path.join("inplace-dirty.txt")).unwrap(),
        "inplace dirty edit\n",
        "expected in-place handoff rollback to preserve parent uncommitted file"
    );
    let inplace_tasks = env.store().list_tasks().unwrap();
    assert_eq!(inplace_tasks.len(), 1);
    assert!(inplace_tasks[0].hold);
    assert!(inplace_tasks[0]
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("simulated in-place tmux spawn failure")));
}

#[test]
fn test_scenario_b_multiple_queued_tasks_same_branch_non_inline_with_fake_tmux() {
    let env = TestEnv::setup(&["syrah", "melon"]);
    let fake_tmux = env.fake_tmux();

    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
printf "%s\n" "$SAISONNIER_PROMPT" >> shared-history.txt
git add shared-history.txt
git commit -q -m "Turn: $SAISONNIER_PROMPT"
'''
"#,
    );

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/shared",
            "First turn on shared branch",
        ])
        .assert()
        .success();
    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/shared",
            "Second turn on shared branch",
        ])
        .assert()
        .success();

    // Non-inline `tick` with `FakeTmux`: Task 1 claims `feat/shared` on one cep and stays `Running`,
    // while Task 2 is deferred (`hold == false`, `last_error == None`) during the same pass.
    env.cmd_with_tmux(&fake_tmux).arg("tick").assert().success();

    let receipts_after_pass1 = env.store().list_receipts().unwrap();
    assert_eq!(receipts_after_pass1.len(), 1);
    let run1 = &receipts_after_pass1[0];
    assert_eq!(run1.status, RunStatus::Running);
    assert_eq!(run1.branch, "feat/shared");
    assert!(fake_tmux.is_session_registered(&run1.tmux_session));

    let queued_after_pass1 = env.store().list_tasks().unwrap();
    assert_eq!(queued_after_pass1.len(), 1);
    assert_eq!(queued_after_pass1[0].prompt, "Second turn on shared branch");
    assert!(!queued_after_pass1[0].hold);
    assert!(queued_after_pass1[0].last_error.is_none());

    // Execute Run 1 (`exec` finishes Run 1, releases the cep, and triggers post-release `tick` which claims Task 2).
    env.cmd_with_tmux(&fake_tmux)
        .args(["exec", &run1.run_id])
        .assert()
        .success();
    fake_tmux.remove_session(&run1.tmux_session);

    assert!(env.store().list_tasks().unwrap().is_empty());
    let run2 = env
        .store()
        .list_receipts()
        .unwrap()
        .into_iter()
        .find(|r| r.run_id != run1.run_id)
        .unwrap();
    assert_eq!(run2.status, RunStatus::Running);
    assert_eq!(run2.branch, "feat/shared");

    env.cmd_with_tmux(&fake_tmux)
        .args(["exec", &run2.run_id])
        .assert()
        .success();
    fake_tmux.remove_session(&run2.tmux_session);

    let run2_done = env.store().read_receipt(&run2.run_id).unwrap();
    assert_eq!(run2_done.status, RunStatus::Completed);
    let log_on_shared = env
        .git()
        .git(&["show", "feat/shared:shared-history.txt"])
        .unwrap();
    assert_eq!(
        log_on_shared.trim(),
        "First turn on shared branch\nSecond turn on shared branch"
    );
}

#[test]
fn test_scenario_d_terminal_hook_dirty_artifacts_post_hook_ownership_and_inline_followup() {
    // Part 1: `on_completed` hook dirties the worktree and enqueues a follow-up task during an `--inline` run.
    let env = TestEnv::setup(&["syrah"]);
    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
echo '{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}' >> "$SAISONNIER_SESSION_PATH"
if [ -z "${SAISONNIER_CONTINUE_FROM:-}" ]; then
  echo "turn 1" > turn1.txt
  git add turn1.txt
  git commit -q -m "Turn 1 commit"
else
  test -f hook-dirty.txt
  test "$(cat hook-dirty.txt)" = "created by on_completed hook"
  git add hook-dirty.txt
  git commit -q -m "Turn 2 commits hook artifact"
fi
'''

[saisonnier.hooks]
on_completed = '''
set -eu
if [ -z "${SAISONNIER_CONTINUE_FROM:-}" ]; then
  printf "created by on_completed hook\n" > hook-dirty.txt
  saisonnier enqueue --no-tick --continue-from "$SAISONNIER_RUN_ID" "Follow up from on_completed"
fi
'''
"#,
    );

    env.cmd()
        .args([
            "run",
            "--print",
            "--inline",
            "-b",
            "feat/hook-followup",
            "Start turn 1",
        ])
        .assert()
        .success();

    assert!(env.store().list_tasks().unwrap().is_empty());
    let receipts = env.store().list_receipts().unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].status, RunStatus::Completed);
    assert_eq!(receipts[0].turns.len(), 2);
    assert_eq!(
        env.git()
            .git(&["show", "feat/hook-followup:hook-dirty.txt"])
            .unwrap()
            .trim(),
        "created by on_completed hook"
    );

    // Part 2: If a terminal hook releases and reassigns the cep to another owner while `tick.lock` is dropped,
    // `finalize_post_hook_worktree_release` re-verifies ownership and does not clobber the new owner's worktree.
    let env2 = TestEnv::setup(&["syrah"]);
    env2.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
echo "done" > done.txt
git add done.txt
git commit -q -m "Worker commit"
'''

[saisonnier.hooks]
post_run = '''
set -eu
git worktree unlock "$SAISONNIER_WORKTREE_PATH"
git worktree lock --reason "manual-reassigned-owner" "$SAISONNIER_WORKTREE_PATH"
printf "new owner uncommitted edit\n" > "$SAISONNIER_WORKTREE_PATH/new-owner.txt"
'''
"#,
    );

    env2.cmd()
        .args([
            "run",
            "--print",
            "--inline",
            "-b",
            "feat/hook-reassigned",
            "Run with reassigning post_run hook",
        ])
        .assert()
        .success();

    let syrah_path = env2.cep_path("syrah");
    let syrah_wt = list_worktrees(&env2.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert_eq!(
        syrah_wt.locked.as_deref(),
        Some("manual-reassigned-owner"),
        "expected post-hook release to respect reassigned worktree lock"
    );
    assert_eq!(
        fs::read_to_string(syrah_path.join("new-owner.txt")).unwrap(),
        "new owner uncommitted edit\n"
    );
}

#[test]
fn test_scenario_e_resume_and_continuation_branch_preservation_and_log_append() {
    let env = TestEnv::setup(&["syrah", "merlot"]);
    let fake_tmux = env.fake_tmux();
    fake_tmux.set_exec_on_spawn(true);

    fs::write(env.repo_dir.join(".git/info/exclude"), ".vignoble.toml\n").unwrap();
    let run_env_capture = env._tmp.path().join("interactive-continue-env.txt");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "worker"
default_model = "sonnet-4"

[saisonnier.profiles.worker]
run = '''
set -eu
echo "Initial print output line"
printf "turn\n" >> turns.txt
echo '{{"session_id":"00000000-0000-4000-8000-000000000901"}}' >> "$SAISONNIER_SESSION_PATH"
git add turns.txt
git commit -q -m "Print turn: $SAISONNIER_PROMPT"
'''
resume = '''
set -eu
printf "%s|%s|%s|%s|%s|%s\n" "$SAISONNIER_BRANCH" "$SAISONNIER_BASE" "${{SAISONNIER_MODEL:-}}" "$SAISONNIER_SESSION_ID" "${{SAISONNIER_CONTINUE_FROM:-}}" "$SAISONNIER_PROMPT" > '{}'
printf "resumed\n" >> turns.txt
git add turns.txt
git commit -q -m "Resume turn"
'''
"#,
        run_env_capture.display()
    ));

    let base_sha = env.git().git(&["rev-parse", "origin/main"]).unwrap();

    // E.1: Run initial `--print --inline` task, then `saisonnier resume` with `FakeTmux` `capture-pane`.
    env.cmd()
        .args([
            "run",
            "--print",
            "--inline",
            "-b",
            "feat/scenario-e",
            "Initial E1 turn",
        ])
        .assert()
        .success();

    let initial_receipt = env
        .store()
        .find_receipt_by_branch("feat/scenario-e")
        .unwrap()
        .unwrap();
    assert_eq!(initial_receipt.status, RunStatus::Completed);
    assert_eq!(initial_receipt.start_sha, base_sha);
    let commit1_sha = initial_receipt.end_sha.clone().unwrap();
    assert_ne!(commit1_sha, base_sha);

    fake_tmux.set_scrollback(
        "Resumed interactive scrollback line 1\nResumed interactive scrollback line 2\n",
    );
    env.cmd_with_tmux(&fake_tmux)
        .args(["resume", &initial_receipt.run_id])
        .assert()
        .success();

    let after_resume1 = env.store().read_receipt(&initial_receipt.run_id).unwrap();
    assert_eq!(after_resume1.status, RunStatus::Completed);
    assert_eq!(
        after_resume1.start_sha, base_sha,
        "expected resume to retain initial start_sha"
    );
    let commit2_sha = after_resume1.end_sha.clone().unwrap();
    assert_ne!(commit2_sha, commit1_sha);

    let combined_log = fs::read_to_string(&after_resume1.log_path).unwrap();
    assert!(
        combined_log.contains("Initial print output line"),
        "expected initial print log to be preserved in:\n{combined_log}"
    );
    assert!(
        combined_log.contains("--- Resumed session ---\nResumed interactive scrollback line 1\nResumed interactive scrollback line 2\n"),
        "expected resumed capture-pane output to be appended with separator in:\n{combined_log}"
    );

    // E.2: Delete `feat/scenario-e` locally. Verify both `saisonnier resume` (without flags)
    // and continuation via `saisonnier send` recreate `feat/scenario-e` at `end_sha` (never `base`).
    run_git(&env.repo_dir, &["branch", "-D", "feat/scenario-e"]);
    assert!(!env.git().branch_exists("feat/scenario-e", None));

    env.cmd_with_tmux(&fake_tmux)
        .args(["resume", &initial_receipt.run_id])
        .assert()
        .success();
    assert!(env.git().branch_exists("feat/scenario-e", None));
    let commit3_sha = env.git().git(&["rev-parse", "feat/scenario-e"]).unwrap();
    assert_eq!(
        env.git().git(&["rev-parse", "feat/scenario-e~1"]).unwrap(),
        commit2_sha,
        "expected recreated branch on resume to start at commit2_sha, not base"
    );

    run_git(&env.repo_dir, &["branch", "-D", "feat/scenario-e"]);
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "send",
            &initial_receipt.run_id,
            "Continue after deleting branch",
        ])
        .assert()
        .success();
    assert!(env.git().branch_exists("feat/scenario-e", None));
    let send_receipt = env
        .store()
        .find_receipt_by_branch("feat/scenario-e")
        .unwrap()
        .unwrap();
    assert_eq!(send_receipt.run_id, initial_receipt.run_id);
    assert_eq!(send_receipt.status, RunStatus::Completed);
    assert_eq!(
        env.git().git(&["rev-parse", "feat/scenario-e~1"]).unwrap(),
        commit3_sha,
        "expected tick continuation to recreate deleted branch at parent end_sha, not base"
    );

    // E.3: Check out `feat/scenario-e` in clean unlocked linked cep `merlot`, then in clean unlocked `main`.
    // Verify `saisonnier resume` auto-detaches `merlot`, and `vignoble api` Web UI resume with `detach_holder`
    // detaches `main` and keeps the resumed run on `refs/heads/feat/scenario-e`.
    let merlot_path = env.cep_path("merlot");
    run_git(&merlot_path, &["checkout", "feat/scenario-e"]);
    env.cmd_with_tmux(&fake_tmux)
        .args(["resume", &send_receipt.run_id])
        .assert()
        .success();
    let merlot_wt = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "merlot")
        .unwrap();
    assert_eq!(merlot_wt.head, WorktreeHead::Detached);

    run_git(&env.repo_dir, &["checkout", "feat/scenario-e"]);
    let detail_out = env
        .vignoble_cmd()
        .env("PATH", fake_tmux.path_env())
        .args(["api", "GET", &format!("/api/runs/{}", send_receipt.run_id)])
        .assert()
        .success()
        .get_output()
        .clone();
    let detail_json: Value = serde_json::from_slice(&detail_out.stdout).unwrap();
    assert_eq!(detail_json["branch_checked_out_in"], "my-repo");
    assert_eq!(detail_json["branch_holder_can_detach"], true);

    env.vignoble_cmd()
        .env("PATH", fake_tmux.path_env())
        .args([
            "api",
            "POST",
            &format!("/api/runs/{}/resume", send_receipt.run_id),
        ])
        .write_stdin(
            serde_json::to_string(&json!({
                "mode": "auto",
                "branch_action": "detach_holder"
            }))
            .unwrap(),
        )
        .assert()
        .success();

    let main_wt = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.is_main)
        .unwrap();
    assert_eq!(main_wt.head, WorktreeHead::Detached);
    run_git(&env.repo_dir, &["checkout", "main"]);

    // E.4: `saisonnier run --continue-from <target> --inline` inherits branch, base, profile, model, session_id, and prompt.
    assert_eq!(send_receipt.session_id, initial_receipt.session_id);
    env.cmd()
        .args([
            "run",
            "--continue-from",
            &send_receipt.run_id,
            "--inline",
            "Interactive continuation prompt",
        ])
        .assert()
        .success();

    let captured_env = fs::read_to_string(&run_env_capture).unwrap();
    assert_eq!(
        captured_env.trim(),
        format!(
            "feat/scenario-e|origin/main|sonnet-4|{}|{}|Interactive continuation prompt",
            send_receipt.session_id, send_receipt.run_id
        )
    );

    // E.5: When `$TERM` is unknown (`xterm-kitty`), `saisonnier` selects the first supported terminfo (`tmux-256color`).
    // `saisonnier attach` on a `Cancelled` receipt with a live `tmux` session heals the receipt to `Running`,
    // re-locks `syrah`, restores `🤖`, and attaches without killing the session.
    fake_tmux.set_supported_terms(&["tmux-256color", "xterm"]);
    let syrah_path = env.cep_path("syrah");
    let live_heal_receipt = env
        .store()
        .find_receipt_by_branch("feat/scenario-e")
        .unwrap()
        .unwrap();
    let live_heal_id = live_heal_receipt.run_id.clone();
    let live_heal_session = format!("saisonnier-{}", live_heal_id);
    run_git(&syrah_path, &["checkout", "feat/scenario-e"]);
    git_core::worktree::unlock_worktree(&env.git(), &syrah_path).unwrap();
    git_core::worktree::clear_agent_marker(&env.git(), "syrah").unwrap();

    let mut desync = live_heal_receipt.clone();
    desync.cep = "syrah".to_string();
    desync.status = RunStatus::Cancelled;
    desync.tmux_session = live_heal_session.clone();
    desync.finished_at = Some("2026-12-04T04:00:00Z".to_string());
    desync.exit_code = Some(130);
    desync.seen = false;
    env.store().write_receipt(&desync).unwrap();
    fake_tmux.register_session(&live_heal_session, &syrah_path, "saisonnier exec");
    fake_tmux.clear_invocations();

    env.cmd_with_tmux(&fake_tmux)
        .env("TERM", "xterm-kitty")
        .args(["attach", &live_heal_id])
        .assert()
        .success();

    assert_eq!(
        fake_tmux.last_term().as_deref(),
        Some("tmux-256color"),
        "expected unknown TERM=xterm-kitty to fall back to tmux-256color"
    );
    assert!(
        fake_tmux.is_session_registered(&live_heal_session),
        "live tmux session must never be killed on attach/resume"
    );
    let e5_invocations = fake_tmux.invocations();
    assert!(!e5_invocations.iter().any(|l| l.contains("kill-session")));
    assert!(!e5_invocations.iter().any(|l| l.contains("new-session")));
    assert!(e5_invocations
        .iter()
        .any(|l| l.contains(&format!("attach-session -t ={}", live_heal_session))));

    let healed_e5 = env.store().read_receipt(&live_heal_id).unwrap();
    assert_eq!(healed_e5.status, RunStatus::Running);
    assert!(healed_e5.finished_at.is_none());
    assert!(healed_e5.exit_code.is_none());
    assert!(healed_e5.seen);
    let syrah_after_e5 = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "syrah")
        .unwrap();
    assert_eq!(
        syrah_after_e5.locked.as_deref(),
        Some(format!("saisonnier:{} (feat/scenario-e)", live_heal_id).as_str())
    );
    assert_eq!(get_agent_marker(&env.git(), "syrah").as_deref(), Some("🤖"));

    fake_tmux.remove_session(&live_heal_session);
    git_core::worktree::release_worktree_to_pool(&env.git(), &syrah_path, "syrah", false).unwrap();
    let mut done_e5 = healed_e5;
    done_e5.status = RunStatus::Completed;
    done_e5.tmux_session.clear();
    done_e5.finished_at = Some("2026-12-04T04:01:00Z".to_string());
    done_e5.exit_code = Some(0);
    env.store().write_receipt(&done_e5).unwrap();

    // E.6: An interactive run with `.session.jsonl` turns and `tmux capture-pane` TUI output
    // uses the structured `.session.jsonl` transcript in `receipt.summary`, `saisonnier logs`,
    // `saisonnier inspect`, and `vignoble api GET /api/runs/<id>`.
    let fail_resume_flag = env._tmp.path().join("fail-startup-resume");
    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "inter_worker"

[saisonnier.profiles.inter_worker]
interactive = '''
set -eu
echo '{{"type":"message","message":{{"role":"assistant","content":[{{"type":"toolCall","name":"bash","arguments":{{"command":"cargo test"}}}}]}}}}' >> "$SAISONNIER_SESSION_PATH"
echo '{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"Interactive structured summary from session.jsonl"}}]}}}}\n' >> "$SAISONNIER_SESSION_PATH"
printf "inter\n" >> turns.txt
git add turns.txt
git commit -q -m "Interactive turn commit"
'''
resume = '''
set -eu
if [ -f '{}' ]; then
  exit 1
fi
exit 0
'''
"#,
        fail_resume_flag.display()
    ));

    fake_tmux.set_scrollback("╔══ TUI Chrome Banner ══╗\nGemini 4 Argon | powerline footer\n");
    env.cmd_with_tmux(&fake_tmux)
        .args([
            "run",
            "-b",
            "feat/inter-jsonl",
            "Interactive structured turn",
        ])
        .assert()
        .success();

    let inter_jsonl = env
        .store()
        .find_receipt_by_branch("feat/inter-jsonl")
        .unwrap()
        .unwrap();
    assert_eq!(inter_jsonl.status, RunStatus::Completed);
    assert_eq!(
        inter_jsonl.summary.as_deref(),
        Some("Interactive structured summary from session.jsonl"),
        "expected structured assistant turn summary instead of TUI footer"
    );
    let log_on_disk = fs::read_to_string(&inter_jsonl.log_path).unwrap_or_default();
    assert!(
        !log_on_disk.contains("TUI Chrome Banner"),
        "expected capture-pane TUI dump not to be written when .session.jsonl has turns"
    );

    // When `.log` also contains output, `logs`, `inspect`, and `vignoble ui` still return
    // the structured `.session.jsonl` transcript.
    fs::write(
        &inter_jsonl.log_path,
        "╔══ TUI Chrome Banner ══╗\nGemini 4 Argon | powerline footer\n",
    )
    .unwrap();
    env.cmd()
        .args(["logs", "--raw", &inter_jsonl.run_id])
        .assert()
        .success()
        .stdout(predicate::eq(
            "[bash] cargo test\nInteractive structured summary from session.jsonl\n",
        ));
    env.cmd()
        .args(["inspect", &inter_jsonl.run_id])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Interactive structured summary from session.jsonl",
        ))
        .stdout(predicate::str::contains("TUI Chrome Banner").not());

    let ui_detail_out = env
        .vignoble_cmd()
        .env("PATH", fake_tmux.path_env())
        .args(["api", "GET", &format!("/api/runs/{}", inter_jsonl.run_id)])
        .assert()
        .success()
        .get_output()
        .clone();
    let ui_detail_json: Value = serde_json::from_slice(&ui_detail_out.stdout).unwrap();
    assert_eq!(
        ui_detail_json["log"].as_str(),
        Some("[bash] cargo test\nInteractive structured summary from session.jsonl\n")
    );

    // A clean resume with no new turns (`exit 0`, `!session_updated`) keeps `receipt.summary`
    // and does not read `receipt.log_path`.
    env.cmd_with_tmux(&fake_tmux)
        .args(["resume", &inter_jsonl.run_id])
        .assert()
        .success();
    let after_noop_resume = env.store().read_receipt(&inter_jsonl.run_id).unwrap();
    assert_eq!(
        after_noop_resume.summary.as_deref(),
        Some("Interactive structured summary from session.jsonl")
    );

    // E.7: A startup failure before the first turn (`exit_code != 0 && !session_updated`) writes
    // `tmux` scrollback to `<run_id>.log` and stores the error in `receipt.summary`.
    fs::remove_file(&inter_jsonl.log_path).unwrap();
    fs::write(&fail_resume_flag, "1\n").unwrap();
    fake_tmux.set_scrollback("Fatal startup error: expired auth token\n");
    env.cmd_with_tmux(&fake_tmux)
        .args(["resume", &inter_jsonl.run_id])
        .assert()
        .success();

    let after_crash_resume = env.store().read_receipt(&inter_jsonl.run_id).unwrap();
    assert_eq!(after_crash_resume.status, RunStatus::Failed);
    assert_eq!(
        fs::read_to_string(&after_crash_resume.log_path).unwrap(),
        "Fatal startup error: expired auth token\n"
    );
    assert_eq!(
        after_crash_resume.summary.as_deref(),
        Some("Fatal startup error: expired auth token")
    );
}

#[test]
fn test_scenario_f_cancel_scrollback_auto_stash_keep_lock_and_orphaned_reconcile() {
    let env = TestEnv::setup(&["syrah", "merlot"]);
    let fake_tmux = env.fake_tmux();

    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
echo "claimed after cancel" > claimed-after-cancel.txt
git add claimed-after-cancel.txt
git commit -q -m "Claimed after cancel"
'''
"#,
    );

    let syrah_path = env.cep_path("syrah");
    let merlot_path = env.cep_path("merlot");
    let start_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();

    // F.1: Default `cancel` on a running FakeTmux worker captures pane scrollback, snapshots dirty files,
    // kills the tmux session, releases `syrah`, and ticks the next queued task.
    let run1_id = "20261203-060001-cancel-tmux".to_string();
    let run1_session = format!("saisonnier-{}", run1_id);
    fake_tmux.register_session(&run1_session, &syrah_path, "saisonnier exec");
    fake_tmux.set_session_scrollback(
        &run1_session,
        "Worker partial output before cancel\nSecond scrollback line\n",
    );

    run_git(&syrah_path, &["checkout", "-b", "feat/cancel-f1"]);
    fs::write(
        syrah_path.join("dirty-f1.txt"),
        "dirty work before cancel\n",
    )
    .unwrap();
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!("saisonnier:{} (feat/cancel-f1)", run1_id)),
    )
    .unwrap();

    let run1_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: run1_id.clone(),
        task_id: "20261203-060001-task".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/cancel-f1".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: start_sha.clone(),
        end_sha: None,
        profile: "worker".to_string(),
        model: None,
        prompt_file: env.store().prompt_path(&run1_id),
        log_path: env.store().log_path(&run1_id),
        session_path: env.store().session_path(&run1_id),
        session_id: "00000000-0000-4000-8000-000000000951".to_string(),
        tmux_session: run1_session.clone(),
        pid: None,
        started_at: "2026-12-03T06:00:01Z".to_string(),
        finished_at: None,
        exit_code: None,
        status: RunStatus::Running,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: None,
        turns: Vec::new(),
    };
    env.store().write_receipt(&run1_receipt).unwrap();

    env.cmd_with_tmux(&fake_tmux)
        .args(["cancel", "--no-tick", &run1_id])
        .assert()
        .success()
        .stdout(predicate::str::contains("released worktree syrah"));

    assert!(!fake_tmux.is_session_registered(&run1_session));
    let cancelled1 = env.store().read_receipt(&run1_id).unwrap();
    assert_eq!(cancelled1.status, RunStatus::Cancelled);
    assert!(cancelled1.paused_stash_sha.is_some());
    assert_eq!(
        fs::read_to_string(&cancelled1.log_path).unwrap(),
        "Worker partial output before cancel\nSecond scrollback line\n"
    );

    // F.2: An orphaned `Cancelled` receipt with a normal `saisonnier:<id>` lock is auto-reconciled (stashed & released)
    // on `tick`, whereas `saisonnier:keep:<id>` (`--no-release`) is preserved.
    let orphan_id = "20261203-060002-orphan-cancel".to_string();
    run_git(&syrah_path, &["checkout", "-b", "feat/orphan-cancel"]);
    fs::write(syrah_path.join("orphan-wip.txt"), "orphan cancelled edit\n").unwrap();
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!("saisonnier:{} (feat/orphan-cancel)", orphan_id)),
    )
    .unwrap();
    env.store()
        .write_receipt(&RunReceipt {
            run_id: orphan_id.clone(),
            task_id: "20261203-060002-task".to_string(),
            cep: "syrah".to_string(),
            branch: "feat/orphan-cancel".to_string(),
            prompt_file: env.store().prompt_path(&orphan_id),
            log_path: env.store().log_path(&orphan_id),
            session_path: env.store().session_path(&orphan_id),
            tmux_session: String::new(),
            pid: None,
            status: RunStatus::Cancelled,
            finished_at: Some("2026-12-03T06:02:00Z".to_string()),
            paused_stash_sha: None,
            ..run1_receipt.clone()
        })
        .unwrap();

    let keep_id = "20261203-060003-keep-cancel".to_string();
    run_git(&merlot_path, &["checkout", "-b", "feat/keep-cancel"]);
    fs::write(merlot_path.join("keep-wip.txt"), "keep cancelled edit\n").unwrap();
    lock_worktree(
        &env.git(),
        &merlot_path,
        Some(&format!("saisonnier:keep:{} (feat/keep-cancel)", keep_id)),
    )
    .unwrap();
    env.store()
        .write_receipt(&RunReceipt {
            run_id: keep_id.clone(),
            task_id: "20261203-060003-task".to_string(),
            cep: "merlot".to_string(),
            branch: "feat/keep-cancel".to_string(),
            prompt_file: env.store().prompt_path(&keep_id),
            log_path: env.store().log_path(&keep_id),
            session_path: env.store().session_path(&keep_id),
            tmux_session: String::new(),
            pid: None,
            status: RunStatus::Cancelled,
            finished_at: Some("2026-12-03T06:03:00Z".to_string()),
            paused_stash_sha: None,
            ..run1_receipt
        })
        .unwrap();

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "-b",
            "feat/after-orphan-reconcile",
            "Claim syrah after orphan reconcile",
        ])
        .assert()
        .success();

    env.cmd().args(["tick", "--inline"]).assert().success();

    let reconciled_orphan = env.store().read_receipt(&orphan_id).unwrap();
    assert!(
        reconciled_orphan.paused_stash_sha.is_some(),
        "expected orphaned Cancelled worktree to be snapshotted and released"
    );
    let after_orphan = env
        .store()
        .find_receipt_by_branch("feat/after-orphan-reconcile")
        .unwrap()
        .unwrap();
    assert_eq!(after_orphan.status, RunStatus::Completed);
    assert_eq!(after_orphan.cep, "syrah");

    let merlot_wt = list_worktrees(&env.git())
        .unwrap()
        .into_iter()
        .find(|w| w.short_name == "merlot")
        .unwrap();
    assert_eq!(
        merlot_wt.locked.as_deref(),
        Some("saisonnier:keep:20261203-060003-keep-cancel (feat/keep-cancel)")
    );
}

#[test]
fn test_scenario_g_zero_turn_startup_failure_vs_no_changes_continuation() {
    let env = TestEnv::setup(&["syrah"]);
    let env_log = env._tmp.path().join("scenario-g-env.log");

    env.write_config(&format!(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
printf "CONTINUE_FROM=%s|PROMPT=%s\n" "${{SAISONNIER_CONTINUE_FROM:-}}" "$SAISONNIER_PROMPT" >> '{}'
case "$SAISONNIER_PROMPT" in
  "FAIL_STARTUP:"*)
    echo "startup auth failure before creating session file" >&2
    exit 1
    ;;
  "NO_CHANGES:"*)
    echo '{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"Blocked waiting for input"}}]}}
}}' > "$SAISONNIER_SESSION_PATH"
    exit 0
    ;;
  *)
    echo '{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"Completed work"}}]}}
}}' >> "$SAISONNIER_SESSION_PATH"
    echo "$SAISONNIER_PROMPT" > scenario-g.txt
    git add scenario-g.txt
    git commit -q -m "Scenario G commit"
    ;;
esac
'''
"#,
        env_log.display()
    ));

    // G.1: 0-turn startup failure (`exit 1`, no session file created).
    env.cmd()
        .args([
            "enqueue",
            "--inline",
            "-b",
            "feat/startup-fail",
            "FAIL_STARTUP: Initial prompt",
        ])
        .assert()
        .success();

    let failed_receipt = env
        .store()
        .find_receipt_by_branch("feat/startup-fail")
        .unwrap()
        .unwrap();
    assert_eq!(failed_receipt.status, RunStatus::Failed);
    assert!(!failed_receipt.session_path.exists());

    // Continuing a 0-turn startup failure must NOT export `SAISONNIER_CONTINUE_FROM`
    // (because no prior session file exists) and must preserve the prompt.
    fs::write(&env_log, "").unwrap();
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "send",
            &failed_receipt.run_id,
            "Retry after startup failure",
        ])
        .assert()
        .success();

    let g1_env = fs::read_to_string(&env_log).unwrap();
    assert_eq!(
        g1_env.trim(),
        "CONTINUE_FROM=|PROMPT=Retry after startup failure"
    );
    let retried_receipt = env
        .store()
        .find_receipt_by_branch("feat/startup-fail")
        .unwrap()
        .unwrap();
    assert_eq!(retried_receipt.status, RunStatus::Completed);

    // G.2: `exit 0` with no commits and a session file maps to `RunStatus::NoChanges`,
    // and continuing it DOES export `SAISONNIER_CONTINUE_FROM`.
    env.cmd()
        .args([
            "enqueue",
            "--inline",
            "-b",
            "feat/no-changes-g2",
            "NO_CHANGES: Inspect only",
        ])
        .assert()
        .success();

    let no_changes_receipt = env
        .store()
        .find_receipt_by_branch("feat/no-changes-g2")
        .unwrap()
        .unwrap();
    assert_eq!(no_changes_receipt.status, RunStatus::NoChanges);
    assert!(no_changes_receipt.session_path.is_file());

    fs::write(&env_log, "").unwrap();
    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "send",
            &no_changes_receipt.run_id,
            "Apply changes on follow-up",
        ])
        .assert()
        .success();

    let g2_env = fs::read_to_string(&env_log).unwrap();
    assert_eq!(
        g2_env.trim(),
        format!(
            "CONTINUE_FROM={}|PROMPT=Apply changes on follow-up",
            no_changes_receipt.run_id
        )
    );
    let completed_g2 = env
        .store()
        .find_receipt_by_branch("feat/no-changes-g2")
        .unwrap()
        .unwrap();
    assert_eq!(completed_g2.status, RunStatus::Completed);
}

#[test]
fn test_phase_2_to_4_regressions_cancel_stash_clean_hold_migration_and_send_guard() {
    let env = TestEnv::setup(&["syrah", "merlot"]);
    let fake_tmux = env.fake_tmux();

    env.write_config(
        r#"
[saisonnier]
default_profile = "claude"

[saisonnier.profiles.claude]
session_file = "~/.claude/projects/*/{session_id}.jsonl"
run = '''
set -eu
echo "migrated" > migrated.txt
git add migrated.txt
git commit -q -m "Migrated claude turn"
'''
"#,
    );

    let syrah_path = env.cep_path("syrah");
    let merlot_path = env.cep_path("merlot");
    let start_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();

    // 1. Regression: cancelling a queued follow-up task preserves `refs/vignoble/paused/<parent_id>`
    //    and `parent.paused_stash_sha` while the parent receipt still exists.
    run_git(&syrah_path, &["checkout", "-b", "feat/parent-stash-reg"]);
    fs::write(syrah_path.join("parent-stash.txt"), "preserve me\n").unwrap();
    let parent_id = "20261203-080001-parent-stash".to_string();
    let stash_sha =
        git_core::worktree::snapshot_and_clean_worktree(&env.git(), &syrah_path, &parent_id)
            .unwrap()
            .unwrap();
    git_core::worktree::release_worktree_to_pool(&env.git(), &syrah_path, "syrah", false).unwrap();

    let parent_receipt = RunReceipt {
        schema_version: SCHEMA_VERSION,
        run_id: parent_id.clone(),
        task_id: "20261203-080001-task".to_string(),
        title: None,
        cep: "syrah".to_string(),
        branch: "feat/parent-stash-reg".to_string(),
        base: Some("origin/main".to_string()),
        start_sha: start_sha.clone(),
        end_sha: Some(start_sha.clone()),
        profile: "claude".to_string(),
        model: Some("claude-sonnet-4-5".to_string()),
        prompt_file: env.store().prompt_path(&parent_id),
        log_path: env.store().log_path(&parent_id),
        session_path: env.store().session_path(&parent_id),
        session_id: "00000000-0000-4000-8000-000000000991".to_string(),
        tmux_session: String::new(),
        pid: None,
        started_at: "2026-12-03T08:00:01Z".to_string(),
        finished_at: Some("2026-12-03T08:01:00Z".to_string()),
        exit_code: Some(0),
        status: RunStatus::Dirty,
        summary: None,
        seen: false,
        labels: Default::default(),
        interactive: false,
        continue_from: None,
        pr_urls: Vec::new(),
        pause_requested: false,
        paused_stash_sha: Some(stash_sha.clone()),
        turns: Vec::new(),
    };
    env.store().write_receipt(&parent_receipt).unwrap();

    env.cmd()
        .args([
            "enqueue",
            "--no-tick",
            "--continue-from",
            &parent_id,
            "Temporary follow-up to cancel",
        ])
        .assert()
        .success();
    let followup_task = env.store().list_tasks().unwrap().remove(0);

    env.cmd()
        .args(["cancel", &followup_task.task_id])
        .assert()
        .success();

    assert_eq!(
        env.git()
            .git(&[
                "rev-parse",
                "--verify",
                &format!("refs/vignoble/paused/{}", parent_id)
            ])
            .unwrap(),
        stash_sha
    );
    assert_eq!(
        env.store()
            .read_receipt(&parent_id)
            .unwrap()
            .paused_stash_sha
            .as_deref(),
        Some(stash_sha.as_str())
    );

    // 2. Regression: `saisonnier clean --all` skips `Dirty` / `Cancelled` / `Failed` / `Crashed` receipts
    //    that still have an unapplied `paused_stash_sha` unless `--force` is passed.
    env.cmd()
        .args(["clean", "--all"])
        .assert()
        .success()
        .stderr(predicate::str::contains("has unapplied stashed changes"));
    assert!(env.store().read_receipt(&parent_id).is_ok());
    assert!(env
        .git()
        .git(&[
            "rev-parse",
            "--verify",
            &format!("refs/vignoble/paused/{}", parent_id)
        ])
        .is_ok());

    // 3. Regression: `agent.rs` cross-worktree session migration rewrites the old worktree path to the new worktree path
    //    in the copied `.jsonl`, copies any companion `<session_id>/` directory in `~/.claude/projects/<slug>/`,
    //    and preserves mid-session model changes (`extract_last_session_model_from_jsonl`).
    let syrah_canon = syrah_path.canonicalize().unwrap();
    let merlot_canon = merlot_path.canonicalize().unwrap();
    let syrah_slug = saisonnier::agent::encode_claude_project_slug(&syrah_canon);
    let claude_syrah_dir = env
        ._tmp
        .path()
        .join(".claude")
        .join("projects")
        .join(&syrah_slug);
    let companion_dir = claude_syrah_dir.join(&parent_receipt.session_id);
    fs::create_dir_all(&companion_dir).unwrap();
    let transcript_content = format!(
        "{{\"type\":\"user\",\"cwd\":\"{}\",\"message\":{{\"role\":\"user\",\"content\":\"Edit {}/src/lib.rs\"}}}}\n{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"model\":\"claude-opus-4-6\",\"content\":[{{\"type\":\"text\",\"text\":\"Updated {}/src/lib.rs\"}}]}}}}\n",
        syrah_canon.display(),
        syrah_canon.display(),
        syrah_canon.display()
    );
    fs::write(
        claude_syrah_dir.join(format!("{}.jsonl", parent_receipt.session_id)),
        &transcript_content,
    )
    .unwrap();
    fs::write(
        companion_dir.join("subagent.jsonl"),
        format!("{{\"cwd\":\"{}\"}}\n", syrah_canon.display()),
    )
    .unwrap();

    // Lock `syrah` so the continuation task must migrate from `syrah` to `merlot`.
    lock_worktree(&env.git(), &syrah_path, Some("manual-lock-on-syrah")).unwrap();

    env.cmd()
        .env("SAISONNIER_RUNNER", "inline")
        .args([
            "enqueue",
            "--continue-from",
            &parent_id,
            "Continue on merlot with migrated session",
        ])
        .assert()
        .success();

    let migrated_receipt = env.store().read_receipt(&parent_id).unwrap();
    assert_eq!(migrated_receipt.cep, "merlot");
    assert_eq!(migrated_receipt.turns.len(), 2);
    assert_eq!(
        migrated_receipt.model.as_deref(),
        Some("claude-opus-4-6"),
        "expected mid-session model switch from JSONL to be preserved on continuation"
    );

    let merlot_slug = saisonnier::agent::encode_claude_project_slug(&merlot_canon);
    let claude_merlot_dir = env
        ._tmp
        .path()
        .join(".claude")
        .join("projects")
        .join(&merlot_slug);
    let migrated_jsonl =
        fs::read_to_string(claude_merlot_dir.join(format!("{}.jsonl", parent_receipt.session_id)))
            .unwrap();
    assert!(migrated_jsonl.contains(merlot_canon.to_string_lossy().as_ref()));
    assert!(!migrated_jsonl.contains(syrah_canon.to_string_lossy().as_ref()));

    let migrated_companion = fs::read_to_string(
        claude_merlot_dir
            .join(&parent_receipt.session_id)
            .join("subagent.jsonl"),
    )
    .unwrap();
    assert!(migrated_companion.contains(merlot_canon.to_string_lossy().as_ref()));
    assert!(!migrated_companion.contains(syrah_canon.to_string_lossy().as_ref()));

    git_core::worktree::unlock_worktree(&env.git(), &syrah_path).unwrap();

    // 4. Regression: `saisonnier hold` multi-target partial failure resilience & `fallback_task` persistence,
    //    and `saisonnier send` active `🤖` turn collision guard.
    let live_syrah_id = "20261203-080004-live-syrah".to_string();
    let live_syrah_sess = format!("saisonnier-{}", live_syrah_id);
    fake_tmux.register_session(&live_syrah_sess, &syrah_path, "saisonnier exec");
    run_git(&syrah_path, &["checkout", "-b", "feat/send-guard"]);
    lock_worktree(
        &env.git(),
        &syrah_path,
        Some(&format!("saisonnier:{} (feat/send-guard)", live_syrah_id)),
    )
    .unwrap();
    set_agent_marker(&env.git(), "syrah", "🤖").unwrap();

    let live_syrah_receipt = RunReceipt {
        run_id: live_syrah_id.clone(),
        task_id: "20261203-080004-task".to_string(),
        cep: "syrah".to_string(),
        branch: "feat/send-guard".to_string(),
        prompt_file: env.store().prompt_path(&live_syrah_id),
        log_path: env.store().log_path(&live_syrah_id),
        session_path: env.store().session_path(&live_syrah_id),
        tmux_session: live_syrah_sess.clone(),
        pid: None,
        status: RunStatus::Running,
        finished_at: None,
        exit_code: None,
        paused_stash_sha: None,
        ..parent_receipt.clone()
    };
    env.store().write_receipt(&live_syrah_receipt).unwrap();

    // `saisonnier send` rejects mid-turn injection while marker is `🤖`.
    fake_tmux.clear_invocations();
    env.cmd_with_tmux(&fake_tmux)
        .args(["send", "syrah", "Should be rejected mid-turn"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("is actively working (🤖)"));
    assert!(fake_tmux.last_pasted_buffer().is_none());

    // Once marker is `💬`, `saisonnier send` dispatches the prompt to `FakeTmux`.
    set_agent_marker(&env.git(), "syrah", "💬").unwrap();
    env.cmd_with_tmux(&fake_tmux)
        .args(["send", "syrah", "Allowed at turn boundary"])
        .assert()
        .success();
    assert_eq!(
        fake_tmux.pasted_to_session(&live_syrah_sess).as_deref(),
        Some("Allowed at turn boundary")
    );

    // Multi-target `hold`: simulate an un-snapshotable rebase on `syrah` while `merlot` is a healthy dirty worker.
    let syrah_git_dir_raw = env
        .git()
        .git(&[
            "-C",
            syrah_path.to_string_lossy().as_ref(),
            "rev-parse",
            "--git-dir",
        ])
        .unwrap();
    let syrah_git_dir = PathBuf::from(syrah_git_dir_raw.trim());
    fs::create_dir_all(syrah_git_dir.join("rebase-merge")).unwrap();
    fs::write(syrah_path.join("rebase-wip.txt"), "in rebase\n").unwrap();

    let live_merlot_id = "20261203-080005-live-merlot".to_string();
    let live_merlot_sess = format!("saisonnier-{}", live_merlot_id);
    fake_tmux.register_session(&live_merlot_sess, &merlot_path, "saisonnier exec");
    run_git(&merlot_path, &["checkout", "-b", "feat/hold-merlot"]);
    fs::write(merlot_path.join("merlot-wip.txt"), "merlot paused work\n").unwrap();
    lock_worktree(
        &env.git(),
        &merlot_path,
        Some(&format!("saisonnier:{} (feat/hold-merlot)", live_merlot_id)),
    )
    .unwrap();
    let live_merlot_receipt = RunReceipt {
        run_id: live_merlot_id.clone(),
        task_id: "20261203-080005-task".to_string(),
        cep: "merlot".to_string(),
        branch: "feat/hold-merlot".to_string(),
        prompt_file: env.store().prompt_path(&live_merlot_id),
        log_path: env.store().log_path(&live_merlot_id),
        session_path: env.store().session_path(&live_merlot_id),
        tmux_session: live_merlot_sess,
        pid: None,
        status: RunStatus::Running,
        finished_at: None,
        exit_code: None,
        paused_stash_sha: None,
        ..parent_receipt
    };
    env.store()
        .write_prompt(&live_merlot_id, "Hold merlot prompt")
        .unwrap();
    env.store().write_receipt(&live_merlot_receipt).unwrap();

    env.cmd_with_tmux(&fake_tmux)
        .args(["hold", "--now", "--no-tick", "syrah", "merlot"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(&live_syrah_id));

    // Even though `syrah` failed to snapshot (marked `Dirty` with `⚠`), `merlot` was finalized to `Paused`!
    let syrah_after_hold = env.store().read_receipt(&live_syrah_id).unwrap();
    assert_eq!(syrah_after_hold.status, RunStatus::Dirty);
    let merlot_after_hold = env.store().read_receipt(&live_merlot_id).unwrap();
    assert_eq!(merlot_after_hold.status, RunStatus::Paused);
    assert!(merlot_after_hold.paused_stash_sha.is_some());

    // Delete the held task for `live_merlot_id` and verify `finalize_paused_run` / `unhold` persists `fallback_task`.
    for t in env.store().list_tasks().unwrap() {
        env.store().remove_task(&t.task_id).unwrap();
    }
    let ctx = saisonnier::commands::ExecutionContext::load(&env.repo_dir, None, false).unwrap();
    let (_, fallback_task) =
        saisonnier::commands::hold::finalize_paused_run(&ctx, &live_merlot_id).unwrap();
    assert!(
        env.store()
            .find_task(&fallback_task.task_id)
            .unwrap()
            .is_some(),
        "expected fallback_task for Paused run to be persisted in queue/"
    );

    // 5. Regression: `saisonnier hold` cooperative checkpoint does not treat `❓` or an in-flight
    //    background tool call (`run_in_background: true` without `<task-notification>`) as a safe boundary.
    let bg_run_id = "20261203-080006-bg-hold".to_string();
    let bg_sess = format!("saisonnier-{}", bg_run_id);
    fake_tmux.register_session(&bg_sess, &merlot_path, "saisonnier exec");
    run_git(&merlot_path, &["checkout", "-b", "feat/bg-checkpoint"]);
    lock_worktree(
        &env.git(),
        &merlot_path,
        Some(&format!("saisonnier:{} (feat/bg-checkpoint)", bg_run_id)),
    )
    .unwrap();
    let bg_session_path = env.store().session_path(&bg_run_id);
    fs::write(
        &bg_session_path,
        "{\"type\":\"tool_use\",\"name\":\"Bash\",\"input\":{\"command\":\"cargo test\",\"run_in_background\":true}}\n",
    )
    .unwrap();
    let bg_receipt = RunReceipt {
        run_id: bg_run_id.clone(),
        task_id: "20261203-080006-task".to_string(),
        cep: "merlot".to_string(),
        branch: "feat/bg-checkpoint".to_string(),
        profile: "worker".to_string(),
        prompt_file: env.store().prompt_path(&bg_run_id),
        log_path: env.store().log_path(&bg_run_id),
        session_path: bg_session_path.clone(),
        tmux_session: bg_sess.clone(),
        pid: None,
        status: RunStatus::Running,
        finished_at: None,
        exit_code: None,
        paused_stash_sha: None,
        ..live_merlot_receipt
    };
    env.store().write_receipt(&bg_receipt).unwrap();

    // Marker `❓` is not a cooperative checkpoint, and marker `💬` with an in-flight background tool call is not either.
    set_agent_marker(&env.git(), "merlot", "❓").unwrap();
    let _ = fs::remove_dir_all(syrah_git_dir.join("rebase-merge"));
    let poll_count_file = fake_tmux.state_dir.join("bg_poll_count");
    fake_tmux.set_on_list_panes_script(Some(&format!(
        r#"
if [ "$FAKE_TMUX_SESSION" != "{bg_sess}" ]; then
  exit 0
fi
count=0
if [ -f '{poll_file}' ]; then
  count="$(cat '{poll_file}')"
fi
count=$((count + 1))
printf '%s' "$count" > '{poll_file}'
if [ "$count" = "3" ]; then
  git -C '{repo_dir}' config cep.state.merlot.marker '💬'
elif [ "$count" = "4" ]; then
  printf '<task-notification>done</task-notification>\n' >> '{session_file}'
fi
"#,
        bg_sess = bg_sess,
        poll_file = poll_count_file.display(),
        repo_dir = env.repo_dir.display(),
        session_file = bg_session_path.display(),
    )));
    env.cmd_with_tmux(&fake_tmux)
        .args(["hold", "--timeout", "30", "--no-tick", &bg_run_id])
        .assert()
        .success();
    fake_tmux.set_on_list_panes_script(None);
    assert_eq!(
        fs::read_to_string(&poll_count_file).unwrap().trim(),
        "6",
        "expected hold to reject ❓ on poll 2 and in-flight background tool on poll 3 before finalizing on poll 4"
    );
    assert_eq!(
        env.store().read_receipt(&bg_run_id).unwrap().status,
        RunStatus::Paused
    );

    // Finally, verify `saisonnier clean --all --force` removes stashed receipts and deletes their stash refs.
    for t in env.store().list_tasks().unwrap() {
        env.store().remove_task(&t.task_id).unwrap();
    }
    env.cmd()
        .args(["clean", "--all", "--force"])
        .assert()
        .success();
    assert!(env.store().read_receipt(&parent_id).is_err());
    assert!(env
        .git()
        .git(&[
            "rev-parse",
            "--verify",
            &format!("refs/vignoble/paused/{}", parent_id)
        ])
        .is_err());
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatrixWorktreeState {
    Clean,
    DirtyTracked,
    DirtyUntracked,
    StashedAndReleased,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatrixAction {
    Tick,
    Resume,
    Send,
    Cancel,
    Clean,
    CleanForce,
    Hold,
    Unhold,
}

struct MatrixCase {
    name: &'static str,
    initial_status: RunStatus,
    worktree_state: MatrixWorktreeState,
    action: MatrixAction,
}

fn stash_commit_contains_file_payload(
    git: &GitRunner,
    stash_sha: &str,
    filename: &str,
    expected_payload: &str,
) -> bool {
    for rev in [
        format!("{}:{}", stash_sha, filename),
        format!("{}^3:{}", stash_sha, filename),
    ] {
        if let Ok(content) = git.git(&["show", &rev]) {
            if content.contains(expected_payload) {
                return true;
            }
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn assert_all_five_global_invariants(
    env: &TestEnv,
    fake_tmux: &FakeTmux,
    case: &MatrixCase,
    original_branch: &str,
    initial_end_sha: &str,
    tracked_or_untracked_file: &str,
    expected_payload: Option<&str>,
    progress_branch: Option<&str>,
) {
    let git = env.git();
    let store = env.store();
    let worktrees = list_worktrees(&git).unwrap();
    let receipts = store.list_receipts().unwrap();
    let tasks = store.list_tasks().unwrap();

    // Global Invariant 1: No leaked `cep` locks.
    // Every `saisonnier`-locked worktree must be owned by a live `Running` receipt,
    // explicitly locked with `saisonnier:keep:<run_id>`, or marked `⚠`.
    for wt in &worktrees {
        let Some(ref lock_reason) = wt.locked else {
            continue;
        };
        let Some(locked_run_id) = git_core::worktree::extract_saisonnier_run_id(lock_reason) else {
            // Non-saisonnier manual lock is allowed.
            continue;
        };
        if git_core::worktree::is_saisonnier_keep_lock(Some(lock_reason.as_str())) {
            continue;
        }
        if get_agent_marker(&git, &wt.short_name).as_deref()
            == Some(cli_core::ui::AGENT_WARNING_SYMBOL)
        {
            continue;
        }
        let owner = receipts.iter().find(|r| r.run_id == locked_run_id);
        let is_live_running = owner.is_some_and(|r| {
            r.status == RunStatus::Running
                && (!r.tmux_session.is_empty() && fake_tmux.is_session_registered(&r.tmux_session))
        });
        assert!(
            is_live_running,
            "[{}] Invariant 1 violated: worktree '{}' has leaked lock '{}' (owner: {:?})",
            case.name, wt.short_name, lock_reason, owner
        );
    }

    // Global Invariant 2: No lost uncommitted work.
    if let Some(payload) = expected_payload {
        if case.action != MatrixAction::CleanForce {
            let in_worktree = worktrees.iter().any(|wt| {
                fs::read_to_string(wt.path.join(tracked_or_untracked_file))
                    .map(|c| c.contains(payload))
                    .unwrap_or(false)
            });
            let on_branch = git
                .git(&[
                    "show",
                    &format!("{}:{}", original_branch, tracked_or_untracked_file),
                ])
                .map(|c| c.contains(payload))
                .unwrap_or(false);
            let in_valid_stash = receipts.iter().any(|r| {
                r.paused_stash_sha.as_deref().is_some_and(|sha| {
                    git.git(&[
                        "rev-parse",
                        "--verify",
                        &format!("refs/vignoble/paused/{}", r.run_id),
                    ])
                    .ok()
                    .as_deref()
                        == Some(sha)
                        && stash_commit_contains_file_payload(
                            &git,
                            sha,
                            tracked_or_untracked_file,
                            payload,
                        )
                })
            });
            assert!(
                in_worktree || on_branch || in_valid_stash,
                "[{}] Invariant 2 violated: uncommitted payload '{}' in '{}' was lost (in_worktree={}, on_branch={}, in_valid_stash={})",
                case.name,
                payload,
                tracked_or_untracked_file,
                in_worktree,
                on_branch,
                in_valid_stash
            );
        }
    }

    // Global Invariant 3: No dangling stash refs.
    let raw_refs = git
        .git(&[
            "for-each-ref",
            "--format=%(refname)",
            "refs/vignoble/paused",
        ])
        .unwrap_or_default();
    for line in raw_refs.lines() {
        let refname = line.trim();
        let Some(stash_run_id) = refname.strip_prefix("refs/vignoble/paused/") else {
            continue;
        };
        let referenced_by_receipt = receipts
            .iter()
            .any(|r| r.run_id == stash_run_id && r.paused_stash_sha.is_some());
        let referenced_by_task = tasks.iter().any(|t| {
            t.paused_from_run.as_deref() == Some(stash_run_id)
                || t.continue_from.as_deref() == Some(stash_run_id)
        });
        assert!(
            referenced_by_receipt || referenced_by_task,
            "[{}] Invariant 3 violated: dangling stash ref '{}' is not referenced by any receipt or queued task",
            case.name,
            refname
        );
    }

    // Global Invariant 4: Forward progress of `tick`.
    if let Some(target_branch) = progress_branch {
        let progress_receipt = store.find_receipt_by_branch(target_branch).unwrap();
        assert!(
            progress_receipt.is_some_and(|r| r.status == RunStatus::Completed),
            "[{}] Invariant 4 violated: expected ready task on '{}' to be claimed and completed during tick",
            case.name,
            target_branch
        );
    }

    // Global Invariant 5: Branch preservation on resume & continuation.
    if matches!(
        case.action,
        MatrixAction::Resume | MatrixAction::Send | MatrixAction::Unhold
    ) {
        assert!(
            git.branch_exists(original_branch, None),
            "[{}] Invariant 5 violated: original branch '{}' does not exist after {:?}",
            case.name,
            original_branch,
            case.action
        );
        let ancestor_ok = git
            .git(&[
                "merge-base",
                "--is-ancestor",
                initial_end_sha,
                original_branch,
            ])
            .is_ok();
        assert!(
            ancestor_ok,
            "[{}] Invariant 5 violated: initial end_sha '{}' is no longer an ancestor of '{}' after {:?}",
            case.name,
            initial_end_sha,
            original_branch,
            case.action
        );
        let latest_for_branch = store
            .find_receipt_by_branch(original_branch)
            .unwrap()
            .expect("expected receipt on original branch");
        assert_eq!(
            latest_for_branch.branch, original_branch,
            "[{}] Invariant 5 violated: receipt branch changed from '{}' to '{}'",
            case.name, original_branch, latest_for_branch.branch
        );
        let current_branch_sha = git.git(&["rev-parse", original_branch]).unwrap();
        assert_ne!(
            current_branch_sha, initial_end_sha,
            "[{}] Invariant 5 violated: original branch '{}' did not advance past initial_end_sha '{}' after {:?}",
            case.name, original_branch, initial_end_sha, case.action
        );
        assert_eq!(
            latest_for_branch.end_sha.as_deref(),
            Some(current_branch_sha.as_str()),
            "[{}] Invariant 5 violated: receipt end_sha {:?} does not match refs/heads/{} '{}'",
            case.name,
            latest_for_branch.end_sha,
            original_branch,
            current_branch_sha
        );
    }
}

#[test]
fn test_curated_global_invariant_state_transition_matrix() {
    let cases = [
        // Paused (6 cases)
        MatrixCase {
            name: "01_paused_stashed_unhold",
            initial_status: RunStatus::Paused,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::Unhold,
        },
        MatrixCase {
            name: "02_paused_stashed_resume",
            initial_status: RunStatus::Paused,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::Resume,
        },
        MatrixCase {
            name: "03_paused_stashed_send",
            initial_status: RunStatus::Paused,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::Send,
        },
        MatrixCase {
            name: "04_paused_stashed_cancel_task",
            initial_status: RunStatus::Paused,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::Cancel,
        },
        MatrixCase {
            name: "05_paused_stashed_clean_force",
            initial_status: RunStatus::Paused,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::CleanForce,
        },
        MatrixCase {
            name: "06_paused_clean_unhold",
            initial_status: RunStatus::Paused,
            worktree_state: MatrixWorktreeState::Clean,
            action: MatrixAction::Unhold,
        },
        // Completed (5 cases)
        MatrixCase {
            name: "07_completed_clean_resume",
            initial_status: RunStatus::Completed,
            worktree_state: MatrixWorktreeState::Clean,
            action: MatrixAction::Resume,
        },
        MatrixCase {
            name: "08_completed_clean_send_deleted_branch",
            initial_status: RunStatus::Completed,
            worktree_state: MatrixWorktreeState::Clean,
            action: MatrixAction::Send,
        },
        MatrixCase {
            name: "09_completed_clean_clean",
            initial_status: RunStatus::Completed,
            worktree_state: MatrixWorktreeState::Clean,
            action: MatrixAction::Clean,
        },
        MatrixCase {
            name: "10_completed_clean_tick_forward_progress",
            initial_status: RunStatus::Completed,
            worktree_state: MatrixWorktreeState::Clean,
            action: MatrixAction::Tick,
        },
        MatrixCase {
            name: "11_completed_dirty_tracked_tick_reconcile",
            initial_status: RunStatus::Completed,
            worktree_state: MatrixWorktreeState::DirtyTracked,
            action: MatrixAction::Tick,
        },
        // NoChanges (4 cases)
        MatrixCase {
            name: "12_no_changes_clean_resume",
            initial_status: RunStatus::NoChanges,
            worktree_state: MatrixWorktreeState::Clean,
            action: MatrixAction::Resume,
        },
        MatrixCase {
            name: "13_no_changes_clean_send",
            initial_status: RunStatus::NoChanges,
            worktree_state: MatrixWorktreeState::Clean,
            action: MatrixAction::Send,
        },
        MatrixCase {
            name: "14_no_changes_clean_clean",
            initial_status: RunStatus::NoChanges,
            worktree_state: MatrixWorktreeState::Clean,
            action: MatrixAction::Clean,
        },
        MatrixCase {
            name: "15_no_changes_dirty_untracked_tick_reconcile",
            initial_status: RunStatus::NoChanges,
            worktree_state: MatrixWorktreeState::DirtyUntracked,
            action: MatrixAction::Tick,
        },
        // Dirty (5 cases)
        MatrixCase {
            name: "16_dirty_tracked_tick_reconcile",
            initial_status: RunStatus::Dirty,
            worktree_state: MatrixWorktreeState::DirtyTracked,
            action: MatrixAction::Tick,
        },
        MatrixCase {
            name: "17_dirty_untracked_send_in_place",
            initial_status: RunStatus::Dirty,
            worktree_state: MatrixWorktreeState::DirtyUntracked,
            action: MatrixAction::Send,
        },
        MatrixCase {
            name: "18_dirty_stashed_resume",
            initial_status: RunStatus::Dirty,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::Resume,
        },
        MatrixCase {
            name: "19_dirty_stashed_clean_protected",
            initial_status: RunStatus::Dirty,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::Clean,
        },
        MatrixCase {
            name: "20_dirty_stashed_clean_force",
            initial_status: RunStatus::Dirty,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::CleanForce,
        },
        // Failed (4 cases)
        MatrixCase {
            name: "21_failed_clean_resume",
            initial_status: RunStatus::Failed,
            worktree_state: MatrixWorktreeState::Clean,
            action: MatrixAction::Resume,
        },
        MatrixCase {
            name: "22_failed_dirty_tracked_tick_reconcile",
            initial_status: RunStatus::Failed,
            worktree_state: MatrixWorktreeState::DirtyTracked,
            action: MatrixAction::Tick,
        },
        MatrixCase {
            name: "23_failed_stashed_send",
            initial_status: RunStatus::Failed,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::Send,
        },
        MatrixCase {
            name: "24_failed_stashed_clean_protected",
            initial_status: RunStatus::Failed,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::Clean,
        },
        // Crashed (3 cases)
        MatrixCase {
            name: "25_crashed_dirty_untracked_tick_reconcile",
            initial_status: RunStatus::Crashed,
            worktree_state: MatrixWorktreeState::DirtyUntracked,
            action: MatrixAction::Tick,
        },
        MatrixCase {
            name: "26_crashed_stashed_resume",
            initial_status: RunStatus::Crashed,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::Resume,
        },
        MatrixCase {
            name: "27_crashed_stashed_clean_force",
            initial_status: RunStatus::Crashed,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::CleanForce,
        },
        // Cancelled (3 cases)
        MatrixCase {
            name: "28_cancelled_dirty_tracked_tick_reconcile",
            initial_status: RunStatus::Cancelled,
            worktree_state: MatrixWorktreeState::DirtyTracked,
            action: MatrixAction::Tick,
        },
        MatrixCase {
            name: "29_cancelled_stashed_send",
            initial_status: RunStatus::Cancelled,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::Send,
        },
        MatrixCase {
            name: "30_cancelled_stashed_clean_protected",
            initial_status: RunStatus::Cancelled,
            worktree_state: MatrixWorktreeState::StashedAndReleased,
            action: MatrixAction::Clean,
        },
        // Running -> Hold & Cancel transitions (2 cases)
        MatrixCase {
            name: "31_running_dirty_tracked_hold",
            initial_status: RunStatus::Running,
            worktree_state: MatrixWorktreeState::DirtyTracked,
            action: MatrixAction::Hold,
        },
        MatrixCase {
            name: "32_running_dirty_untracked_cancel",
            initial_status: RunStatus::Running,
            worktree_state: MatrixWorktreeState::DirtyUntracked,
            action: MatrixAction::Cancel,
        },
    ];

    assert!(
        (25..=35).contains(&cases.len()),
        "expected curated matrix to have 25..=35 cases, got {}",
        cases.len()
    );

    let indexed_cases: Vec<(usize, &MatrixCase)> = cases.iter().enumerate().collect();
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for chunk in indexed_cases.chunks(8) {
            handles.push(scope.spawn(move || {
                run_matrix_case_chunk(chunk);
            }));
        }
        for handle in handles {
            handle.join().expect("matrix chunk thread panicked");
        }
    });
}

fn run_matrix_case_chunk(chunk: &[(usize, &MatrixCase)]) {
    let env = TestEnv::setup(&["syrah", "merlot"]);
    let fake_tmux = env.fake_tmux();
    fake_tmux.set_exec_on_spawn(true);

    env.write_config(
        r#"
[saisonnier]
default_profile = "worker"

[saisonnier.profiles.worker]
run = '''
set -eu
echo '{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"matrix turn"}]}}' >> "$SAISONNIER_SESSION_PATH"
printf "run-%s\n" "$SAISONNIER_RUN_ID" >> matrix-turns.txt
git add -A
git commit -q -m "Matrix run commit for $SAISONNIER_BRANCH"
'''
resume = '''
set -eu
echo '{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"matrix resume"}]}}' >> "$SAISONNIER_SESSION_PATH"
printf "resume-%s\n" "$SAISONNIER_RUN_ID" >> matrix-turns.txt
git add -A
git commit -q -m "Matrix resume commit for $SAISONNIER_BRANCH"
'''
"#,
    );

    let syrah_path = env.cep_path("syrah");
    let merlot_path = env.cep_path("merlot");
    let base_sha = env.git().git(&["rev-parse", "origin/main"]).unwrap();

    for &(idx, case) in chunk {
        // Reset worktrees, store, and stash refs cleanly before each case.
        for wt_path in [&syrah_path, &merlot_path] {
            let _ = git_core::worktree::unlock_worktree(&env.git(), wt_path);
            let wt_str = wt_path.to_string_lossy();
            let _ = env
                .git()
                .git(&["-C", wt_str.as_ref(), "reset", "--hard", "-q"]);
            let _ = env
                .git()
                .git(&["-C", wt_str.as_ref(), "clean", "-fd", "-q"]);
            let _ = git_core::worktree::detach_worktree_head(&env.git(), wt_path);
        }
        let _ = git_core::worktree::clear_agent_marker(&env.git(), "syrah");
        let _ = git_core::worktree::clear_agent_marker(&env.git(), "merlot");
        for r in env.store().list_receipts().unwrap() {
            git_core::worktree::delete_paused_worktree_ref(&env.git(), &r.run_id);
            let _ = env.store().remove_receipt(&r.run_id);
        }
        for t in env.store().list_tasks().unwrap() {
            let _ = env.store().remove_task(&t.task_id);
        }
        let leftover_refs = env
            .git()
            .git(&[
                "for-each-ref",
                "--format=%(refname)",
                "refs/vignoble/paused",
            ])
            .unwrap_or_default();
        for line in leftover_refs.lines() {
            if !line.trim().is_empty() {
                let _ = env.git().git(&["update-ref", "-d", line.trim()]);
            }
        }

        let run_id = format!("20261203-09{:04}-matrix", idx + 1);
        let branch = format!("feat/matrix-case-{}", idx + 1);
        run_git(&syrah_path, &["checkout", "-B", &branch, "origin/main"]);
        let tracked_file = format!("tracked-{}.txt", idx + 1);
        fs::write(
            syrah_path.join(&tracked_file),
            format!("base tracked content {}\n", idx + 1),
        )
        .unwrap();
        run_git(&syrah_path, &["add", &tracked_file]);
        run_git(
            &syrah_path,
            &[
                "commit",
                "-q",
                "-m",
                &format!("Initial commit for {}", case.name),
            ],
        );
        let initial_end_sha = worktree_head_sha(&env.git(), &syrah_path).unwrap();

        let (target_file, expected_payload, paused_stash_sha) = match case.worktree_state {
            MatrixWorktreeState::Clean => {
                if case.action == MatrixAction::Tick {
                    lock_worktree(
                        &env.git(),
                        &syrah_path,
                        Some(&format!("saisonnier:{} ({})", run_id, branch)),
                    )
                    .unwrap();
                } else {
                    git_core::worktree::release_worktree_to_pool(
                        &env.git(),
                        &syrah_path,
                        "syrah",
                        false,
                    )
                    .unwrap();
                }
                (tracked_file.clone(), None, None)
            }
            MatrixWorktreeState::DirtyTracked => {
                let payload = format!("dirty-tracked-payload-{}", idx + 1);
                fs::write(
                    syrah_path.join(&tracked_file),
                    format!("base tracked content {}\n{}\n", idx + 1, payload),
                )
                .unwrap();
                lock_worktree(
                    &env.git(),
                    &syrah_path,
                    Some(&format!("saisonnier:{} ({})", run_id, branch)),
                )
                .unwrap();
                (tracked_file.clone(), Some(payload), None)
            }
            MatrixWorktreeState::DirtyUntracked => {
                let untracked_file = format!("untracked-{}.txt", idx + 1);
                let payload = format!("dirty-untracked-payload-{}", idx + 1);
                fs::write(syrah_path.join(&untracked_file), format!("{}\n", payload)).unwrap();
                lock_worktree(
                    &env.git(),
                    &syrah_path,
                    Some(&format!("saisonnier:{} ({})", run_id, branch)),
                )
                .unwrap();
                (untracked_file, Some(payload), None)
            }
            MatrixWorktreeState::StashedAndReleased => {
                let untracked_file = format!("stashed-{}.txt", idx + 1);
                let payload = format!("stashed-payload-{}", idx + 1);
                fs::write(syrah_path.join(&untracked_file), format!("{}\n", payload)).unwrap();
                let sha = git_core::worktree::snapshot_and_clean_worktree(
                    &env.git(),
                    &syrah_path,
                    &run_id,
                )
                .unwrap()
                .expect("expected stash sha");
                git_core::worktree::release_worktree_to_pool(
                    &env.git(),
                    &syrah_path,
                    "syrah",
                    false,
                )
                .unwrap();
                (untracked_file, Some(payload), Some(sha))
            }
        };

        let tmux_session = if case.initial_status == RunStatus::Running {
            let sess = format!("saisonnier-{}", run_id);
            fake_tmux.register_session(&sess, &syrah_path, "saisonnier exec");
            sess
        } else {
            String::new()
        };

        env.store()
            .write_prompt(&run_id, &format!("Prompt for {}", case.name))
            .unwrap();
        let session_path = env.store().session_path(&run_id);
        if let Some(parent_dir) = session_path.parent() {
            fs::create_dir_all(parent_dir).unwrap();
        }
        fs::write(
            &session_path,
            "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"prior turn\"}]}}\n",
        )
        .unwrap();

        let receipt = RunReceipt {
            schema_version: SCHEMA_VERSION,
            run_id: run_id.clone(),
            task_id: format!("20261203-09{:04}-task", idx + 1),
            title: Some(case.name.to_string()),
            cep: "syrah".to_string(),
            branch: branch.clone(),
            base: Some("origin/main".to_string()),
            start_sha: if case.initial_status == RunStatus::NoChanges {
                initial_end_sha.clone()
            } else {
                base_sha.clone()
            },
            end_sha: Some(initial_end_sha.clone()),
            profile: "worker".to_string(),
            model: None,
            prompt_file: env.store().prompt_path(&run_id),
            log_path: env.store().log_path(&run_id),
            session_path,
            session_id: format!("00000000-0000-4000-8000-00000000{:04}", idx + 1),
            tmux_session,
            pid: None,
            started_at: "2026-12-03T09:00:00Z".to_string(),
            finished_at: (case.initial_status != RunStatus::Running)
                .then(|| "2026-12-03T09:01:00Z".to_string()),
            exit_code: match case.initial_status {
                RunStatus::Running
                | RunStatus::Paused
                | RunStatus::Cancelled
                | RunStatus::Crashed => None,
                RunStatus::Failed => Some(1),
                RunStatus::Completed | RunStatus::NoChanges | RunStatus::Dirty => Some(0),
            },
            status: case.initial_status,
            summary: Some(format!("Initial {}", case.name)),
            seen: false,
            labels: Default::default(),
            interactive: false,
            continue_from: None,
            pr_urls: Vec::new(),
            pause_requested: false,
            paused_stash_sha: paused_stash_sha.clone(),
            turns: Vec::new(),
        };
        env.store().write_receipt(&receipt).unwrap();

        let held_task_id = format!("20261203-09{:04}-held", idx + 1);
        if case.initial_status == RunStatus::Paused && case.action != MatrixAction::CleanForce {
            env.store()
                .write_task(&saisonnier::store::QueuedTask {
                    schema_version: SCHEMA_VERSION,
                    task_id: held_task_id.clone(),
                    created_at: "2026-12-03T09:01:01Z".to_string(),
                    title: Some(format!("Held {}", case.name)),
                    prompt: format!("Prompt for {}", case.name),
                    branch: Some(branch.clone()),
                    base: Some("origin/main".to_string()),
                    profile: Some("worker".to_string()),
                    model: None,
                    continue_from: Some(run_id.clone()),
                    labels: Default::default(),
                    hold: true,
                    interactive: false,
                    paused_stash_sha: paused_stash_sha.clone(),
                    paused_from_run: Some(run_id.clone()),
                    last_error: None,
                })
                .unwrap();
        }

        let mut progress_branch = None;

        match case.action {
            MatrixAction::Tick => {
                // Seed a colliding task on locked `merlot`, a needs-fixing held task, and a ready task
                // to verify Global Invariant 4 (forward progress of `tick`).
                let occupied_branch = format!("feat/occupied-{}", idx + 1);
                run_git(
                    &merlot_path,
                    &["checkout", "-B", &occupied_branch, "origin/main"],
                );
                lock_worktree(&env.git(), &merlot_path, Some("manual-lock")).unwrap();

                env.store()
                    .write_task(&saisonnier::store::QueuedTask {
                        schema_version: SCHEMA_VERSION,
                        task_id: format!("20261203-09{:04}-colliding", idx + 1),
                        created_at: "2026-12-03T09:01:30Z".to_string(),
                        title: None,
                        prompt: "Colliding task ahead in queue".to_string(),
                        branch: Some(occupied_branch),
                        base: Some("origin/main".to_string()),
                        profile: Some("worker".to_string()),
                        model: None,
                        continue_from: None,
                        labels: Default::default(),
                        hold: false,
                        interactive: false,
                        paused_stash_sha: None,
                        paused_from_run: None,
                        last_error: None,
                    })
                    .unwrap();

                env.store()
                    .write_task(&saisonnier::store::QueuedTask {
                        schema_version: SCHEMA_VERSION,
                        task_id: format!("20261203-09{:04}-needsfix", idx + 1),
                        created_at: "2026-12-03T09:02:00Z".to_string(),
                        title: None,
                        prompt: "Needs fixing task".to_string(),
                        branch: Some(format!("feat/needs-fix-{}", idx + 1)),
                        base: Some("origin/main".to_string()),
                        profile: Some("worker".to_string()),
                        model: None,
                        continue_from: None,
                        labels: Default::default(),
                        hold: true,
                        interactive: false,
                        paused_stash_sha: None,
                        paused_from_run: None,
                        last_error: Some("previous error".to_string()),
                    })
                    .unwrap();

                let ready_branch = format!("feat/progress-{}", idx + 1);
                env.store()
                    .write_task(&saisonnier::store::QueuedTask {
                        schema_version: SCHEMA_VERSION,
                        task_id: format!("20261203-09{:04}-ready", idx + 1),
                        created_at: "2026-12-03T09:02:30Z".to_string(),
                        title: None,
                        prompt: "Ready task that must make forward progress".to_string(),
                        branch: Some(ready_branch.clone()),
                        base: Some("origin/main".to_string()),
                        profile: Some("worker".to_string()),
                        model: None,
                        continue_from: None,
                        labels: Default::default(),
                        hold: false,
                        interactive: false,
                        paused_stash_sha: None,
                        paused_from_run: None,
                        last_error: None,
                    })
                    .unwrap();
                progress_branch = Some(ready_branch);

                env.cmd_with_tmux(&fake_tmux)
                    .args(["tick", "--inline"])
                    .assert()
                    .success();
            }
            MatrixAction::Resume => {
                env.cmd_with_tmux(&fake_tmux)
                    .args(["resume", "--inline", &run_id])
                    .assert()
                    .success();
            }
            MatrixAction::Send => {
                if case.name == "08_completed_clean_send_deleted_branch" {
                    run_git(&env.repo_dir, &["branch", "-D", &branch]);
                }
                env.cmd_with_tmux(&fake_tmux)
                    .env("SAISONNIER_RUNNER", "inline")
                    .args(["send", &run_id, &format!("Follow up for {}", case.name)])
                    .assert()
                    .success();
            }
            MatrixAction::Unhold => {
                env.cmd_with_tmux(&fake_tmux)
                    .args(["unhold", "--inline", &run_id])
                    .assert()
                    .success();
            }
            MatrixAction::Hold => {
                env.cmd_with_tmux(&fake_tmux)
                    .args(["hold", "--now", "--no-tick", &run_id])
                    .assert()
                    .success();
            }
            MatrixAction::Cancel => {
                let target = if case.initial_status == RunStatus::Paused {
                    held_task_id.as_str()
                } else {
                    run_id.as_str()
                };
                env.cmd_with_tmux(&fake_tmux)
                    .args(["cancel", "--no-tick", target])
                    .assert()
                    .success();
            }
            MatrixAction::Clean => {
                env.cmd_with_tmux(&fake_tmux)
                    .args(["clean", "--all"])
                    .assert()
                    .success();
            }
            MatrixAction::CleanForce => {
                env.cmd_with_tmux(&fake_tmux)
                    .args(["clean", "--all", "--force"])
                    .assert()
                    .success();
            }
        }

        assert_all_five_global_invariants(
            &env,
            &fake_tmux,
            case,
            &branch,
            &initial_end_sha,
            &target_file,
            expected_payload.as_deref(),
            progress_branch.as_deref(),
        );
    }
}
