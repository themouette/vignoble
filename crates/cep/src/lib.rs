pub mod commands;
pub mod config;
pub mod names;
pub mod parcelle;

use anyhow::Result;
use clap::{CommandFactory, Parser, Subcommand};
use cli_core::{
    config::PathExpandContext,
    ui::{
        agent_symbols_help_section, exit_on_cli_result, format_config_help_section,
        sync_symbols_help_section,
    },
};
use commands::{
    cd::{self, CdArgs},
    claim::{self, ClaimArgs},
    create::{self, CreateArgs},
    detach::{self, DetachArgs},
    ensure_not_managed_saisonnier,
    list::{self, ListArgs},
    main_wt::{self, MainArgs},
    release::{self, ReleaseArgs},
    remove::{self, RemoveArgs},
    ExecutionContext,
};
use config::discover_config_paths;
use git_core::GitRunner;
use std::{env, ffi::OsString};

pub const VERSION: &str = cli_core::version::SUITE_VERSION;

fn config_help_section() -> String {
    let cwd = env::current_dir().unwrap_or_default();
    let main_repo_root = GitRunner::new(&cwd, false).main_repo_root().ok();
    let active_paths = discover_config_paths(&cwd, main_repo_root.as_deref());
    format_config_help_section(&active_paths, true)
}

fn colored_after_help() -> String {
    let bin_name = "cep";

    format!(
        "{}\n\n\
         {}\n\n\
         Target resolution precedence:\n\
         \x20 1. '<parcelle>[:<cep>]' when the target contains ':' and is not a local path\n\
         \x20 2. Worktree short name (e.g. 'syrah', 'merlot')\n\
         \x20 3. Checked-out branch name (e.g. 'feat/login')\n\
         \x20 4. Filesystem path\n\n\
         More usage examples:\n\n\
         \x20 # List all worktrees (including detached/unclaimed pool worktrees)\n\
         \x20 {bin_name}\n\
         \x20 {bin_name} list -P web-ui\n\n\
         \x20 # Create a new detached worktree with a random French grape variety name\n\
         \x20 {bin_name} create\n\n\
         \x20 # Claim an available worktree and check out a branch\n\
         \x20 {bin_name} claim -b feat/login -m \"working on login\"\n\
         \x20 {bin_name} claim --create -b feat/login -P devbox/web-ui\n\n\
         \x20 # Release a worktree back to the pool (detaches HEAD, unlocks, and triggers `saisonnier tick`)\n\
         \x20 {bin_name} release syrah\n\
         \x20 {bin_name} release --no-tick devbox/web-ui:syrah\n\n\
         \x20 # View, enable, or disable main worktree pool fallback (cep.use-main-worktree)\n\
         \x20 {bin_name} main --enable\n\
         \x20 {bin_name} main -P devbox/web-ui --enable\n\n\
         \x20 # Navigate between worktrees or parcelles (requires `eval \"$(vignoble shell-init)\"`)\n\
         \x20 {bin_name} cd syrah\n\
         \x20 {bin_name} cd web-ui:syrah\n\
         \x20 {bin_name} cd -\n\n\
         {}",
        sync_symbols_help_section(),
        agent_symbols_help_section(),
        config_help_section(),
        bin_name = bin_name,
    )
}

#[derive(Parser, Debug)]
#[command(
    name = "cep",
    version = VERSION,
    about = "Manage a pool of long-living, reusable git worktrees",
    after_help = colored_after_help()
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Target parcelle (by full name, repo short name, host key for the current repository, name prefix, local path, or '[user@]host:path')
    #[arg(short = 'P', long = "parcelle")]
    pub parcelle: Option<String>,

    /// Turn on debug output
    #[arg(short = 'd', long = "debug", env = "CEP_DEBUG", global = true)]
    pub debug: bool,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// List all worktrees (including detached/unclaimed worktrees)
    #[command(visible_alias = "ls")]
    List(ListArgs),

    /// Create a new worktree (defaults to random French grape variety in detached HEAD)
    #[command(visible_alias = "new", alias = "add")]
    Create(CreateArgs),

    /// Change directory to a worktree (by name, branch, path, '-' for previous, 'main', or '<parcelle>[:<cep>]')
    Cd(CdArgs),

    /// Detach HEAD in a worktree so it points to no branch (preserves claim status)
    Detach(DetachArgs),

    /// Claim an available worktree for exclusive use (fails if none free unless --create)
    Claim(ClaimArgs),

    /// Release a worktree back to the pool (detaches HEAD, unlocks, and triggers `saisonnier tick`)
    Release(ReleaseArgs),

    /// View, enable, or disable claiming the main worktree when no pooled cep is free
    Main(MainArgs),

    /// Remove one or more worktrees by name, branch, path, or '<parcelle>:<cep>'
    #[command(visible_alias = "rm")]
    Remove(RemoveArgs),
}

impl Commands {
    fn apply_top_level_parcelle(&mut self, top_parcelle: Option<String>) {
        let Some(p) = top_parcelle.filter(|s| !s.trim().is_empty()) else {
            return;
        };
        match self {
            Commands::List(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Create(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Cd(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Detach(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Claim(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Release(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Main(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            Commands::Remove(a) if a.parcelle.is_none() => a.parcelle = Some(p),
            _ => {}
        }
    }
}

pub fn build_cli() -> clap::Command {
    Cli::command()
}

pub fn run(cli: Cli) -> Result<()> {
    let cwd = env::current_dir()?;
    let expand_ctx = PathExpandContext::from_env().ok();

    let mut command = cli
        .command
        .unwrap_or_else(|| Commands::List(ListArgs::default()));
    command.apply_top_level_parcelle(cli.parcelle);

    match command {
        Commands::List(args) => {
            if args
                .parcelle
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty())
            {
                return parcelle::execute_parcelle_list(&args, &cwd, cli.debug);
            }
            let ctx =
                ExecutionContext::load_with_context(&cwd, None, expand_ctx.as_ref(), cli.debug)?;
            list::execute(&ctx)
        }
        Commands::Create(mut args) => {
            let (p_opt, name_opt) = parcelle::resolve_command_parcelle_and_target(
                args.parcelle.as_deref(),
                args.name.as_deref(),
                &cwd,
                expand_ctx.as_ref(),
                "create",
                false,
            )?;
            args.name = name_opt;
            if let Some(p_query) = p_opt {
                return parcelle::execute_parcelle_create(&p_query, &args, &cwd, cli.debug);
            }
            let ctx =
                ExecutionContext::load_with_context(&cwd, None, expand_ctx.as_ref(), cli.debug)?;
            create::execute(&ctx, &args)
        }
        Commands::Cd(args) => {
            let (p_opt, cep_opt) = parcelle::resolve_command_parcelle_and_target(
                args.parcelle.as_deref(),
                args.target.as_deref(),
                &cwd,
                expand_ctx.as_ref(),
                "cd",
                false,
            )?;
            if let Some(p_query) = p_opt {
                return parcelle::execute_parcelle_cd(
                    &p_query,
                    cep_opt.as_deref(),
                    args.shell_eval,
                    &cwd,
                    cli.debug,
                );
            }
            let ctx =
                ExecutionContext::load_with_context(&cwd, None, expand_ctx.as_ref(), cli.debug)?;
            cd::execute(&ctx, &args)
        }
        Commands::Detach(args) => {
            ensure_not_managed_saisonnier("detach")?;
            let (p_opt, cep_opt) = parcelle::resolve_command_parcelle_and_target(
                args.parcelle.as_deref(),
                args.target.as_deref(),
                &cwd,
                expand_ctx.as_ref(),
                "detach",
                true,
            )?;
            if let Some(p_query) = p_opt {
                let cep = cep_opt.expect("require_cep_when_parcelle guarantees cep");
                return parcelle::execute_parcelle_detach(&p_query, &cep, &cwd, cli.debug);
            }
            let ctx =
                ExecutionContext::load_with_context(&cwd, None, expand_ctx.as_ref(), cli.debug)?;
            detach::execute(&ctx, &args)
        }
        Commands::Claim(args) => {
            ensure_not_managed_saisonnier("claim")?;
            let (p_opt, cep_opt) = parcelle::resolve_command_parcelle_and_target(
                args.parcelle.as_deref(),
                args.target.as_deref(),
                &cwd,
                expand_ctx.as_ref(),
                "claim",
                false,
            )?;
            if let Some(p_query) = p_opt {
                return parcelle::execute_parcelle_claim(
                    &p_query,
                    cep_opt.as_deref(),
                    &args,
                    &cwd,
                    cli.debug,
                );
            }
            let ctx =
                ExecutionContext::load_with_context(&cwd, None, expand_ctx.as_ref(), cli.debug)?;
            claim::execute(&ctx, &args)
        }
        Commands::Release(args) => {
            ensure_not_managed_saisonnier("release")?;
            let (p_opt, cep_opt) = parcelle::resolve_command_parcelle_and_target(
                args.parcelle.as_deref(),
                args.target.as_deref(),
                &cwd,
                expand_ctx.as_ref(),
                "release",
                true,
            )?;
            if let Some(p_query) = p_opt {
                let cep = cep_opt.expect("require_cep_when_parcelle guarantees cep");
                return parcelle::execute_parcelle_release(&p_query, &cep, &args, &cwd, cli.debug);
            }
            let ctx =
                ExecutionContext::load_with_context(&cwd, None, expand_ctx.as_ref(), cli.debug)?;
            release::execute(&ctx, &args)
        }
        Commands::Main(args) => {
            if args.enable || args.disable {
                ensure_not_managed_saisonnier("main")?;
            }
            if args
                .parcelle
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty())
            {
                return parcelle::execute_parcelle_main(&args, &cwd, cli.debug);
            }
            let ctx =
                ExecutionContext::load_with_context(&cwd, None, expand_ctx.as_ref(), cli.debug)?;
            main_wt::execute(&ctx, &args)
        }
        Commands::Remove(args) => {
            let expand_ctx = match expand_ctx {
                Some(ctx) => ctx,
                None => PathExpandContext::from_env()?,
            };
            let (resolved_parcelle, cep_targets) = parcelle::resolve_remove_parcelle_targets(
                args.parcelle.as_deref(),
                &args.targets,
                &cwd,
                &expand_ctx,
                cli.debug,
            )?;
            if let Some(ref resolved) = resolved_parcelle {
                return parcelle::execute_parcelle_remove(
                    resolved,
                    cep_targets,
                    args.force,
                    &expand_ctx,
                    cli.debug,
                );
            }
            let ctx =
                ExecutionContext::load_with_context(&cwd, None, Some(&expand_ctx), cli.debug)?;
            remove::execute(&ctx, &args)
        }
    }
}

pub fn main_from_args<I, T>(args: I) -> !
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let collected: Vec<OsString> = args.into_iter().map(Into::into).collect();
    if let Some(raw_input) = cli_core::parcelle::try_parse_internal_complete_parcelles(&collected) {
        cli_core::parcelle::execute_complete_parcelles(&raw_input);
        std::process::exit(0);
    }
    let cli = Cli::parse_from(collected);
    let debug = cli.debug;
    exit_on_cli_result(run(cli), debug)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_debug_assert_and_parcelle_flags() {
        Cli::command().debug_assert();

        let list_p = Cli::try_parse_from(["cep", "list", "-P", "web-ui"]).unwrap();
        match list_p.command {
            Some(Commands::List(args)) => assert_eq!(args.parcelle.as_deref(), Some("web-ui")),
            other => panic!("expected List, got {:?}", other),
        }

        let claim_p = Cli::try_parse_from([
            "cep",
            "claim",
            "--parcelle",
            "devbox/web-ui",
            "-b",
            "feat/x",
            "--create",
        ])
        .unwrap();
        match claim_p.command {
            Some(Commands::Claim(args)) => {
                assert_eq!(args.parcelle.as_deref(), Some("devbox/web-ui"));
                assert_eq!(args.branch.as_deref(), Some("feat/x"));
                assert!(args.create);
            }
            other => panic!("expected Claim, got {:?}", other),
        }

        let main_p =
            Cli::try_parse_from(["cep", "main", "-P", "devbox/web-ui", "--enable"]).unwrap();
        match main_p.command {
            Some(Commands::Main(args)) => {
                assert_eq!(args.parcelle.as_deref(), Some("devbox/web-ui"));
                assert!(args.enable);
                assert!(!args.disable);
            }
            other => panic!("expected Main, got {:?}", other),
        }
    }
}
