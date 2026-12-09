pub mod agent_state;
pub mod completion;
pub mod parcelle;
pub mod plugin;
pub mod postinstall;
pub mod ui;

use agent_state::AgentStateCommand;
use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use cli_core::{
    config::{discover_cascading_paths, PathExpandContext},
    parcelle::{
        cwd_repo_key, load_registered_parcelles, resolve_parcelle_in_repo, ParcelleConfig,
        VIGNOBLE_APP_NAME,
    },
    ssh::{
        run_ssh_background_with_builder, shell_quote, SshCommandBuilder, SshError, SshMode,
        SshOutput,
    },
    ui::{
        agent_symbols_help_section, color_str, exit_on_cli_result, format_config_help_section,
        sync_symbols_help_section, GREEN_TICK_SYMBOL, RED_CROSS_SYMBOL,
    },
    update::{self, UpdateArgs},
};
use git_core::GitRunner;
use parcelle::{
    list::{self, ListArgs},
    plant::{self, PlantArgs},
    uproot::{self, UprootArgs},
    visit::{self, VisitArgs},
};
use plugin::PluginCommand;
use postinstall::PostinstallArgs;
use std::{collections::BTreeMap, env, ffi::OsString, path::Path, process::Command, thread};
use ui::UiArgs;

pub const VERSION: &str = cli_core::version::SUITE_VERSION;
pub const RETIRED_PARCELLE_ERROR: &str =
    "'parcelle' has been folded into 'vignoble' and 'cep'. Use 'vignoble list|plant|uproot|visit' and 'cep -P <parcelle>' (or '<parcelle>:<cep>').";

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

fn render_cep_bash_zsh_wrapper(bin_name: &str) -> String {
    format!(
        r#"{bin}() {{
  if [ "$1" = "cd" ] && [ -t 1 ]; then
    local _cep_arg _cep_eval=1 _cep_out
    for _cep_arg in "${{@:2}}"; do
      case "$_cep_arg" in
        -h|--help) _cep_eval=0; break ;;
      esac
    done
    if [ "$_cep_eval" = 1 ]; then
      _cep_out="$(command {bin} cd --shell-eval "${{@:2}}")" && eval "$_cep_out"
    else
      command {bin} "$@"
    fi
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

fn render_cep_fish_wrapper(bin_name: &str) -> String {
    format!(
        r#"function {bin}
    if test "$argv[1]" = "cd"; and isatty stdout
        set -l _cep_eval 1
        for _cep_arg in $argv[2..-1]
            switch $_cep_arg
                case -h --help
                    set _cep_eval 0
                    break
            end
        end
        if test $_cep_eval -eq 1
            set -l _cep_out (command {bin} cd --shell-eval $argv[2..-1])
            and eval (string join \n -- $_cep_out)
        else
            command {bin} $argv
        end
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
            and eval (string join \n -- $_cep_out)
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

fn render_vignoble_bash_zsh_wrapper(bin_name: &str) -> String {
    format!(
        r#"{bin}() {{
  if [ "$1" = "visit" ] && [ -t 1 ]; then
    local _v_arg _v_eval=1 _v_out
    for _v_arg in "${{@:2}}"; do
      case "$_v_arg" in
        -h|--help|--print-path|--no-cd) _v_eval=0; break ;;
      esac
    done
    if [ "$_v_eval" = 1 ]; then
      _v_out="$(command {bin} visit --shell-eval "${{@:2}}")" && eval "$_v_out"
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

fn render_vignoble_fish_wrapper(bin_name: &str) -> String {
    format!(
        r#"function {bin}
    if test "$argv[1]" = "visit"; and isatty stdout
        set -l _v_eval 1
        for _v_arg in $argv[2..-1]
            switch $_v_arg
                case -h --help --print-path --no-cd
                    set _v_eval 0
                    break
            end
        end
        if test $_v_eval -eq 1
            set -l _v_out (command {bin} visit --shell-eval $argv[2..-1])
            and eval (string join \n -- $_v_out)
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

/// Render the shell wrapper functions for `cep` and `vignoble` in the target shell.
pub fn render_shell_init(shell: Shell, with_completion: bool) -> String {
    let cep_bins = ["cep", "cep-dev", "cep-debug"];
    let vignoble_bins = ["vignoble", "vignoble-dev", "vignoble-debug"];
    let wrapper = match shell {
        Shell::Bash | Shell::Zsh => cep_bins
            .iter()
            .map(|b| render_cep_bash_zsh_wrapper(b))
            .chain(
                vignoble_bins
                    .iter()
                    .map(|b| render_vignoble_bash_zsh_wrapper(b)),
            )
            .collect::<Vec<_>>()
            .join("\n"),
        Shell::Fish => cep_bins
            .iter()
            .map(|b| render_cep_fish_wrapper(b))
            .chain(
                vignoble_bins
                    .iter()
                    .map(|b| render_vignoble_fish_wrapper(b)),
            )
            .collect::<Vec<_>>()
            .join("\n"),
    };

    if !with_completion {
        return wrapper;
    }

    format!("{}\n\n{}", wrapper, completion::render_completions(shell))
}

fn config_help_section() -> String {
    let cwd = env::current_dir().unwrap_or_default();
    let main_repo_root = GitRunner::new(&cwd, false).main_repo_root().ok();
    let active_paths = discover_cascading_paths(VIGNOBLE_APP_NAME, &cwd, main_repo_root.as_deref());
    format_config_help_section(&active_paths, true)
}

const COMMAND_GROUPS: &[(&str, &[&str])] = &[
    (
        "Parcelle Registry & Navigation:",
        &["list", "plant", "uproot", "visit"],
    ),
    (
        "Suite & Agent Management:",
        &[
            "ui",
            "plugin",
            "update",
            "shell-init",
            "postinstall",
            "help",
        ],
    ),
];

fn grouped_commands_help() -> String {
    let cmd = <Commands as clap::Subcommand>::augment_subcommands(clap::Command::new("vignoble"));
    COMMAND_GROUPS
        .iter()
        .map(|(heading, names)| {
            let mut section = color_str(heading, "bold");
            for &name in *names {
                let sub = cmd.find_subcommand(name);
                let about = sub
                    .and_then(|s| s.get_about())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| {
                        if name == "help" {
                            "Print this message or the help of the given subcommand(s)".to_string()
                        } else {
                            String::new()
                        }
                    });
                let aliases: Vec<&str> = sub
                    .map(|s| s.get_visible_aliases().collect())
                    .unwrap_or_default();
                let alias_suffix = match aliases.as_slice() {
                    [] => String::new(),
                    [single] => format!(" [alias: {}]", single),
                    many => format!(" [aliases: {}]", many.join(", ")),
                };
                section.push_str(&format!(
                    "\n  {:<12} {}{}",
                    color_str(name, "cyan"),
                    about,
                    alias_suffix
                ));
            }
            section
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn colored_after_help() -> String {
    let bin_name = "vignoble";

    format!(
        "{}\n\n\
         {}\n\n\
         Parcelle name resolution precedence:\n\
         \x20 1. Exact full-name match (e.g. 'web-ui' or 'devbox/web-ui')\n\
         \x20 2. Unambiguous repository suffix match ('<host>/<query>')\n\
         \x20 3. Host-key match ('<host>' or 'host_alias', picking the current repository on multi-repo hosts and warning on single-repo mismatch)\n\
         \x20 4. Unambiguous name-prefix match ('<query>/<repo>')\n\
         \x20 5. Remote '[user@]host:path' match or local filesystem path match ('.', '~/...', etc.)\n\n\
         More usage examples:\n\n\
         \x20 # List all ceps and worker status across local and remote parcelles\n\
         \x20 {bin_name}\n\
         \x20 {bin_name} --short\n\
         \x20 {bin_name} --watch --short\n\
         \x20 {bin_name} --attention\n\
         \x20 {bin_name} --unread\n\
         \x20 {bin_name} --status blocked,waiting,needs-fix -f feature:auth\n\
         \x20 {bin_name} list --by host\n\
         \x20 {bin_name} list --by repo\n\
         \x20 {bin_name} list --json\n\n\
         \x20 # Filter inventory by parcelle, host key, or repository key\n\
         \x20 {bin_name} list web-ui\n\
         \x20 {bin_name} list --host devbox\n\
         \x20 {bin_name} list --repo github.com/owner/web-ui\n\n\
         \x20 # Register the current Git repository in ~/.config/vignoble/parcelles.toml\n\
         \x20 {bin_name} plant .\n\n\
         \x20 # Register a remote SSH repository and push ~/.config/vignoble/repos/<repo>.toml\n\
         \x20 {bin_name} plant --use-main --sync-config user@devbox:~/projects/web-ui\n\n\
         \x20 # Backfill missing repository keys or overwrite a stale key from 'origin'\n\
         \x20 {bin_name} plant --refresh --all\n\
         \x20 {bin_name} plant --refresh --force devbox/web-ui\n\n\
         \x20 # Visit a local or remote parcelle or cep (requires `eval \"$({bin_name} shell-init)\"`)\n\
         \x20 {bin_name} visit web-ui:syrah\n\
         \x20 {bin_name} visit --claim --create devbox/web-ui\n\n\
         \x20 # Remove a registered parcelle from ~/.config/vignoble/parcelles.toml (defaults to '.')\n\
         \x20 {bin_name} uproot\n\
         \x20 {bin_name} uproot web-ui\n\n\
         \x20 # Update vignoble locally, on one remote machine by host key, or across all remote hosts\n\
         \x20 {bin_name} update\n\
         \x20 {bin_name} update --host devbox\n\
         \x20 {bin_name} update --all\n\n\
         {}",
        sync_symbols_help_section(),
        agent_symbols_help_section(),
        config_help_section(),
        bin_name = bin_name,
    )
}

fn top_level_help_template() -> String {
    format!(
        "{{about-with-newline}}\n\
         {{usage-heading}} {{usage}}\n\n\
         {}\n\n\
         {}\n{{options}}\n\n\
         {{after-help}}",
        grouped_commands_help(),
        color_str("Options:", "bold"),
    )
}

#[derive(Parser, Debug)]
#[command(
    name = "vignoble",
    version = VERSION,
    about = "Manage the vignoble git workflow suite (vignoble, sarment, cep, saisonnier) and registered parcelles",
    help_template = top_level_help_template(),
    after_help = colored_after_help()
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    #[command(flatten)]
    pub list_flags: saisonnier::commands::list::TopLevelListFlags,

    /// Filter tasks and runs by label (e.g. key:value, key:v1,v2, key, -key, -key:v1,v2)
    #[arg(
        short = 'f',
        long = "filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub filter: Vec<String>,

    /// Maximum number of recent runs to display per parcelle
    #[arg(short = 'n', long = "limit", value_name = "LIMIT")]
    pub limit: Option<usize>,

    /// Show all recent runs per parcelle (ignores --limit)
    #[arg(short = 'a', long = "all")]
    pub all: bool,

    /// Turn on debug output
    #[arg(long = "debug", env = "VIGNOBLE_DEBUG", global = true)]
    pub debug: bool,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// List ceps and worker status across local and remote parcelles (default)
    #[command(visible_alias = "ls")]
    List(ListArgs),

    /// Register a repository in ~/.config/vignoble/parcelles.toml or refresh repository keys
    Plant(PlantArgs),

    /// Remove a registered parcelle from ~/.config/vignoble/parcelles.toml
    #[command(visible_alias = "rm")]
    Uproot(UprootArgs),

    /// Visit a parcelle or cep worktree (cd locally or open an interactive SSH + tmux session remotely)
    Visit(VisitArgs),

    /// Update vignoble locally or on registered remote parcelles over SSH
    Update(UpdateArgs),

    /// Ensure suite CLI links (sarment, cep, saisonnier) exist, backfill missing parcelle repository keys, and refresh installed agent plugins
    Postinstall(PostinstallArgs),

    /// Output shell integration wrappers for vignoble and cep and optional tab completions
    ShellInit {
        /// Target shell (auto-detected from $SHELL when omitted)
        #[arg(long, value_enum)]
        shell: Option<Shell>,

        /// Include shell tab completions for vignoble, sarment, cep, and saisonnier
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

    /// Run suite subtools (sarment, cep, saisonnier) directly via vignoble
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

pub use cli_core::version::invoked_tool_name;

fn exit_retired_parcelle() -> ! {
    eprintln!(
        "{}",
        color_str(&format!("Error: {}", RETIRED_PARCELLE_ERROR), "red")
    );
    std::process::exit(1);
}

fn main() {
    let args: Vec<OsString> = env::args_os().collect();
    if let Some(raw_input) = cli_core::parcelle::try_parse_internal_complete_parcelles(&args) {
        cli_core::parcelle::execute_complete_parcelles(&raw_input);
        std::process::exit(0);
    }
    if let Some(complete_args) = saisonnier::try_parse_internal_complete_labels(&args) {
        let _ = saisonnier::execute_complete_labels(&complete_args);
        std::process::exit(0);
    }
    if let Some(first) = args.first() {
        match invoked_tool_name(Path::new(first)) {
            Some("sarment") => sarment::main_from_args(args),
            Some("cep") => cep::main_from_args(args),
            Some("saisonnier") => saisonnier::main_from_args(args),
            Some("parcelle") => exit_retired_parcelle(),
            _ => {}
        }
    }

    if let Some(second) = args.get(1).and_then(|s| s.to_str()) {
        match second {
            "sarment" => sarment::main_from_args(args[1..].to_vec()),
            "cep" => cep::main_from_args(args[1..].to_vec()),
            "saisonnier" => saisonnier::main_from_args(args[1..].to_vec()),
            "parcelle" => exit_retired_parcelle(),
            _ => {}
        }
    }

    let cli = Cli::parse_from(args);
    let debug = cli.debug;
    exit_on_cli_result(run(cli), debug);
}

impl Commands {
    fn subcommand_display_name(&self) -> String {
        match self {
            Commands::List(_) => "list".to_string(),
            Commands::Plant(_) => "plant".to_string(),
            Commands::Uproot(_) => "uproot".to_string(),
            Commands::Visit(_) => "visit".to_string(),
            Commands::Update(_) => "update".to_string(),
            Commands::Postinstall(_) => "postinstall".to_string(),
            Commands::ShellInit { .. } => "shell-init".to_string(),
            Commands::Plugin { .. } => "plugin".to_string(),
            Commands::Ui(_) => "ui".to_string(),
            Commands::AgentState { .. } => "agent-state".to_string(),
            Commands::Api(_) => "api".to_string(),
            Commands::External(args) => args
                .first()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "external".to_string()),
        }
    }

    fn apply_top_level_list_flags(
        &mut self,
        top: saisonnier::commands::list::TopLevelListFlags,
        filter: Vec<String>,
        limit: Option<usize>,
        all: bool,
    ) -> Result<()> {
        let first_used = top.first_used_flag().or_else(|| {
            [
                (!filter.is_empty(), "--filter"),
                (limit.is_some(), "--limit"),
                (all, "--all"),
            ]
            .into_iter()
            .find_map(|(used, name)| used.then_some(name))
        });
        let Some(flag_name) = first_used else {
            if let Commands::List(args) = self {
                args.validate()?;
            }
            return Ok(());
        };
        match self {
            Commands::List(args) => {
                args.merge_top_level(top, filter, limit, all);
                args.validate()
            }
            other => anyhow::bail!(
                "'{}' cannot be used with 'vignoble {}'",
                flag_name,
                other.subcommand_display_name()
            ),
        }
    }
}

impl Cli {
    pub fn into_resolved_command(self) -> Result<(bool, Commands)> {
        let mut command = self
            .command
            .unwrap_or_else(|| Commands::List(ListArgs::default()));
        command.apply_top_level_list_flags(self.list_flags, self.filter, self.limit, self.all)?;
        Ok((self.debug, command))
    }
}

fn run(cli: Cli) -> Result<()> {
    let (debug, command) = cli.into_resolved_command()?;
    match command {
        Commands::List(ref args) => list::execute(args, debug),
        Commands::Plant(ref args) => plant::execute(args, debug),
        Commands::Uproot(ref args) => uproot::execute(args),
        Commands::Visit(ref args) => visit::execute(args, debug),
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
        Commands::Ui(ref args) => ui::execute(args, debug),
        Commands::AgentState { ref command } => agent_state::execute(command),
        Commands::Api(ref args) => ui::execute_api(args, debug),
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
                "parcelle" => anyhow::bail!("{}", RETIRED_PARCELLE_ERROR),
                other => anyhow::bail!(
                    "Unknown command '{}'. Available suite tools: sarment, cep, saisonnier",
                    other
                ),
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteHostTarget {
    pub host_key: String,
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

/// Group remote parcelles by host key in BTreeMap order. Keep the first literal SSH host for each group.
pub fn collect_unique_remote_hosts(
    registered: &BTreeMap<String, ParcelleConfig>,
) -> Vec<RemoteHostTarget> {
    let mut targets: Vec<RemoteHostTarget> = Vec::new();
    for (name, cfg) in registered {
        let Some(host) = cfg.host.as_deref().map(str::trim).filter(|h| !h.is_empty()) else {
            continue;
        };
        let host_key = cfg.host_key();
        if let Some(existing) = targets.iter_mut().find(|t| t.host_key == host_key.as_str()) {
            existing.parcelles.push(name.clone());
        } else {
            targets.push(RemoteHostTarget {
                host_key: host_key.as_str().to_string(),
                host: host.to_string(),
                parcelles: vec![name.clone()],
            });
        }
    }
    targets
}

/// Run a remote `vignoble update` command on `target` over SSH with optional SSH overrides.
pub fn update_remote_host_with_ssh(
    target: &RemoteHostTarget,
    args: &UpdateArgs,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> std::result::Result<SshOutput, SshError> {
    let remote_cmd = build_remote_update_command(args).map_err(|err| SshError::CommandFailed {
        host: target.host.clone(),
        exit_code: None,
        stderr: err.to_string(),
    })?;
    let mut builder = SshCommandBuilder::new(&target.host, remote_cmd).mode(SshMode::Background);
    if let Some(prog) = ssh_program {
        builder = builder.ssh_program(prog);
    }
    if let Some(dir) = control_dir {
        builder = builder.control_dir(dir);
    }
    let first_parcelle = target.parcelles.first().map(String::as_str);
    let output = run_ssh_background_with_builder(&builder, first_parcelle, None)?;
    if !output.status.success() {
        return Err(ssh_command_failed(&target.host, &output));
    }
    Ok(output)
}

/// Run a remote `vignoble update` command on `target` over SSH.
pub fn update_remote_host(
    target: &RemoteHostTarget,
    args: &UpdateArgs,
) -> std::result::Result<SshOutput, SshError> {
    update_remote_host_with_ssh(target, args, None, None)
}

/// Execute `vignoble update` with explicit path expansion, working directory, and SSH overrides.
pub fn execute_update_with_context(
    args: &UpdateArgs,
    expand_ctx: &PathExpandContext,
    cwd: Option<&Path>,
    ssh_program: Option<&Path>,
    control_dir: Option<&Path>,
) -> Result<()> {
    if let Some(ref query) = args.parcelle {
        let registered = load_registered_parcelles(expand_ctx)?;
        let cwd_repo = cwd.and_then(|dir| cwd_repo_key(&registered, dir, Some(expand_ctx), false));
        let resolution =
            resolve_parcelle_in_repo(&registered, query, cwd, Some(expand_ctx), cwd_repo.as_ref())?;
        if let Some(ref warning) = resolution.warning {
            eprintln!("{warning}");
        }
        let (resolved_name, cfg) = (resolution.name, resolution.config);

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
        let _ = build_remote_update_command(args)?;
        let target = RemoteHostTarget {
            host_key: cfg.host_key().as_str().to_string(),
            host: host.to_string(),
            parcelles: vec![resolved_name.to_string()],
        };
        let output = update_remote_host_with_ssh(&target, args, ssh_program, control_dir)?;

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

    if let Some(ref raw_host) = args.host {
        let requested_host = raw_host.trim();
        if requested_host.is_empty() {
            anyhow::bail!("Invalid host key: value cannot be empty.");
        }
        let registered = load_registered_parcelles(expand_ctx)?;
        let targets = collect_unique_remote_hosts(&registered);
        let Some(target) = targets.iter().find(|t| t.host_key == requested_host) else {
            if targets.is_empty() {
                anyhow::bail!("Unknown host '{requested_host}'. No remote hosts are registered.");
            }
            let known: Vec<&str> = targets.iter().map(|t| t.host_key.as_str()).collect();
            anyhow::bail!(
                "Unknown host '{requested_host}'. Known hosts: {}",
                known.join(", ")
            );
        };

        let _ = build_remote_update_command(args)?;
        let output = update_remote_host_with_ssh(target, args, ssh_program, control_dir)?;
        let parcelles_label = target.parcelles.join(", ");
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
        return Ok(());
    }

    if args.all {
        let registered = load_registered_parcelles(expand_ctx)?;
        let targets = collect_unique_remote_hosts(&registered);
        if targets.is_empty() {
            println!("No remote parcelles registered.");
            return Ok(());
        }

        let _ = build_remote_update_command(args)?;
        let results: Vec<_> = thread::scope(|s| {
            let handles: Vec<_> = targets
                .iter()
                .map(|target| {
                    s.spawn(move || {
                        update_remote_host_with_ssh(target, args, ssh_program, control_dir)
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
                Ok(output) => {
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

fn execute_update(args: &UpdateArgs) -> Result<()> {
    let cwd = env::current_dir().ok();
    let expand_ctx = PathExpandContext::from_env()?;
    execute_update_with_context(args, &expand_ctx, cwd.as_deref(), None, None)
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
    use crate::parcelle::list::ListGroupBy;
    use clap::CommandFactory;

    #[test]
    fn test_cli_debug_assert_and_subcommands() {
        Cli::command().debug_assert();

        let bare = Cli::try_parse_from(["vignoble"]).unwrap();
        assert!(bare.command.is_none());
        assert!(!bare.debug);

        let ls_filtered = Cli::try_parse_from(["vignoble", "ls", "web-ui", "--json"]).unwrap();
        match ls_filtered.command {
            Some(Commands::List(args)) => {
                assert_eq!(args.parcelle.as_deref(), Some("web-ui"));
                assert_eq!(args.by, None);
                assert_eq!(args.host, None);
                assert_eq!(args.repo, None);
                assert!(args.json);
            }
            other => panic!("expected List via ls alias, got {:?}", other),
        }

        let ls_by_host =
            Cli::try_parse_from(["vignoble", "list", "--by", "host", "--host", "devbox"]).unwrap();
        match ls_by_host.command {
            Some(Commands::List(args)) => {
                assert_eq!(args.by, Some(ListGroupBy::Host));
                assert_eq!(args.host.as_deref(), Some("devbox"));
                assert_eq!(args.repo, None);
            }
            other => panic!("expected List with --by host, got {:?}", other),
        }

        let ls_by_repo = Cli::try_parse_from([
            "vignoble",
            "list",
            "--by",
            "repo",
            "--repo",
            "github.com/DataDog/web-ui",
        ])
        .unwrap();
        match ls_by_repo.command {
            Some(Commands::List(args)) => {
                assert_eq!(args.by, Some(ListGroupBy::Repo));
                assert_eq!(args.repo.as_deref(), Some("github.com/DataDog/web-ui"));
                assert_eq!(args.host, None);
            }
            other => panic!("expected List with --by repo, got {:?}", other),
        }

        assert!(Cli::try_parse_from(["vignoble", "list", "--by", "invalid"]).is_err());

        let plant_default = Cli::try_parse_from(["vignoble", "plant"]).unwrap();
        match plant_default.command {
            Some(Commands::Plant(args)) => {
                assert_eq!(args.target.as_deref(), Some("."));
                assert!(!args.refresh);
                assert!(!args.all);
                assert!(!args.force);
            }
            other => panic!("expected Plant, got {:?}", other),
        }

        let plant_named = Cli::try_parse_from([
            "vignoble",
            "plant",
            "--name",
            "work/web-ui",
            "--sync-config",
            "-y",
            "user@devbox:repos/web-ui",
        ])
        .unwrap();
        match plant_named.command {
            Some(Commands::Plant(args)) => {
                assert_eq!(args.target.as_deref(), Some("user@devbox:repos/web-ui"));
                assert_eq!(args.name.as_deref(), Some("work/web-ui"));
                assert!(args.sync_config);
                assert!(args.yes);
                assert!(!args.refresh);
            }
            other => panic!("expected Plant, got {:?}", other),
        }

        let plant_refresh_single =
            Cli::try_parse_from(["vignoble", "plant", "--refresh", "devbox/api"]).unwrap();
        match plant_refresh_single.command {
            Some(Commands::Plant(args)) => {
                assert!(args.refresh);
                assert!(!args.all);
                assert!(!args.force);
                assert_eq!(args.target.as_deref(), Some("devbox/api"));
            }
            other => panic!("expected Plant --refresh, got {:?}", other),
        }

        let plant_refresh_all_force =
            Cli::try_parse_from(["vignoble", "plant", "--refresh", "--all", "--force"]).unwrap();
        match plant_refresh_all_force.command {
            Some(Commands::Plant(args)) => {
                assert!(args.refresh);
                assert!(args.all);
                assert!(args.force);
                assert!(args.target.is_none());
            }
            other => panic!("expected Plant --refresh --all --force, got {:?}", other),
        }

        for invalid_plant in [
            &["vignoble", "plant", "--refresh"][..],
            &["vignoble", "plant", "--refresh", "--all", "devbox/api"][..],
            &["vignoble", "plant", "--all"][..],
            &["vignoble", "plant", "--force"][..],
            &["vignoble", "plant", ".", "--force"][..],
            &[
                "vignoble",
                "plant",
                "--refresh",
                "--name",
                "foo",
                "devbox/api",
            ][..],
            &["vignoble", "plant", "--refresh", "--sync-config", "--all"][..],
            &["vignoble", "plant", "--refresh", "--use-main", "--all"][..],
            &["vignoble", "plant", "--refresh", "--no-use-main", "--all"][..],
        ] {
            assert!(
                Cli::try_parse_from(invalid_plant).is_err(),
                "expected clap to reject {:?}",
                invalid_plant
            );
        }

        let uproot_rm = Cli::try_parse_from(["vignoble", "rm", "web-ui"]).unwrap();
        match uproot_rm.command {
            Some(Commands::Uproot(args)) => assert_eq!(args.parcelle, "web-ui"),
            other => panic!("expected Uproot via rm alias, got {:?}", other),
        }

        let visit_cmd = Cli::try_parse_from([
            "vignoble",
            "visit",
            "--claim",
            "--create",
            "--shell-eval",
            "devbox/web-ui:syrah",
        ])
        .unwrap();
        match visit_cmd.command {
            Some(Commands::Visit(args)) => {
                assert_eq!(args.target, "devbox/web-ui:syrah");
                assert!(args.claim);
                assert!(args.create);
                assert!(args.shell_eval);
            }
            other => panic!("expected Visit, got {:?}", other),
        }

        let update_host =
            Cli::try_parse_from(["vignoble", "update", "--host", "devbox", "--check", "0.4.0"])
                .unwrap();
        match update_host.command {
            Some(Commands::Update(args)) => {
                assert_eq!(args.host.as_deref(), Some("devbox"));
                assert_eq!(args.parcelle, None);
                assert!(!args.all);
                assert!(args.check);
                assert_eq!(args.version.as_deref(), Some("0.4.0"));
            }
            other => panic!("expected Update with --host, got {:?}", other),
        }

        let debug_ui = Cli::try_parse_from(["vignoble", "--debug", "ui", "--no-open"]).unwrap();
        assert!(debug_ui.debug);
        assert!(matches!(debug_ui.command, Some(Commands::Ui(_))));

        let api_debug =
            Cli::try_parse_from(["vignoble", "api", "--debug", "GET", "/api/state"]).unwrap();
        assert!(api_debug.debug);
        assert!(matches!(api_debug.command, Some(Commands::Api(_))));

        let error_cases: &[&[&str]] = &[
            &["vignoble", "list", "--watch", "--json"],
            &["vignoble", "list", "-w", "--json"],
            &["vignoble", "list", "--watch-interval", "5", "--json"],
            &["vignoble", "list", "--short", "--json"],
            &["vignoble", "list", "-s", "--json"],
            &["vignoble", "list", "--watch-interval", "0"],
            &["vignoble", "--watch-interval", "0"],
            &["vignoble", "-w", "list", "--json"],
            &["vignoble", "--watch-interval", "5", "list", "--json"],
            &["vignoble", "-s", "list", "--json"],
            &["vignoble", "-s", "cep"],
            &["vignoble", "-w", "saisonnier"],
            &["vignoble", "--attention", "sarment"],
            &["vignoble", "-w", "ui"],
            &["vignoble", "ui", "-w"],
            &["vignoble", "-n", "5", "ui"],
            &["vignoble", "-a", "plant"],
            &["vignoble", "-f", "feature:auth", "visit", "web-ui"],
            &["vignoble", "--status", "running", "update"],
            &["vignoble", "--unread", "uproot", "web-ui"],
            &["vignoble", "--watch-interval", "5", "shell-init"],
        ];
        for argv in error_cases {
            let res = Cli::try_parse_from(*argv)
                .map_err(anyhow::Error::from)
                .and_then(|cli| cli.into_resolved_command());
            assert!(res.is_err(), "expected error for {argv:?}, got {res:?}");
        }

        let (_, bare_default_cmd) = Cli::try_parse_from(["vignoble", "-s"])
            .unwrap()
            .into_resolved_command()
            .unwrap();
        let Commands::List(d_args) = bare_default_cmd else {
            panic!("expected Commands::List");
        };
        assert!(d_args.short && d_args.limit == 20 && !d_args.all);

        let (_, bare_forwarded) = Cli::try_parse_from([
            "vignoble",
            "-s",
            "-w",
            "--watch-interval",
            "4",
            "--status",
            "blocked,needs-fix",
            "--needs-attention",
            "-u",
            "-f",
            "feature:auth",
            "-n",
            "5",
            "-a",
        ])
        .unwrap()
        .into_resolved_command()
        .unwrap();
        let Commands::List(args) = bare_forwarded else {
            panic!("expected Commands::List");
        };
        assert!(args.short && args.watch && args.attention && args.unread && args.all);
        assert_eq!(args.watch_interval, Some(4));
        assert_eq!(
            args.status,
            vec![list::StatusFilter::Blocked, list::StatusFilter::NeedsFix]
        );
        assert_eq!(args.filter, vec!["feature:auth"]);
        assert_eq!(args.limit, 5);

        let (_, ls_forwarded) = Cli::try_parse_from([
            "vignoble",
            "ls",
            "--attention",
            "--status",
            "no-changes",
            "-n",
            "10",
        ])
        .unwrap()
        .into_resolved_command()
        .unwrap();
        let Commands::List(ls_args) = ls_forwarded else {
            panic!("expected Commands::List via ls alias");
        };
        assert!(ls_args.attention && ls_args.limit == 10);
        assert_eq!(ls_args.status, vec![list::StatusFilter::NoChanges]);
    }

    #[test]
    fn test_grouped_commands_help_covers_all_visible_subcommands() {
        let rendered = grouped_commands_help();
        let grouped_names: Vec<&str> = COMMAND_GROUPS
            .iter()
            .flat_map(|(_, names)| names.iter().copied())
            .collect();

        let cmd = Cli::command();
        for sub in cmd.get_subcommands() {
            let name = sub.get_name();
            if sub.is_hide_set() {
                assert!(
                    !grouped_names.contains(&name),
                    "hidden subcommand '{}' should not be in COMMAND_GROUPS",
                    name
                );
                if let Some(about) = sub.get_about() {
                    assert!(!rendered.contains(&about.to_string()));
                }
                continue;
            }
            assert!(
                grouped_names.contains(&name),
                "visible subcommand '{}' missing from COMMAND_GROUPS",
                name
            );
            let about = sub
                .get_about()
                .expect("visible subcommand must have about text")
                .to_string();
            assert!(
                rendered.contains(&about),
                "grouped_commands_help missing about text for '{}': {}",
                name,
                about
            );
            let aliases: Vec<&str> = sub.get_visible_aliases().collect();
            match aliases.as_slice() {
                [] => {}
                [single] => assert!(rendered.contains(&format!("[alias: {}]", single))),
                many => assert!(rendered.contains(&format!("[aliases: {}]", many.join(", ")))),
            }
        }
        for (idx, &name) in grouped_names.iter().enumerate() {
            assert!(
                !grouped_names[..idx].contains(&name),
                "duplicate subcommand '{}' in COMMAND_GROUPS",
                name
            );
            if name != "help" {
                assert!(
                    cmd.find_subcommand(name).is_some(),
                    "COMMAND_GROUPS entry '{}' does not exist on Cli",
                    name
                );
            }
        }
        assert!(grouped_names.contains(&"help"));
        assert!(rendered.contains("Print this message or the help of the given subcommand(s)"));

        let after_help = colored_after_help();
        for flag in ["--watch", "--short", "--attention", "--unread", "--status"] {
            assert!(
                after_help.contains(flag),
                "colored_after_help missing {flag}"
            );
        }
    }

    #[test]
    fn test_render_shell_init_bash() {
        let out = render_shell_init(Shell::Bash, false);
        assert!(out.contains("cep() {"));
        assert!(out.contains(r#"if [ "$1" = "cd" ] && [ -t 1 ]; then"#));
        assert!(out
            .contains(r#"_cep_out="$(command cep cd --shell-eval "${@:2}")" && eval "$_cep_out""#));
        assert!(out.contains(r#"elif [ "$1" = "claim" ] && [ -t 1 ]; then"#));
        assert!(out.contains(r#"-h|--help|--print-path|--no-cd"#));
        assert!(out.contains(
            r#"_cep_out="$(command cep claim --shell-eval "${@:2}")" && eval "$_cep_out""#
        ));
        assert!(out.contains(r#"command cep "$@""#));

        for bin in ["vignoble", "vignoble-dev", "vignoble-debug"] {
            assert!(out.contains(&format!("{bin}() {{")));
            assert!(out.contains(&format!(
                r#"_v_out="$(command {bin} visit --shell-eval "${{@:2}}")" && eval "$_v_out""#
            )));
            assert!(out.contains(&format!(r#"command {bin} "$@""#)));
        }

        assert!(!out.contains("parcelle()"));
        assert!(!out.contains("parcelle-dev()"));
        assert!(!out.contains("parcelle-debug()"));
    }

    #[test]
    fn test_render_shell_init_zsh() {
        let out = render_shell_init(Shell::Zsh, false);
        assert!(out.contains("cep() {"));
        assert!(out
            .contains(r#"_cep_out="$(command cep cd --shell-eval "${@:2}")" && eval "$_cep_out""#));
        assert!(out.contains(r#"elif [ "$1" = "claim" ] && [ -t 1 ]; then"#));
        assert!(out.contains(r#"command cep "$@""#));

        for bin in ["vignoble", "vignoble-dev", "vignoble-debug"] {
            assert!(out.contains(&format!("{bin}() {{")));
            assert!(out.contains(&format!(
                r#"_v_out="$(command {bin} visit --shell-eval "${{@:2}}")" && eval "$_v_out""#
            )));
            assert!(out.contains(&format!(r#"command {bin} "$@""#)));
        }

        assert!(!out.contains("parcelle()"));
    }

    #[test]
    fn test_render_shell_init_fish() {
        let out = render_shell_init(Shell::Fish, false);
        assert!(out.contains("function cep"));
        assert!(out.contains(r#"if test "$argv[1]" = "cd"; and isatty stdout"#));
        assert!(out.contains("set -l _cep_out (command cep cd --shell-eval $argv[2..-1])"));
        assert!(out.contains("and eval (string join \\n -- $_cep_out)"));
        assert!(out.contains(r#"else if test "$argv[1]" = "claim"; and isatty stdout"#));
        assert!(out.contains("case -h --help --print-path --no-cd"));
        assert!(out.contains("set -l _cep_out (command cep claim --shell-eval $argv[2..-1])"));
        assert!(out.contains("command cep $argv"));

        for bin in ["vignoble", "vignoble-dev", "vignoble-debug"] {
            assert!(out.contains(&format!("function {bin}")));
            assert!(out.contains(&format!(
                "set -l _v_out (command {bin} visit --shell-eval $argv[2..-1])"
            )));
            assert!(out.contains("and eval (string join \\n -- $_v_out)"));
            assert!(out.contains(&format!("command {bin} $argv")));
        }

        assert!(!out.contains("function parcelle"));
    }

    #[test]
    fn test_render_shell_init_with_completion_includes_four_suite_tools() {
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let out = render_shell_init(shell, true);
            assert!(out.contains("vignoble"));
            assert!(out.contains("sarment"));
            assert!(out.contains("cep"));
            assert!(out.contains("saisonnier"));
            assert!(out.contains("visit"));
            assert!(out.contains("uproot"));
            assert!(out.contains("filter"));
            assert!(!out.contains("_parcelle()"));
            assert!(!out.contains("compdef _parcelle"));
            assert!(!out.contains("-c parcelle "));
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
            "a/svc".to_string(),
            ParcelleConfig {
                host: Some("user@10.0.0.5".to_string()),
                path: "/srv/a".to_string(),
                repo: None,
                host_alias: Some("box".to_string()),
            },
        );
        registered.insert(
            "b/svc".to_string(),
            ParcelleConfig {
                host: Some("box.internal".to_string()),
                path: "/srv/b".to_string(),
                repo: None,
                host_alias: Some("box".to_string()),
            },
        );
        registered.insert(
            "devbox/web-ui".to_string(),
            ParcelleConfig::remote("devbox", "/srv/web-ui"),
        );
        registered.insert(
            "devbox/api".to_string(),
            ParcelleConfig::remote("user@devbox.corp", "/srv/api"),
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
                    host_key: "box".to_string(),
                    host: "user@10.0.0.5".to_string(),
                    parcelles: vec!["a/svc".to_string(), "b/svc".to_string()],
                },
                RemoteHostTarget {
                    host_key: "devbox".to_string(),
                    host: "user@devbox.corp".to_string(),
                    parcelles: vec!["devbox/api".to_string(), "devbox/web-ui".to_string()],
                },
                RemoteHostTarget {
                    host_key: "staging".to_string(),
                    host: "user@staging".to_string(),
                    parcelles: vec!["staging/web".to_string()],
                },
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_execute_update_with_context_host_filter_and_unknown_host_error() {
        use cli_core::parcelle::{default_parcelles_toml_path, upsert_parcelle_in_toml_file};
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use tempfile::tempdir;

        let tmp = tempdir().unwrap();
        let home_dir = tmp.path().join("home");
        let control_dir = tmp.path().join("ssh-ctrl");
        fs::create_dir_all(&home_dir).unwrap();
        fs::create_dir_all(&control_dir).unwrap();
        fs::set_permissions(&control_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let expand_ctx = PathExpandContext::for_home(&home_dir);
        let parcelles_path = default_parcelles_toml_path(&expand_ctx);

        let ssh_log = tmp.path().join("ssh.log");
        let fake_ssh = tmp.path().join("fake-ssh.sh");
        fs::write(
            &fake_ssh,
            format!(
                "#!/bin/sh\n\
                 host=\"\"\n\
                 prev=\"\"\n\
                 for arg in \"$@\"; do\n\
                   host=\"$prev\"\n\
                   prev=\"$arg\"\n\
                 done\n\
                 remote_cmd=\"$prev\"\n\
                 printf '%s|%s\\n' \"$host\" \"$remote_cmd\" >> \"{log}\"\n\
                 echo \"updated $host\"\n",
                log = ssh_log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_ssh, fs::Permissions::from_mode(0o755)).unwrap();

        let empty_err = execute_update_with_context(
            &UpdateArgs {
                host: Some("   ".to_string()),
                check: true,
                ..Default::default()
            },
            &expand_ctx,
            Some(tmp.path()),
            Some(&fake_ssh),
            Some(&control_dir),
        )
        .unwrap_err()
        .to_string();
        assert!(empty_err.contains("Invalid host key"));
        assert!(!ssh_log.exists());

        let no_hosts_err = execute_update_with_context(
            &UpdateArgs {
                host: Some("nope".to_string()),
                check: true,
                ..Default::default()
            },
            &expand_ctx,
            Some(tmp.path()),
            Some(&fake_ssh),
            Some(&control_dir),
        )
        .unwrap_err()
        .to_string();
        assert!(
            no_hosts_err.contains("Unknown host 'nope'")
                && no_hosts_err.contains("No remote hosts are registered"),
            "unexpected error when no remote hosts exist: {no_hosts_err}"
        );
        assert!(!ssh_log.exists());

        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "devbox/web-ui",
            &ParcelleConfig::remote("devbox", "/srv/web-ui"),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "devbox/api",
            &ParcelleConfig::remote("user@devbox.corp", "/srv/api"),
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "a/svc",
            &ParcelleConfig {
                host: Some("user@10.0.0.5".to_string()),
                path: "/srv/a".to_string(),
                repo: None,
                host_alias: Some("box".to_string()),
            },
        )
        .unwrap();
        upsert_parcelle_in_toml_file(
            &parcelles_path,
            "b/svc",
            &ParcelleConfig {
                host: Some("box.internal".to_string()),
                path: "/srv/b".to_string(),
                repo: None,
                host_alias: Some("box".to_string()),
            },
        )
        .unwrap();

        let unknown_err = execute_update_with_context(
            &UpdateArgs {
                host: Some("nope".to_string()),
                check: true,
                ..Default::default()
            },
            &expand_ctx,
            Some(tmp.path()),
            Some(&fake_ssh),
            Some(&control_dir),
        )
        .unwrap_err()
        .to_string();
        assert!(
            unknown_err.contains("Unknown host 'nope'")
                && unknown_err.contains("Known hosts: box, devbox"),
            "unexpected unknown host error: {unknown_err}"
        );
        assert!(
            !ssh_log.exists(),
            "SSH must not be invoked when --host does not match a known host key"
        );

        execute_update_with_context(
            &UpdateArgs {
                host: Some("devbox".to_string()),
                check: true,
                ..Default::default()
            },
            &expand_ctx,
            Some(tmp.path()),
            Some(&fake_ssh),
            Some(&control_dir),
        )
        .unwrap();

        let logged = fs::read_to_string(&ssh_log).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "expected 1 SSH call for --host devbox: {lines:?}"
        );
        assert!(lines[0].starts_with("user@devbox.corp|"));
        assert!(lines[0].contains("vignoble update --yes --check'"));

        fs::remove_file(&ssh_log).unwrap();
        execute_update_with_context(
            &UpdateArgs {
                all: true,
                check: true,
                ..Default::default()
            },
            &expand_ctx,
            Some(tmp.path()),
            Some(&fake_ssh),
            Some(&control_dir),
        )
        .unwrap();

        let all_logged = fs::read_to_string(&ssh_log).unwrap();
        let mut all_lines: Vec<&str> = all_logged.lines().collect();
        all_lines.sort();
        assert_eq!(
            all_lines.len(),
            2,
            "expected once-per-host-key SSH calls for --all: {all_lines:?}"
        );
        assert!(all_lines[0].starts_with("user@10.0.0.5|"));
        assert!(all_lines[0].contains("vignoble update --yes --check'"));
        assert!(all_lines[1].starts_with("user@devbox.corp|"));
        assert!(all_lines[1].contains("vignoble update --yes --check'"));
    }
}
