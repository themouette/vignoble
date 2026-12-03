use anyhow::Result;
use clap::Subcommand;
use git_core::{
    worktree::{clear_agent_marker, get_pause_request, list_worktrees, set_agent_marker},
    GitRunner,
};
use std::{env, path::Path};

pub const POST_TOOL_PAUSE_JSON: &str =
    r#"{"continue": false, "stopReason": "Paused by saisonnier hold"}"#;

#[derive(Subcommand, Debug, Clone)]
pub enum AgentStateCommand {
    /// Set the agent status marker for the current worktree
    Set {
        /// Status badge (for example "🤖" or "💬")
        marker: String,
    },
    /// Clear the agent status marker for the current worktree
    Clear,
    /// Exit with code 0 when the current worktree has a pause request, or 1 otherwise
    CheckPause,
    /// Print PostToolUse stop JSON when a managed saisonnier worktree has a pause request
    PostTool,
}

pub fn check_pause_in_dir(cwd: &Path) -> bool {
    let git = GitRunner::new(cwd, false);
    let Ok(worktrees) = list_worktrees(&git) else {
        return false;
    };
    let Some(current) = worktrees.into_iter().find(|wt| wt.is_current) else {
        return false;
    };
    get_pause_request(&git, &current.short_name).is_some()
}

pub fn post_tool_in_dir(cwd: &Path, is_saisonnier: bool) -> Option<String> {
    if !is_saisonnier || !check_pause_in_dir(cwd) {
        return None;
    }
    Some(POST_TOOL_PAUSE_JSON.to_string())
}

pub fn execute(cmd: &AgentStateCommand) -> Result<()> {
    if matches!(cmd, AgentStateCommand::CheckPause) {
        let paused = env::current_dir()
            .ok()
            .is_some_and(|cwd| check_pause_in_dir(&cwd));
        std::process::exit(if paused { 0 } else { 1 });
    }
    let Ok(cwd) = env::current_dir() else {
        return Ok(());
    };
    execute_in_dir(&cwd, cmd)
}

/// Agent lifecycle hooks run in arbitrary directories.
/// Ignore non-repository directories so hooks never fail an agent turn.
pub fn execute_in_dir(cwd: &Path, cmd: &AgentStateCommand) -> Result<()> {
    match cmd {
        AgentStateCommand::Set { marker } => {
            let git = GitRunner::new(cwd, false);
            if let Ok(worktrees) = list_worktrees(&git) {
                if let Some(current) = worktrees.into_iter().find(|wt| wt.is_current) {
                    let _ = set_agent_marker(&git, &current.short_name, marker);
                }
            }
        }
        AgentStateCommand::Clear => {
            let git = GitRunner::new(cwd, false);
            if let Ok(worktrees) = list_worktrees(&git) {
                if let Some(current) = worktrees.into_iter().find(|wt| wt.is_current) {
                    let _ = clear_agent_marker(&git, &current.short_name);
                }
            }
        }
        AgentStateCommand::CheckPause => {
            if !check_pause_in_dir(cwd) {
                anyhow::bail!("No pause request is active for the current worktree");
            }
        }
        AgentStateCommand::PostTool => {
            let is_saisonnier = env::var("VIGNOBLE_SAISONNIER").ok().as_deref() == Some("1");
            if let Some(json_line) = post_tool_in_dir(cwd, is_saisonnier) {
                println!("{}", json_line);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use git_core::worktree::{clear_pause_request, get_agent_marker, set_pause_request};
    use std::fs;
    use std::process::Command;
    use tempfile::tempdir;

    pub(crate) fn run_git(cwd: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-c")
            .arg("commit.gpgsign=false")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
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
    }

    pub(crate) fn init_repo(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        run_git(dir, &["init", "-b", "main"]);
        run_git(dir, &["config", "user.name", "Test User"]);
        run_git(dir, &["config", "user.email", "test@example.com"]);
        run_git(dir, &["config", "commit.gpgsign", "false"]);
        fs::write(dir.join("README.md"), "initial\n").unwrap();
        run_git(dir, &["add", "README.md"]);
        run_git(dir, &["commit", "-m", "Initial commit"]);
    }

    #[test]
    fn test_agent_state_set_and_clear_in_repo() {
        let tmp = tempdir().unwrap();
        let repo_dir = tmp.path().join("my-repo");
        init_repo(&repo_dir);

        execute_in_dir(
            &repo_dir,
            &AgentStateCommand::Set {
                marker: "🤖".to_string(),
            },
        )
        .unwrap();

        let git = GitRunner::new(&repo_dir, false);
        assert_eq!(get_agent_marker(&git, "my-repo").as_deref(), Some("🤖"));

        execute_in_dir(&repo_dir, &AgentStateCommand::Clear).unwrap();
        assert_eq!(get_agent_marker(&git, "my-repo"), None);
    }

    #[test]
    fn test_agent_state_outside_repo_is_silent_noop() {
        let tmp = tempdir().unwrap();
        let res = execute_in_dir(
            tmp.path(),
            &AgentStateCommand::Set {
                marker: "🤖".to_string(),
            },
        );
        assert!(res.is_ok());
    }

    #[test]
    fn test_agent_state_check_pause_reflects_worktree_pause_config() {
        let tmp = tempdir().unwrap();
        let non_repo_dir = tmp.path().join("outside");
        fs::create_dir_all(&non_repo_dir).unwrap();
        assert!(!check_pause_in_dir(&non_repo_dir));
        assert!(execute_in_dir(&non_repo_dir, &AgentStateCommand::CheckPause).is_err());

        let repo_dir = tmp.path().join("my-repo");
        init_repo(&repo_dir);
        let git = GitRunner::new(&repo_dir, false);

        assert!(!check_pause_in_dir(&repo_dir));
        assert!(execute_in_dir(&repo_dir, &AgentStateCommand::CheckPause).is_err());

        set_pause_request(&git, "my-repo", "20261201-0001-run").unwrap();
        assert!(check_pause_in_dir(&repo_dir));
        assert!(execute_in_dir(&repo_dir, &AgentStateCommand::CheckPause).is_ok());

        clear_pause_request(&git, "my-repo").unwrap();
        assert!(!check_pause_in_dir(&repo_dir));
        assert!(execute_in_dir(&repo_dir, &AgentStateCommand::CheckPause).is_err());
    }

    #[test]
    fn test_agent_state_post_tool_emits_stop_json_when_saisonnier_pause_set() {
        let tmp = tempdir().unwrap();
        let non_repo_dir = tmp.path().join("outside");
        fs::create_dir_all(&non_repo_dir).unwrap();
        assert_eq!(post_tool_in_dir(&non_repo_dir, true), None);

        let repo_dir = tmp.path().join("my-repo");
        init_repo(&repo_dir);
        let git = GitRunner::new(&repo_dir, false);

        assert_eq!(post_tool_in_dir(&repo_dir, false), None);
        assert_eq!(post_tool_in_dir(&repo_dir, true), None);

        set_pause_request(&git, "my-repo", "20261201-0001-run").unwrap();
        assert_eq!(post_tool_in_dir(&repo_dir, false), None);
        let json_str = post_tool_in_dir(&repo_dir, true)
            .expect("expected stop JSON when saisonnier pause is active");
        assert_eq!(json_str, POST_TOOL_PAUSE_JSON);
        let parsed: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["continue"], serde_json::json!(false));
        assert_eq!(
            parsed["stopReason"],
            serde_json::json!("Paused by saisonnier hold")
        );

        clear_pause_request(&git, "my-repo").unwrap();
        assert_eq!(post_tool_in_dir(&repo_dir, true), None);
    }
}
