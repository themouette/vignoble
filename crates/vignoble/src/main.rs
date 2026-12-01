pub mod agent_state;
pub mod plugin;
pub mod postinstall;
pub mod ui;

use agent_state::AgentStateCommand;
use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::generate;
use cli_core::{
    config::PathExpandContext,
    parcelle::{load_registered_parcelles, resolve_parcelle, ParcelleConfig},
    ssh::{run_ssh_background, shell_quote, SshError, SshOutput},
    ui::{agent_symbols_help_section, color_str, GREEN_TICK_SYMBOL, RED_CROSS_SYMBOL},
    update::{self, UpdateArgs},
};
use plugin::PluginCommand;
use postinstall::PostinstallArgs;
use std::{collections::BTreeMap, env, ffi::OsString, path::Path, process::Command, thread};
use ui::UiArgs;

pub const VERSION: &str = env!("VIGNOBLE_VERSION");

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum Shell {
    Bash,
    Zsh,
    Fish,
}

impl Shell {
    /// Detect the active shell from a `$SHELL` value, defaulting to `Bash`.
    pub fn from_env_value(shell_env: Option<&str>) -> Self {
        match shell_env {
            Some(s) if s.ends_with("fish") => Shell::Fish,
            Some(s) if s.ends_with("zsh") => Shell::Zsh,
            _ => Shell::Bash,
        }
    }

    fn to_clap_shell(self) -> clap_complete::Shell {
        match self {
            Shell::Bash => clap_complete::Shell::Bash,
            Shell::Zsh => clap_complete::Shell::Zsh,
            Shell::Fish => clap_complete::Shell::Fish,
        }
    }
}

fn render_bash_zsh_wrapper(bin_name: &str) -> String {
    format!(
        r#"{bin}() {{
  if [ "$1" = "cd" ]; then
    eval "$(command {bin} cd --shell-eval "${{@:2}}")"
  elif [ "$1" = "claim" ] && [ -t 1 ]; then
    local _cep_arg _cep_eval=1 _cep_out
    for _cep_arg in "${{@:2}}"; do
      case "$_cep_arg" in
        -h|--help|--print-path|--no-cd) _cep_eval=0; break ;;
      esac
    done
    if [ "$_cep_eval" = 1 ]; then
      _cep_out="$(command {bin} claim --shell-eval "${{@:2}}")" && eval "$_cep_out"
    else
      command {bin} "$@"
    fi
  else
    command {bin} "$@"
  fi
}}"#,
        bin = bin_name
    )
}

fn render_fish_wrapper(bin_name: &str) -> String {
    format!(
        r#"function {bin}
    if test "$argv[1]" = "cd"
        eval (command {bin} cd --shell-eval $argv[2..-1])
    else if test "$argv[1]" = "claim"; and isatty stdout
        set -l _cep_eval 1
        for _cep_arg in $argv[2..-1]
            switch $_cep_arg
                case -h --help --print-path --no-cd
                    set _cep_eval 0
                    break
            end
        end
        if test $_cep_eval -eq 1
            set -l _cep_out (command {bin} claim --shell-eval $argv[2..-1])
            and eval $_cep_out
        else
            command {bin} $argv
        end
    else
        command {bin} $argv
    end
end"#,
        bin = bin_name
    )
}

fn render_parcelle_bash_zsh_wrapper(bin_name: &str) -> String {
    format!(
        r#"{bin}() {{
  if [ "$1" = "visit" ] && [ -t 1 ]; then
    local _parcelle_arg _parcelle_eval=1 _parcelle_out
    for _parcelle_arg in "${{@:2}}"; do
      case "$_parcelle_arg" in
        -h|--help|--print-path|--no-cd) _parcelle_eval=0; break ;;
      esac
    done
    if [ "$_parcelle_eval" = 1 ]; then
      _parcelle_out="$(command {bin} visit --shell-eval "${{@:2}}")" && eval "$_parcelle_out"
    else
      command {bin} "$@"
    fi
  elif [ "$1" = "claim" ] && [ -t 1 ]; then
    local _parcelle_arg _parcelle_eval=1 _parcelle_out
    for _parcelle_arg in "${{@:2}}"; do
      case "$_parcelle_arg" in
        -h|--help|--print-path|--no-cd) _parcelle_eval=0; break ;;
      esac
    done
    if [ "$_parcelle_eval" = 1 ]; then
      _parcelle_out="$(command {bin} claim --shell-eval "${{@:2}}")" && eval "$_parcelle_out"
    else
      command {bin} "$@"
    fi
  else
    command {bin} "$@"
  fi
}}"#,
        bin = bin_name
    )
}

fn render_parcelle_fish_wrapper(bin_name: &str) -> String {
    format!(
        r#"function {bin}
    if test "$argv[1]" = "visit"; and isatty stdout
        set -l _parcelle_eval 1
        for _parcelle_arg in $argv[2..-1]
            switch $_parcelle_arg
                case -h --help --print-path --no-cd
                    set _parcelle_eval 0
                    break
            end
        end
        if test $_parcelle_eval -eq 1
            set -l _parcelle_out (command {bin} visit --shell-eval $argv[2..-1])
            and eval $_parcelle_out
        else
            command {bin} $argv
        end
    else if test "$argv[1]" = "claim"; and isatty stdout
        set -l _parcelle_eval 1
        for _parcelle_arg in $argv[2..-1]
            switch $_parcelle_arg
                case -h --help --print-path --no-cd
                    set _parcelle_eval 0
                    break
            end
        end
        if test $_parcelle_eval -eq 1
            set -l _parcelle_out (command {bin} claim --shell-eval $argv[2..-1])
            and eval $_parcelle_out
        else
            command {bin} $argv
        end
    else
        command {bin} $argv
    end
end"#,
        bin = bin_name
    )
}

/// Render the shell wrapper functions for `cep` and `parcelle` in the target shell.
pub fn render_shell_init(shell: Shell, with_completion: bool) -> String {
    let cep_bins = ["cep", "cep-dev", "cep-debug"];
    let parcelle_bins = ["parcelle", "parcelle-dev", "parcelle-debug"];
    let wrapper = match shell {
        Shell::Bash | Shell::Zsh => cep_bins
            .iter()
            .map(|b| render_bash_zsh_wrapper(b))
            .chain(
                parcelle_bins
                    .iter()
                    .map(|b| render_parcelle_bash_zsh_wrapper(b)),
            )
            .collect::<Vec<_>>()
            .join("\n"),
        Shell::Fish => cep_bins
            .iter()
            .map(|b| render_fish_wrapper(b))
            .chain(
                parcelle_bins
                    .iter()
                    .map(|b| render_parcelle_fish_wrapper(b)),
            )
            .collect::<Vec<_>>()
            .join("\n"),
    };

    if !with_completion {
        return wrapper;
    }

    let mut buf = Vec::new();
    let clap_shell = shell.to_clap_shell();

    let mut vignoble_cmd = Cli::command();
    generate(clap_shell, &mut vignoble_cmd, "vignoble", &mut buf);

    let mut sarment_cmd = sarment::build_cli();
    generate(clap_shell, &mut sarment_cmd, "sarment", &mut buf);

    let mut cep_cmd = cep::build_cli();
    generate(clap_shell, &mut cep_cmd, "cep", &mut buf);

    let mut saisonnier_cmd = saisonnier::build_cli();
    generate(clap_shell, &mut saisonnier_cmd, "saisonnier", &mut buf);

    let mut parcelle_cmd = parcelle::build_cli();
    generate(clap_shell, &mut parcelle_cmd, "parcelle", &mut buf);

    let completions = String::from_utf8_lossy(&buf);
    format!("{}\n\n{}", wrapper, completions.trim_end())
}

#[derive(Parser, Debug)]
#[command(
    name = "vignoble",
    version = VERSION,
    about = "Manage the vignoble git workflow suite (vignoble, sarment, cep, saisonnier, parcelle)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Update vignoble locally or on registered remote parcelles over SSH
    Update(UpdateArgs),

    /// Ensure suite CLI links (sarment, cep, saisonnier, parcelle) exist and refresh installed agent plugins
    Postinstall(PostinstallArgs),

    /// Output shell integration wrappers for cep and parcelle and optional tab completions
    ShellInit {
        /// Target shell (auto-detected from $SHELL when omitted)
        #[arg(long, value_enum)]
        shell: Option<Shell>,

        /// Include shell tab completions for vignoble, sarment, cep, saisonnier, and parcelle
        #[arg(long)]
        with_completion: bool,
    },

    /// Manage AI coding-agent skills and activity hooks
    #[command(after_help = agent_symbols_help_section())]
    Plugin {
        #[command(subcommand)]
        command: PluginCommand,
    },

    /// Start the web UI to manage the saisonnier queue, review runs, and resume tasks
    Ui(UiArgs),

    /// Internal helper invoked by coding-agent hooks to set or clear worktree status markers
    #[command(hide = true)]
    AgentState {
        #[command(subcommand)]
        command: AgentStateCommand,
    },

    /// Dispatch one-shot JSON RPC calls for local and remote parcelles
    #[command(hide = true)]
    Api(ui::ApiArgs),

    /// Run sarment branch stage commands directly via vignoble
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

/// Extract the invoked binary stem from `argv[0]`, stripping `.exe` and `-dev` / `-debug` suffixes
/// (for example `"cep"` from `"/usr/local/bin/cep-dev"` or `"sarment"` from `"sarment-debug"`).
pub fn invoked_tool_name(arg0: &Path) -> Option<&str> {
    let raw = arg0.to_str()?;
    let file_name = raw.rsplit(['/', '\\']).next()?;
    if file_name.is_empty() {
        return None;
    }
    let no_ext = file_name.strip_suffix(".exe").unwrap_or(file_name);
    let base = no_ext
        .strip_suffix("-dev")
        .or_else(|| no_ext.strip_suffix("-debug"))
        .unwrap_or(no_ext);
    Some(base)
}

fn main() {
    let args: Vec<OsString> = env::args_os().collect();
    if let Some(first) = args.first() {
        match invoked_tool_name(Path::new(first)) {
            Some("sarment") => sarment::main_from_args(args),
            Some("cep") => cep::main_from_args(args),
            Some("saisonnier") => saisonnier::main_from_args(args),
            Some("parcelle") => parcelle::main_from_args(args),
            _ => {}
        }
    }

    let cli = Cli::parse_from(args);

    if let Err(err) = run(cli) {
        eprintln!("{}", color_str(&format!("Error: {}", err), "red"));
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::Update(ref args) => execute_update(args),
        Commands::Postinstall(ref args) => postinstall::execute(args, VERSION),
        Commands::ShellInit {
            shell,
            with_completion,
        } => {
            let detected =
                shell.unwrap_or_else(|| Shell::from_env_value(env::var("SHELL").ok().as_deref()));
            println!("{}", render_shell_init(detected, with_completion));
            Ok(())
        }
        Commands::Plugin { ref command } => plugin::execute(command, VERSION),
        Commands::Ui(ref args) => ui::execute(args),
        Commands::AgentState { ref command } => agent_state::execute(command),
        Commands::Api(ref args) => ui::execute_api(args),
        Commands::External(ext_args) => {
            let Some((subtool, rest)) = ext_args.split_first() else {
                anyhow::bail!("Unknown subcommand");
            };
            let subtool_str = subtool.to_string_lossy();
            let mut forwarded = Vec::with_capacity(rest.len() + 1);
            forwarded.push(subtool.clone());
            forwarded.extend_from_slice(rest);

            match subtool_str.as_ref() {
                "sarment" => sarment::main_from_args(forwarded),
                "cep" => cep::main_from_args(forwarded),
                "saisonnier" => saisonnier::main_from_args(forwarded),
                "parcelle" => parcelle::main_from_args(forwarded),
                other => anyhow::bail!(
                    "Unknown command '{}'. Available suite tools: sarment, cep, saisonnier, parcelle",
                    other
                ),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteHostTarget {
    pub host: String,
    pub parcelles: Vec<String>,
}

fn is_safe_shell_token(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}

/// Build the non-interactive remote `vignoble update` command string.
pub fn build_remote_update_command(args: &UpdateArgs) -> Result<String> {
    let mut cmd = String::from("vignoble update --yes");
    if args.check {
        cmd.push_str(" --check");
    }
    if let Some(version) = args
        .version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        if version.starts_with('-') {
            anyhow::bail!("Invalid update version '{version}': value cannot start with '-'.");
        }
        cmd.push(' ');
        if is_safe_shell_token(version) {
            cmd.push_str(version);
        } else {
            cmd.push_str(&shell_quote(version));
        }
    }
    Ok(cmd)
}

fn ssh_command_failed(host: &str, output: &SshOutput) -> SshError {
    let stderr = output.stderr_lossy();
    let stdout = output.stdout_lossy();
    let detail = if stderr.trim().is_empty() {
        stdout.trim().to_string()
    } else {
        stderr.trim().to_string()
    };
    SshError::CommandFailed {
        host: host.to_string(),
        exit_code: output.status.code(),
        stderr: detail,
    }
}

/// Collect unique remote SSH hosts across registered parcelles in deterministic order.
pub fn collect_unique_remote_hosts(
    registered: &BTreeMap<String, ParcelleConfig>,
) -> Vec<RemoteHostTarget> {
    let mut targets: Vec<RemoteHostTarget> = Vec::new();
    for (name, cfg) in registered {
        let Some(host) = cfg.host.as_deref().map(str::trim).filter(|h| !h.is_empty()) else {
            continue;
        };
        if let Some(existing) = targets.iter_mut().find(|t| t.host == host) {
            existing.parcelles.push(name.clone());
        } else {
            targets.push(RemoteHostTarget {
                host: host.to_string(),
                parcelles: vec![name.clone()],
            });
        }
    }
    targets
}

fn execute_update(args: &UpdateArgs) -> Result<()> {
    if let Some(ref query) = args.parcelle {
        let expand_ctx = PathExpandContext::from_env()?;
        let registered = load_registered_parcelles(&expand_ctx)?;
        let (resolved_name, cfg) = resolve_parcelle(&registered, query)?;

        if cfg.is_local() {
            let updated = update::execute("vignoble", VERSION, args)?;
            if updated {
                spawn_postinstall_from_new_binary(args.yes)?;
            }
            return Ok(());
        }

        let host = cfg
            .host
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .expect("remote parcelle must have a non-empty host");
        let remote_cmd = build_remote_update_command(args)?;
        let output = run_ssh_background(host, Some(resolved_name), &remote_cmd, None)?;
        if !output.status.success() {
            return Err(ssh_command_failed(host, &output).into());
        }

        println!(
            "{}{} ({})",
            color_str(GREEN_TICK_SYMBOL, "green"),
            color_str(resolved_name, "bold"),
            host
        );
        let stdout = output.stdout_lossy();
        let trimmed = stdout.trim_end();
        if !trimmed.is_empty() {
            println!("{}", trimmed);
        }
        return Ok(());
    }

    if args.all {
        let expand_ctx = PathExpandContext::from_env()?;
        let registered = load_registered_parcelles(&expand_ctx)?;
        let targets = collect_unique_remote_hosts(&registered);
        if targets.is_empty() {
            println!("No remote parcelles registered.");
            return Ok(());
        }

        let remote_cmd = build_remote_update_command(args)?;
        let results: Vec<_> = thread::scope(|s| {
            let handles: Vec<_> = targets
                .iter()
                .map(|target| {
                    let remote_cmd = &remote_cmd;
                    let first_parcelle = target.parcelles.first().map(String::as_str);
                    s.spawn(move || {
                        run_ssh_background(&target.host, first_parcelle, remote_cmd, None)
                    })
                })
                .collect();
            handles
                .into_iter()
                .zip(targets.iter())
                .map(|(handle, target)| {
                    handle.join().unwrap_or_else(|_| {
                        Err(SshError::CommandFailed {
                            host: target.host.clone(),
                            exit_code: None,
                            stderr: "Remote update worker thread panicked.".to_string(),
                        })
                    })
                })
                .collect()
        });

        let mut failures = Vec::new();
        for (target, result) in targets.iter().zip(results) {
            let parcelles_label = target.parcelles.join(", ");
            match result {
                Ok(output) if output.status.success() => {
                    println!(
                        "{}{} ({})",
                        color_str(GREEN_TICK_SYMBOL, "green"),
                        color_str(&target.host, "bold"),
                        parcelles_label
                    );
                    let stdout = output.stdout_lossy();
                    for line in stdout.lines() {
                        println!("  {}", line);
                    }
                }
                Ok(output) => {
                    let err = ssh_command_failed(&target.host, &output);
                    println!(
                        "{}{} ({}): {}",
                        color_str(RED_CROSS_SYMBOL, "red"),
                        color_str(&target.host, "bold"),
                        parcelles_label,
                        color_str(&err.to_string(), "red")
                    );
                    failures.push(format!("{} ({}): {}", target.host, parcelles_label, err));
                }
                Err(err) => {
                    println!(
                        "{}{} ({}): {}",
                        color_str(RED_CROSS_SYMBOL, "red"),
                        color_str(&target.host, "bold"),
                        parcelles_label,
                        color_str(&err.to_string(), "red")
                    );
                    failures.push(format!("{} ({}): {}", target.host, parcelles_label, err));
                }
            }
        }

        if !failures.is_empty() {
            anyhow::bail!(
                "Failed to update {} remote host(s):\n  {}",
                failures.len(),
                failures.join("\n  ")
            );
        }
        return Ok(());
    }

    let updated = update::execute("vignoble", VERSION, args)?;
    if updated {
        spawn_postinstall_from_new_binary(args.yes)?;
    }
    Ok(())
}

/// Spawn `postinstall` on the newly replaced executable on disk so new suite tools
/// and updated embedded agent plugins from the target release are applied.
fn spawn_postinstall_from_new_binary(yes: bool) -> Result<()> {
    let exe_path = env::current_exe()?;
    let mut cmd = Command::new(&exe_path);
    cmd.arg("postinstall");
    if yes {
        cmd.arg("--yes");
    }
    let status = cmd.status()?;
    if !status.success() {
        anyhow::bail!("vignoble postinstall exited with status {}", status);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render_shell_init_bash() {
        let out = render_shell_init(Shell::Bash, false);
        assert!(out.contains("cep() {"));
        assert!(out.contains(r#"eval "$(command cep cd --shell-eval "${@:2}")""#));
        assert!(out.contains(r#"elif [ "$1" = "claim" ] && [ -t 1 ]; then"#));
        assert!(out.contains(r#"-h|--help|--print-path|--no-cd"#));
        assert!(out.contains(
            r#"_cep_out="$(command cep claim --shell-eval "${@:2}")" && eval "$_cep_out""#
        ));
        assert!(out.contains(r#"command cep "$@""#));

        for bin in ["parcelle", "parcelle-dev", "parcelle-debug"] {
            assert!(out.contains(&format!("{bin}() {{")));
            assert!(out.contains(&format!(
                r#"_parcelle_out="$(command {bin} visit --shell-eval "${{@:2}}")" && eval "$_parcelle_out""#
            )));
            assert!(out.contains(&format!(
                r#"_parcelle_out="$(command {bin} claim --shell-eval "${{@:2}}")" && eval "$_parcelle_out""#
            )));
            assert!(out.contains(&format!(r#"command {bin} "$@""#)));
        }
    }

    #[test]
    fn test_render_shell_init_zsh() {
        let out = render_shell_init(Shell::Zsh, false);
        assert!(out.contains("cep() {"));
        assert!(out.contains(r#"eval "$(command cep cd --shell-eval "${@:2}")""#));
        assert!(out.contains(r#"elif [ "$1" = "claim" ] && [ -t 1 ]; then"#));
        assert!(out.contains(r#"command cep "$@""#));

        for bin in ["parcelle", "parcelle-dev", "parcelle-debug"] {
            assert!(out.contains(&format!("{bin}() {{")));
            assert!(out.contains(&format!(
                r#"_parcelle_out="$(command {bin} visit --shell-eval "${{@:2}}")" && eval "$_parcelle_out""#
            )));
            assert!(out.contains(&format!(
                r#"_parcelle_out="$(command {bin} claim --shell-eval "${{@:2}}")" && eval "$_parcelle_out""#
            )));
            assert!(out.contains(&format!(r#"command {bin} "$@""#)));
        }
    }

    #[test]
    fn test_render_shell_init_fish() {
        let out = render_shell_init(Shell::Fish, false);
        assert!(out.contains("function cep"));
        assert!(out.contains("eval (command cep cd --shell-eval $argv[2..-1])"));
        assert!(out.contains(r#"else if test "$argv[1]" = "claim"; and isatty stdout"#));
        assert!(out.contains("case -h --help --print-path --no-cd"));
        assert!(out.contains("set -l _cep_out (command cep claim --shell-eval $argv[2..-1])"));
        assert!(out.contains("and eval $_cep_out"));
        assert!(out.contains("command cep $argv"));

        for bin in ["parcelle", "parcelle-dev", "parcelle-debug"] {
            assert!(out.contains(&format!("function {bin}")));
            assert!(out.contains(&format!(
                "set -l _parcelle_out (command {bin} visit --shell-eval $argv[2..-1])"
            )));
            assert!(out.contains(&format!(
                "set -l _parcelle_out (command {bin} claim --shell-eval $argv[2..-1])"
            )));
            assert!(out.contains("and eval $_parcelle_out"));
            assert!(out.contains(&format!("command {bin} $argv")));
        }
    }

    #[test]
    fn test_render_shell_init_with_completion_includes_all_suite_tools() {
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let out = render_shell_init(shell, true);
            assert!(out.contains("vignoble"));
            assert!(out.contains("sarment"));
            assert!(out.contains("cep"));
            assert!(out.contains("saisonnier"));
            assert!(out.contains("parcelle"));
            assert!(out.contains("visit"));
            assert!(out.contains("uproot"));
            assert!(out.contains("filter"));
        }
    }

    #[test]
    fn test_shell_detection_from_env() {
        assert_eq!(Shell::from_env_value(Some("/bin/zsh")), Shell::Zsh);
        assert_eq!(
            Shell::from_env_value(Some("/opt/homebrew/bin/fish")),
            Shell::Fish
        );
        assert_eq!(Shell::from_env_value(Some("/bin/bash")), Shell::Bash);
        assert_eq!(Shell::from_env_value(None), Shell::Bash);
    }

    #[test]
    fn test_invoked_tool_name() {
        assert_eq!(
            invoked_tool_name(Path::new("/Users/dev/.local/bin/cep")),
            Some("cep")
        );
        assert_eq!(
            invoked_tool_name(Path::new("/Users/dev/.local/bin/cep-dev")),
            Some("cep")
        );
        assert_eq!(
            invoked_tool_name(Path::new("/Users/dev/.local/bin/sarment-debug")),
            Some("sarment")
        );
        assert_eq!(
            invoked_tool_name(Path::new("C:\\Users\\dev\\bin\\sarment.exe")),
            Some("sarment")
        );
        assert_eq!(
            invoked_tool_name(Path::new("vignoble-dev")),
            Some("vignoble")
        );
        assert_eq!(
            invoked_tool_name(Path::new("/Users/dev/.local/bin/saisonnier")),
            Some("saisonnier")
        );
        assert_eq!(
            invoked_tool_name(Path::new("/Users/dev/.local/bin/saisonnier-dev")),
            Some("saisonnier")
        );
        assert_eq!(
            invoked_tool_name(Path::new("/Users/dev/.local/bin/saisonnier-debug")),
            Some("saisonnier")
        );
        assert_eq!(
            invoked_tool_name(Path::new("/Users/dev/.local/bin/parcelle")),
            Some("parcelle")
        );
        assert_eq!(
            invoked_tool_name(Path::new("/Users/dev/.local/bin/parcelle-dev")),
            Some("parcelle")
        );
        assert_eq!(
            invoked_tool_name(Path::new("/Users/dev/.local/bin/parcelle-debug")),
            Some("parcelle")
        );
    }

    #[test]
    fn test_build_remote_update_command_formats_yes_check_and_version() {
        let default_args = UpdateArgs::default();
        assert_eq!(
            build_remote_update_command(&default_args).unwrap(),
            "vignoble update --yes"
        );

        let check_args = UpdateArgs {
            check: true,
            ..Default::default()
        };
        assert_eq!(
            build_remote_update_command(&check_args).unwrap(),
            "vignoble update --yes --check"
        );

        let version_args = UpdateArgs {
            version: Some("v0.4.0".to_string()),
            ..Default::default()
        };
        assert_eq!(
            build_remote_update_command(&version_args).unwrap(),
            "vignoble update --yes v0.4.0"
        );

        let check_and_quoted_version = UpdateArgs {
            version: Some("0.4.0 rc 1".to_string()),
            check: true,
            ..Default::default()
        };
        assert_eq!(
            build_remote_update_command(&check_and_quoted_version).unwrap(),
            "vignoble update --yes --check '0.4.0 rc 1'"
        );

        let dash_version = UpdateArgs {
            version: Some("--all".to_string()),
            ..Default::default()
        };
        assert!(build_remote_update_command(&dash_version).is_err());
    }

    #[test]
    fn test_collect_unique_remote_hosts_deduplicates_shared_hosts_in_deterministic_order() {
        let mut registered = BTreeMap::new();
        registered.insert(
            "local-ui".to_string(),
            ParcelleConfig::local("/Users/dev/web-ui"),
        );
        registered.insert(
            "devbox/web-ui".to_string(),
            ParcelleConfig::remote("user@devbox", "/srv/web-ui"),
        );
        registered.insert(
            "devbox/api".to_string(),
            ParcelleConfig::remote("user@devbox", "/srv/api"),
        );
        registered.insert(
            "staging/web".to_string(),
            ParcelleConfig::remote("user@staging", "/srv/web"),
        );

        let hosts = collect_unique_remote_hosts(&registered);
        assert_eq!(
            hosts,
            vec![
                RemoteHostTarget {
                    host: "user@devbox".to_string(),
                    parcelles: vec!["devbox/api".to_string(), "devbox/web-ui".to_string()],
                },
                RemoteHostTarget {
                    host: "user@staging".to_string(),
                    parcelles: vec!["staging/web".to_string()],
                },
            ]
        );
    }
}
