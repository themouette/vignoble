pub mod commands;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use cli_core::{
    config::discover_cascading_paths,
    parcelle::VIGNOBLE_APP_NAME,
    ui::{agent_symbols_help_section, color_str, sync_symbols_help_section},
};
use commands::{
    claim::{self, ClaimArgs},
    detach::{self, DetachArgs},
    list::{self, ListArgs},
    plant::{self, PlantArgs},
    release::{self, ReleaseArgs},
    uproot::{self, UprootArgs},
    visit::{self, VisitArgs},
};
use git_core::GitRunner;
use std::{env, ffi::OsString};

fn config_help_section() -> String {
    let cwd = env::current_dir().unwrap_or_default();
    let main_repo_root = GitRunner::new(&cwd, false).main_repo_root().ok();
    let active_paths = discover_cascading_paths(VIGNOBLE_APP_NAME, &cwd, main_repo_root.as_deref());

    if active_paths.is_empty() {
        format!(
            "Configuration:\n\
             \x20 No configuration file found (using built-in defaults).\n\
             \x20 You can configure parcelle in:\n\
             \x20   - {} or {} (global)\n\
             \x20   - {} (dynamic parcelle registry)",
            color_str("~/.config/vignoble/config.toml", "cyan"),
            color_str("~/.config/vignoble.toml", "cyan"),
            color_str("~/.config/vignoble/parcelles.toml", "cyan"),
        )
    } else {
        let list = active_paths
            .iter()
            .map(|p| format!("  * {}", color_str(&p.display().to_string(), "cyan")))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "Configuration files in use (lowest to highest precedence):\n{}",
            list
        )
    }
}

fn grouped_commands_help() -> String {
    format!(
        "{}\n\
         \x20 {:<10} List ceps and worker status across local and remote parcelles (default) [alias: ls]\n\
         \x20 {:<10} Register a repository in ~/.config/vignoble/parcelles.toml\n\
         \x20 {:<10} Remove a registered parcelle from ~/.config/vignoble/parcelles.toml [alias: rm]\n\n\
         {}\n\
         \x20 {:<10} Visit a parcelle or cep (cd locally or open an SSH + tmux session remotely)\n\
         \x20 {:<10} Claim an available cep in a parcelle and switch into it\n\
         \x20 {:<10} Detach HEAD in a parcelle's cep while preserving its claim lock\n\
         \x20 {:<10} Release a parcelle's cep back to the pool\n\
         \x20 {:<10} Print this message or the help of the given subcommand(s)",
        color_str("Parcelle Registry & Inventory:", "bold"),
        color_str("list", "cyan"),
        color_str("plant", "cyan"),
        color_str("uproot", "cyan"),
        color_str("Navigation & Worktree Lifecycle:", "bold"),
        color_str("visit", "cyan"),
        color_str("claim", "cyan"),
        color_str("detach", "cyan"),
        color_str("release", "cyan"),
        color_str("help", "cyan"),
    )
}

fn colored_after_help() -> String {
    let bin_name = "parcelle";

    format!(
        "{}\n\n\
         {}\n\n\
         Parcelle name resolution precedence:\n\
         \x20 1. Exact full-name match (e.g. 'web-ui' or 'devbox/web-ui')\n\
         \x20 2. Unambiguous repository suffix match ('<host>/<query>')\n\
         \x20 3. Unambiguous host prefix match ('<query>/<repo>')\n\n\
         More usage examples:\n\n\
         \x20 # List all ceps and worker status across local and remote parcelles\n\
         \x20 {bin_name}\n\
         \x20 {bin_name} list --json\n\n\
         \x20 # Filter inventory to a single parcelle by full or short name\n\
         \x20 {bin_name} list web-ui\n\n\
         \x20 # Visit a local or remote parcelle or cep (requires `eval \"$(vignoble shell-init)\"`)\n\
         \x20 {bin_name} visit web-ui:syrah\n\
         \x20 {bin_name} visit devbox/web-ui:syrah\n\n\
         \x20 # Claim an available cep in a parcelle (creating one if needed) and switch into it\n\
         \x20 {bin_name} claim --create -b feat/login -m \"working on login\" web-ui\n\
         \x20 {bin_name} claim --create devbox/web-ui\n\n\
         \x20 # Detach HEAD or release a cep back to the pool\n\
         \x20 {bin_name} detach web-ui:syrah\n\
         \x20 {bin_name} release --no-tick devbox/web-ui:syrah\n\n\
         \x20 # Register the current Git repository in ~/.config/vignoble/parcelles.toml\n\
         \x20 {bin_name} plant .\n\n\
         \x20 # Register a repository under a custom parcelle name\n\
         \x20 {bin_name} plant --name work/web-ui ~/work/web-ui\n\n\
         \x20 # Register a remote SSH repository and push ~/.config/vignoble/repos/<repo>.toml\n\
         \x20 {bin_name} plant --sync-config user@devbox:~/projects/web-ui\n\n\
         \x20 # Remove a registered parcelle from ~/.config/vignoble/parcelles.toml\n\
         \x20 {bin_name} uproot web-ui\n\n\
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
    name = "parcelle",
    version = env!("PARCELLE_VERSION"),
    about = "Manage local and remote repositories across your vignoble workspace",
    help_template = top_level_help_template(),
    after_help = colored_after_help()
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Turn on debug output
    #[arg(short = 'd', long = "debug", env = "PARCELLE_DEBUG", global = true)]
    pub debug: bool,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// List ceps and worker status across local and remote parcelles (default)
    #[command(visible_alias = "ls")]
    List(ListArgs),

    /// Register a repository in ~/.config/vignoble/parcelles.toml
    Plant(PlantArgs),

    /// Remove a registered parcelle from ~/.config/vignoble/parcelles.toml
    #[command(visible_alias = "rm")]
    Uproot(UprootArgs),

    /// Visit a parcelle or cep (cd locally or open an interactive SSH + tmux session remotely)
    Visit(VisitArgs),

    /// Claim an available cep in a parcelle and switch into it
    Claim(ClaimArgs),

    /// Detach HEAD in a parcelle's cep while preserving its claim lock
    Detach(DetachArgs),

    /// Release a parcelle's cep back to the pool (detaches HEAD, unlocks, and triggers `saisonnier tick`)
    Release(ReleaseArgs),
}

pub fn build_cli() -> clap::Command {
    Cli::command()
}

pub fn run(cli: Cli) -> Result<()> {
    match cli
        .command
        .unwrap_or_else(|| Commands::List(ListArgs::default()))
    {
        Commands::List(args) => list::execute(&args, cli.debug),
        Commands::Plant(args) => plant::execute(&args, cli.debug),
        Commands::Uproot(args) => uproot::execute(&args),
        Commands::Visit(args) => visit::execute(&args, cli.debug),
        Commands::Claim(args) => claim::execute(&args, cli.debug),
        Commands::Detach(args) => detach::execute(&args, cli.debug),
        Commands::Release(args) => release::execute(&args, cli.debug),
    }
}

pub fn run_from<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = Cli::parse_from(args);
    run(cli)
}

pub fn main_from_args<I, T>(args: I) -> !
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = Cli::parse_from(args);
    let debug = cli.debug;

    if let Err(err) = run(cli) {
        if debug {
            eprintln!("{:?}", err);
        } else {
            eprintln!("{}", color_str(&format!("Error: {}", err), "red"));
        }
        std::process::exit(1);
    }
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_debug_assert() {
        Cli::command().debug_assert();
    }

    #[test]
    fn test_cli_parses_list_plant_and_uproot_aliases() {
        let bare = Cli::try_parse_from(["parcelle"]).unwrap();
        assert!(bare.command.is_none());

        let ls_filtered = Cli::try_parse_from(["parcelle", "ls", "web-ui", "--json"]).unwrap();
        match ls_filtered.command {
            Some(Commands::List(args)) => {
                assert_eq!(args.parcelle.as_deref(), Some("web-ui"));
                assert!(args.json);
            }
            other => panic!("expected List via ls alias, got {:?}", other),
        }

        let plant_default = Cli::try_parse_from(["parcelle", "plant"]).unwrap();
        match plant_default.command {
            Some(Commands::Plant(args)) => {
                assert_eq!(args.target, ".");
                assert_eq!(args.name, None);
                assert!(!args.sync_config);
                assert!(!args.yes);
            }
            other => panic!("expected Plant, got {:?}", other),
        }

        let plant_named = Cli::try_parse_from([
            "parcelle",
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
                assert_eq!(args.target, "user@devbox:repos/web-ui");
                assert_eq!(args.name.as_deref(), Some("work/web-ui"));
                assert!(args.sync_config);
                assert!(args.yes);
            }
            other => panic!("expected Plant, got {:?}", other),
        }

        let uproot_rm = Cli::try_parse_from(["parcelle", "rm", "web-ui"]).unwrap();
        match uproot_rm.command {
            Some(Commands::Uproot(args)) => assert_eq!(args.parcelle, "web-ui"),
            other => panic!("expected Uproot via rm alias, got {:?}", other),
        }

        let visit_cmd = Cli::try_parse_from([
            "parcelle",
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

        let claim_cmd = Cli::try_parse_from([
            "parcelle",
            "claim",
            "-b",
            "feat/auth",
            "-m",
            "working on auth",
            "--create",
            "--shell-eval",
            "web-ui:syrah",
        ])
        .unwrap();
        match claim_cmd.command {
            Some(Commands::Claim(args)) => {
                assert_eq!(args.target, "web-ui:syrah");
                assert_eq!(args.branch.as_deref(), Some("feat/auth"));
                assert_eq!(args.reason.as_deref(), Some("working on auth"));
                assert!(args.create);
                assert!(args.shell_eval);
            }
            other => panic!("expected Claim, got {:?}", other),
        }

        let detach_cmd = Cli::try_parse_from(["parcelle", "detach", "web-ui:syrah"]).unwrap();
        match detach_cmd.command {
            Some(Commands::Detach(args)) => assert_eq!(args.target, "web-ui:syrah"),
            other => panic!("expected Detach, got {:?}", other),
        }

        let release_cmd =
            Cli::try_parse_from(["parcelle", "release", "--no-tick", "devbox/web-ui:syrah"])
                .unwrap();
        match release_cmd.command {
            Some(Commands::Release(args)) => {
                assert_eq!(args.target, "devbox/web-ui:syrah");
                assert!(args.no_tick);
            }
            other => panic!("expected Release, got {:?}", other),
        }
    }
}
