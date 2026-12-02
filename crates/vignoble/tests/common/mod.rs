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
