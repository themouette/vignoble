use anyhow::Result;
use cep::parcelle::{execute_visit, VisitParcelleOptions};
use clap::Args;

#[derive(Args, Debug, Clone)]
pub struct VisitArgs {
    /// Target parcelle and optional cep in '<parcelle>[:<cep>]' format
    pub target: String,

    /// Claim the target cep (or an available pool worktree) before visiting
    #[arg(long = "claim")]
    pub claim: bool,

    /// Create a new worktree if the target cep does not exist or no pool worktree is free
    #[arg(short = 'c', long = "create")]
    pub create: bool,

    /// Check out (or create) a branch when claiming or creating a worktree
    #[arg(short = 'b', long = "branch")]
    pub branch: Option<String>,

    /// Base ref to branch from when claiming or creating a worktree
    #[arg(long = "base")]
    pub base: Option<String>,

    /// Reason recorded in the worktree lock when claiming
    #[arg(short = 'm', long = "reason")]
    pub reason: Option<String>,

    /// Re-claim an already claimed worktree when --claim is set
    #[arg(short = 'f', long = "force")]
    pub force: bool,

    /// Print only the resolved worktree path to stdout
    #[arg(long = "print-path")]
    pub print_path: bool,

    /// Do not change directory or open a remote session
    #[arg(long = "no-cd")]
    pub no_cd: bool,

    /// Emit shell `cd '<path>'` or `ssh -t ...` command for `eval "$(vignoble shell-init)"`
    #[arg(long = "shell-eval", hide = true)]
    pub shell_eval: bool,
}

pub fn execute(args: &VisitArgs, debug: bool) -> Result<()> {
    let opts = VisitParcelleOptions {
        target: &args.target,
        claim: args.claim,
        create: args.create,
        branch: args.branch.as_deref(),
        base: args.base.as_deref(),
        reason: args.reason.as_deref(),
        force: args.force,
        print_path: args.print_path,
        no_cd: args.no_cd,
        shell_eval: args.shell_eval,
    };
    execute_visit(&opts, debug)
}

#[cfg(test)]
mod tests {
    use cep::parcelle::{
        build_remote_cd_script, build_remote_ssh_eval_command, extract_remote_basename,
        parse_optional_parcelle_cep_target,
    };

    #[test]
    fn test_build_remote_tmux_attach_and_ssh_eval_commands() {
        assert_eq!(
            parse_optional_parcelle_cep_target("devbox/api:syrah", "vignoble visit").unwrap(),
            ("devbox/api", Some("syrah"))
        );
        assert_eq!(
            parse_optional_parcelle_cep_target("devbox/api", "vignoble visit").unwrap(),
            ("devbox/api", None)
        );
        assert!(parse_optional_parcelle_cep_target("", "vignoble visit").is_err());
        assert!(parse_optional_parcelle_cep_target("devbox/api:-bad", "vignoble visit").is_err());
        assert_eq!(
            extract_remote_basename("/srv/worktrees/api/syrah/", "api"),
            "syrah"
        );
        assert_eq!(extract_remote_basename("~", "devbox/api"), "api");

        let tmux_cmd =
            build_remote_cd_script("/srv/worktrees/api", "devbox/api", Some("syrah"), false)
                .unwrap();
        assert!(tmux_cmd.contains("cd -- '/srv/worktrees/api'"));
        assert!(tmux_cmd.contains("cep cd 'syrah'"));
        assert!(tmux_cmd.contains("new-session -A -s \"api/$cep_name\" -c \"$target_dir\""));

        let ssh_eval = build_remote_ssh_eval_command("user@devbox", &tmux_cmd).unwrap();
        assert!(ssh_eval.starts_with("ssh -t -o 'ControlMaster=auto'"));
        assert!(ssh_eval.contains("'user@devbox'"));
        assert!(ssh_eval.contains("new-session -A -s"));
        assert!(ssh_eval.contains("api/"));
    }
}
